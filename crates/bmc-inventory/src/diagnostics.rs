// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The report of the `diagnose` command: each BMC's inventory and every
//! Redfish request made to read it, cleaned on a best-effort basis.

use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, PoisonError};

use bmc_dispatch::{ObservedBody, ObservedRequest, RequestObserver, RequestOutcome};
use bmc_error::sanitize_error_message;
use mac_address::MacAddress;
use serde::Serialize;
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use url::{Position, Url};

use crate::COLLECTOR_VERSION;
use crate::config::ResolvedTarget;
use crate::models::{NodeInventory, TargetKind};

/// The most response body bytes a run keeps, for all BMCs together.
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
/// The most requests a run records, for all BMCs together.
const MAX_REQUESTS: usize = 10_000;
const MAX_ERROR_BYTES: usize = 4 * 1024;
/// An error response body is parsed as JSON only up to this size, and a
/// longer one is cut to it.
const MAX_ERROR_BODY_BYTES: usize = 1024 * 1024;

const REDACTED: &str = "[REDACTED]";

/// Parts of property names whose values are credentials, compared after
/// [`normalized`].
const CREDENTIAL_NAME_PARTS: &[&str] = &[
    "password",
    "passphrase",
    "secret",
    "token",
    "key",
    "credential",
    "authorization",
    "cookie",
    "session",
    "community",
];

/// Property names whose values are network addresses or name hosts, compared
/// after [`normalized`].
const NETWORK_NAMES: &[&str] = &[
    "address",
    "hostname",
    "fqdn",
    "domainname",
    "nameservers",
    "staticnameservers",
    "ntpservers",
    "staticntpservers",
];

/// The diagnostics report of one BMC.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BmcReport {
    bmc_mac: String,
    name: Option<String>,
    kind: TargetKind,
    /// The inventory as the collector would upload it, cleaned.
    inventory: Value,
    #[serde(flatten)]
    recorded: Requests,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Requests {
    /// Every attempt, in the order they finished.
    requests: Vec<RecordedRequest>,
    /// Attempts past the run's request limit, which aren't listed.
    requests_left_out: usize,
    /// Listed attempts whose body was dropped at the run's body limit.
    bodies_left_out: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RecordedRequest {
    method: &'static str,
    path: String,
    status: Option<u16>,
    elapsed_ms: u128,
    outcome: RequestOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<Value>,
    /// A body that isn't JSON.
    #[serde(skip_serializing_if = "Option::is_none")]
    body_text: Option<String>,
}

/// Records the Redfish requests of a diagnostics run, within the run's limits.
pub struct Recorder {
    max_requests: usize,
    max_body_bytes: usize,
    state: Mutex<RecorderState>,
}

#[derive(Default)]
struct RecorderState {
    /// The requests of the BMC being read.
    current: Requests,
    /// What the whole run recorded so far.
    recorded: usize,
    body_bytes: usize,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            max_requests: MAX_REQUESTS,
            max_body_bytes: MAX_BODY_BYTES,
            state: Mutex::default(),
        }
    }
}

impl Recorder {
    /// The report of the BMC `inventory` came from, with the requests
    /// recorded since the previous report.
    ///
    /// # Errors
    ///
    /// Returns an error if the inventory can't be converted to JSON.
    pub fn report(&self, inventory: &NodeInventory) -> serde_json::Result<BmcReport> {
        let mut inventory_json = serde_json::to_value(inventory)?;
        cut_inventory_errors(&mut inventory_json);
        clean(&mut inventory_json);
        Ok(BmcReport {
            bmc_mac: inventory.source.mac.clone(),
            name: inventory
                .name
                .as_deref()
                .map(|name| clean_text(name, false)),
            kind: inventory.kind,
            inventory: inventory_json,
            recorded: self.take(),
        })
    }

    fn take(&self) -> Requests {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut state.current)
    }
}

impl RequestObserver for Recorder {
    fn observe(&self, request: ObservedRequest) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.recorded == self.max_requests {
            state.current.requests_left_out += 1;
            return;
        }
        state.recorded += 1;
        let (mut body, mut body_text) = match request.body {
            Some(ObservedBody::Json(mut document)) => {
                clean(&mut document);
                (Some(document), None)
            }
            Some(ObservedBody::Text(text)) => error_body(text),
            None => (None, None),
        };
        // Sizes as they are printed, with JSON escapes.
        let size = body
            .as_ref()
            .map_or(0, |document| document.to_string().len())
            + body_text
                .as_ref()
                .map_or(0, |text| Value::from(text.as_str()).to_string().len());
        if state.body_bytes + size > self.max_body_bytes {
            state.current.bodies_left_out += 1;
            (body, body_text) = (None, None);
        } else {
            state.body_bytes += size;
        }
        state.current.requests.push(RecordedRequest {
            method: "GET",
            path: clean_text(&request.path, false),
            status: request.status,
            elapsed_ms: request.elapsed.as_millis(),
            outcome: request.outcome,
            error: request
                .error
                .map(|error| clean_text(&cut(error, MAX_ERROR_BYTES), false)),
            body,
            body_text,
        });
    }
}

