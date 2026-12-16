// Copyright (c) 2025-2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
// SPDX-License-Identifier: Apache-2.0

use std::error::Error;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine;
use bmc_dispatch::{DispatchError, FailureKind, RequestGate};
use http_proxy::{ProxyScope, client_builder};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::time::{Instant as TokioInstant, error::Elapsed, sleep_until, timeout_at};
use url::Url;

mod diagnostics;

pub use diagnostics::{AttestationDiagnostics, write_diagnostics_report};
use diagnostics::{Check, Outcome, RequestFacts, ResponseFacts, Stage};

const DEFAULT_SPDM_SLOT_ID: u8 = 0;
/// Identifies collector traffic in BMC access logs.
const USER_AGENT: &str = "fleet-intelligence-oob-collector";

#[derive(Clone)]
pub struct RedfishAttestationSource {
    proxy_url: Option<Url>,
    port: u16,
    task_timeout: Duration,
    task_poll_interval: Duration,
    client: reqwest::Client,
}

#[derive(Clone, Debug)]
pub struct MeasurementRequest {
    pub measurement_indices: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct NonceData {
    pub nonce: String,
    pub nonce_refresh_timestamp: Option<String>,
}

pub struct SourceRecord {
    pub target: crate::config::Target,
    pub collected_at: String,
    pub nonce_refresh_timestamp: Option<String>,
    pub result: Result<RedfishAttestationReport, String>,
    /// The failure was a credential rejection or a transient error, so the
    /// target is worth another attempt later in the cycle.
    pub retryable: bool,
}

impl SourceRecord {
    pub fn failed(
        target: crate::config::Target,
        nonce_refresh_timestamp: Option<String>,
        error: impl Into<String>,
    ) -> Self {
        Self {
            target,
            collected_at: now_rfc3339(),
            nonce_refresh_timestamp,
            result: Err(error.into()),
            retryable: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RedfishAttestationReport {
    pub evidences: Vec<AttestationEvidenceData>,
    pub errors: Vec<ComponentErrorData>,
}

#[derive(Clone, Debug)]
pub struct AttestationEvidenceData {
    pub component_id: String,
    pub arch: Option<String>,
    pub vbios_version: Option<String>,
    pub nonce: String,
    pub evidence: String,
    pub certificate: String,
    pub version: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ComponentErrorData {
    pub component_id: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug)]
struct ComponentCandidate {
    id: String,
    action_target: String,
}

#[derive(Clone, Debug, Default)]
struct GpuContext {
    arch: Option<String>,
    vbios_version: Option<String>,
}

/// Resolves current credentials for a target whose identity and endpoint stay fixed.
pub type CredentialReloader<'a> =
    dyn Fn(&crate::config::Target) -> Result<(String, String), Box<dyn Error>> + Send + Sync + 'a;

struct BmcSession<'a> {
    target: crate::config::Target,
    base_url: Url,
    gate: RequestGate,
    reload_credentials: &'a CredentialReloader<'a>,
    credentials_reloaded: bool,
    proxy: bool,
    diagnostics: Option<AttestationDiagnostics>,
}

/// Whether a request may be sent again after a transient failure.
#[derive(Clone, Copy)]
enum Idempotency {
    Retry,
    /// The request has side effects, such as a measurement `POST`.
    SendOnce,
}

impl BmcSession<'_> {
    fn last_check(&mut self) -> Option<&mut Check> {
        self.diagnostics.as_mut()?.last_check()
    }

    fn log_diagnostic_step(&self, message: &str) {
        if let Some(diagnostics) = &self.diagnostics {
            tracing::info!(
                bmc_mac = %self.target.bmc_mac,
                component_id = diagnostics.component_id(),
                "{message}"
            );
        }
    }

    fn describe_request(
        &self,
        method: &'static str,
        reference: &str,
        url: &Url,
    ) -> Option<RequestFacts> {
        self.diagnostics.as_ref()?;
        Some(RequestFacts::new(method, reference, url))
    }

    async fn request_json<T: serde::de::DeserializeOwned>(
        &mut self,
        stage: Stage,
        idempotency: Idempotency,
        request_facts: Option<RequestFacts>,
        deadline: Option<TokioInstant>,
        request: impl Fn() -> reqwest::RequestBuilder,
    ) -> Result<T, Box<dyn Error>> {
        let started = self.diagnostics.as_ref().map(|_| Instant::now());
        let response = started.map(|_| Mutex::new(ResponseFacts::default()));
        let send = self.send_json(idempotency, request, response.as_ref());
        // Cancel the request inside the recorder so a task deadline cannot
        // discard the path or response headers the collector already saw.
        let result = if let Some(deadline) = deadline {
            timeout_at(deadline, send)
                .await
                .unwrap_or_else(|error| Err(error.into()))
        } else {
            send.await
        };
        if let Some(diagnostics) = &mut self.diagnostics {
            let facts = response
                .and_then(|response| response.into_inner().ok())
                .unwrap_or_default();
            let outcome = match &result {
                Ok(_) => Outcome::Ok,
                Err(error) if error.is::<Elapsed>() => match facts.status {
                    Some(400..=599) => Outcome::HttpError,
                    _ => Outcome::Timeout,
                },
                Err(error) => Outcome::from_error(error.as_ref()),
            };
            diagnostics.record(
                stage,
                outcome,
                started.map(|time| time.elapsed()),
                request_facts,
                facts,
            );
        }
        result
    }

    async fn send_json<T: serde::de::DeserializeOwned>(
        &mut self,
        idempotency: Idempotency,
        request: impl Fn() -> reqwest::RequestBuilder,
        response_facts: Option<&Mutex<ResponseFacts>>,
    ) -> Result<T, Box<dyn Error>> {
        loop {
            let credentials = if self.proxy {
                bmc_dispatch::BmcCredentials::Anonymous
            } else {
                bmc_dispatch::BmcCredentials::new(
                    self.target.username.clone(),
                    self.target.password.clone(),
                )
            };
            let forwarded = if self.proxy {
                Some(bmc_dispatch::proxy::forwarded_header(&self.target.bmc_mac)?)
            } else {
                None
            };
            let send = || async {
                let request = match &forwarded {
                    Some(header) => request().header(reqwest::header::FORWARDED, header.clone()),
                    None => {
                        request().basic_auth(&self.target.username, Some(&self.target.password))
                    }
                };
                if let Some(facts) = response_facts {
                    *facts.lock().unwrap_or_else(PoisonError::into_inner) =
                        ResponseFacts::default();
                }
                let mut response = request.send().await?;
                if let Some(facts) = response_facts {
                    let status = response.status();
                    *facts.lock().unwrap_or_else(PoisonError::into_inner) = ResponseFacts {
                        status: Some(status.as_u16()),
                        location_present: response
                            .headers()
                            .contains_key(reqwest::header::LOCATION),
                        ..ResponseFacts::default()
                    };
                    if (status.is_client_error() || status.is_server_error())
                        && let Ok((code, message_ids)) = tokio::time::timeout(
                            Duration::from_secs(1),
                            diagnostics::redfish_error_details(&mut response),
                        )
                        .await
                    {
                        let mut facts = facts.lock().unwrap_or_else(PoisonError::into_inner);
                        facts.redfish_error_code = code;
                        facts.redfish_message_ids = message_ids;
                    }
                }
                response.error_for_status()?.json::<T>().await
            };
            let classify = |error: &reqwest::Error| classify_error(error, self.proxy);
            let result = match idempotency {
                Idempotency::Retry => {
                    self.gate
                        .execute_idempotent(&credentials, send, classify)
                        .await
                }
                Idempotency::SendOnce => {
                    self.gate
                        .execute_classified(&credentials, send(), classify)
                        .await
                }
            };
            match result {
                Ok(value) => return Ok(value),
                // Inventory may have latched these credentials already.
                Err(DispatchError::CredentialsRejected)
                    if !self.proxy && !self.credentials_reloaded => {}
                Err(DispatchError::Transport(err))
                    if classify_error(&err, self.proxy) == FailureKind::CredentialsRejected
                        && !self.proxy
                        && !self.credentials_reloaded => {}
                Err(err) => return Err(err.into()),
            }
            self.credentials_reloaded = true;
            // Only credentials can change here. Retry this request with the same
            // nonce, retaining measurements already collected for other components.
            // Unchanged credentials stay rejected, so the retry fails locally.
            let (username, password) = (self.reload_credentials)(&self.target)
                .map_err(|_| "failed to reload BMC credentials")?;
            self.target.username = username;
            self.target.password = password;
            tracing::info!(bmc_mac = %self.target.bmc_mac, "BMC credentials reloaded; retrying authentication once");
        }
    }
}

impl RedfishAttestationSource {
    pub fn new(
        port: u16,
        insecure_tls: bool,
        request_timeout: Duration,
        task_timeout: Duration,
        task_poll_interval: Duration,
    ) -> Result<Self, Box<dyn Error>> {
        Self::new_with_proxy(
            port,
            insecure_tls,
            request_timeout,
            task_timeout,
            task_poll_interval,
            None,
        )
    }

