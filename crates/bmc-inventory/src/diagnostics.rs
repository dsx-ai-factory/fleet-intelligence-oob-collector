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

//! Evidence for diagnosing how the collector reads and attests a BMC: every
//! request and response, the inventory and attestation it produced, and
//! findings that point at what went wrong.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bmc_dispatch::{ObservedRequest, RequestObserver, RequestOutcome};
use bmc_error::{sanitize_error_message, sanitize_uri_reference};
use mac_address::MacAddress;
use nv_redfish::quirks::{BmcQuirks, RootEvidence};
use serde::Serialize;
use serde_json::{Map, Value};
use url::Url;

mod redact;
mod survey;

use redact::{REDACTED, redact, redact_text};
pub use survey::{ManagerSummary, Survey, SurveyedCollection, survey};

use crate::COLLECTOR_VERSION;
use crate::config::Target;
use crate::models::{NodeInventory, TargetKind};
use crate::source::{ExpandPolicy, InventorySource, LatencyProbe, RedfishSource, now_rfc3339};

/// Inventory fields that differ between any two collections.
const VOLATILE_FIELDS: &[&str] = &["collectedAt", "latency"];
/// The longest response body kept as text.
const MAX_TEXT_BYTES: usize = 64 * 1024;
/// Reports kept per BMC in a failure report directory.
const KEPT_FAILURE_REPORTS: usize = 3;
/// The most a failure report directory holds; the oldest reports of any BMC
/// go first. Well below the volume the Helm chart mounts there, so saving a
/// report cannot get the pod evicted.
const MAX_FAILURE_REPORT_BYTES: u64 = 64 * 1024 * 1024;
/// Proxy variables BMC requests follow unless a NICo BMC proxy is configured.
const PROXY_VARIABLES: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];
/// Inventory fields that identify hardware, where a placeholder hides it.
const IDENTITY_FIELDS: &[&str] = &[
    "serialNumber",
    "partNumber",
    "sku",
    "uuid",
    "model",
    "manufacturer",
    "assetTag",
];
/// Values firmware reports when it has no real one, compared lowercase.
const PLACEHOLDERS: &[&str] = &[
    "",
    "0",
    "na",
    "n/a",
    "none",
    "null",
    "unknown",
    "not available",
    "not specified",
    "default string",
    "to be filled by o.e.m.",
    "00000000-0000-0000-0000-000000000000",
];

/// Everything one `diagnose` run found.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsReport {
    pub generated_at: String,
    pub collector_version: &'static str,
    pub os: &'static str,
    pub arch: &'static str,
    /// Proxy variables set for the collector, without proxy credentials. BMC
    /// requests follow them unless a NICo BMC proxy is configured.
    pub proxy_environment: BTreeMap<&'static str, String>,
    pub settings: DiagnosticsSettings,
    pub targets: Vec<TargetDiagnostics>,
}

impl DiagnosticsReport {
    #[must_use]
    pub fn new(settings: DiagnosticsSettings, targets: Vec<TargetDiagnostics>) -> Self {
        Self {
            generated_at: now_rfc3339(),
            collector_version: COLLECTOR_VERSION,
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
            proxy_environment: proxy_environment(|name| std::env::var(name).ok()),
            settings,
            targets,
        }
    }

    /// # Errors
    ///
    /// Returns an error if the report does not serialize to JSON.
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }
}

/// The settings the BMCs were read with.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiagnosticsSettings {
    /// Whether requests went through the NICo BMC proxy.
    pub bmc_proxy: bool,
    pub insecure_tls: bool,
    pub timeout_seconds: u64,
    pub bmc_max_in_flight: u32,
    pub bmc_requests_per_second: u64,
    pub bmc_burst: u64,
    /// Whether attestation was collected.
    pub attestation: bool,
}

/// What the collector saw while reading and attesting one BMC.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TargetDiagnostics {
    pub bmc_mac: String,
    pub name: Option<String>,
    pub kind: TargetKind,
    /// The credentials profile the target names. Credentials never appear.
    pub credentials_profile: Option<String>,
    /// Problems found in everything below.
    pub findings: Vec<Finding>,
    /// `None` when inventory could not read the service root.
    pub service_root: Option<ServiceRootSummary>,
    /// The BMC read as the collector reads it.
    pub inventory: CollectionRun,
    /// The BMC read again with `$expand` toggled.
    pub expand_comparison: Option<Comparison>,
    /// Why no `$expand` comparison ran.
    pub expand_comparison_skipped: Option<&'static str>,
    /// Members an `$expand` read inlined without properties the BMC returns
    /// when the member is read on its own. Only members both reads saw are
    /// compared, which needs one inventory read with `$expand` and one without.
    pub incomplete_expanded_members: Vec<IncompleteMember>,
    pub attestation: Option<AttestationRun>,
    /// Why attestation was not collected.
    pub attestation_skipped: Option<&'static str>,
    pub probes: Probes,
    /// A read of the BMC's main collections that does not stop at errors.
    pub survey: Option<Survey>,
    /// Why the survey did not run.
    pub survey_skipped: Option<&'static str>,
    /// Reads of the paths the operator asked for with `--path`.
    pub paths: Vec<RecordedRequest>,
    /// Reports saved when collecting this BMC's inventory failed, newest
    /// first; see [`FailureReports`]. `None` without a report directory.
    pub saved_failure_reports: Option<Vec<Value>>,
}

impl TargetDiagnostics {
    /// Adds the survey, with its findings.
    pub fn add_survey(&mut self, mut survey: Survey) {
        for mut finding in survey.findings.drain(..) {
            finding.message = redact_text(&finding.message);
            finding.subject = finding.subject.as_deref().map(redact_text);
            self.findings.push(finding);
        }
        self.survey = Some(survey);
        self.survey_skipped = None;
    }
}

/// Checks paths an operator asked to read: each must be a Redfish path on
/// the BMC, not a URL.
///
/// # Errors
///
/// Returns the first path that is not.
pub fn check_paths(paths: &[String]) -> Result<(), String> {
    match paths.iter().find(|path| {
        !path.starts_with("/redfish/")
            || path.contains("..")
            || path.contains("://")
            || path.chars().any(char::is_whitespace)
    }) {
        Some(path) => Err(format!(
            "--path {path:?} is not a Redfish path; use a path such as /redfish/v1/Chassis"
        )),
        None => Ok(()),
    }
}

/// One problem the diagnostics found.
#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Finding {
    pub kind: FindingKind,
    /// The request, resource, or component the finding is about.
    pub subject: Option<String>,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum FindingKind {
    /// Inventory could not read the BMC at all.
    TargetError,
    /// Inventory could not read one area of the BMC.
    DomainError,
    /// Attestation of the BMC failed as a whole.
    AttestationFailed,
    /// Attestation of one component failed.
    AttestationComponentError,
    /// None of the BMC's network interfaces has the configured BMC MAC.
    ConfiguredMacNotOnBmc,
    /// A request's last attempt failed.
    RequestFailed,
    /// A request failed, then succeeded on a later attempt.
    RequestRecovered,
    /// A request took at least half the request timeout.
    RequestSlow,
    /// The latency probe did not measure the BMC.
    LatencyProbe,
    /// An `$expand` read inlined a member with less than its own read.
    IncompleteExpandedMember,
    /// Reading with `$expand` toggled changes the inventory.
    ExpandChangesInventory,
    /// A collection response holds only some of the collection's members.
    PartialCollection,
    /// A collection lists a member, or a page, that cannot be read.
    UnreadableMember,
    /// A resource lacks a property every Redfish resource has.
    MissingRequiredProperty,
    /// A collection's member count differs from the members its pages list.
    MemberCountMismatch,
    /// A collection lists a member more than once.
    DuplicateMember,
    /// The BMC reports a resource as not ready, such as `Starting`.
    ResourceNotReady,
    /// A manager's clock is far from the collector's.
    ClockSkew,
    /// The survey stopped before reading everything.
    SurveyIncomplete,
    /// Inventory has no value where the BMC's document has one.
    ValueNotReported,
    /// An identifying inventory value is a placeholder such as `N/A`.
    PlaceholderValue,
}

/// The service root fields that decide how the BMC is read.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceRootSummary {
    pub vendor: Option<String>,
    pub product: Option<String>,
    pub redfish_version: Option<String>,
    /// Keys of the root's `Oem` object, which identify OEM firmware stacks.
    pub oem: Vec<String>,
    pub protocol_features_supported: Option<Value>,
    /// The platform workarounds nv-redfish applies to this BMC.
    pub nv_redfish_quirks: String,
}

impl ServiceRootSummary {
    fn new(root: &Value) -> Self {
        let text = |key: &str| root.get(key).and_then(Value::as_str).map(str::to_string);
        Self {
            vendor: text("Vendor"),
            product: text("Product"),
            redfish_version: text("RedfishVersion"),
            oem: root
                .get("Oem")
                .and_then(Value::as_object)
                .map(|oem| oem.keys().cloned().collect())
                .unwrap_or_default(),
            protocol_features_supported: root.get("ProtocolFeaturesSupported").cloned(),
            nv_redfish_quirks: format!("{:?}", BmcQuirks::classify(&RootEvidence::from_root(root))),
        }
    }
}

/// One inventory collection of a BMC.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionRun {
    pub expand: ExpandPolicy,
    /// Whether any read used `$expand`.
    pub used_expand: bool,
    /// The inventory as the collector would upload it.
    pub inventory: Value,
    /// Every read attempt, in the order they finished.
    pub requests: Vec<RecordedRequest>,
}

/// A collection with `$expand` toggled, and how its inventory differs.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Comparison {
    #[serde(flatten)]
    pub run: CollectionRun,
    /// Where this inventory differs from the collection's, ignoring
    /// `collectedAt` and `latency`.
    pub differences: Vec<Difference>,
}