/// An error response body as a cleaned JSON document when it is small and
/// JSON, and otherwise as cleaned text, cut to the same size.
fn error_body(text: String) -> (Option<Value>, Option<String>) {
    if text.len() <= MAX_ERROR_BODY_BYTES
        && let Ok(mut document) = serde_json::from_str::<Value>(&text)
    {
        clean(&mut document);
        return (Some(document), None);
    }
    (
        None,
        Some(clean_text(&cut(text, MAX_ERROR_BODY_BYTES), false)),
    )
}

/// Cuts the target and domain errors of an inventory like request errors: an
/// error can quote a whole response, such as a proxy's error page.
fn cut_inventory_errors(inventory: &mut Value) {
    if let Some(Value::String(text)) = inventory.get_mut("targetError") {
        *text = cut(std::mem::take(text), MAX_ERROR_BYTES);
    }
    if let Some(Value::Array(errors)) = inventory.get_mut("domainErrors") {
        for error in errors {
            if let Some(Value::String(text)) = error.get_mut("message") {
                *text = cut(std::mem::take(text), MAX_ERROR_BYTES);
            }
        }
    }
}

fn cut(mut text: String, max: usize) -> String {
    if text.len() > max {
        text.truncate(text.floor_char_boundary(max));
        text.push_str(" [cut]");
    }
    text
}

/// The configured targets whose BMC MAC is in `bmc_macs`, in configuration
/// order.
///
/// # Errors
///
/// Returns an error naming a MAC that isn't valid or that no target has.
pub fn select_targets(
    targets: Vec<ResolvedTarget>,
    bmc_macs: &[String],
) -> Result<Vec<ResolvedTarget>, String> {
    let mut selected = Vec::with_capacity(bmc_macs.len());
    for wanted in bmc_macs {
        let mac: MacAddress = wanted
            .trim()
            .parse()
            .map_err(|_| format!("--bmc-mac {wanted:?} is not a MAC address"))?;
        if !targets.iter().any(|target| target.mac == mac) {
            return Err(format!("no configured target has BMC MAC {mac}"));
        }
        selected.push(mac);
    }
    Ok(targets
        .into_iter()
        .filter(|target| selected.contains(&target.mac))
        .collect())
}

/// Writes the report of a diagnostics run as indented JSON.
///
/// # Errors
///
/// Returns an error if writing fails.
pub fn write_report(bmcs: &[BmcReport], mut writer: impl Write) -> io::Result<()> {
    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct Report<'a> {
        generated_at: String,
        collector_version: &'a str,
        bmcs: &'a [BmcReport],
    }
    let report = Report {
        generated_at: OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .map_err(io::Error::other)?,
        collector_version: COLLECTOR_VERSION,
        bmcs,
    };
    serde_json::to_writer_pretty(&mut writer, &report)?;
    writeln!(writer)?;
    writer.flush()
}

/// Hides credentials, network addresses, host names, and URL hosts in
/// `document`, on a best-effort basis.
fn clean(document: &mut Value) {
    clean_value("", document);
}

