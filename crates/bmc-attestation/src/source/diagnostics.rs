// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::borrow::Cow;
use std::error::Error;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bmc_dispatch::{DispatchError, RequestGate};
use bmc_error::SanitizedUriReference;
use serde::Serialize;
use serde::de::DeserializeOwned;
use url::Url;

use super::{
    BmcSession, CredentialReloader, Idempotency, MeasurementRequest, NonceData,
    RedfishAttestationSource, TaskResponse,
};

const MAX_CHECKS: usize = 1024;
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
const MAX_REDFISH_MESSAGE_IDS: usize = 8;
const MAX_REQUEST_PATH_BYTES: usize = 1024;
const REDACTED_PATH_SUFFIX: &str = "[REDACTED]";

#[derive(Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct AttestationDiagnostics {
    pub(super) success: bool,
    pub(super) collected_components: usize,
    pub(super) failed_components: usize,
    pub(super) failed_member_reads: usize,
    pub(super) missing_actions: usize,
    pub(super) missing_task_references: usize,
    checks: Vec<Check>,
    checks_left_out: usize,
    #[serde(skip)]
    component_id: Option<SanitizedUriReference>,
    #[serde(skip)]
    awaiting_task_reference: bool,
    #[serde(skip)]
    pending_check: Option<PendingCheck>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Stage {
    Configuration,
    ComponentIntegrity,
    ComponentMember,
    SignedMeasurementAction,
    Task,
    SignedMeasurements,
    CertificateChain,
    GpuContext,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) enum Outcome {
    Ok,
    HttpError,
    ConnectionError,
    Timeout,
    TransportError,
    InvalidResponse,
    CredentialsRejected,
    RequestRejected,
    NoQualifyingGpuIrot,
    MissingAction,
    MissingTaskReference,
    MissingField,
    TaskFailed,
}

impl Outcome {
    pub(super) fn from_error(error: &(dyn Error + 'static)) -> Self {
        match error.downcast_ref::<DispatchError<reqwest::Error>>() {
            Some(DispatchError::Transport(error)) if error.is_status() => Self::HttpError,
            Some(DispatchError::Transport(error)) if error.is_timeout() => Self::Timeout,
            Some(DispatchError::Transport(error)) if error.is_connect() => Self::ConnectionError,
            Some(DispatchError::Transport(error)) if error.is_decode() => Self::InvalidResponse,
            Some(DispatchError::Transport(_)) => Self::TransportError,
            Some(DispatchError::CredentialsRejected) => Self::CredentialsRejected,
            _ => Self::RequestRejected,
        }
    }
}

#[derive(Default)]
struct ResponseFacts {
    status: Option<u16>,
    location_present: bool,
    redfish_error_code: Option<String>,
    redfish_message_ids: Vec<String>,
}

struct PendingCheck {
    stage: Stage,
    request: Option<RequestFacts>,
    started: Instant,
    response: Arc<ResponseCapture>,
}

#[derive(Default)]
pub(super) struct ResponseCapture(Mutex<ResponseFacts>);

impl ResponseCapture {
    pub(super) async fn send_json<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T, reqwest::Error> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = ResponseFacts::default();
        let mut response = request.send().await?;
        let status = response.status();
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = ResponseFacts {
            status: Some(status.as_u16()),
            location_present: response.headers().contains_key(reqwest::header::LOCATION),
            ..ResponseFacts::default()
        };
        if (status.is_client_error() || status.is_server_error())
            && let Ok((code, message_ids)) =
                tokio::time::timeout(Duration::from_secs(1), redfish_error_details(&mut response))
                    .await
        {
            let mut facts = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            facts.redfish_error_code = code;
            facts.redfish_message_ids = message_ids;
        }
        response.error_for_status()?.json::<T>().await
    }