    /// Select mTLS before reading static-target forward-proxy settings.
    pub fn new_with_proxy(
        port: u16,
        insecure_tls: bool,
        request_timeout: Duration,
        task_timeout: Duration,
        task_poll_interval: Duration,
        proxy: Option<&bmc_dispatch::proxy::BmcProxyConfig>,
    ) -> Result<Self, Box<dyn Error>> {
        if request_timeout.is_zero() {
            return Err("request timeout must be greater than zero".into());
        }
        if task_timeout.is_zero() {
            return Err("task timeout must be greater than zero".into());
        }
        if task_poll_interval.is_zero() {
            return Err("task poll interval must be greater than zero".into());
        }
        if let Some(proxy) = proxy {
            return Ok(Self {
                proxy_url: Some(proxy.endpoint()?),
                port,
                task_timeout,
                task_poll_interval,
                client: proxy.client(request_timeout)?,
            });
        }
        let client = client_builder(ProxyScope::Bmc)?
            .user_agent(USER_AGENT)
            .timeout(request_timeout)
            .connect_timeout(request_timeout.min(Duration::from_secs(10)))
            .tls_danger_accept_invalid_certs(insecure_tls)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            proxy_url: None,
            port,
            task_timeout,
            task_poll_interval,
            client,
        })
    }

    pub async fn collect(
        &self,
        target: crate::config::Target,
        nonce: NonceData,
        request: MeasurementRequest,
        gate: RequestGate,
        reload_credentials: &CredentialReloader<'_>,
    ) -> SourceRecord {
        let collected_at = now_rfc3339();
        let nonce_refresh_timestamp = nonce.nonce_refresh_timestamp.clone();
        let (result, retryable) = match self
            .collect_report(&target, &nonce, &request, gate, reload_credentials)
            .await
        {
            Ok((report, retryable)) => (Ok(report), retryable),
            Err(error) => {
                let retryable = is_retryable(error.as_ref(), self.proxy_url.is_some());
                (Err(error.to_string()), retryable)
            }
        };
        SourceRecord {
            target,
            collected_at,
            nonce_refresh_timestamp,
            result,
            retryable,
        }
    }