/// One value that differs between the collection and the comparison.
#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Difference {
    /// JSON pointer into the inventory.
    pub path: String,
    /// A scalar value, or a summary in parentheses such as `(3 items)`.
    pub collection: Value,
    pub comparison: Value,
}

/// A member an `$expand` read inlined with less than its own read returns.
#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IncompleteMember {
    /// The member's `@odata.id`.
    pub member: String,
    /// The `$expand` read that inlined it.
    pub expanded_read: String,
    /// Properties the member's own read has, that the inlined member lacks or
    /// has as `null`. Annotations such as `@odata.etag` are not compared.
    pub missing_properties: Vec<String>,
}

/// One attestation collection of a BMC. Nothing is uploaded.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttestationRun {
    /// Generated for this run, so the evidence cannot be verified.
    pub nonce: String,
    /// The attestation as the collector would upload it.
    pub result: Value,
    /// Every request attempt, in the order they finished.
    pub requests: Vec<RecordedRequest>,
}

impl AttestationRun {
    /// # Errors
    ///
    /// Returns an error if `result` does not serialize to JSON.
    pub fn new(
        nonce: String,
        result: &impl Serialize,
        trace: &RequestTrace,
    ) -> Result<Self, serde_json::Error> {
        let mut result = serde_json::to_value(result)?;
        redact(&mut result);
        Ok(Self {
            nonce,
            result,
            requests: trace.take(),
        })
    }
}

/// Reads beyond what collection sends.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Probes {
    /// MAC addresses of the BMC's own network interfaces, or `None` when
    /// they could not be read.
    pub bmc_interface_macs: Option<Vec<String>>,
    /// Whether every manager and network interface was read, so a MAC
    /// missing from `bmc_interface_macs` is not on the BMC.
    pub bmc_interface_scan_complete: bool,
    /// Inventory responses that were not JSON, read again for their body,
    /// and the reads of the BMC's network interfaces.
    pub requests: Vec<RecordedRequest>,
}

/// One request attempt, sanitized.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedRequest {
    pub method: String,
    /// Path and query, without the BMC address. Query values other than
    /// OData's own, such as `$expand`, are removed: a BMC link can carry a
    /// token in its query.
    pub path: String,
    /// The path as requested, for reading it again; never exported.
    #[serde(skip)]
    pub(crate) requested_path: String,
    /// The JSON body the request sent, if any.
    pub request_document: Option<Value>,
    pub elapsed_ms: u64,
    pub outcome: RequestOutcome,
    /// The response status, when the client exposes it. Inventory reads
    /// expose it only for responses treated as errors.
    pub status: Option<u16>,
    /// Why the attempt failed, with URLs removed. A decode failure names the
    /// property that did not decode.
    pub error: Option<String>,
    /// The JSON the BMC returned, before the collector repaired it.
    pub document: Option<Value>,
    /// The body the BMC returned when it was not JSON, cut at 64 KiB.
    pub text: Option<String>,
}

/// Records every request attempt reported to it, sanitized as it arrives:
/// absolute URLs keep only their path, and URLs inside other text are
/// removed, as in inventory output.
#[derive(Default)]
pub struct RequestTrace {
    requests: Mutex<Vec<RecordedRequest>>,
    failure_documents_only: bool,
}

impl RequestTrace {
    /// A trace that keeps the response documents of the service root and of
    /// failed attempts only, for tracing every collection.
    #[must_use]
    pub fn failure_documents_only() -> Self {
        Self {
            requests: Mutex::default(),
            failure_documents_only: true,
        }
    }

    /// The attempts recorded so far, leaving the trace empty.
    pub fn take(&self) -> Vec<RecordedRequest> {
        std::mem::take(&mut *self.requests.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl RequestObserver for RequestTrace {
    fn observe(&self, request: ObservedRequest) {
        let sanitized = |document: Option<Value>| {
            document.map(|mut document| {
                sanitize_strings(&mut document);
                redact(&mut document);
                document
            })
        };
        let keeps_document = !self.failure_documents_only
            || request.outcome != RequestOutcome::Ok
            || is_service_root(&request.path);
        // A JSON error body is a document, as attestation records it.
        let (document, text) = match (request.document, request.text) {
            (None, Some(text)) => match serde_json::from_str::<Value>(&text) {
                Ok(document) => (Some(document), None),
                Err(_) => (None, Some(text)),
            },
            received => received,
        };
        let record = RecordedRequest {
            request_document: sanitized(request.request_document),
            elapsed_ms: u64::try_from(request.elapsed.as_millis()).unwrap_or(u64::MAX),
            outcome: request.outcome,
            status: request.status,
            error: request
                .error
                .map(|error| redact_text(&sanitize_error_message(&error))),
            document: sanitized(document.filter(|_| keeps_document)),
            method: request.method,
            path: shareable_path(&request.path),
            requested_path: request.path,
            text: text.map(|text| truncated(redact_text(&sanitize_error_message(&text)))),
        };
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
    }
}

/// `path` with the values of query parameters removed, except OData's own
/// (`$expand`, `$skip`, `$filter`), which describe the read.
fn shareable_path(path: &str) -> String {
    let Some((path, query)) = path.split_once('?') else {
        return path.to_string();
    };
    let query: Vec<String> = query
        .split('&')
        .map(|parameter| match parameter.split_once('=') {
            Some((name, _))
                if !(name.starts_with('$') || name.to_ascii_lowercase().starts_with("%24")) =>
            {
                format!("{name}={REDACTED}")
            }
            _ => parameter.to_string(),
        })
        .collect();
    format!("{path}?{}", query.join("&"))
}

/// `value` as JSON, without secrets or network details.
fn redacted_value(value: &impl Serialize) -> Result<Value, serde_json::Error> {
    let mut value = serde_json::to_value(value)?;
    redact(&mut value);
    Ok(value)
}

fn is_service_root(path: &str) -> bool {
    path.trim_end_matches('/') == "/redfish/v1"
}

fn truncated(text: String) -> String {
    if text.len() <= MAX_TEXT_BYTES {
        return text;
    }
    let end = text.floor_char_boundary(MAX_TEXT_BYTES);
    format!("{} [{} more bytes]", &text[..end], text.len() - end)
}

/// Reduces absolute URLs to their paths and removes URLs embedded in text,
/// so a document never carries a BMC address in a URL.
fn sanitize_strings(value: &mut Value) {
    match value {
        Value::String(text) => {
            *text = if Url::parse(text).is_ok_and(|url| url.has_host()) {
                sanitize_uri_reference(text)
            } else {
                sanitize_error_message(text)
            };
        }
        Value::Array(items) => items.iter_mut().for_each(sanitize_strings),
        Value::Object(fields) => fields.values_mut().for_each(sanitize_strings),
        _ => {}
    }
}

/// Each proxy variable `lookup` finds. Proxy URLs keep only their scheme,
/// host, and port, which drops any credentials in them.
fn proxy_environment(lookup: impl Fn(&str) -> Option<String>) -> BTreeMap<&'static str, String> {
    PROXY_VARIABLES
        .iter()
        .filter_map(|name| {
            let value = lookup(name)?;
            let shown = if name.eq_ignore_ascii_case("NO_PROXY") {
                REDACTED.to_string()
            } else {
                match Url::parse(&value) {
                    Ok(url) if url.has_host() => {
                        let port = url
                            .port()
                            .map(|port| format!(":{port}"))
                            .unwrap_or_default();
                        format!("{}://{REDACTED}{port}", url.scheme())
                    }
                    _ => "(set)".into(),
                }
            };
            Some((*name, shown))
        })
        .collect()
}

/// The configured targets with the requested BMC MACs, in the order requested.
///
/// # Errors
///
/// Returns an error for a MAC that does not parse or that no target has.
pub fn select_targets(targets: &[Target], macs: &[String]) -> Result<Vec<Target>, String> {
    let mut selected: Vec<Target> = Vec::new();
    for requested in macs {
        let mac = requested
            .trim()
            .parse::<MacAddress>()
            .map_err(|error| format!("invalid BMC MAC {requested:?}: {error}"))?;
        if selected.iter().any(|target| target.mac == mac) {
            continue;
        }
        let target = targets
            .iter()
            .find(|target| target.mac == mac)
            .ok_or_else(|| format!("no configured target has BMC MAC {mac}"))?;
        selected.push(target.clone());
    }
    Ok(selected)
}

/// Inventory's part of one BMC's diagnostics.
#[derive(Debug)]
pub struct InventoryDiagnostics {
    pub service_root: Option<ServiceRootSummary>,
    pub collection: CollectionRun,
    pub comparison: Option<Comparison>,
    pub comparison_skipped: Option<&'static str>,
}

/// Collects inventory from `target` as the collector does, recording every
/// read, then once more with `$expand` toggled when that would change how the
/// BMC is read.
///
/// # Errors
///
/// Returns an error if an inventory does not serialize to JSON.
pub async fn diagnose_inventory(
    source: &RedfishSource,
    target: &Target,
) -> Result<InventoryDiagnostics, serde_json::Error> {
    let collection = collect(source.clone(), target, ExpandPolicy::Advertised).await?;
    let root = collection
        .requests
        .iter()
        .find(|read| is_service_root(&read.path))
        .and_then(|read| read.document.as_ref());
    let service_root = root.map(ServiceRootSummary::new);
    let policy = root.map_or(Err("inventory could not read the service root"), |root| {
        comparison_policy(root, collection.used_expand)
    });
    let (comparison, comparison_skipped) = match policy {
        Ok(expand) => {
            let source = source.clone().with_latency_probe(LatencyProbe::Disabled);
            let run = collect(source, target, expand).await?;
            let differences = differences(&collection.inventory, &run.inventory);
            (Some(Comparison { run, differences }), None)
        }
        Err(reason) => (None, Some(reason)),
    };
    Ok(InventoryDiagnostics {
        service_root,
        collection,
        comparison,
        comparison_skipped,
    })
}

/// The `$expand` policy that reads the BMC differently from the collection,
/// or why none does. Only a collection that sent `$expand` can be read
/// differently: nv-redfish decides when to send it.
fn comparison_policy(root: &Value, used_expand: bool) -> Result<ExpandPolicy, &'static str> {
    if used_expand {
        return Ok(ExpandPolicy::Off);
    }
    let advertised = ["NoLinks", "ExpandAll"].iter().any(|feature| {
        root.pointer(&format!("/ProtocolFeaturesSupported/ExpandQuery/{feature}"))
            == Some(&Value::Bool(true))
    });
    if !advertised {
        Err("the BMC does not advertise $expand")
    } else if BmcQuirks::classify(&RootEvidence::from_root(root)).expand_is_not_working_properly() {
        Err("nv-redfish turns $expand off for this BMC's platform")
    } else {
        Err("inventory sent no $expand request")
    }
}

async fn collect(
    source: RedfishSource,
    target: &Target,
    expand: ExpandPolicy,
) -> Result<CollectionRun, serde_json::Error> {
    let trace = std::sync::Arc::new(RequestTrace::default());
    let inventory = source
        .without_failure_reports()
        .with_expand(expand)
        .with_request_observer(trace.clone())
        .collect(target.clone())
        .await;
    let requests = trace.take();
    Ok(CollectionRun {
        expand,
        used_expand: requests.iter().any(|read| read.path.contains("$expand=")),
        inventory: redacted_value(&inventory)?,
        requests,
    })
}

/// A future that reads one BMC document.
pub type DocumentFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, ReadError>> + Send + 'a>>;

/// Why a document read failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadError {
    /// The HTTP status, when the BMC answered with an error.
    pub status: Option<u16>,
    pub message: String,
}