fn clean_value(name: &str, value: &mut Value) {
    // A boolean or a null only says whether there is a value, as
    // `PasswordChangeRequired` does.
    if hides(name) && !matches!(value, Value::Bool(_) | Value::Null) {
        *value = Value::String(REDACTED.to_owned());
        return;
    }
    match value {
        // Firmware versions such as 1.2.3.4 look like IP addresses.
        Value::String(text) => *text = clean_text(text, name.contains("version")),
        Value::Array(items) => {
            for item in items {
                clean_value(name, item);
            }
        }
        Value::Object(fields) => {
            for (key, field) in fields {
                clean_value(&normalized(key), field);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn hides(name: &str) -> bool {
    CREDENTIAL_NAME_PARTS.iter().any(|part| name.contains(part)) || NETWORK_NAMES.contains(&name)
}

/// `name` in lowercase without `-` and `_`, so `X-Auth-Token` and
/// `x_auth_token` compare alike.
fn normalized(name: &str) -> String {
    name.chars()
        .filter(|character| !matches!(character, '-' | '_'))
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

/// A URL keeps its path and OData query options, other text has its URLs
/// replaced and the query values of its paths hidden, and IP addresses are
/// hidden unless `keep_ips`.
fn clean_text(text: &str, keep_ips: bool) -> String {
    let text = match Url::parse(text) {
        Ok(url) if url.has_host() => clean_query(&url[Position::BeforePath..]),
        _ => hide_query_values(&sanitize_error_message(text)),
    };
    if keep_ips { text } else { hide_ips(&text) }
}

/// Cleans the query of each word that has one, such as a relative link or a
/// path in an error message. Double quotes and angle brackets end a word, so a
/// link in an HTML error page keeps the markup around it. An apostrophe can be
/// part of a query value, as in `user=O'Brien`.
fn hide_query_values(text: &str) -> String {
    text.split_inclusive(|character: char| character.is_whitespace() || "\"<>".contains(character))
        .map(|piece| {
            // Punctuation after a path, as in `(see /x?a=b).`, isn't part of it.
            let word = piece.trim_end_matches(|character: char| {
                character.is_whitespace() || ".,;:)]}\"'<>".contains(character)
            });
            if word.contains('?') {
                clean_query(word) + &piece[word.len()..]
            } else {
                piece.to_owned()
            }
        })
        .collect()
}

/// Hides the value of every query parameter but OData options such as
/// `$expand`.
fn clean_query(reference: &str) -> String {
    let Some((path, query)) = reference.split_once('?') else {
        return reference.to_owned();
    };
    let parameters: Vec<String> = query
        .split('&')
        .map(|parameter| match parameter.split_once('=') {
            Some((name, _)) if !name.starts_with('$') => format!("{name}={REDACTED}"),
            _ => parameter.to_owned(),
        })
        .collect();
    format!("{path}?{}", parameters.join("&"))
}

/// Hides each word that is an IP address, with or without a port.
fn hide_ips(text: &str) -> String {
    let mut cleaned = String::with_capacity(text.len());
    for piece in text.split_inclusive(is_word_separator) {
        let word = piece
            .trim_end_matches(is_word_separator)
            .trim_end_matches('.');
        // Go network errors end an address with a colon, as in
        // `dial tcp 192.0.2.10:443: connect`; `2001:db8::` must match whole.
        let word = if is_ip(word) {
            word
        } else {
            word.trim_end_matches(':')
        };
        if is_ip(word) {
            cleaned.push_str(REDACTED);
            cleaned.push_str(&piece[word.len()..]);
        } else {
            cleaned.push_str(piece);
        }
    }
    cleaned
}

fn is_ip(word: &str) -> bool {
    word.parse::<IpAddr>().is_ok() || word.parse::<SocketAddr>().is_ok()
}

/// `-` separates the two ends of a Go connection error, as in
/// `192.0.2.10:53122->192.0.2.20:443`, and never appears in an IP address.
fn is_word_separator(character: char) -> bool {
    character.is_whitespace() || ",;()[]{}<>\"'=/@-".contains(character)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;

    #[test]
    fn clean_hides_credentials_hosts_and_ip_addresses() {
        let mut document = json!({
            "Password": "hunter2",
            "X-Auth-Token": "abc",
            "api_key": ["k1", "k2"],
            "PasswordChangeRequired": true,
            "HostName": "bmc-7.corp.example",
            "IPv4Addresses": [{"Address": "192.0.2.10", "Gateway": "192.0.2.1"}],
            "Link": "https://admin:pw@bmc.example:8443/redfish/v1/Systems?$expand=.&user=admin",
            "Description": "reachable at 198.51.100.7:443 and [2001:db8::1]",
            "Message": "see https://bmc.example/help",
            "FirmwareVersion": "1.2.3.4",
            "SerialNumber": "SN-123",
        });

        clean(&mut document);

        assert_eq!(
            document,
            json!({
                "Password": REDACTED,
                "X-Auth-Token": REDACTED,
                "api_key": REDACTED,
                "PasswordChangeRequired": true,
                "HostName": REDACTED,
                "IPv4Addresses": [{"Address": REDACTED, "Gateway": REDACTED}],
                "Link": "/redfish/v1/Systems?$expand=.&user=[REDACTED]",
                "Description": "reachable at [REDACTED] and [[REDACTED]]",
                "Message": "see [URL_REDACTED]",
                "FirmwareVersion": "1.2.3.4",
                "SerialNumber": "SN-123",
            })
        );
    }

    #[test]
    fn clean_hides_query_values_and_addresses_inside_text() {
        let mut document = json!({
            "Link": "redfish/v1/UpdateService/upload?token=example",
            "Message": "GET /redfish/v1/Systems?$expand=.&token=abc failed (see /x?key=k).",
            "Error": "dial tcp 192.0.2.10:443: connect: connection refused",
            "Proxy": "proxy [2001:db8::1]:3128: timeout; 2001:db8:: unreachable",
            "Reset": "read tcp 192.0.2.10:53122->192.0.2.20:443: read: connection reset by peer",
            "Page": "<a href=\"/redfish/v1/Systems?token=example\">Retry</a> <p>/x?key=k</p>",
            "Account": "/redfish/v1/AccountService/Accounts?user=O'Brien",
            "Question": "Is it ready?",
        });

        clean(&mut document);

        assert_eq!(
            document,
            json!({
                "Link": "redfish/v1/UpdateService/upload?token=[REDACTED]",
                "Message": "GET /redfish/v1/Systems?$expand=.&token=[REDACTED] failed (see /x?key=[REDACTED]).",
                "Error": "dial tcp [REDACTED]: connect: connection refused",
                "Proxy": "proxy [[REDACTED]]:3128: timeout; [REDACTED] unreachable",
                "Reset": "read tcp [REDACTED]->[REDACTED]: read: connection reset by peer",
                "Page": "<a href=\"/redfish/v1/Systems?token=[REDACTED]\">Retry</a> <p>/x?key=[REDACTED]</p>",
                "Account": "/redfish/v1/AccountService/Accounts?user=[REDACTED]",
                "Question": "Is it ready?",
            })
        );
    }

    fn observed(body: Option<ObservedBody>, error: Option<String>) -> ObservedRequest {
        ObservedRequest {
            path: "/redfish/v1".into(),
            elapsed: Duration::from_millis(5),
            status: None,
            outcome: RequestOutcome::Ok,
            error,
            body,
        }
    }

    #[test]
    fn requests_and_bodies_past_the_run_limits_are_counted_not_kept() {
        let recorder = Recorder {
            max_requests: 3,
            max_body_bytes: 30,
            state: Mutex::default(),
        };
        let body = || Some(ObservedBody::Json(json!({"Name": "x".repeat(10)})));

        recorder.observe(observed(body(), None));
        recorder.observe(observed(body(), None));
        recorder.observe(observed(None, Some("e".repeat(10_000))));
        recorder.observe(observed(body(), None));
        let first = serde_json::to_value(recorder.take()).unwrap();
        recorder.observe(observed(body(), None));
        let second = serde_json::to_value(recorder.take()).unwrap();

        let requests = first["requests"].as_array().unwrap();
        assert_eq!(requests.len(), 3);
        assert_eq!(requests[0]["body"], json!({"Name": "xxxxxxxxxx"}));
        assert!(requests[1].get("body").is_none());
        assert!(requests[2]["error"].as_str().unwrap().len() < 5_000);
        assert_eq!(first["bodiesLeftOut"], 1);
        assert_eq!(first["requestsLeftOut"], 1);
        // The limits cover the whole run, not each BMC.
        assert_eq!(second["requests"], json!([]));
        assert_eq!(second["requestsLeftOut"], 1);
    }

    #[test]
    fn text_bodies_count_toward_the_limit_as_printed() {
        let recorder = Recorder {
            max_requests: 10,
            max_body_bytes: 15,
            state: Mutex::default(),
        };
        // Ten bytes of text, printed as 22 with quotes and escapes.
        recorder.observe(observed(Some(ObservedBody::Text("\n".repeat(10))), None));

        let recorded = serde_json::to_value(recorder.take()).unwrap();
        assert!(recorded["requests"][0].get("bodyText").is_none());
        assert_eq!(recorded["bodiesLeftOut"], 1);
    }

    #[test]
    fn report_says_when_and_by_which_collector_it_was_made() {
        let mut written = Vec::new();
        write_report(&[], &mut written).unwrap();

        let report: Value = serde_json::from_slice(&written).unwrap();
        let generated_at = report["generatedAt"].as_str().unwrap();
        assert!(OffsetDateTime::parse(generated_at, &Rfc3339).is_ok());
        assert_eq!(report["collectorVersion"], COLLECTOR_VERSION);
        assert_eq!(report["bmcs"], json!([]));
    }

    #[test]
    fn inventory_errors_are_cut_like_request_errors() {
        let mut inventory = json!({
            "targetError": "t".repeat(10_000),
            "domainErrors": [{"domain": "systems", "message": "m".repeat(10_000)}],
        });

        cut_inventory_errors(&mut inventory);

        assert!(inventory["targetError"].as_str().unwrap().len() < 5_000);
        let message = inventory["domainErrors"][0]["message"].as_str().unwrap();
        assert!(message.len() < 5_000);
    }
}