    fn take(&self) -> ResponseFacts {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[derive(Serialize)]
pub(super) struct RequestFacts {
    method: &'static str,
    path: SanitizedUriReference,
}

impl RequestFacts {
    pub(super) fn new(method: &'static str, reference: &str, url: &Url) -> Self {
        let reference_path = reference.split(['?', '#']).next().unwrap_or_default();
        // The attestation URL builder treats references as path segments. An
        // absolute reference could put its authority and userinfo in the path.
        let path = if reference_path.starts_with("//")
            || reference_path.contains("://")
            || reference_path.contains('\\')
            || reference_path
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            || Url::parse(reference_path).is_ok()
        {
            Cow::Borrowed("")
        } else {
            let path = url.path();
            // The builder percent-encodes query and fragment delimiters when
            // they appear in a reference. Show the delimiter so the redacted
            // request can be distinguished from a request without the suffix.
            let suffix = ["%3F", "%23"]
                .into_iter()
                .filter_map(|delimiter| path.find(delimiter).map(|start| start + delimiter.len()))
                .min();
            match suffix {
                Some(end) if end + REDACTED_PATH_SUFFIX.len() <= MAX_REQUEST_PATH_BYTES => {
                    Cow::Owned(format!("{}{REDACTED_PATH_SUFFIX}", &path[..end]))
                }
                None if path.len() <= MAX_REQUEST_PATH_BYTES => Cow::Borrowed(path),
                _ => Cow::Borrowed(""),
            }
        };
        Self {
            method,
            path: SanitizedUriReference::new(path),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Check {
    stage: Stage,
    pub(super) outcome: Outcome,
    #[serde(flatten)]
    request: Option<RequestFacts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    component_id: Option<SanitizedUriReference>,
    #[serde(skip_serializing_if = "Option::is_none")]
    elapsed_ms: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    redfish_error_code: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    redfish_message_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    location_present: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_reference_present: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) task_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) task_status: Option<&'static str>,
}

impl AttestationDiagnostics {
    pub(super) fn set_component(&mut self, component_id: Option<&str>) {
        self.component_id = component_id.map(|id| {
            let id = id.split(['?', '#']).next().unwrap_or_default();
            let id = SanitizedUriReference::new(id);
            SanitizedUriReference::new(id.chars().take(128).collect::<String>())
        });
    }

    pub(super) fn component_id(&self) -> Option<&str> {
        self.component_id.as_deref()
    }

    fn start_request(
        &mut self,
        stage: Stage,
        request: Option<RequestFacts>,
    ) -> Arc<ResponseCapture> {
        let response = Arc::new(ResponseCapture::default());
        // Keep the response capture with the report. The task timer can drop
        // an in-flight request after it has already received HTTP headers.
        self.pending_check = Some(PendingCheck {
            stage,
            request,
            started: Instant::now(),
            response: Arc::clone(&response),
        });
        response
    }

    fn finish_request(&mut self, outcome: Outcome) {
        if let Some(check) = self.pending_check.take() {
            let response = check.response.take();
            let outcome = if matches!(outcome, Outcome::Timeout)
                && matches!(response.status, Some(400..=599))
            {
                Outcome::HttpError
            } else {
                outcome
            };
            self.record(
                check.stage,
                outcome,
                Some(check.started.elapsed()),
                check.request,
                response,
            );
        }
    }

    pub(super) fn note_task_timeout(&mut self, elapsed: Duration) {
        if self.pending_check.is_some() {
            self.finish_request(Outcome::Timeout);
        } else {
            self.record_summary(Stage::Task, Outcome::Timeout, Some(elapsed));
        }
    }

    pub(super) fn note_task_state(&mut self, task: &TaskResponse) {
        if let Some(check) = self.last_check() {
            check.task_state = task.task_state.as_deref().map(task_state_label);
            check.task_status = task.task_status.as_deref().map(task_status_label);
        }
    }

    pub(super) fn record_summary(
        &mut self,
        stage: Stage,
        outcome: Outcome,
        elapsed: Option<Duration>,
    ) {
        self.record(stage, outcome, elapsed, None, ResponseFacts::default());
    }

    fn record(
        &mut self,
        stage: Stage,
        outcome: Outcome,
        elapsed: Option<Duration>,
        request: Option<RequestFacts>,
        response: ResponseFacts,
    ) {
        let action = matches!(stage, Stage::SignedMeasurementAction);
        if action {
            self.awaiting_task_reference = response.status == Some(202);
        }
        if self.checks.len() == MAX_CHECKS {
            self.checks_left_out += 1;
            return;
        }
        self.checks.push(Check {
            stage,
            outcome,
            request,
            component_id: self.component_id.clone(),
            elapsed_ms: elapsed.map(|elapsed| elapsed.as_millis()),
            http_status: response.status,
            redfish_error_code: response.redfish_error_code,
            redfish_message_ids: response.redfish_message_ids,
            location_present: action.then_some(response.location_present),
            task_reference_present: (action && response.status == Some(202)).then_some(false),
            task_state: None,
            task_status: None,
        });
    }

    pub(super) fn note_task_reference(&mut self, present: bool) -> bool {
        let missing = self.awaiting_task_reference && !present;
        if missing {
            self.missing_task_references += 1;
        }
        if let Some(check) = self.last_check() {
            check.task_reference_present = Some(present);
            if missing {
                check.outcome = Outcome::MissingTaskReference;
            }
        }
        missing
    }

    pub(super) fn last_check(&mut self) -> Option<&mut Check> {
        (self.checks_left_out == 0)
            .then(|| self.checks.last_mut())
            .flatten()
    }
}

impl RedfishAttestationSource {
    /// Exercise the normal collection path and return bounded diagnostic facts.
    /// The caller supplies a local nonce and controls which BMCs to check.
    pub async fn diagnose(
        &self,
        target: &crate::config::Target,
        nonce: &NonceData,
        request: &MeasurementRequest,
        gate: RequestGate,
        reload_credentials: &CredentialReloader<'_>,
    ) -> AttestationDiagnostics {
        let mut diagnostics = AttestationDiagnostics::default();
        let Ok(mut session) = self.session(target, gate, reload_credentials) else {
            diagnostics.record_summary(Stage::Configuration, Outcome::RequestRejected, None);
            return diagnostics;
        };
        session.diagnostics = Some(diagnostics);
        let result = self
            .collect_session_report(&mut session, nonce, request)
            .await;
        let mut diagnostics = session
            .diagnostics
            .take()
            .expect("diagnostics were enabled");
        if let Ok((report, _)) = result {
            diagnostics.collected_components = report.evidences.len();
            diagnostics.failed_components = report.errors.len();
            diagnostics.success = !report.evidences.is_empty()
                && report.errors.is_empty()
                && diagnostics.failed_member_reads == 0
                && diagnostics.missing_actions == 0
                && diagnostics.missing_task_references == 0;
        }
        diagnostics
    }
}

impl BmcSession<'_> {
    pub(super) fn last_check(&mut self) -> Option<&mut Check> {
        self.diagnostics.as_mut()?.last_check()
    }

    pub(super) fn log_diagnostic_step(&self, message: &str) {
        if let Some(diagnostics) = &self.diagnostics {
            tracing::info!(
                bmc_mac = %self.target.bmc_mac,
                component_id = diagnostics.component_id(),
                "{message}"
            );
        }
    }

    pub(super) fn describe_request(
        &self,
        method: &'static str,
        reference: &str,
        url: &Url,
    ) -> Option<RequestFacts> {
        self.diagnostics.as_ref()?;
        Some(RequestFacts::new(method, reference, url))
    }

    pub(super) fn start_component_check(
        &mut self,
        component_id: &str,
        component_number: usize,
        component_count: usize,
    ) -> Option<Instant> {
        let diagnostics = self.diagnostics.as_mut()?;
        diagnostics.set_component(Some(component_id));
        tracing::info!(
            bmc_mac = %self.target.bmc_mac,
            component_id = diagnostics.component_id(),
            component_number,
            component_count,
            action = "SPDMGetSignedMeasurements",
            "GPU IRoT attestation check started"
        );
        Some(Instant::now())
    }

    pub(super) fn finish_component_check(
        &self,
        started: Option<Instant>,
        component_number: usize,
        component_count: usize,
        evidence_collected: bool,
    ) {
        if let (Some(diagnostics), Some(started)) = (&self.diagnostics, started) {
            tracing::info!(
                bmc_mac = %self.target.bmc_mac,
                component_id = diagnostics.component_id(),
                component_number,
                component_count,
                evidence_collected,
                elapsed_ms = started.elapsed().as_millis(),
                "GPU IRoT attestation check finished"
            );
        }
    }

    pub(super) fn log_component_member_count(&self, member_count: usize) {
        if self.diagnostics.is_some() {
            tracing::info!(
                bmc_mac = %self.target.bmc_mac,
                member_count,
                "checking ComponentIntegrity members for GPU IRoTs and measurement actions"
            );
        }
    }

    pub(super) fn log_task_wait(&self, timeout: Duration) {
        if let Some(diagnostics) = &self.diagnostics {
            tracing::info!(
                bmc_mac = %self.target.bmc_mac,
                component_id = diagnostics.component_id(),
                timeout_seconds = timeout.as_secs(),
                "waiting for GPU IRoT measurement task"
            );
        }
    }

    pub(super) async fn request_json<T: DeserializeOwned>(
        &mut self,
        stage: Stage,
        idempotency: Idempotency,
        request_facts: Option<RequestFacts>,
        request: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<T, Box<dyn Error>> {
        let Some(diagnostics) = &mut self.diagnostics else {
            return self.send_json(idempotency, request, None).await;
        };
        let capture = diagnostics.start_request(stage, request_facts);
        let result = self.send_json(idempotency, request, Some(&capture)).await;
        if let Some(diagnostics) = &mut self.diagnostics {
            let outcome = match &result {
                Ok(_) => Outcome::Ok,
                Err(error) => Outcome::from_error(error.as_ref()),
            };
            diagnostics.finish_request(outcome);
        }
        result
    }
}

fn task_state_label(state: &str) -> &'static str {
    match state.to_ascii_lowercase().as_str() {
        "new" => "New",
        "starting" => "Starting",
        "running" => "Running",
        "suspended" => "Suspended",
        "interrupted" => "Interrupted",
        "pending" => "Pending",
        "stopping" => "Stopping",
        "completed" => "Completed",
        "killed" => "Killed",
        "exception" => "Exception",
        "cancelled" | "canceled" => "Cancelled",
        _ => "Unknown",
    }
}

fn task_status_label(status: &str) -> &'static str {
    match status.to_ascii_lowercase().as_str() {
        "ok" => "OK",
        "warning" => "Warning",
        "critical" => "Critical",
        _ => "Unknown",
    }
}

/// Keep only registry IDs from a small Redfish error response.
async fn redfish_error_details(response: &mut reqwest::Response) -> (Option<String>, Vec<String>) {
    let mut body = Vec::new();
    loop {
        let chunk = match response.chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(_) => return (None, Vec::new()),
        };
        if chunk.len() > MAX_ERROR_BODY_BYTES - body.len() {
            return (None, Vec::new());
        }
        body.extend_from_slice(&chunk);
    }
    let Ok(json) = serde_json::from_slice(&body) else {
        return (None, Vec::new());
    };
    parse_redfish_error_details(&json)
}