impl std::fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// Reads BMC documents outside collection, reporting each request to a
/// [`RequestTrace`].
pub trait DocumentReader: Send + Sync {
    /// The document at `path`, which may carry a query, or why the read
    /// failed or its body is not JSON.
    fn read<'a>(&'a self, path: &'a str) -> DocumentFuture<'a>;
}

/// The MAC addresses of the BMC's own network interfaces.
#[derive(Debug, Default)]
pub struct InterfaceScan {
    /// `None` when the managers could not be read.
    pub macs: Option<Vec<String>>,
    /// Whether every manager and interface was read, across all pages.
    pub complete: bool,
}

/// Reads again each inventory response that was not JSON, so the trace
/// records its body, and scans the BMC's own network interfaces.
pub async fn probe(reader: &dyn DocumentReader, inventory: &InventoryDiagnostics) -> InterfaceScan {
    let unparsed: BTreeSet<&str> = inventory
        .collection
        .requests
        .iter()
        .filter(|read| read.outcome == RequestOutcome::DecodeError && read.document.is_none())
        .map(|read| read.requested_path.as_str())
        .collect();
    for path in unparsed {
        // The trace keeps the body; the result adds nothing.
        let _ = reader.read(path).await;
    }
    interface_macs(reader).await
}

async fn interface_macs(reader: &dyn DocumentReader) -> InterfaceScan {
    let Ok(managers) = reader.read("/redfish/v1/Managers").await else {
        return InterfaceScan::default();
    };
    let paged = |collection: &Value| collection.get("Members@odata.nextLink").is_some();
    let mut complete = !paged(&managers);
    let mut macs = BTreeSet::new();
    for manager in member_paths(&managers) {
        let Ok(manager) = reader.read(&manager).await else {
            complete = false;
            continue;
        };
        let Some(interfaces) = manager
            .pointer("/EthernetInterfaces/@odata.id")
            .and_then(Value::as_str)
            .map(resource_path)
        else {
            continue;
        };
        let Ok(interfaces) = reader.read(&interfaces).await else {
            complete = false;
            continue;
        };
        complete &= !paged(&interfaces);
        for interface in member_paths(&interfaces) {
            let Ok(interface) = reader.read(&interface).await else {
                complete = false;
                continue;
            };
            for property in ["MACAddress", "PermanentMACAddress"] {
                if let Some(mac) = interface
                    .get(property)
                    .and_then(Value::as_str)
                    .and_then(|mac| mac.trim().parse::<MacAddress>().ok())
                {
                    macs.insert(mac.to_string());
                }
            }
        }
    }
    InterfaceScan {
        macs: Some(macs.into_iter().collect()),
        complete,
    }
}

fn member_paths(collection: &Value) -> Vec<String> {
    collection
        .get("Members")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|member| member.get("@odata.id").and_then(Value::as_str))
        .map(resource_path)
        .collect()
}

/// A link's path, also when the BMC wrote it as an absolute URL.
fn resource_path(link: &str) -> String {
    match Url::parse(link) {
        Ok(url) if url.has_host() => bmc_dispatch::path_and_query(&url),
        _ => link.to_string(),
    }
}

/// Puts one BMC's diagnostics together and lists what they found.
#[must_use]
pub fn assemble(
    target: &Target,
    inventory: InventoryDiagnostics,
    attestation: Result<AttestationRun, &'static str>,
    probes: Probes,
    request_timeout: Duration,
) -> TargetDiagnostics {
    let mut runs = vec![&inventory.collection];
    runs.extend(
        inventory
            .comparison
            .as_ref()
            .map(|comparison| &comparison.run),
    );
    let incomplete_expanded_members = incomplete_expanded_members(&runs);
    let (attestation, attestation_skipped) = match attestation {
        Ok(run) => (Some(run), None),
        Err(reason) => (None, Some(reason)),
    };

    let bmc_mac = target.mac.to_string();
    let mut findings = Vec::new();
    inventory_findings(&inventory.collection.inventory, &mut findings);
    if let Some(attestation) = &attestation {
        attestation_findings(&attestation.result, &mut findings);
    }
    // An incomplete scan may have missed the interface with the MAC.
    if let Some(macs) = &probes.bmc_interface_macs
        && probes.bmc_interface_scan_complete
        && !macs.is_empty()
        && !macs.contains(&bmc_mac)
    {
        findings.push(Finding {
            kind: FindingKind::ConfiguredMacNotOnBmc,
            subject: Some(bmc_mac.clone()),
            message: format!(
                "no network interface of this BMC has the configured MAC; its interfaces have {}",
                macs.join(", ")
            ),
        });
    }
    request_findings(
        "inventory",
        &inventory.collection.requests,
        request_timeout,
        &mut findings,
    );
    if let Some(attestation) = &attestation {
        request_findings(
            "attestation",
            &attestation.requests,
            request_timeout,
            &mut findings,
        );
    }
    latency_findings(&inventory.collection.inventory, &mut findings);
    for member in &incomplete_expanded_members {
        findings.push(Finding {
            kind: FindingKind::IncompleteExpandedMember,
            subject: Some(member.member.clone()),
            message: format!(
                "{} returned this member without {}",
                member.expanded_read,
                member.missing_properties.join(", ")
            ),
        });
    }
    partial_collections(
        runs.iter()
            .flat_map(|run| &run.requests)
            .chain(attestation.iter().flat_map(|run| &run.requests)),
        &mut findings,
    );
    if let Some(comparison) = &inventory.comparison
        && !comparison.differences.is_empty()
    {
        let examples: Vec<&str> = comparison
            .differences
            .iter()
            .take(3)
            .map(|difference| difference.path.as_str())
            .collect();
        let toggled = if comparison.run.used_expand {
            "with $expand"
        } else {
            "without $expand"
        };
        findings.push(Finding {
            kind: FindingKind::ExpandChangesInventory,
            subject: None,
            message: format!(
                "the second read, {toggled}, differs from the first in {} inventory values, such as {}; the BMC may also have answered differently",
                comparison.differences.len(),
                examples.join(", ")
            ),
        });
    }
    unreported_values(&inventory.collection, &mut findings);
    placeholder_values(&inventory.collection.inventory, &mut findings);
    for finding in &mut findings {
        finding.message = redact_text(&finding.message);
        finding.subject = finding.subject.as_deref().map(redact_text);
    }

    TargetDiagnostics {
        bmc_mac,
        name: target.name.clone(),
        kind: target.kind,
        credentials_profile: target.credentials_profile.clone(),
        findings,
        service_root: inventory.service_root,
        inventory: inventory.collection,
        expand_comparison: inventory.comparison,
        expand_comparison_skipped: inventory.comparison_skipped,
        incomplete_expanded_members,
        attestation,
        attestation_skipped,
        probes,
        survey: None,
        survey_skipped: Some("not run during inventory collection"),
        paths: Vec::new(),
        saved_failure_reports: None,
    }
}

fn inventory_findings(inventory: &Value, found: &mut Vec<Finding>) {
    if let Some(error) = inventory.get("targetError").and_then(Value::as_str) {
        found.push(Finding {
            kind: FindingKind::TargetError,
            subject: None,
            message: error.to_string(),
        });
    }
    for error in inventory
        .get("domainErrors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let text = |key: &str| error.get(key).and_then(Value::as_str).unwrap_or_default();
        found.push(Finding {
            kind: FindingKind::DomainError,
            subject: error
                .get("resource")
                .and_then(Value::as_str)
                .map(str::to_string),
            message: format!("{}: {}", text("domain"), text("message")),
        });
    }
}

