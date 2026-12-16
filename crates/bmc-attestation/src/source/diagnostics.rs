// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::borrow::Cow;
use std::error::Error;
use std::io::{self, Write};
use std::time::Duration;

use bmc_dispatch::DispatchError;
use bmc_error::SanitizedUriReference;
use serde::Serialize;
use url::Url;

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
    pub(super) missing_actions: usize,
    pub(super) missing_task_references: usize,
    checks: Vec<Check>,
    checks_left_out: usize,
    #[serde(skip)]
    component_id: Option<SanitizedUriReference>,
    #[serde(skip)]
    awaiting_task_reference: bool,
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
pub(super) struct ResponseFacts {
    pub(super) status: Option<u16>,
    pub(super) location_present: bool,
    pub(super) redfish_error_code: Option<String>,
    pub(super) redfish_message_ids: Vec<String>,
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
            let id = SanitizedUriReference::new(id);
            SanitizedUriReference::new(id.chars().take(128).collect::<String>())
        });
    }

    pub(super) fn component_id(&self) -> Option<&str> {
        self.component_id.as_deref()
    }

    pub(super) fn record(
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

/// Keep only registry IDs from a small Redfish error response.
pub(super) async fn redfish_error_details(
    response: &mut reqwest::Response,
) -> (Option<String>, Vec<String>) {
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