fn parse_redfish_error_details(json: &serde_json::Value) -> (Option<String>, Vec<String>) {
    let code = json
        .pointer("/error/code")
        .and_then(serde_json::Value::as_str)
        .filter(|id| is_registry_id(id));
    let mut message_ids = Vec::new();
    if let Some(messages) = json
        .pointer("/error/@Message.ExtendedInfo")
        .and_then(serde_json::Value::as_array)
    {
        for id in messages
            .iter()
            .filter_map(|message| message.get("MessageId")?.as_str())
            .filter(|id| is_registry_id(id))
        {
            if code == Some(id) || message_ids.contains(&id) {
                continue;
            }
            message_ids.push(id);
            if message_ids.len() == MAX_REDFISH_MESSAGE_IDS {
                break;
            }
        }
    }
    (
        code.map(str::to_owned),
        message_ids.into_iter().map(str::to_owned).collect(),
    )
}

fn is_registry_id(code: &str) -> bool {
    if code.len() > 128 {
        return false;
    }
    let mut parts = code.split('.');
    let is_identifier = |value: &str| {
        value.starts_with(|c: char| c.is_ascii_alphabetic())
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
    };
    parts.next().is_some_and(is_identifier)
        && parts.next_back().is_some_and(is_identifier)
        && parts.clone().count() >= 2
        && parts.all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
}