fn attestation_findings(result: &Value, found: &mut Vec<Finding>) {
    if result.get("success") == Some(&Value::Bool(false)) {
        found.push(Finding {
            kind: FindingKind::AttestationFailed,
            subject: None,
            message: result
                .get("errorMessage")
                .and_then(Value::as_str)
                .unwrap_or("attestation failed")
                .to_string(),
        });
    }
    for error in result
        .get("componentErrors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        found.push(Finding {
            kind: FindingKind::AttestationComponentError,
            subject: error
                .get("componentId")
                .and_then(Value::as_str)
                .map(str::to_string),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        });
    }
}

/// Requests whose last attempt failed, that failed before succeeding, or
/// that took at least half the request timeout. Attempts are grouped by
/// method and path, so repeated reads such as task polls count as one.
fn request_findings(
    workflow: &str,
    requests: &[RecordedRequest],
    timeout: Duration,
    found: &mut Vec<Finding>,
) {
    let mut groups: Vec<(String, Vec<&RecordedRequest>)> = Vec::new();
    for request in requests {
        let key = format!("{} {}", request.method, request.path);
        match groups.iter_mut().find(|(existing, _)| *existing == key) {
            Some((_, attempts)) => attempts.push(request),
            None => groups.push((key, vec![request])),
        }
    }
    let slow_ms = u64::try_from(timeout.as_millis() / 2).unwrap_or(u64::MAX);
    for (subject, attempts) in groups {
        let failures: Vec<&&RecordedRequest> = attempts
            .iter()
            .filter(|attempt| attempt.outcome != RequestOutcome::Ok)
            .collect();
        let last = attempts[attempts.len() - 1];
        if last.outcome != RequestOutcome::Ok {
            found.push(Finding {
                kind: FindingKind::RequestFailed,
                subject: Some(subject.clone()),
                message: format!(
                    "{workflow}: {} ({} failed attempts)",
                    describe(last),
                    failures.len()
                ),
            });
        } else if let Some(failure) = failures.last() {
            found.push(Finding {
                kind: FindingKind::RequestRecovered,
                subject: Some(subject.clone()),
                message: format!(
                    "{workflow}: succeeded after {} failed attempts; the last failed with {}",
                    failures.len(),
                    describe(failure)
                ),
            });
        }
        if let Some(slowest) = attempts.iter().map(|attempt| attempt.elapsed_ms).max()
            && slow_ms > 0
            && slowest >= slow_ms
        {
            found.push(Finding {
                kind: FindingKind::RequestSlow,
                subject: Some(subject),
                message: format!(
                    "{workflow}: took {slowest} ms, at least half the {} s request timeout",
                    timeout.as_secs()
                ),
            });
        }
    }
}

fn describe(request: &RecordedRequest) -> String {
    let outcome = match request.outcome {
        RequestOutcome::Ok => "success",
        RequestOutcome::HttpError => "HTTP error",
        RequestOutcome::DecodeError => "decode error",
        RequestOutcome::TransportError => "transport error",
        RequestOutcome::Error => "error",
    };
    let status = request
        .status
        .map(|status| format!(" {status}"))
        .unwrap_or_default();
    match &request.error {
        Some(error) => format!("{outcome}{status}: {error}"),
        None => format!("{outcome}{status}"),
    }
}

fn latency_findings(inventory: &Value, found: &mut Vec<Finding>) {
    for measurement in inventory
        .get("latency")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let status = measurement
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if status == "ok" || status == "disabled" {
            continue;
        }
        let error = measurement
            .get("error")
            .and_then(Value::as_str)
            .map(|error| format!(": {error}"))
            .unwrap_or_default();
        found.push(Finding {
            kind: FindingKind::LatencyProbe,
            subject: measurement
                .get("destination")
                .and_then(Value::as_str)
                .map(str::to_string),
            message: format!("latency probe {status}{error}"),
        });
    }
}

/// Inventory fields that are `null` where the document the collector decoded
/// for that resource has a value under the same name, ignoring case.
fn unreported_values(run: &CollectionRun, found: &mut Vec<Finding>) {
    let documents = documents_by_resource(&run.requests);
    visit_objects(&run.inventory, &mut |object| {
        let Some(id) = object.get("odataId").and_then(Value::as_str) else {
            return;
        };
        let Some(document) = documents
            .get(id.trim_end_matches('/'))
            .and_then(|document| document.as_object())
        else {
            return;
        };
        for (field, value) in object {
            if !value.is_null() {
                continue;
            }
            let Some((property, bmc_value)) = document
                .iter()
                .find(|(property, _)| property.eq_ignore_ascii_case(field))
            else {
                continue;
            };
            let reported = match bmc_value {
                Value::String(text) => !text.trim().is_empty(),
                Value::Number(_) | Value::Bool(_) => true,
                _ => false,
            };
            if reported {
                found.push(Finding {
                    kind: FindingKind::ValueNotReported,
                    subject: Some(format!("{id} {property}")),
                    message: format!(
                        "inventory {field} is null, but the BMC returned {property} {bmc_value}"
                    ),
                });
            }
        }
    });
}

/// The document each resource was decoded from: its own read, or the member
/// an `$expand` read inlined when it was not read on its own.
fn documents_by_resource(requests: &[RecordedRequest]) -> HashMap<&str, &Value> {
    let mut documents = HashMap::new();
    for request in requests {
        let Some(document) = &request.document else {
            continue;
        };
        if !request.path.contains('?') {
            documents.insert(request.path.trim_end_matches('/'), document);
            continue;
        }
        for member in document
            .get("Members")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(id) = member.get("@odata.id").and_then(Value::as_str)
                && member.as_object().is_some_and(|member| member.len() > 1)
            {
                documents.entry(id.trim_end_matches('/')).or_insert(member);
            }
        }
    }
    documents
}

/// Collection responses that hold only some members: a next link, which
/// neither nv-redfish nor attestation follows, or a count that differs from
/// the members sent. Each path is reported once across runs.
fn partial_collections<'a>(
    reads: impl Iterator<Item = &'a RecordedRequest>,
    found: &mut Vec<Finding>,
) {
    let mut seen = BTreeSet::new();
    for read in reads {
        let Some(document) = &read.document else {
            continue;
        };
        let Some(members) = document.get("Members").and_then(Value::as_array) else {
            continue;
        };
        let count = document.get("Members@odata.count").and_then(Value::as_u64);
        let next = document
            .get("Members@odata.nextLink")
            .and_then(Value::as_str);
        let message = match (next, count) {
            (Some(next), _) => format!(
                "the BMC returned {}{} members and a link to the rest, {next}, which is not followed",
                members.len(),
                count.map_or_else(String::new, |count| format!(" of {count}")),
            ),
            (None, Some(count)) if usize::try_from(count).ok() != Some(members.len()) => format!(
                "the BMC returned {} members but counts {count}",
                members.len()
            ),
            _ => continue,
        };
        if seen.insert(read.path.as_str()) {
            found.push(Finding {
                kind: FindingKind::PartialCollection,
                subject: Some(format!("{} {}", read.method, read.path)),
                message,
            });
        }
    }
}

fn placeholder_values(inventory: &Value, found: &mut Vec<Finding>) {
    visit_objects(inventory, &mut |object| {
        for field in IDENTITY_FIELDS {
            let Some(Value::String(value)) = object.get(*field) else {
                continue;
            };
            if !PLACEHOLDERS.contains(&value.trim().to_ascii_lowercase().as_str()) {
                continue;
            }
            let subject = match object.get("odataId").and_then(Value::as_str) {
                Some(id) => format!("{id} {field}"),
                None => (*field).to_string(),
            };
            found.push(Finding {
                kind: FindingKind::PlaceholderValue,
                subject: Some(subject),
                message: format!("{field} is the placeholder {value:?}"),
            });
        }
    });
}

fn visit_objects<'a>(value: &'a Value, visit: &mut impl FnMut(&'a Map<String, Value>)) {
    match value {
        Value::Object(object) => {
            visit(object);
            for value in object.values() {
                visit_objects(value, visit);
            }
        }
        Value::Array(items) => {
            for value in items {
                visit_objects(value, visit);
            }
        }
        _ => {}
    }
}