    async fn collect_report(
        &self,
        target: &crate::config::Target,
        nonce: &NonceData,
        request: &MeasurementRequest,
        gate: RequestGate,
        reload_credentials: &CredentialReloader<'_>,
    ) -> Result<(RedfishAttestationReport, bool), Box<dyn Error>> {
        let mut session = self.session(target, gate, reload_credentials)?;
        self.collect_session_report(&mut session, nonce, request)
            .await
    }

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
            diagnostics.record(
                Stage::Configuration,
                Outcome::RequestRejected,
                None,
                None,
                ResponseFacts::default(),
            );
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
                && diagnostics.missing_actions == 0
                && diagnostics.missing_task_references == 0;
        }
        diagnostics
    }

    fn session<'a>(
        &self,
        target: &crate::config::Target,
        gate: RequestGate,
        reload_credentials: &'a CredentialReloader<'a>,
    ) -> Result<BmcSession<'a>, Box<dyn Error>> {
        Ok(BmcSession {
            target: target.clone(),
            base_url: match &self.proxy_url {
                Some(url) => url.clone(),
                None => bmc_url(&target.address, self.port)?,
            },
            gate,
            reload_credentials,
            credentials_reloaded: false,
            proxy: self.proxy_url.is_some(),
            diagnostics: None,
        })
    }

    /// Also reports whether any component failed in a way a later attempt
    /// could fix.
    async fn collect_session_report(
        &self,
        session: &mut BmcSession<'_>,
        nonce: &NonceData,
        request: &MeasurementRequest,
    ) -> Result<(RedfishAttestationReport, bool), Box<dyn Error>> {
        let components = self.discover_gpu_irot_components(session).await?;
        if components.is_empty() {
            if let Some(diagnostics) = &mut session.diagnostics {
                diagnostics.set_component(None);
                diagnostics.record(
                    Stage::ComponentIntegrity,
                    Outcome::NoQualifyingGpuIrot,
                    None,
                    None,
                    ResponseFacts::default(),
                );
            }
            return Err("no GPU IRoT ComponentIntegrity resources found".into());
        }

        let mut evidences = Vec::new();
        let mut component_errors = Vec::new();
        let mut retryable = false;
        let component_count = components.len();
        for (index, component) in components.into_iter().enumerate() {
            let component_number = index + 1;
            let started = session.diagnostics.as_mut().map(|diagnostics| {
                diagnostics.set_component(Some(&component.id));
                tracing::info!(
                    bmc_mac = %session.target.bmc_mac,
                    component_id = diagnostics.component_id(),
                    component_number,
                    component_count,
                    action = "SPDMGetSignedMeasurements",
                    "GPU IRoT attestation check started"
                );
                Instant::now()
            });
            let result = self
                .collect_component(session, &component, nonce, request)
                .await;
            if let (Some(diagnostics), Some(started)) = (&session.diagnostics, started) {
                tracing::info!(
                    bmc_mac = %session.target.bmc_mac,
                    component_id = diagnostics.component_id(),
                    component_number,
                    component_count,
                    evidence_collected = result.is_ok(),
                    elapsed_ms = started.elapsed().as_millis(),
                    "GPU IRoT attestation check finished"
                );
            }
            match result {
                Ok(evidence) => evidences.push(evidence),
                Err(err) => {
                    retryable |= is_retryable(err.as_ref(), session.proxy);
                    component_errors.push(ComponentErrorData {
                        component_id: Some(component.id),
                        message: err.to_string(),
                    });
                }
            }
        }

        Ok((
            RedfishAttestationReport {
                evidences,
                errors: component_errors,
            },
            retryable,
        ))
    }

    async fn discover_gpu_irot_components(
        &self,
        session: &mut BmcSession<'_>,
    ) -> Result<Vec<ComponentCandidate>, Box<dyn Error>> {
        session.log_diagnostic_step("checking BMC Redfish access via ComponentIntegrity");
        let collection = self
            .get_json::<ComponentIntegrityCollection>(
                session,
                Stage::ComponentIntegrity,
                "/redfish/v1/ComponentIntegrity",
            )
            .await?;
        if session.diagnostics.is_some() {
            tracing::info!(
                bmc_mac = %session.target.bmc_mac,
                member_count = collection.members.len(),
                "checking ComponentIntegrity members for GPU IRoTs and measurement actions"
            );
        }
        let mut out = Vec::new();
        for member in collection.members {
            if let Some(diagnostics) = &mut session.diagnostics {
                diagnostics.set_component(Some(component_id_from_uri(&member.odata_id)));
            }
            let resource = self
                .get_json::<ComponentIntegrityResource>(
                    session,
                    Stage::ComponentMember,
                    &member.odata_id,
                )
                .await?;
            match component_candidate(member.odata_id, resource) {
                Ok(Some(candidate)) => out.push(candidate),
                Ok(None) => {}
                Err(()) => {
                    if let Some(diagnostics) = &mut session.diagnostics {
                        diagnostics.missing_actions += 1;
                        if let Some(check) = diagnostics.last_check() {
                            check.outcome = Outcome::MissingAction;
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    async fn collect_component(
        &self,
        session: &mut BmcSession<'_>,
        component: &ComponentCandidate,
        nonce: &NonceData,
        request: &MeasurementRequest,
    ) -> Result<AttestationEvidenceData, Box<dyn Error>> {
        let task = self
            .post_json::<SpdmMeasurementBody, TaskResponse>(
                session,
                &component.action_target,
                &SpdmMeasurementBody {
                    slot_id: DEFAULT_SPDM_SLOT_ID,
                    measurement_indices: request.measurement_indices.clone(),
                    nonce: nonce.nonce.clone(),
                },
            )
            .await?;
        if let Some(diagnostics) = &mut session.diagnostics
            && diagnostics.note_task_reference(
                task.odata_id
                    .as_deref()
                    .is_some_and(|path| !path.trim().is_empty()),
            )
        {
            return Err("SPDM measurement action accepted without a task URI".into());
        }
        if let Some(task_path) = task.odata_id.as_deref() {
            if let Some(diagnostics) = &session.diagnostics {
                tracing::info!(
                    bmc_mac = %session.target.bmc_mac,
                    component_id = diagnostics.component_id(),
                    timeout_seconds = self.task_timeout.as_secs(),
                    "waiting for GPU IRoT measurement task"
                );
            }
            self.wait_for_task(session, task_path).await?;
        }

        let data_path = format!("{}/data", component.action_target.trim_end_matches('/'));
        session.log_diagnostic_step("reading GPU IRoT signed measurements");
        let data = self
            .get_json::<SpdmMeasurementData>(session, Stage::SignedMeasurements, &data_path)
            .await?;
        if data.signed_measurements.is_empty() {
            if let Some(check) = session.last_check() {
                check.outcome = Outcome::MissingField;
            }
            return Err("SPDM measurement data missing SignedMeasurements".into());
        }

        session.log_diagnostic_step("checking GPU IRoT certificate chain access");
        let cert = self
            .get_json::<CertificateChain>(
                session,
                Stage::CertificateChain,
                &format!(
                    "/redfish/v1/Chassis/{}/Certificates/CertChain",
                    component.id
                ),
            )
            .await?;
        if cert.certificate_string.is_empty() {
            if let Some(check) = session.last_check() {
                check.outcome = Outcome::MissingField;
            }
            return Err("certificate chain missing CertificateString".into());
        }
        let certificate = base64::engine::general_purpose::STANDARD.encode(cert.certificate_string);
        session.log_diagnostic_step("reading GPU IRoT chassis metadata");
        let gpu_context = self.gpu_context(session, &component.id).await;

        Ok(AttestationEvidenceData {
            component_id: component.id.clone(),
            arch: gpu_context.arch,
            vbios_version: gpu_context.vbios_version,
            nonce: nonce.nonce.clone(),
            evidence: data.signed_measurements,
            certificate,
            version: data.version,
        })
    }

    async fn wait_for_task(
        &self,
        session: &mut BmcSession<'_>,
        task_path: &str,
    ) -> Result<(), Box<dyn Error>> {
        let started = Instant::now();
        let deadline = TokioInstant::now() + self.task_timeout;
        let url = join_redfish_path(&session.base_url, task_path)?;
        while TokioInstant::now() < deadline {
            let request = session.describe_request("GET", task_path, &url);
            let result = session
                .request_json::<TaskResponse>(
                    Stage::Task,
                    Idempotency::Retry,
                    request,
                    Some(deadline),
                    || self.client.get(url.clone()),
                )
                .await;
            let task = match result {
                Err(error) if error.is::<Elapsed>() => {
                    return Err(format!("SPDM task {task_path} timed out").into());
                }
                result => result?,
            };
            if let Some(check) = session.last_check() {
                check.task_state = task.task_state.as_deref().map(task_state_label);
                check.task_status = task.task_status.as_deref().map(task_status_label);
            }
            if let Some(state) = task.task_state.as_deref() {
                if is_success_task_state(state) {
                    return Ok(());
                }
                if is_failed_task_state(state) {
                    if let Some(check) = session.last_check() {
                        check.outcome = Outcome::TaskFailed;
                    }
                    return Err(format!(
                        "SPDM task {task_path} ended with state {state} and status {:?}",
                        task.task_status
                    )
                    .into());
                }
            }
            sleep_until((TokioInstant::now() + self.task_poll_interval).min(deadline)).await;
        }
        if let Some(diagnostics) = &mut session.diagnostics {
            diagnostics.record(
                Stage::Task,
                Outcome::Timeout,
                Some(started.elapsed()),
                None,
                ResponseFacts::default(),
            );
        }
        Err(format!("SPDM task {task_path} timed out").into())
    }

    async fn gpu_context(&self, session: &mut BmcSession<'_>, component_id: &str) -> GpuContext {
        let mut context = GpuContext::default();
        let chassis = self
            .get_json::<ChassisContext>(
                session,
                Stage::GpuContext,
                &format!("/redfish/v1/Chassis/{component_id}"),
            )
            .await
            .ok();
        if let Some(chassis) = chassis {
            context.vbios_version = chassis.firmware_version;
            context.arch = infer_arch([
                Some(component_id),
                chassis.name.as_deref(),
                chassis.model.as_deref(),
                chassis.sku.as_deref(),
                chassis.part_number.as_deref(),
            ]);
        }
        context
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        session: &mut BmcSession<'_>,
        stage: Stage,
        path: &str,
    ) -> Result<T, Box<dyn Error>> {
        let url = join_redfish_path(&session.base_url, path)?;
        let request = session.describe_request("GET", path, &url);
        session
            .request_json(stage, Idempotency::Retry, request, None, || {
                self.client.get(url.clone())
            })
            .await
    }

    async fn post_json<B: Serialize, T: serde::de::DeserializeOwned>(
        &self,
        session: &mut BmcSession<'_>,
        path: &str,
        body: &B,
    ) -> Result<T, Box<dyn Error>> {
        let url = join_redfish_path(&session.base_url, path)?;
        let request = session.describe_request("POST", path, &url);
        session
            .request_json(
                Stage::SignedMeasurementAction,
                Idempotency::SendOnce,
                request,
                None,
                || self.client.post(url.clone()).json(body),
            )
            .await
    }
}

/// Whether a failed collection could succeed on a later attempt this cycle:
/// the BMC rejected the credentials, which may since have been rotated, or a
/// request still failed transiently after its retries.
fn is_retryable(error: &(dyn Error + 'static), proxy: bool) -> bool {
    match error.downcast_ref::<DispatchError<reqwest::Error>>() {
        Some(DispatchError::CredentialsRejected) => !proxy,
        Some(DispatchError::Transport(error)) => {
            classify_error(error, proxy) != FailureKind::Permanent
        }
        _ => false,
    }
}

/// Only a direct-BMC 401 rejects local credentials; a proxy 401 is permanent.
/// A 403 forbids one resource. Timeouts,
/// failed connections and overload responses are transient.
fn classify_error(error: &reqwest::Error, proxy: bool) -> FailureKind {
    match error.status().map(|status| status.as_u16()) {
        Some(401) if !proxy => FailureKind::CredentialsRejected,
        Some(429 | 502 | 503 | 504) => FailureKind::Transient,
        None if error.is_timeout() || error.is_connect() || error.is_request() => {
            FailureKind::Transient
        }
        Some(_) | None => FailureKind::Permanent,
    }
}

#[derive(Debug, Deserialize)]
struct OdataRef {
    #[serde(rename = "@odata.id")]
    odata_id: String,
}

#[derive(Debug, Deserialize)]
struct ComponentIntegrityCollection {
    #[serde(rename = "Members")]
    members: Vec<OdataRef>,
}

#[derive(Debug, Deserialize)]
struct ComponentIntegrityResource {
    #[serde(rename = "@odata.id")]
    odata_id: Option<String>,
    #[serde(rename = "Id")]
    id: Option<String>,
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "Actions")]
    actions: Option<ComponentActions>,
}

#[derive(Debug, Deserialize)]
struct ComponentActions {
    #[serde(rename = "#ComponentIntegrity.SPDMGetSignedMeasurements")]
    spdm_get_signed_measurements: Option<ComponentAction>,
}

#[derive(Debug, Deserialize)]
struct ComponentAction {
    target: String,
}

#[derive(Debug, Serialize)]
struct SpdmMeasurementBody {
    #[serde(rename = "SlotId")]
    slot_id: u8,
    #[serde(rename = "MeasurementIndices")]
    measurement_indices: Vec<u8>,
    #[serde(rename = "Nonce")]
    nonce: String,
}

#[derive(Debug, Deserialize)]
struct TaskResponse {
    #[serde(rename = "@odata.id")]
    odata_id: Option<String>,
    #[serde(rename = "Id")]
    _id: Option<String>,
    #[serde(rename = "TaskState")]
    task_state: Option<String>,
    #[serde(rename = "TaskStatus")]
    task_status: Option<String>,
}

#[derive(Debug, Deserialize)]
struct SpdmMeasurementData {
    #[serde(rename = "SignedMeasurements", default)]
    signed_measurements: String,
    #[serde(rename = "Version")]
    version: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CertificateChain {
    #[serde(rename = "CertificateString", default)]
    certificate_string: String,
}

#[derive(Debug, Deserialize)]
struct ChassisContext {
    #[serde(rename = "Name")]
    name: Option<String>,
    #[serde(rename = "Model")]
    model: Option<String>,
    #[serde(rename = "SKU")]
    sku: Option<String>,
    #[serde(rename = "PartNumber")]
    part_number: Option<String>,
    #[serde(rename = "FirmwareVersion")]
    firmware_version: Option<String>,
}

fn component_candidate(
    member_odata_id: String,
    resource: ComponentIntegrityResource,
) -> Result<Option<ComponentCandidate>, ()> {
    let id = resource
        .id
        .unwrap_or_else(|| component_id_from_uri(&member_odata_id).to_owned());
    let odata_id = resource.odata_id.unwrap_or(member_odata_id);
    if !contains_gpu_irot([
        Some(id.as_str()),
        resource.name.as_deref(),
        Some(odata_id.as_str()),
    ]) {
        return Ok(None);
    }
    let action_target = resource
        .actions
        .and_then(|actions| actions.spdm_get_signed_measurements)
        .ok_or(())?
        .target;
    Ok(Some(ComponentCandidate { id, action_target }))
}

fn component_id_from_uri(uri: &str) -> &str {
    let path = uri.split(['?', '#']).next().unwrap_or_default();
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or_default()
}

fn contains_gpu_irot<'a>(values: impl IntoIterator<Item = Option<&'a str>>) -> bool {
    let haystack = values
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    haystack.contains("gpu") && haystack.contains("irot")
}

fn infer_arch<'a>(values: impl IntoIterator<Item = Option<&'a str>>) -> Option<String> {
    let haystack = values
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if haystack.contains("blackwell") || haystack.contains("gb200") || haystack.contains("b200") {
        return Some("BLACKWELL".to_string());
    }
    if haystack.contains("hopper") || haystack.contains("h100") || haystack.contains("h200") {
        return Some("HOPPER".to_string());
    }
    None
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

fn is_success_task_state(state: &str) -> bool {
    state.eq_ignore_ascii_case("Completed")
}

fn is_failed_task_state(state: &str) -> bool {
    matches!(
        state.to_ascii_lowercase().as_str(),
        "killed" | "exception" | "interrupted" | "cancelled" | "canceled"
    )
}

fn join_redfish_path(base_url: &Url, path: &str) -> Result<Url, Box<dyn Error>> {
    let mut url = base_url.clone();
    let mut segments = url
        .path_segments_mut()
        .map_err(|()| "BMC base URL cannot be a base")?;
    segments.clear();
    for segment in path.trim_start_matches('/').split('/') {
        if !segment.is_empty() {
            segments.push(segment);
        }
    }
    drop(segments);
    Ok(url)
}

fn bmc_url(address: &str, default_port: u16) -> Result<Url, Box<dyn Error>> {
    let mut url: Url = if address.starts_with("http://") || address.starts_with("https://") {
        address.parse()?
    } else {
        format!("https://{address}").parse()?
    };
    // Reject plaintext targets up front: attestation attaches Redfish Basic Auth
    // credentials, which must never be sent over an unencrypted http:// connection.
    if url.scheme() != "https" {
        return Err(format!(
            "BMC target {address:?} must use https://; plaintext http:// is not allowed because Redfish credentials would be sent in cleartext"
        )
        .into());
    }
    if url.port().is_none() {
        url.set_port(Some(default_port))
            .map_err(|()| format!("cannot set port {default_port} on {url}"))?;
    }
    Ok(url)
}

pub fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use bmc_dispatch::{Dispatcher, DispatcherConfig};

    use super::*;

    #[test]
    fn gpu_irot_selector_is_case_insensitive() {
        assert!(contains_gpu_irot([
            Some("Baseboard GPU IRoT 0"),
            None,
            Some("/redfish/v1/ComponentIntegrity/Foo")
        ]));
        assert!(!contains_gpu_irot([Some("HGX_ERoT_CPU_0")]));
    }

    #[test]
    fn component_candidate_requires_gpu_irot_and_action() {
        let candidate = component_candidate(
            "/redfish/v1/ComponentIntegrity/Custom_0".to_string(),
            ComponentIntegrityResource {
                odata_id: None,
                id: Some("Custom_0".to_string()),
                name: Some("My GPU IRoT".to_string()),
                actions: Some(ComponentActions {
                    spdm_get_signed_measurements: Some(ComponentAction {
                        target: "/redfish/v1/ComponentIntegrity/Custom_0/Actions/ComponentIntegrity.SPDMGetSignedMeasurements".to_string(),
                    }),
                }),
            },
        )
        .expect("measurement action").expect("candidate");

        assert_eq!(candidate.id, "Custom_0");
        assert_eq!(
            candidate.action_target,
            "/redfish/v1/ComponentIntegrity/Custom_0/Actions/ComponentIntegrity.SPDMGetSignedMeasurements"
        );
    }

    #[test]
    fn component_member_id_excludes_query_and_fragment() {
        assert_eq!(
            component_id_from_uri(
                "/redfish/v1/ComponentIntegrity/GPU_IRoT_0?token=fixture/private#link"
            ),
            "GPU_IRoT_0"
        );
    }

    #[test]
    fn infers_arch_from_redfish_inventory_context() {
        assert_eq!(
            infer_arch([Some("NVIDIA B200 SXM"), Some("GB200")]).as_deref(),
            Some("BLACKWELL")
        );
        assert_eq!(
            infer_arch([Some("NVIDIA H100 SXM")]).as_deref(),
            Some("HOPPER")
        );
    }

    #[test]
    fn bmc_url_adds_scheme_and_default_port() {
        let url = bmc_url("10.0.0.1", 443).expect("url");

        assert_eq!(url.as_str(), "https://10.0.0.1/");
        assert_eq!(url.port_or_known_default(), Some(443));
    }

    #[test]
    fn bmc_url_rejects_plaintext_http() {
        let error = bmc_url("http://10.0.0.1", 443)
            .expect_err("plaintext http should be rejected")
            .to_string();

        assert!(
            error.contains("must use https://"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn diagnostic_request_path_keeps_resource_path_and_omits_credentials() {
        let base = Url::parse("https://bmc.example").unwrap();
        for (reference, expected) in [
            (
                "/redfish/v1/Chassis/Shelf:1/Certificates/CertChain",
                "/redfish/v1/Chassis/Shelf:1/Certificates/CertChain",
            ),
            (
                "redfish/v1/TaskService/Tasks/1?token=private#private",
                "/redfish/v1/TaskService/Tasks/1%3F[REDACTED]",
            ),
            (
                "/redfish/v1/TaskService/Tasks/1#private",
                "/redfish/v1/TaskService/Tasks/1%23[REDACTED]",
            ),
            (
                "https://user:password@bmc.example/redfish/v1/TaskService/Tasks/1",
                "[URL_REDACTED]",
            ),
            (
                "//user:password@bmc.example/redfish/v1/TaskService/Tasks/1",
                "[URL_REDACTED]",
            ),
        ] {
            let url = join_redfish_path(&base, reference).unwrap();
            let facts = RequestFacts::new("GET", reference, &url);
            let json = serde_json::to_value(facts).unwrap();
            assert_eq!(json, serde_json::json!({"method": "GET", "path": expected}));
        }
    }

    // Private HTTP fixtures exercise retry behavior; public collection still requires HTTPS.
    async fn read_request(socket: &mut tokio::net::TcpStream) -> String {
        read_request_or_eof(socket)
            .await
            .expect("incomplete request")
    }

    async fn read_request_or_eof(socket: &mut tokio::net::TcpStream) -> Option<String> {
        use tokio::io::AsyncReadExt;
        let mut request = Vec::new();
        loop {
            let mut bytes = [0; 4096];
            let count = match socket.read(&mut bytes).await {
                Ok(0) => return None,
                Ok(count) => count,
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => return None,
                Err(error) => panic!("failed to read test request: {error}"),
            };
            request.extend_from_slice(&bytes[..count]);
            if let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&request[..end]);
                let length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                    .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
                if request.len() >= end + 4 + length {
                    return Some(String::from_utf8(request).unwrap());
                }
            }
        }
    }

    #[tokio::test]
    async fn diagnostics_keep_per_gpu_results_without_retaining_evidence() {
        use serde_json::json;
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let gpu_ids = [
                "GPU_IRoT_0",
                "GPU_IRoT_1",
                "GPU_IRoT_2",
                "GPU_IRoT_3",
                "GPU_IRoT_4",
                "GPU_IRoT_5",
            ];
            while let Ok((mut socket, _)) = listener.accept().await {
                // The task deadline can cancel a poll before the request arrives.
                let Some(request) = read_request_or_eof(&mut socket).await else {
                    continue;
                };
                let mut words = request.split_whitespace();
                let method = words.next().unwrap();
                let path = words.next().unwrap();
                let mut location = "";
                let (status, body) = match path {
                    "/redfish/v1/ComponentIntegrity" => {
                        let members: Vec<_> = gpu_ids.iter().map(|id| {
                            json!({"@odata.id": format!("/redfish/v1/ComponentIntegrity/{id}")})
                        }).collect();
                        (200, json!({"Members": members}))
                    }
                    "/redfish/v1/TaskService/Tasks/1" => {
                        (200, json!({"TaskState": "Completed", "TaskStatus": "OK"}))
                    }
                    "/redfish/v1/TaskService/Tasks/3" => {
                        (200, json!({"TaskState": "Running", "TaskStatus": "OK"}))
                    }
                    "/redfish/v1/Chassis/GPU_IRoT_1/Certificates/CertChain" => (
                        403,
                        json!({"error": {
                            "code": "Base.1.16.GeneralError",
                            "message": "fixture-private-error-body",
                            "@Message.ExtendedInfo": [{
                                "MessageId": "Base.1.16.InsufficientPrivilege",
                                "MessageArgs": ["fixture-private-message-arg"]
                            }]
                        }}),
                    ),
                    _ if path.ends_with("/Certificates/CertChain") => (
                        200,
                        json!({"CertificateString": "fixture-certificate-value"}),
                    ),
                    _ if path.starts_with("/redfish/v1/Chassis/") => (200, json!({})),
                    _ if path.ends_with("/data") && path.contains("GPU_IRoT_5") => (200, json!({})),
                    _ if path.ends_with("/data") => (
                        200,
                        json!({"SignedMeasurements": "fixture-signed-measurements"}),
                    ),
                    _ if method == "POST" => {
                        assert!(request.contains(r#""Nonce":"fixture-local-nonce""#));
                        if path.contains("GPU_IRoT_2") {
                            location = "Location: /redfish/v1/TaskService/Tasks/2/Monitor\r\n";
                            (202, json!({}))
                        } else if path.contains("GPU_IRoT_5") {
                            (200, json!({}))
                        } else {
                            let task = if path.contains("GPU_IRoT_3") { 3 } else { 1 };
                            (
                                202,
                                json!({"@odata.id": format!("/redfish/v1/TaskService/Tasks/{task}")}),
                            )
                        }
                    }
                    _ => {
                        let id = path.rsplit('/').next().unwrap();
                        assert!(gpu_ids.contains(&id), "unexpected route {path}");
                        if id == "GPU_IRoT_4" {
                            (200, json!({"Id": id}))
                        } else {
                            (
                                200,
                                json!({
                                    "Id": id,
                                    "Actions": {
                                        "#ComponentIntegrity.SPDMGetSignedMeasurements": {
                                            "target": format!("{path}/Actions/ComponentIntegrity.SPDMGetSignedMeasurements")
                                        }
                                    }
                                }),
                            )
                        }
                    }
                };
                let body = body.to_string();
                let response = format!(
                    "HTTP/1.1 {status} Fixture\r\n{location}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                // The task deadline may cancel the final poll while writing.
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        // Exercise the same early close as a cancelled task poll.
        drop(tokio::net::TcpStream::connect(address).await.unwrap());
        let mac = "00:11:22:33:44:55";
        let dispatcher = Dispatcher::start(
            DispatcherConfig {
                global_max_in_flight: 1,
                bmc_max_in_flight: 1,
                bmc_requests_per_second: 100,
                bmc_burst: 100,
                workflow_queue_capacity: 8,
            },
            [mac.to_string()],
        )
        .unwrap();
        let mut source = RedfishAttestationSource::new(
            443,
            false,
            Duration::from_secs(2),
            Duration::from_millis(500),
            Duration::from_millis(20),
        )
        .unwrap();
        source.client = reqwest::Client::builder().no_proxy().build().unwrap();
        source.proxy_url = Some(format!("http://{address}").parse().unwrap());
        let report = source
            .diagnose(
                &crate::config::Target {
                    name: mac.into(),
                    bmc_mac: mac.into(),
                    address: "192.0.2.1".into(),
                    credentials_profile: None,
                    username: "fixture-user".into(),
                    password: "fixture-password".into(),
                },
                &NonceData {
                    nonce: "fixture-local-nonce".into(),
                    nonce_refresh_timestamp: None,
                },
                &MeasurementRequest {
                    measurement_indices: vec![255],
                },
                dispatcher.attestation_gate(mac).unwrap(),
                &|_| panic!("proxy requests must not reload BMC credentials"),
            )
            .await;
        server.abort();

        let mut bytes = Vec::new();
        write_diagnostics_report(&[(mac.into(), report)], "fixture-version", &mut bytes).unwrap();
        let output = String::from_utf8(bytes).unwrap();
        for absent in [
            "fixture-user",
            "fixture-password",
            "fixture-local-nonce",
            "fixture-signed-measurements",
            "fixture-certificate-value",
            "fixture-private-error-body",
            "fixture-private-message-arg",
            "192.0.2.1",
        ] {
            assert!(!output.contains(absent), "{output}");
        }
        let json: serde_json::Value = serde_json::from_str(&output).unwrap();
        let bmc = &json["bmcs"][0];
        assert_eq!(bmc["bmcMac"], mac);
        assert_eq!(bmc["success"], false);
        assert_eq!(bmc["collectedComponents"], 1);
        assert_eq!(bmc["failedComponents"], 4);
        assert_eq!(bmc["missingActions"], 1);
        assert_eq!(bmc["missingTaskReferences"], 1);
        let checks = bmc["checks"].as_array().unwrap();
        let check = |component, stage, outcome| {
            checks
                .iter()
                .find(|check| {
                    check["componentId"] == component
                        && check["stage"] == stage
                        && check["outcome"] == outcome
                })
                .unwrap_or_else(|| panic!("missing {component} {stage} {outcome} in {output}"))
        };
        let completed = check("GPU_IRoT_0", "task", "ok");
        assert_eq!(completed["taskState"], "Completed");
        assert_eq!(completed["method"], "GET");
        assert_eq!(completed["path"], "/redfish/v1/TaskService/Tasks/1");
        assert_eq!(
            check("GPU_IRoT_0", "certificateChain", "ok")["httpStatus"],
            200
        );
        let denied = check("GPU_IRoT_1", "certificateChain", "httpError");
        assert_eq!(denied["httpStatus"], 403);
        assert_eq!(denied["method"], "GET");
        assert_eq!(denied["redfishErrorCode"], "Base.1.16.GeneralError");
        assert_eq!(
            denied["redfishMessageIds"],
            json!(["Base.1.16.InsufficientPrivilege"])
        );
        assert_eq!(
            denied["path"],
            "/redfish/v1/Chassis/GPU_IRoT_1/Certificates/CertChain"
        );
        let header_only = check(
            "GPU_IRoT_2",
            "signedMeasurementAction",
            "missingTaskReference",
        );
        assert_eq!(header_only["httpStatus"], 202);
        assert_eq!(header_only["method"], "POST");
        assert_eq!(
            header_only["path"],
            "/redfish/v1/ComponentIntegrity/GPU_IRoT_2/Actions/ComponentIntegrity.SPDMGetSignedMeasurements"
        );
        assert_eq!(header_only["locationPresent"], true);
        assert_eq!(header_only["taskReferencePresent"], false);
        assert!(
            checks.iter().all(|check| {
                check["componentId"] != "GPU_IRoT_2"
                    || (check["stage"] != "signedMeasurements"
                        && check["stage"] != "certificateChain")
            }),
            "{output}"
        );
        assert_eq!(check("GPU_IRoT_3", "task", "ok")["taskState"], "Running");
        assert!(check("GPU_IRoT_3", "task", "timeout")["elapsedMs"].is_number());
        assert_eq!(
            check("GPU_IRoT_4", "componentMember", "missingAction")["httpStatus"],
            200
        );
        assert_eq!(
            check("GPU_IRoT_5", "signedMeasurements", "missingField")["httpStatus"],
            200
        );
    }

    #[tokio::test]
    async fn proxy_routes_the_attestation_exchange_without_passwords_or_direct_fallback() {
        use tokio::io::AsyncWriteExt;

        let direct = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url: Url = format!("http://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let server = tokio::spawn(async move {
            for (method, path, status, body) in [
                (
                    "GET",
                    "/redfish/v1/ComponentIntegrity",
                    200,
                    r#"{"Members":[{"@odata.id":"/redfish/v1/ComponentIntegrity/GPU0"}]}"#,
                ),
                (
                    "GET",
                    "/redfish/v1/ComponentIntegrity/GPU0",
                    200,
                    r##"{"Id":"GPU0","Name":"GPU IRoT","Actions":{"#ComponentIntegrity.SPDMGetSignedMeasurements":{"target":"/measurements"}}}"##,
                ),
                ("POST", "/measurements", 200, r#"{"@odata.id":"/task"}"#),
                ("GET", "/task", 200, r#"{"TaskState":"Completed"}"#),
                (
                    "GET",
                    "/measurements/data",
                    200,
                    r#"{"SignedMeasurements":"signed","Version":"1"}"#,
                ),
                (
                    "GET",
                    "/redfish/v1/Chassis/GPU0/Certificates/CertChain",
                    200,
                    r#"{"CertificateString":"certificate"}"#,
                ),
                (
                    "GET",
                    "/redfish/v1/Chassis/GPU0",
                    200,
                    r#"{"Model":"NVIDIA B200"}"#,
                ),
                ("GET", "/redfish/v1/ComponentIntegrity", 401, "{}"),
                ("GET", "/redfish/v1/ComponentIntegrity", 307, "{}"),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                assert!(
                    request.starts_with(&format!("{method} {path} ")),
                    "{request}"
                );
                let headers = request.split("\r\n\r\n").next().unwrap().to_lowercase();
                assert!(headers.contains("forwarded: mac=\"00:11:22:33:44:55\""));
                assert!(!headers.contains("authorization:"));
                assert!(!headers.contains("x-auth-token:"));
                if method == "POST" {
                    assert!(request.contains(r#""Nonce":"same-nonce""#));
                }
                socket.write_all(format!("HTTP/1.1 {status} Test\r\nLocation: https://127.0.0.1/redfish/v1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let mac = "00:11:22:33:44:55";
        let dispatcher = Dispatcher::start(
            DispatcherConfig {
                global_max_in_flight: 1,
                bmc_max_in_flight: 1,
                bmc_requests_per_second: 100,
                bmc_burst: 100,
                workflow_queue_capacity: 8,
            },
            [mac.to_string()],
        )
        .unwrap();
        let mut source = RedfishAttestationSource::new(
            443,
            false,
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_millis(1),
        )
        .unwrap();
        // Only the fixture injects HTTP. Production uses the HTTPS mTLS builder.
        source.proxy_url = Some(proxy_url);
        let target = crate::config::Target {
            name: mac.into(),
            bmc_mac: mac.into(),
            address: format!("https://{}", direct.local_addr().unwrap()),
            credentials_profile: None,
            username: "must-not-send".into(),
            password: "must-not-send".into(),
        };
        let nonce = NonceData {
            nonce: "same-nonce".into(),
            nonce_refresh_timestamp: None,
        };
        let request = MeasurementRequest {
            measurement_indices: vec![255],
        };
        let reload = |_: &crate::config::Target| -> Result<(String, String), Box<dyn Error>> {
            panic!("proxy mode must never reload BMC credentials")
        };
        let first = source
            .collect(
                target.clone(),
                nonce.clone(),
                request.clone(),
                dispatcher.attestation_gate(mac).unwrap(),
                &reload,
            )
            .await;
        let report = first.result.unwrap();
        assert_eq!(report.evidences.len(), 1);
        assert_eq!(report.evidences[0].evidence, "signed");
        assert!(report.errors.is_empty());
        for _ in 0..2 {
            let failed = source
                .collect(
                    target.clone(),
                    nonce.clone(),
                    request.clone(),
                    dispatcher.attestation_gate(mac).unwrap(),
                    &reload,
                )
                .await;
            assert!(failed.result.is_err());
            assert!(
                !failed.retryable,
                "proxy authorization and redirect failures are permanent"
            );
            assert!(!dispatcher.credentials_rejected(mac));
        }
        server.await.unwrap();
        assert!(
            source
                .collect(
                    target,
                    nonce,
                    request,
                    dispatcher.attestation_gate(mac).unwrap(),
                    &reload
                )
                .await
                .result
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(50), direct.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rotated_credentials_retry_measurement_with_same_nonce_only_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            // Rotate on the measurement POST, then reject a later request too.
            // Successful measurements survive; the second 401 cannot reload again.
            for (index, (status, body)) in [
                (401, "{}"),
                (200, "{}"),
                (200, r#"{"SignedMeasurements":"signed","Version":"1"}"#),
                (200, r#"{"CertificateString":"certificate"}"#),
                (200, "{}"),
                (401, "{}"),
            ]
            .into_iter()
            .enumerate()
            {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_request(&mut socket).await;
                let credentials = if index == 0 {
                    "user:old"
                } else {
                    "rotated:new"
                };
                let authorization = base64::engine::general_purpose::STANDARD.encode(credentials);
                let actual_auth = request
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(key, _)| key.eq_ignore_ascii_case("authorization"))
                    .unwrap()
                    .1
                    .trim();
                assert_eq!(actual_auth, format!("Basic {authorization}"));
                if index < 2 {
                    assert!(request.starts_with("POST /measurements "));
                    assert!(request.contains(r#""Nonce":"same-nonce""#));
                }
                socket.write_all(format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let dispatcher = Dispatcher::start(
            DispatcherConfig {
                global_max_in_flight: 1,
                bmc_max_in_flight: 1,
                bmc_requests_per_second: 100,
                bmc_burst: 100,
                workflow_queue_capacity: 8,
            },
            ["bmc-1".to_string()],
        )
        .unwrap();
        let reload_count = AtomicUsize::new(0);
        let reload = |target: &crate::config::Target| {
            assert_eq!(target.bmc_mac, "00:11:22:33:44:55");
            assert_eq!(target.address, "192.0.2.1");
            assert_eq!(target.credentials_profile.as_deref(), Some("bmc"));
            reload_count.fetch_add(1, Ordering::Relaxed);
            Ok(("rotated".into(), "new".into()))
        };
        let mut session = BmcSession {
            target: crate::config::Target {
                name: "bmc-1".into(),
                bmc_mac: "00:11:22:33:44:55".into(),
                address: "192.0.2.1".into(),
                credentials_profile: Some("bmc".into()),
                username: "user".into(),
                password: "old".into(),
            },
            base_url: format!("http://{address}").parse().unwrap(),
            gate: dispatcher.attestation_gate("bmc-1").unwrap(),
            reload_credentials: &reload,
            credentials_reloaded: false,
            proxy: false,
            diagnostics: None,
        };
        let mut source = RedfishAttestationSource::new(
            443,
            false,
            Duration::from_secs(2),
            Duration::from_secs(2),
            Duration::from_millis(1),
        )
        .unwrap();
        source.client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let evidence = source
            .collect_component(
                &mut session,
                &ComponentCandidate {
                    id: "GPU_0".into(),
                    action_target: "/measurements".into(),
                },
                &NonceData {
                    nonce: "same-nonce".into(),
                    nonce_refresh_timestamp: None,
                },
                &MeasurementRequest {
                    measurement_indices: vec![1],
                },
            )
            .await
            .unwrap();
        assert_eq!(evidence.nonce, "same-nonce");
        assert_eq!(evidence.evidence, "signed");
        assert!(
            source
                .get_json::<serde_json::Value>(&mut session, Stage::ComponentIntegrity, "/later")
                .await
                .is_err()
        );
        assert_eq!(reload_count.load(Ordering::Relaxed), 1);
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn auth_retry_is_bounded_and_credential_reload_errors_are_safe() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        // `reloaded` is the reloaded credentials, or `None` when reloading fails.
        // Reloaded credentials equal to the rejected ones are not sent again,
        // and a 401 stops inventory from sending the rejected credentials.
        for (status, reloaded, requests, reloads) in [
            (401, Some(("rotated", "new")), 2, 1),
            (401, Some(("user", "old")), 1, 1),
            (403, Some(("rotated", "new")), 1, 0),
            (401, None, 1, 1),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                for _ in 0..requests {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    read_request(&mut socket).await;
                    socket.write_all(format!("HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
                }
            });
            let dispatcher = Dispatcher::start(
                DispatcherConfig {
                    global_max_in_flight: 1,
                    bmc_max_in_flight: 1,
                    bmc_requests_per_second: 100,
                    bmc_burst: 100,
                    workflow_queue_capacity: 8,
                },
                ["bmc-1".into()],
            )
            .unwrap();
            let count = AtomicUsize::new(0);
            let reload = |_: &crate::config::Target| {
                count.fetch_add(1, Ordering::Relaxed);
                reloaded
                    .map(|(username, password)| (username.into(), password.into()))
                    .ok_or_else(|| "private-credential-detail".into())
            };
            let mut session = BmcSession {
                target: crate::config::Target {
                    name: "bmc-1".into(),
                    bmc_mac: "00:11:22:33:44:55".into(),
                    address: "192.0.2.1".into(),
                    credentials_profile: None,
                    username: "user".into(),
                    password: "old".into(),
                },
                base_url: format!("http://{address}").parse().unwrap(),
                gate: dispatcher.attestation_gate("bmc-1").unwrap(),
                reload_credentials: &reload,
                credentials_reloaded: false,
                proxy: false,
                diagnostics: None,
            };
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            let error = session
                .request_json::<serde_json::Value>(
                    Stage::ComponentIntegrity,
                    Idempotency::Retry,
                    None,
                    None,
                    || client.get(format!("http://{address}/redfish/v1")),
                )
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("private-credential-detail"));
            assert_eq!(count.load(Ordering::Relaxed), reloads);
            let inventory = dispatcher
                .inventory_gate("bmc-1")
                .unwrap()
                .execute_classified(
                    &bmc_dispatch::BmcCredentials::new("user".into(), "old".into()),
                    async { Ok::<_, Infallible>(()) },
                    |_| FailureKind::Permanent,
                )
                .await;
            assert_eq!(
                matches!(
                    inventory,
                    Err(bmc_dispatch::DispatchError::CredentialsRejected)
                ),
                status == 401,
                "{status}"
            );
            tokio::time::timeout(Duration::from_secs(3), server)
                .await
                .unwrap()
                .unwrap();
        }
    }

    /// Answer every request with `status` and return the listening port.
    async fn spawn_status_server(status: &'static str) -> u16 {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                read_request(&mut stream).await;
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{{}}"
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        port
    }

    #[tokio::test]
    async fn credentials_latched_by_inventory_are_reloaded_once() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncWriteExt;
        // `reloaded` is the password in the credentials file after inventory's 401.
        for (reloaded, sent) in [("new", 1), ("old", 0)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                for _ in 0..sent {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let request = read_request(&mut socket).await;
                    let authorization =
                        base64::engine::general_purpose::STANDARD.encode("user:new");
                    assert!(request.contains(&format!("Basic {authorization}")));
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await.unwrap();
                }
            });
            let dispatcher = Dispatcher::start(
                DispatcherConfig {
                    global_max_in_flight: 1,
                    bmc_max_in_flight: 1,
                    bmc_requests_per_second: 100,
                    bmc_burst: 100,
                    workflow_queue_capacity: 8,
                },
                ["bmc-1".into()],
            )
            .unwrap();
            // Inventory's request with the old password was rejected.
            let _ = dispatcher
                .inventory_gate("bmc-1")
                .unwrap()
                .execute_classified(
                    &bmc_dispatch::BmcCredentials::new("user".into(), "old".into()),
                    async { Err::<(), _>(()) },
                    |_| FailureKind::CredentialsRejected,
                )
                .await;
            let reloads = AtomicUsize::new(0);
            let reload = |_: &crate::config::Target| {
                reloads.fetch_add(1, Ordering::Relaxed);
                Ok(("user".into(), reloaded.into()))
            };
            let mut session = BmcSession {
                target: crate::config::Target {
                    name: "bmc-1".into(),
                    bmc_mac: "00:11:22:33:44:55".into(),
                    address: "192.0.2.1".into(),
                    credentials_profile: None,
                    username: "user".into(),
                    password: "old".into(),
                },
                base_url: format!("http://{address}").parse().unwrap(),
                gate: dispatcher.attestation_gate("bmc-1").unwrap(),
                reload_credentials: &reload,
                credentials_reloaded: false,
                proxy: false,
                diagnostics: None,
            };
            let client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            let result = session
                .request_json::<serde_json::Value>(
                    Stage::ComponentIntegrity,
                    Idempotency::Retry,
                    None,
                    None,
                    || client.get(format!("http://{address}/redfish/v1")),
                )
                .await;
            assert_eq!(result.is_ok(), sent == 1, "{reloaded}");
            assert_eq!(reloads.load(Ordering::Relaxed), 1, "{reloaded}");
            tokio::time::timeout(Duration::from_secs(3), server)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn transient_component_failures_make_the_target_retryable() {
        use tokio::io::AsyncWriteExt;
        for (proxy, status, retryable) in [
            (false, 503, true),
            (false, 404, false),
            (true, 401, false),
            (true, 503, true),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            // Discovery succeeds; the measurement POST, which is sent once, fails.
            let server = tokio::spawn(async move {
                for (status, body) in [
                    (
                        200,
                        r#"{"Members":[{"@odata.id":"/redfish/v1/ComponentIntegrity/GPU_0_IRoT"}]}"#,
                    ),
                    (
                        200,
                        r##"{"Id":"GPU_0_IRoT","Actions":{"#ComponentIntegrity.SPDMGetSignedMeasurements":{"target":"/measurements"}}}"##,
                    ),
                    (status, "{}"),
                ] {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    read_request(&mut socket).await;
                    socket.write_all(format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                }
            });
            let dispatcher = Dispatcher::start(
                DispatcherConfig {
                    global_max_in_flight: 1,
                    bmc_max_in_flight: 1,
                    bmc_requests_per_second: 100,
                    bmc_burst: 100,
                    workflow_queue_capacity: 8,
                },
                ["bmc-1".into()],
            )
            .unwrap();
            let reload = |_: &crate::config::Target| Err("unused".into());
            let mut session = BmcSession {
                target: crate::config::Target {
                    name: "bmc-1".into(),
                    bmc_mac: "00:11:22:33:44:55".into(),
                    address: "192.0.2.1".into(),
                    credentials_profile: None,
                    username: "user".into(),
                    password: "password".into(),
                },
                base_url: format!("http://{address}").parse().unwrap(),
                gate: dispatcher.attestation_gate("bmc-1").unwrap(),
                reload_credentials: &reload,
                credentials_reloaded: false,
                proxy,
                diagnostics: None,
            };
            let mut source = RedfishAttestationSource::new(
                443,
                false,
                Duration::from_secs(2),
                Duration::from_secs(2),
                Duration::from_millis(1),
            )
            .unwrap();
            source.client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            let (report, actual) = source
                .collect_session_report(
                    &mut session,
                    &NonceData {
                        nonce: "nonce".into(),
                        nonce_refresh_timestamp: None,
                    },
                    &MeasurementRequest {
                        measurement_indices: vec![1],
                    },
                )
                .await
                .unwrap();
            assert_eq!(report.errors.len(), 1, "{status}");
            assert_eq!(actual, retryable, "{status}");
            tokio::time::timeout(Duration::from_secs(3), server)
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn only_credential_and_transient_failures_are_retryable() {
        for (status, retryable) in [
            ("401 Unauthorized", true),
            ("403 Forbidden", false),
            ("404 Not Found", false),
        ] {
            let port = spawn_status_server(status).await;
            let dispatcher = Dispatcher::start(
                DispatcherConfig {
                    global_max_in_flight: 1,
                    bmc_max_in_flight: 1,
                    bmc_requests_per_second: 100,
                    bmc_burst: 100,
                    workflow_queue_capacity: 8,
                },
                ["bmc-1".to_string()],
            )
            .expect("dispatcher");
            let mut source = RedfishAttestationSource::new(
                443,
                false,
                Duration::from_secs(5),
                Duration::from_secs(1),
                Duration::from_millis(5),
            )
            .expect("source");
            source.client = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .expect("client");
            // The Secret still holds the rejected credentials.
            let reload = |target: &crate::config::Target| {
                Ok((target.username.clone(), target.password.clone()))
            };
            let mut session = BmcSession {
                target: crate::config::Target {
                    name: "bmc-1".to_string(),
                    bmc_mac: "00:11:22:33:44:55".to_string(),
                    address: "127.0.0.1".to_string(),
                    credentials_profile: None,
                    username: "user".to_string(),
                    password: "secret".to_string(),
                },
                base_url: Url::parse(&format!("http://127.0.0.1:{port}")).expect("base URL"),
                gate: dispatcher
                    .attestation_gate("bmc-1")
                    .expect("attestation gate"),
                reload_credentials: &reload,
                credentials_reloaded: false,
                proxy: false,
                diagnostics: None,
            };

            let error = source
                .get_json::<serde_json::Value>(
                    &mut session,
                    Stage::ComponentIntegrity,
                    "/redfish/v1/ComponentIntegrity",
                )
                .await
                .expect_err("BMC refuses the request");
            assert_eq!(is_retryable(error.as_ref(), false), retryable, "{status}");
        }

        let skipped: Box<dyn Error> =
            Box::new(DispatchError::<reqwest::Error>::CredentialsRejected);
        assert!(is_retryable(skipped.as_ref(), false), "skipped after a 401");
        let no_components: Box<dyn Error> = "no GPU IRoT ComponentIntegrity resources found".into();
        assert!(
            !is_retryable(no_components.as_ref(), false),
            "nothing to attest"
        );
    }

    #[tokio::test]
    async fn diagnostic_task_poll_retains_denial_when_error_body_misses_deadline() {
        use tokio::io::AsyncWriteExt;

        let task_path = "/redfish/v1/TaskService/Tasks/1";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let serve = async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            assert!(
                read_request(&mut socket)
                    .await
                    .starts_with(&format!("GET {task_path} "))
            );
            socket
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n")
                .await
                .unwrap();
            // Keep the connection open without sending the optional error body.
            std::future::pending::<()>().await;
        };

        let mac = "00:11:22:33:44:55";
        let dispatcher = Dispatcher::start(
            DispatcherConfig {
                global_max_in_flight: 1,
                bmc_max_in_flight: 1,
                bmc_requests_per_second: 100,
                bmc_burst: 100,
                workflow_queue_capacity: 8,
            },
            [mac.to_string()],
        )
        .unwrap();
        let mut source = RedfishAttestationSource::new(
            443,
            false,
            Duration::from_secs(2),
            Duration::from_millis(500),
            Duration::from_millis(20),
        )
        .unwrap();
        source.client = reqwest::Client::builder().no_proxy().build().unwrap();
        source.proxy_url = Some(format!("http://{address}").parse().unwrap());
        let target = crate::config::Target {
            name: mac.to_string(),
            bmc_mac: mac.to_string(),
            address: "192.0.2.1".to_string(),
            credentials_profile: None,
            username: String::new(),
            password: String::new(),
        };
        let mut session = source
            .session(&target, dispatcher.attestation_gate(mac).unwrap(), &|_| {
                panic!("proxy requests must not reload BMC credentials")
            })
            .unwrap();
        session.diagnostics = Some(AttestationDiagnostics::default());

        tokio::select! {
            result = source.wait_for_task(&mut session, task_path) => {
                result.expect_err("task poll was denied");
            }
            () = serve => unreachable!("the error body stays pending until the poll deadline"),
        }

        let report = serde_json::to_value(session.diagnostics.unwrap()).unwrap();
        let checks = report["checks"].as_array().unwrap();
        assert_eq!(checks.len(), 1, "{report}");
        let denied = &checks[0];
        assert_eq!(denied["outcome"], "httpError", "{report}");
        assert_eq!(denied["method"], "GET", "{report}");
        assert_eq!(denied["path"], task_path, "{report}");
        assert_eq!(denied["httpStatus"], 403, "{report}");
    }

    #[tokio::test]
    async fn task_poll_deadline_includes_dispatcher_wait() {
        let dispatcher = Dispatcher::start(
            DispatcherConfig {
                global_max_in_flight: 1,
                bmc_max_in_flight: 1,
                bmc_requests_per_second: 100,
                bmc_burst: 100,
                workflow_queue_capacity: 8,
            },
            ["bmc-1".to_string()],
        )
        .expect("dispatcher");
        let blocker = dispatcher.inventory_gate("bmc-1").expect("inventory gate");
        let poll_gate = dispatcher
            .attestation_gate("bmc-1")
            .expect("attestation gate");
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let blocked = tokio::spawn(async move {
            blocker
                .execute(async move {
                    let _ = started_tx.send(());
                    let _ = release_rx.await;
                    Ok::<_, Infallible>(())
                })
                .await
        });
        started_rx.await.expect("blocking request started");

        let source = RedfishAttestationSource::new(
            443,
            true,
            Duration::from_secs(1),
            Duration::from_millis(30),
            Duration::from_millis(5),
        )
        .expect("source");
        let target = crate::config::Target {
            name: "bmc-1".to_string(),
            bmc_mac: "00:11:22:33:44:55".to_string(),
            address: "192.0.2.1".to_string(),
            credentials_profile: Some("bmc".to_string()),
            username: "user".to_string(),
            password: "secret".to_string(),
        };
        let base_url = Url::parse("https://192.0.2.1").expect("base URL");
        let mut session = BmcSession {
            target,
            base_url,
            gate: poll_gate,
            reload_credentials: &|_| panic!("no HTTP request should start"),
            credentials_reloaded: false,
            proxy: false,
            diagnostics: None,
        };
        let started_at = std::time::Instant::now();
        let error = source
            .wait_for_task(&mut session, "/redfish/v1/TaskService/Tasks/1")
            .await
            .expect_err("dispatcher wait should consume the task deadline");

        assert!(error.to_string().contains("timed out"));
        assert!(started_at.elapsed() < Duration::from_millis(250));
        let _ = release_tx.send(());
        blocked.await.expect("blocking task").expect("request");
    }
}