/// Write an attestation diagnostics report to a local output stream.
///
/// # Errors
///
/// Returns an error if the report cannot be written.
pub fn write_diagnostics_report(
    bmcs: &[(String, AttestationDiagnostics)],
    collector_version: &str,
    mut writer: impl Write,
) -> io::Result<()> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Bmc<'a> {
        bmc_mac: &'a str,
        #[serde(flatten)]
        diagnostics: &'a AttestationDiagnostics,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Report<'a> {
        generated_at: String,
        collector_version: &'a str,
        bmcs: Vec<Bmc<'a>>,
    }

    let report = Report {
        generated_at: super::now_rfc3339(),
        collector_version,
        bmcs: bmcs
            .iter()
            .map(|(bmc_mac, diagnostics)| Bmc {
                bmc_mac,
                diagnostics,
            })
            .collect(),
    };
    serde_json::to_writer_pretty(&mut writer, &report)?;
    writeln!(writer)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{MAX_REDFISH_MESSAGE_IDS, parse_redfish_error_details};

    #[test]
    fn extended_error_ids_are_validated_deduplicated_and_bounded() {
        let general_error = "Base.1.16.GeneralError";
        let insufficient_privilege = "Base.1.16.InsufficientPrivilege";
        let mut messages = vec![
            json!({"MessageId": general_error}),
            json!({"MessageId": "https://bmc.example/task?token=private"}),
            json!({"MessageId": 42}),
            json!({"MessageId": insufficient_privilege, "MessageArgs": ["private"]}),
            json!({"MessageId": insufficient_privilege}),
        ];
        messages.extend(
            (1..=MAX_REDFISH_MESSAGE_IDS)
                .map(|index| json!({"MessageId": format!("Base.1.16.ExtraReason{index}")})),
        );
        let response = json!({"error": {"code": general_error, "@Message.ExtendedInfo": messages}});
        let (code, message_ids) = parse_redfish_error_details(&response);

        let expected_ids = std::iter::once(insufficient_privilege.to_owned())
            .chain(
                (1..MAX_REDFISH_MESSAGE_IDS).map(|index| format!("Base.1.16.ExtraReason{index}")),
            )
            .collect::<Vec<_>>();
        assert_eq!(code.as_deref(), Some(general_error));
        assert_eq!(message_ids, expected_ids);
    }

    #[test]
    fn extended_error_ids_are_kept_when_the_top_level_code_is_invalid() {
        let response = json!({"error": {
            "code": "private",
            "@Message.ExtendedInfo": [{"MessageId": "Base.1.16.InsufficientPrivilege"}]
        }});

        assert_eq!(
            parse_redfish_error_details(&response),
            (None, vec!["Base.1.16.InsufficientPrivilege".to_owned()])
        );
    }
}