fn incomplete_expanded_members(runs: &[&CollectionRun]) -> Vec<IncompleteMember> {
    let reads = || runs.iter().flat_map(|run| &run.requests);
    let own_reads: HashMap<&str, &Value> = reads()
        .filter(|read| !read.path.contains('?'))
        .filter_map(|read| Some((read.path.trim_end_matches('/'), read.document.as_ref()?)))
        .collect();
    let mut found = Vec::new();
    for read in reads().filter(|read| read.path.contains("$expand=")) {
        let members = read
            .document
            .as_ref()
            .and_then(|document| document.get("Members"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten();
        for inline in members.filter_map(Value::as_object) {
            // A member with only its link was not inlined; it is read on its own.
            let Some(id) = inline.get("@odata.id").and_then(Value::as_str) else {
                continue;
            };
            if inline.len() == 1 {
                continue;
            }
            let Some(own) = own_reads
                .get(id.trim_end_matches('/'))
                .and_then(|own| own.as_object())
            else {
                continue;
            };
            let missing_properties: Vec<String> = own
                .iter()
                .filter(|(key, value)| {
                    !key.starts_with('@')
                        && !value.is_null()
                        && inline.get(*key).is_none_or(Value::is_null)
                })
                .map(|(key, _)| key.clone())
                .collect();
            if !missing_properties.is_empty() {
                found.push(IncompleteMember {
                    member: id.to_string(),
                    expanded_read: read.path.clone(),
                    missing_properties,
                });
            }
        }
    }
    found
}

fn differences(collection: &Value, comparison: &Value) -> Vec<Difference> {
    let mut found = Vec::new();
    compare(
        String::new(),
        Some(collection),
        Some(comparison),
        &mut found,
    );
    found
}

fn compare(
    path: String,
    collection: Option<&Value>,
    comparison: Option<&Value>,
    found: &mut Vec<Difference>,
) {
    match (collection, comparison) {
        (Some(Value::Object(left)), Some(Value::Object(right))) => {
            let keys: BTreeSet<&String> = left.keys().chain(right.keys()).collect();
            for key in keys {
                if path.is_empty() && VOLATILE_FIELDS.contains(&key.as_str()) {
                    continue;
                }
                let escaped = key.replace('~', "~0").replace('/', "~1");
                compare(
                    format!("{path}/{escaped}"),
                    left.get(key),
                    right.get(key),
                    found,
                );
            }
        }
        (Some(Value::Array(left)), Some(Value::Array(right))) if left.len() == right.len() => {
            for (index, (left, right)) in left.iter().zip(right).enumerate() {
                compare(format!("{path}/{index}"), Some(left), Some(right), found);
            }
        }
        _ if collection != comparison => found.push(Difference {
            path,
            collection: summary(collection),
            comparison: summary(comparison),
        }),
        _ => {}
    }
}

fn summary(value: Option<&Value>) -> Value {
    match value {
        None => "(absent)".into(),
        Some(Value::Array(items)) if items.len() == 1 => "(1 item)".into(),
        Some(Value::Array(items)) => format!("({} items)", items.len()).into(),
        Some(Value::Object(_)) => "(object)".into(),
        Some(scalar) => scalar.clone(),
    }
}

/// Saves a diagnostics report each time collecting a BMC's inventory
/// fails as a whole or in part, so the failure can be diagnosed later. It
/// keeps the newest [`KEPT_FAILURE_REPORTS`] per BMC, and at most
/// [`MAX_FAILURE_REPORT_BYTES`] in all. A report holds the
/// requests that collection sent, with the documents of the service root
/// and of failed requests; see [`RequestTrace::failure_documents_only`].
#[derive(Debug)]
pub struct FailureReports {
    directory: PathBuf,
    settings: DiagnosticsSettings,
}

impl FailureReports {
    #[must_use]
    pub fn new(directory: PathBuf, settings: DiagnosticsSettings) -> Self {
        Self {
            directory,
            settings,
        }
    }

    /// Saves the report of a collection that failed, logging the outcome.
    pub async fn save(
        &self,
        target: &Target,
        inventory: &NodeInventory,
        expand: ExpandPolicy,
        requests: Vec<RecordedRequest>,
    ) {
        let bmc_mac = target.mac.to_string();
        let report = match redacted_value(inventory) {
            Ok(inventory) => {
                let collection = CollectionRun {
                    expand,
                    used_expand: requests.iter().any(|read| read.path.contains("$expand=")),
                    inventory,
                    requests,
                };
                let service_root = collection
                    .requests
                    .iter()
                    .find(|read| is_service_root(&read.path))
                    .and_then(|read| read.document.as_ref())
                    .map(ServiceRootSummary::new);
                let diagnostics = InventoryDiagnostics {
                    service_root,
                    collection,
                    comparison: None,
                    comparison_skipped: Some("not compared during collection"),
                };
                let target = assemble(
                    target,
                    diagnostics,
                    Err("not collected during inventory collection"),
                    Probes::default(),
                    Duration::from_secs(self.settings.timeout_seconds),
                );
                DiagnosticsReport::new(self.settings.clone(), vec![target]).to_json()
            }
            Err(error) => Err(error),
        };
        let saved = match report {
            Ok(report) => {
                let directory = self.directory.clone();
                let mac = bmc_mac.clone();
                tokio::task::spawn_blocking(move || {
                    save_report(&directory, &mac, &report, MAX_FAILURE_REPORT_BYTES)
                })
                .await
                .unwrap_or_else(|error| Err(std::io::Error::other(error)))
            }
            Err(error) => Err(std::io::Error::other(error)),
        };
        match saved {
            Ok(path) => tracing::info!(
                bmc_mac,
                path = %path.display(),
                "saved inventory failure diagnostics"
            ),
            Err(error) => tracing::warn!(
                bmc_mac,
                %error,
                "could not save inventory failure diagnostics"
            ),
        }
    }

    /// The reports saved in `directory` for `bmc_mac`, newest first. A file
    /// that cannot be read appears as an object naming it and the error.
    pub async fn load(directory: &Path, bmc_mac: &str) -> Vec<Value> {
        let (path, mac) = (directory.to_path_buf(), bmc_mac.to_string());
        tokio::task::spawn_blocking(move || load_reports(&path, &mac))
            .await
            .unwrap_or_else(|error| vec![json_error(directory, &error.to_string())])
    }
}

/// A saved report's file name, `<MAC with dashes>-<Unix ms>-<sequence>.json`:
/// names sort oldest first, and the sequence keeps two saves in one
/// millisecond apart.
fn report_name(bmc_mac: &str, millis: u128, sequence: u32) -> String {
    format!(
        "{}-{millis:013}-{sequence:06}.json",
        bmc_mac.replace(':', "-")
    )
}

/// The MAC, as the name spells it, and the order of a saved report's file
/// name, or `None` for a file the collector did not name.
fn parse_report_name(name: &str) -> Option<(&str, (u128, u32))> {
    let stem = name.strip_suffix(".json")?;
    let (rest, sequence) = stem.rsplit_once('-')?;
    let (mac, millis) = rest.rsplit_once('-')?;
    let digits = |text: &str, length: usize| {
        text.len() == length && text.bytes().all(|byte| byte.is_ascii_digit())
    };
    let mac_is_named = mac.len() == 17
        && mac
            .split('-')
            .all(|part| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_hexdigit()));
    if !(mac_is_named && digits(millis, 13) && digits(sequence, 6)) {
        return None;
    }
    Some((mac, (millis.parse().ok()?, sequence.parse().ok()?)))
}

/// The names of the reports saved for `bmc_mac`, oldest first.
fn saved_report_names(directory: &Path, bmc_mac: &str) -> std::io::Result<Vec<String>> {
    let named_mac = bmc_mac.replace(':', "-");
    let mut names = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if let Some((mac, order)) = parse_report_name(&name)
            && mac.eq_ignore_ascii_case(&named_mac)
        {
            names.push((order, name));
        }
    }
    names.sort();
    Ok(names.into_iter().map(|(_, name)| name).collect())
}

/// Removes `path`, which a concurrent save may have removed already.
fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        removed => removed,
    }
}

/// Writes `report` to a new private file, then removes the oldest reports of
/// the BMC beyond [`KEPT_FAILURE_REPORTS`], and the oldest of any BMC while
/// all of them hold more than `max_bytes`. A report larger than `max_bytes`
/// is refused before anything changes. The file is linked into place only
/// once complete, and never replaces another.
fn save_report(
    directory: &Path,
    bmc_mac: &str,
    report: &str,
    max_bytes: u64,
) -> std::io::Result<PathBuf> {
    use std::io::Write as _;
    #[cfg(unix)]
    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
    use std::sync::atomic::{AtomicU32, Ordering};

    /// Saves this process made, for unique names within a millisecond.
    static SAVES: AtomicU32 = AtomicU32::new(0);
    /// Names tried when another process took the name in the same millisecond.
    const NAME_ATTEMPTS: u32 = 16;

    let size = u64::try_from(report.len())
        .unwrap_or(u64::MAX)
        .saturating_add(1);
    if size > max_bytes {
        return Err(std::io::Error::other(format!(
            "the report is {size} bytes, more than the {max_bytes} bytes the directory keeps"
        )));
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(directory)?;
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis());
    let sequence = SAVES.fetch_add(1, Ordering::Relaxed) % 1_000_000;
    let partial = directory.join(format!(
        ".{}.{}.partial",
        report_name(bmc_mac, millis, sequence),
        std::process::id()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    // Only a partial file this save created is removed below.
    let mut file = options.open(&partial)?;
    let written = (|| {
        #[cfg(unix)]
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        file.write_all(report.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        for attempt in 0..NAME_ATTEMPTS {
            let path = directory.join(report_name(
                bmc_mac,
                millis,
                (sequence + attempt) % 1_000_000,
            ));
            match std::fs::hard_link(&partial, &path) {
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                linked => return linked.map(|()| path),
            }
        }
        Err(std::io::Error::other(
            "no free report name in this millisecond",
        ))
    })();
    drop(file);
    let cleanup = std::fs::remove_file(&partial);
    let path = written?;
    cleanup.map_err(|error| {
        std::io::Error::other(format!(
            "saved {}, but could not remove {}: {error}",
            path.display(),
            partial.display()
        ))
    })?;
    let names = saved_report_names(directory, bmc_mac)?;
    let stale = names.len().saturating_sub(KEPT_FAILURE_REPORTS);
    for name in &names[..stale] {
        remove_if_present(&directory.join(name))?;
    }
    remove_oldest_beyond(directory, max_bytes)?;
    Ok(path)
}

/// Removes saved reports of any BMC, oldest first, until all of them hold
/// at most `max_bytes`. Files the collector did not name are left alone.
fn remove_oldest_beyond(directory: &Path, max_bytes: u64) -> std::io::Result<()> {
    let mut reports = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((_, order)) = parse_report_name(&name) else {
            continue;
        };
        match entry.metadata() {
            Ok(metadata) => reports.push((order, metadata.len(), entry.path())),
            // A concurrent save removed this report after the listing.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    reports.sort();
    let mut total: u64 = reports.iter().map(|(_, size, _)| size).sum();
    for (_, size, path) in reports {
        if total <= max_bytes {
            break;
        }
        remove_if_present(&path)?;
        total -= size;
    }
    Ok(())
}

fn load_reports(directory: &Path, bmc_mac: &str) -> Vec<Value> {
    let names = match saved_report_names(directory, bmc_mac) {
        Ok(names) => names,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return vec![json_error(directory, &error.to_string())],
    };
    names
        .iter()
        .rev()
        .map(|name| {
            let path = directory.join(name);
            std::fs::read_to_string(&path)
                .map_err(|error| error.to_string())
                .and_then(|text| serde_json::from_str(&text).map_err(|error| error.to_string()))
                .map(|mut report| {
                    redact(&mut report);
                    report
                })
                .unwrap_or_else(|error| json_error(&path, &error))
        })
        .collect()
}

fn json_error(path: &Path, error: &str) -> Value {
    let mut fields = Map::new();
    fields.insert("file".into(), Value::String(path.display().to_string()));
    fields.insert("error".into(), Value::String(error.to_string()));
    Value::Object(fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn target(mac: &str) -> Target {
        Target {
            kind: TargetKind::Compute,
            name: Some("node-01".into()),
            compute_zone: None,
            node_group: None,
            ip: "192.0.2.10".parse().unwrap(),
            port: None,
            mac: mac.parse().unwrap(),
            address: "192.0.2.10".into(),
            credentials_profile: Some("compute".into()),
            username: "user".into(),
            password: "diagnostics-password".into(),
            labels: Default::default(),
        }
    }

    fn get(path: &str, document: Value) -> RecordedRequest {
        RecordedRequest {
            method: "GET".into(),
            path: path.into(),
            requested_path: path.into(),
            request_document: None,
            elapsed_ms: 1,
            outcome: RequestOutcome::Ok,
            status: None,
            error: None,
            document: Some(document),
            text: None,
        }
    }

    fn failed(path: &str, outcome: RequestOutcome, status: Option<u16>) -> RecordedRequest {
        RecordedRequest {
            outcome,
            status,
            error: Some("fixture failure".into()),
            document: None,
            ..get(path, Value::Null)
        }
    }

    fn run(inventory: Value, requests: Vec<RecordedRequest>) -> CollectionRun {
        CollectionRun {
            expand: ExpandPolicy::Advertised,
            used_expand: false,
            inventory,
            requests,
        }
    }

    fn inventory_only(collection: CollectionRun) -> InventoryDiagnostics {
        InventoryDiagnostics {
            service_root: None,
            collection,
            comparison: None,
            comparison_skipped: Some("not compared in this test"),
        }
    }

    fn kinds(findings: &[Finding]) -> Vec<FindingKind> {
        findings.iter().map(|finding| finding.kind).collect()
    }

    /// A new directory under the system temporary directory, removed on drop.
    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            Self(std::env::temp_dir().join(format!(
                "fleetint-failure-reports-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            )))
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn failure_reports_keep_the_newest_three_private_files_per_bmc() {
        let directory = TemporaryDirectory::new();
        let (first, second) = ("02:00:00:00:00:01", "02:00:00:00:00:02");
        for attempt in 0..5 {
            save_report(
                &directory.0,
                first,
                &json!({ "attempt": attempt }).to_string(),
                u64::MAX,
            )
            .unwrap();
            // Saved reports are named by the millisecond.
            std::thread::sleep(Duration::from_millis(2));
        }
        save_report(
            &directory.0,
            second,
            &json!({ "attempt": 0 }).to_string(),
            u64::MAX,
        )
        .unwrap();

        for (mac, expected) in [
            (first, vec![json!(4), json!(3), json!(2)]),
            (second, vec![json!(0)]),
        ] {
            let attempts: Vec<_> = FailureReports::load(&directory.0, mac)
                .await
                .iter()
                .map(|report| report["attempt"].clone())
                .collect();
            assert_eq!(attempts, expected, "{mac}");
        }
        let files: Vec<_> = std::fs::read_dir(&directory.0)
            .unwrap()
            .map(|entry| entry.unwrap())
            .collect();
        assert_eq!(files.len(), 4, "partial files must not remain");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&directory.0), 0o700);
            assert!(files.iter().all(|file| mode(&file.path()) == 0o600));
        }
    }

    #[tokio::test]
    async fn failure_reports_stay_within_the_directory_budget() {
        let directory = TemporaryDirectory::new();
        let report = json!({ "padding": "x".repeat(100) }).to_string();
        // Two reports fit; each file is the report and a newline.
        let budget = 2 * (report.len() as u64 + 1);
        for mac in [
            "02:00:00:00:00:01",
            "02:00:00:00:00:02",
            "02:00:00:00:00:03",
        ] {
            save_report(&directory.0, mac, &report, budget).unwrap();
            std::thread::sleep(Duration::from_millis(2));
        }
        std::fs::write(directory.0.join("notes.txt"), "kept").unwrap();

        assert!(
            FailureReports::load(&directory.0, "02:00:00:00:00:01")
                .await
                .is_empty()
        );
        for mac in ["02:00:00:00:00:02", "02:00:00:00:00:03"] {
            assert_eq!(
                FailureReports::load(&directory.0, mac).await.len(),
                1,
                "{mac}"
            );
        }
        // A report the directory cannot keep is refused, and the reports it
        // has stay.
        let error = save_report(&directory.0, "02:00:00:00:00:04", &report, 10).unwrap_err();
        assert!(
            error.to_string().contains("bytes the directory keeps"),
            "{error}"
        );
        for mac in ["02:00:00:00:00:02", "02:00:00:00:00:03"] {
            assert_eq!(
                FailureReports::load(&directory.0, mac).await.len(),
                1,
                "{mac}"
            );
        }
        assert!(directory.0.join("notes.txt").exists());
    }

    #[tokio::test]
    async fn saves_in_one_millisecond_keep_separate_reports() {
        let directory = TemporaryDirectory::new();
        let mac = "02:00:00:00:00:01";
        for attempt in 0..3 {
            save_report(
                &directory.0,
                mac,
                &json!({ "attempt": attempt }).to_string(),
                u64::MAX,
            )
            .unwrap();
        }

        assert_eq!(FailureReports::load(&directory.0, mac).await.len(), 3);
        assert_eq!(std::fs::read_dir(&directory.0).unwrap().count(), 3);
    }

    #[tokio::test]
    async fn files_the_collector_did_not_name_are_never_read_or_removed() {
        let directory = TemporaryDirectory::new();
        std::fs::create_dir_all(&directory.0).unwrap();
        let foreign = [
            "maintenance-2026.json",
            "02-00-00-00-00-01-123.json",
            "02-00-00-00-00-01-0000000000001.json",
            ".02-00-00-00-00-01-0000000000001-000000.json.42.partial",
        ];
        for name in foreign {
            std::fs::write(directory.0.join(name), "x".repeat(1000)).unwrap();
        }
        let report = json!({ "padding": "x".repeat(100) }).to_string();

        save_report(&directory.0, "02:00:00:00:00:01", &report, 200).unwrap();

        assert_eq!(
            FailureReports::load(&directory.0, "02:00:00:00:00:01")
                .await
                .len(),
            1
        );
        for name in foreign {
            assert!(directory.0.join(name).exists(), "{name}");
        }
        remove_if_present(&directory.0.join("absent.json")).unwrap();
    }

    #[tokio::test]
    async fn unreadable_failure_reports_name_their_file_and_error() {
        let directory = TemporaryDirectory::new();
        let mac = "02:00:00:00:00:01";
        assert!(FailureReports::load(&directory.0, mac).await.is_empty());

        std::fs::create_dir_all(&directory.0).unwrap();
        std::fs::write(
            directory
                .0
                .join("02-00-00-00-00-01-0000000000001-000000.json"),
            "{",
        )
        .unwrap();
        let reports = FailureReports::load(&directory.0, mac).await;
        assert_eq!(reports.len(), 1);
        assert!(reports[0]["file"].as_str().unwrap().ends_with(".json"));
        assert!(reports[0]["error"].is_string());
    }

    #[test]
    fn failure_traces_keep_documents_of_the_root_and_of_failed_requests() {
        let trace = RequestTrace::failure_documents_only();
        let observe = |path: &str, outcome| {
            trace.observe(ObservedRequest {
                method: "GET".into(),
                path: path.into(),
                request_document: None,
                elapsed: Duration::from_millis(1),
                outcome,
                status: None,
                document: Some(json!({ "@odata.id": path })),
                text: None,
                error: None,
            });
        };
        observe("/redfish/v1/", RequestOutcome::Ok);
        observe("/redfish/v1/Managers", RequestOutcome::Ok);
        observe("/redfish/v1/Chassis?$expand=.", RequestOutcome::DecodeError);

        let kept: Vec<_> = trace
            .take()
            .iter()
            .map(|read| (read.path.clone(), read.document.is_some()))
            .collect();
        assert_eq!(
            kept,
            [
                ("/redfish/v1/".to_string(), true),
                ("/redfish/v1/Managers".to_string(), false),
                ("/redfish/v1/Chassis?$expand=.".to_string(), true),
            ]
        );
    }

    #[test]
    fn collections_with_a_next_link_or_another_count_are_partial() {
        let members = |count: usize| {
            (0..count)
                .map(|index| json!({"@odata.id": format!("/redfish/v1/Chassis/{index}")}))
                .collect::<Vec<_>>()
        };
        let paged = get(
            "/redfish/v1/Chassis?$expand=.",
            json!({
                "Members": members(2),
                "Members@odata.count": 3,
                "Members@odata.nextLink": "/redfish/v1/Chassis?$skip=2"
            }),
        );
        let reads = [
            paged.clone(),
            // The same read in the comparison run is reported once.
            paged,
            get(
                "/redfish/v1/Systems",
                json!({"Members": members(1), "Members@odata.count": 2}),
            ),
            get(
                "/redfish/v1/Managers",
                json!({"Members": members(1), "Members@odata.count": 1}),
            ),
            get("/redfish/v1/Fabrics", json!({"Members": members(1)})),
            get("/redfish/v1", json!({"Name": "Root"})),
        ];

        let mut found = Vec::new();
        partial_collections(reads.iter(), &mut found);

        assert_eq!(kinds(&found), [FindingKind::PartialCollection; 2]);
        let subjects: Vec<_> = found
            .iter()
            .map(|finding| finding.subject.as_deref())
            .collect();
        assert_eq!(
            subjects,
            [
                Some("GET /redfish/v1/Chassis?$expand=."),
                Some("GET /redfish/v1/Systems")
            ]
        );
        assert!(found[0].message.contains("/redfish/v1/Chassis?$skip=2"));
    }

    #[test]
    fn shared_paths_keep_odata_options_and_hide_other_query_values() {
        assert_eq!(
            shareable_path("/redfish/v1/Chassis?$expand=.&$skip=50&token=s3cret&%24top=5"),
            "/redfish/v1/Chassis?$expand=.&$skip=50&token=[REDACTED]&%24top=5"
        );
        assert_eq!(
            shareable_path("/redfish/v1/Chassis/1"),
            "/redfish/v1/Chassis/1"
        );

        let trace = RequestTrace::default();
        trace.observe(ObservedRequest {
            method: "GET".into(),
            path: "/redfish/v1/Logs?session=s3cret".into(),
            request_document: None,
            elapsed: Duration::from_millis(1),
            outcome: RequestOutcome::HttpError,
            status: Some(404),
            document: None,
            text: Some(r#"{"error": {"code": "Base.1.12.InvalidURI"}}"#.into()),
            error: Some("status 404".into()),
        });
        let recorded = trace.take();
        assert_eq!(recorded[0].path, "/redfish/v1/Logs?session=[REDACTED]");
        // The path as requested stays available for reading it again.
        assert_eq!(
            recorded[0].requested_path,
            "/redfish/v1/Logs?session=s3cret"
        );
        assert!(!serde_json::to_string(&recorded).unwrap().contains("s3cret"));
        // A JSON error body is kept as a document.
        assert_eq!(
            recorded[0].document,
            Some(json!({"error": {"code": "Base.1.12.InvalidURI"}}))
        );
        assert_eq!(recorded[0].text, None);
    }

    #[tokio::test]
    async fn an_incomplete_interface_scan_makes_no_claim_about_the_mac() {
        let reader = Documents {
            documents: HashMap::from([
                (
                    "/redfish/v1/Managers",
                    json!({"Members": [{"@odata.id": "/redfish/v1/Managers/BMC"}]}),
                ),
                (
                    "/redfish/v1/Managers/BMC",
                    json!({"EthernetInterfaces": {"@odata.id": "/redfish/v1/Managers/BMC/EthernetInterfaces"}}),
                ),
                (
                    "/redfish/v1/Managers/BMC/EthernetInterfaces",
                    json!({"Members": [
                        {"@odata.id": "/redfish/v1/Managers/BMC/EthernetInterfaces/eth0"},
                        {"@odata.id": "/redfish/v1/Managers/BMC/EthernetInterfaces/eth1"}
                    ]}),
                ),
                (
                    "/redfish/v1/Managers/BMC/EthernetInterfaces/eth0",
                    json!({"MACAddress": "02:00:00:00:00:99"}),
                ),
            ]),
            reads: Mutex::new(Vec::new()),
        };

        let scan = probe(&reader, &inventory_only(run(Value::Null, Vec::new()))).await;

        assert_eq!(scan.macs, Some(vec!["02:00:00:00:00:99".to_string()]));
        assert!(!scan.complete);
        let report = assemble(
            &target("02:00:00:00:00:01"),
            inventory_only(run(json!({}), Vec::new())),
            Err("not collected in this test"),
            Probes {
                bmc_interface_macs: scan.macs,
                bmc_interface_scan_complete: scan.complete,
                requests: Vec::new(),
            },
            Duration::from_secs(30),
        );
        assert!(
            !kinds(&report.findings).contains(&FindingKind::ConfiguredMacNotOnBmc),
            "{:#?}",
            report.findings
        );
    }

    #[test]
    fn trace_removes_bmc_addresses_and_cuts_long_bodies() {
        let trace = RequestTrace::default();
        trace.observe(ObservedRequest {
            method: "POST".into(),
            path: "/redfish/v1/Systems/1/Actions".into(),
            request_document: Some(json!({"Target": "https://192.0.2.10/redfish/v1"})),
            elapsed: Duration::from_millis(12),
            outcome: RequestOutcome::HttpError,
            status: Some(500),
            document: None,
            text: Some(format!(
                "see https://192.0.2.10/log {}",
                "x".repeat(MAX_TEXT_BYTES)
            )),
            error: Some("status 500 for url (https://192.0.2.10/redfish/v1)".into()),
        });

        let recorded = trace.take();
        assert!(trace.take().is_empty());
        let request = &recorded[0];
        assert_eq!(request.elapsed_ms, 12);
        assert_eq!(
            request.request_document,
            Some(json!({"Target": "/redfish/v1"}))
        );
        assert_eq!(
            request.error.as_deref(),
            Some("status 500 for url ([URL_REDACTED])")
        );
        let text = request.text.as_deref().unwrap();
        assert!(text.starts_with("see [URL_REDACTED] xxx"));
        assert!(text.ends_with(" more bytes]"));
        assert!(
            !serde_json::to_string(&recorded)
                .unwrap()
                .contains("192.0.2.10")
        );
    }

    #[test]
    fn documents_keep_resource_paths_but_no_bmc_addresses() {
        let mut document = json!({
            "@odata.id": "/redfish/v1/Chassis/1",
            "Links": [{"@odata.id": "https://192.0.2.10:443/redfish/v1/Systems/1?token=secret"}],
            "Description": "See http://192.0.2.10/help for details",
            "Name": "HGX Baseboard 0"
        });

        sanitize_strings(&mut document);

        assert_eq!(
            document,
            json!({
                "@odata.id": "/redfish/v1/Chassis/1",
                "Links": [{"@odata.id": "/redfish/v1/Systems/1"}],
                "Description": "See [URL_REDACTED] for details",
                "Name": "HGX Baseboard 0"
            })
        );
    }

    #[test]
    fn proxy_environment_keeps_only_which_proxies_are_set_and_their_ports() {
        let environment = proxy_environment(|name| match name {
            "HTTPS_PROXY" => Some("http://user:secret@proxy.example.com:3128/path".into()),
            "http_proxy" => Some("proxy.example.com".into()),
            "NO_PROXY" => Some("10.0.0.0/8,.example.com".into()),
            _ => None,
        });

        assert_eq!(
            environment,
            BTreeMap::from([
                ("HTTPS_PROXY", "http://[REDACTED]:3128".to_string()),
                ("NO_PROXY", REDACTED.to_string()),
                ("http_proxy", "(set)".to_string()),
            ])
        );
    }

    #[test]
    fn requests_are_reported_by_their_last_attempt_and_duration() {
        let mut slow = get("/redfish/v1/Systems/1", json!({}));
        slow.elapsed_ms = 15_000;
        let requests = [
            failed("/redfish/v1/Chassis", RequestOutcome::TransportError, None),
            get("/redfish/v1/Chassis", json!({})),
            failed("/redfish/v1/Fabrics", RequestOutcome::HttpError, Some(404)),
            get("/task/1", json!({"TaskState": "Running"})),
            get("/task/1", json!({"TaskState": "Completed"})),
            slow,
        ];
        let mut findings = Vec::new();

        request_findings(
            "inventory",
            &requests,
            Duration::from_secs(30),
            &mut findings,
        );

        let reported: Vec<_> = findings
            .iter()
            .map(|finding| (finding.kind, finding.subject.as_deref().unwrap()))
            .collect();
        assert_eq!(
            reported,
            [
                (FindingKind::RequestRecovered, "GET /redfish/v1/Chassis"),
                (FindingKind::RequestFailed, "GET /redfish/v1/Fabrics"),
                (FindingKind::RequestSlow, "GET /redfish/v1/Systems/1"),
            ]
        );
        assert_eq!(
            findings[1].message,
            "inventory: HTTP error 404: fixture failure (1 failed attempts)"
        );
    }

    #[test]
    fn values_the_bmc_returned_but_inventory_lacks_are_found() {
        let firmware = "/redfish/v1/UpdateService/FirmwareInventory/GPU_0";
        let collection = run(
            json!({
                "chassis": [{"odataId": "/redfish/v1/Chassis/1", "model": null, "sku": null}],
                "firmware": [{"odataId": firmware, "version": null}]
            }),
            vec![
                get(
                    "/redfish/v1/Chassis/1",
                    json!({"Model": "HGX B300", "SKU": "", "SerialNumber": "S1"}),
                ),
                get(
                    "/redfish/v1/UpdateService/FirmwareInventory?$expand=.",
                    json!({"Members": [{"@odata.id": firmware, "Version": "1.2"}]}),
                ),
            ],
        );
        let mut findings = Vec::new();

        unreported_values(&collection, &mut findings);

        let subjects: Vec<_> = findings
            .iter()
            .map(|finding| finding.subject.as_deref().unwrap())
            .collect();
        assert_eq!(
            subjects,
            [
                "/redfish/v1/Chassis/1 Model",
                &format!("{firmware} Version")
            ]
        );
        assert_eq!(kinds(&findings), [FindingKind::ValueNotReported; 2]);
    }

    #[test]
    fn assembled_diagnostics_report_attestation_identity_and_latency_problems() {
        let collection = run(
            json!({
                "targetError": null,
                "domainErrors": [{"domain": "chassis", "resource": null, "message": "decode failed"}],
                "latency": [
                    {"status": "intercepted", "destination": "192.0.2.10:443", "error": null},
                    {"status": "disabled", "destination": "192.0.2.10:443", "error": null}
                ],
                "chassis": [{"odataId": "/redfish/v1/Chassis/1", "serialNumber": "To Be Filled By O.E.M."}]
            }),
            Vec::new(),
        );
        let attestation = AttestationRun {
            nonce: "00".into(),
            result: json!({
                "success": true,
                "componentErrors": [{"componentId": "HGX_GPU_0", "message": "SPDM task failed"}]
            }),
            requests: Vec::new(),
        };
        let probes = Probes {
            bmc_interface_macs: Some(vec!["02:00:00:00:00:99".into()]),
            bmc_interface_scan_complete: true,
            requests: Vec::new(),
        };

        let report = assemble(
            &target("02:00:00:00:00:01"),
            inventory_only(collection),
            Ok(attestation),
            probes,
            Duration::from_secs(30),
        );

        assert_eq!(
            kinds(&report.findings),
            [
                FindingKind::DomainError,
                FindingKind::AttestationComponentError,
                FindingKind::ConfiguredMacNotOnBmc,
                FindingKind::LatencyProbe,
                FindingKind::PlaceholderValue,
            ]
        );
        assert_eq!(report.credentials_profile.as_deref(), Some("compute"));
        assert!(
            !serde_json::to_string(&report)
                .unwrap()
                .contains("diagnostics-password")
        );

        let failed = assemble(
            &target("02:00:00:00:00:01"),
            inventory_only(run(json!({"targetError": "BMC unreachable"}), Vec::new())),
            Ok(AttestationRun {
                nonce: "00".into(),
                result: json!({"success": false, "errorMessage": "no GPU IRoT ComponentIntegrity resources found"}),
                requests: Vec::new(),
            }),
            Probes::default(),
            Duration::from_secs(30),
        );
        assert_eq!(
            kinds(&failed.findings),
            [FindingKind::TargetError, FindingKind::AttestationFailed]
        );
    }

    /// Serves documents by path and records what was read.
    struct Documents {
        documents: HashMap<&'static str, Value>,
        reads: Mutex<Vec<String>>,
    }

    impl DocumentReader for Documents {
        fn read<'a>(&'a self, path: &'a str) -> DocumentFuture<'a> {
            self.reads.lock().unwrap().push(path.to_string());
            let document = self.documents.get(path).cloned().ok_or_else(|| ReadError {
                status: Some(404),
                message: "status 404".into(),
            });
            Box::pin(async move { document })
        }
    }

    #[tokio::test]
    async fn probes_read_unparsed_responses_again_and_the_bmc_interface_macs() {
        let reader = Documents {
            documents: HashMap::from([
                (
                    "/redfish/v1/Managers",
                    json!({"Members": [{"@odata.id": "https://192.0.2.10/redfish/v1/Managers/BMC"}]}),
                ),
                (
                    "/redfish/v1/Managers/BMC",
                    json!({"EthernetInterfaces": {"@odata.id": "/redfish/v1/Managers/BMC/EthernetInterfaces"}}),
                ),
                (
                    "/redfish/v1/Managers/BMC/EthernetInterfaces",
                    json!({"Members": [{"@odata.id": "/redfish/v1/Managers/BMC/EthernetInterfaces/eth0"}]}),
                ),
                (
                    "/redfish/v1/Managers/BMC/EthernetInterfaces/eth0",
                    json!({"MACAddress": "02-00-00-00-00-01", "PermanentMACAddress": "02:00:00:00:00:02"}),
                ),
            ]),
            reads: Mutex::new(Vec::new()),
        };
        let inventory = inventory_only(run(
            Value::Null,
            vec![
                failed(
                    "/redfish/v1/Systems?$expand=.",
                    RequestOutcome::DecodeError,
                    None,
                ),
                get("/redfish/v1/Chassis", json!({})),
            ],
        ));

        let scan = probe(&reader, &inventory).await;

        assert_eq!(
            scan.macs,
            Some(vec!["02:00:00:00:00:01".into(), "02:00:00:00:00:02".into()])
        );
        assert!(scan.complete);
        assert_eq!(
            reader.reads.lock().unwrap()[..2],
            ["/redfish/v1/Systems?$expand=.", "/redfish/v1/Managers"]
        );
    }

    #[test]
    fn differences_point_at_changed_values_and_summarize_containers() {
        let collection = json!({
            "collectedAt": "first", "latency": [],
            "chassis": [],
            "firmware": [{"id": "gpu", "version": null}],
            "labels": {"example.com/rack": "a"},
            "domainErrors": [{"domain": "chassis"}]
        });
        let comparison = json!({
            "collectedAt": "second", "latency": [{"ms": 1}],
            "chassis": [{"id": "1"}],
            "firmware": [{"id": "gpu", "version": "1.0"}],
            "labels": {"example.com/rack": "b"},
            "domainErrors": []
        });

        assert_eq!(
            differences(&collection, &comparison),
            [
                Difference {
                    path: "/chassis".into(),
                    collection: json!("(0 items)"),
                    comparison: json!("(1 item)"),
                },
                Difference {
                    path: "/domainErrors".into(),
                    collection: json!("(1 item)"),
                    comparison: json!("(0 items)"),
                },
                Difference {
                    path: "/firmware/0/version".into(),
                    collection: Value::Null,
                    comparison: json!("1.0"),
                },
                Difference {
                    path: "/labels/example.com~1rack".into(),
                    collection: json!("a"),
                    comparison: json!("b"),
                },
            ]
        );
        assert!(differences(&collection, &collection).is_empty());
        assert_eq!(
            differences(&json!({"name": "node"}), &json!({"uuid": {"value": 1}})),
            [
                Difference {
                    path: "/name".into(),
                    collection: json!("node"),
                    comparison: json!("(absent)"),
                },
                Difference {
                    path: "/uuid".into(),
                    collection: json!("(absent)"),
                    comparison: json!("(object)"),
                },
            ]
        );
    }

    #[test]
    fn expanded_members_are_compared_with_their_own_reads() {
        let firmware = "/redfish/v1/UpdateService/FirmwareInventory";
        let expanded = run(
            Value::Null,
            vec![
                get(
                    "/redfish/v1/Chassis?$expand=.",
                    json!({"Members": [
                        {"@odata.id": "/redfish/v1/Chassis/1", "Id": "1", "SerialNumber": "S1"},
                        {"@odata.id": "/redfish/v1/Chassis/2"},
                        {"@odata.id": "/redfish/v1/Chassis/3", "Id": "3"}
                    ]}),
                ),
                get(
                    &format!("{firmware}?$expand=."),
                    json!({"Members": [
                        {"@odata.id": format!("{firmware}/GPU_0"), "Id": "GPU_0", "Version": null}
                    ]}),
                ),
            ],
        );
        let own = run(
            Value::Null,
            vec![
                get(
                    "/redfish/v1/Chassis/1",
                    json!({
                        "@odata.id": "/redfish/v1/Chassis/1", "@odata.etag": "\"1\"",
                        "Id": "1", "Name": "Baseboard", "SerialNumber": "S1", "Model": null
                    }),
                ),
                get(
                    "/redfish/v1/Chassis/2",
                    json!({"Id": "2", "Name": "Links only"}),
                ),
                get(
                    &format!("{firmware}/GPU_0"),
                    json!({"Id": "GPU_0", "Version": "1.0"}),
                ),
            ],
        );

        assert_eq!(
            incomplete_expanded_members(&[&expanded, &own]),
            [
                IncompleteMember {
                    member: "/redfish/v1/Chassis/1".into(),
                    expanded_read: "/redfish/v1/Chassis?$expand=.".into(),
                    missing_properties: vec!["Name".into()],
                },
                IncompleteMember {
                    member: format!("{firmware}/GPU_0"),
                    expanded_read: format!("{firmware}?$expand=."),
                    missing_properties: vec!["Version".into()],
                },
            ]
        );
        assert!(incomplete_expanded_members(&[&expanded]).is_empty());
    }

    #[test]
    fn comparison_toggles_expand_from_how_the_collection_read() {
        let mut root = json!({"Vendor": "Fixture"});
        assert_eq!(
            comparison_policy(&root, false),
            Err("the BMC does not advertise $expand")
        );
        root["ProtocolFeaturesSupported"] = json!({"ExpandQuery": {"NoLinks": true}});
        assert_eq!(comparison_policy(&root, true), Ok(ExpandPolicy::Off));
        assert_eq!(
            comparison_policy(&root, false),
            Err("inventory sent no $expand request")
        );
        // GB300 firmware advertises $expand that nv-redfish knows is broken.
        root["Vendor"] = json!("NVIDIA");
        root["Product"] = json!("GB BMC");
        root["Oem"] = json!({"Ami": {"RtpVersion": "13.09.1"}});
        assert_eq!(
            comparison_policy(&root, false),
            Err("nv-redfish turns $expand off for this BMC's platform")
        );
    }

    #[test]
    fn selects_requested_targets_once_in_request_order() {
        let targets = [target("02:00:00:00:00:01"), target("02:00:00:00:00:02")];
        let requested = [
            " 02-00-00-00-00-02 ".to_string(),
            "02:00:00:00:00:01".to_string(),
            "02:00:00:00:00:02".to_string(),
        ];

        let selected = select_targets(&targets, &requested).unwrap();

        let macs: Vec<_> = selected.iter().map(|t| t.mac.to_string()).collect();
        assert_eq!(macs, ["02:00:00:00:00:02", "02:00:00:00:00:01"]);
        assert!(
            select_targets(&targets, &["02:00:00:00:00:03".into()])
                .unwrap_err()
                .contains("no configured target")
        );
        assert!(select_targets(&targets, &["not-a-mac".into()]).is_err());
    }
}
