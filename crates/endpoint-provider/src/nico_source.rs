// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! NICo REST machine discovery. Consumers resolve BMC credentials separately.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use mac_address::MacAddress;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderValue};
use serde::{Deserialize, de::DeserializeOwned};
use url::Url;

use super::{Endpoint, EndpointSnapshot, EndpointSource, EndpointSourceError, OAuth2Config};
use crate::models::EndpointKind;

type Result<T> = std::result::Result<T, EndpointSourceError>;
const PAGE_SIZE: usize = 100;
const MAX_PAGES: usize = 1000;
const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_TOKEN_RESPONSE_BYTES: usize = 128 * 1024;
const MAX_ACCESS_TOKEN_BYTES: usize = 64 * 1024;
const OAUTH2_FAILED: &str = "OAuth2 client-credentials exchange failed; check client credentials, token URL, CA trust, and configured scopes";

/// NICo REST settings and paths to mounted OAuth2 client credential files.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct NicoRestConfig {
    /// REST prefix including `/v2`, without organization or resource segments.
    pub api_url: String,
    pub org: String,
    /// Optional site used to scope discovery.
    #[serde(default)]
    pub site_id: Option<String>,
    pub oauth2: OAuth2Config,
    /// Timeout for each OAuth2, site, or machine-page HTTP request.
    #[serde(default = "default_timeout")]
    pub timeout_seconds: u64,
}

fn default_timeout() -> u64 {
    30
}

/// A scoped NICo API adapter. It never contacts a BMC or follows HTTP redirects.
pub struct NicoRestEndpointSource {
    config: NicoRestConfig,
    machines_url: Url,
    sites_url: Url,
    token_url: Url,
    client: reqwest::Client,
}

impl NicoRestEndpointSource {
    /// Construct an HTTPS-only source. Relative credential paths must be rooted at
    /// the config directory by the caller before constructing this source.
    pub fn new(config: NicoRestConfig) -> Result<Self> {
        let mut url = https_url("NICo api_url", &config.api_url)?;
        let token_url = https_url("OAuth2 token_url", &config.oauth2.token_url)?;
        if config.org.trim().is_empty()
            || config.org == "."
            || config.org == ".."
            || !config.oauth2.client_id_file.is_absolute()
            || !config.oauth2.client_secret_file.is_absolute()
            || !(1..=3600).contains(&config.timeout_seconds)
        {
            return Err("NICo requires organization, absolute OAuth2 client credential paths, timeout_seconds in 1..=3600".into());
        }
        url.path_segments_mut()
            .map_err(|_| "invalid NICo REST API prefix")?
            .pop_if_empty()
            .extend(["org", &config.org, "nico", "machine"]);
        let sites_url = url.join("site").map_err(|_| "invalid NICo site URL")?;
        if config
            .site_id
            .as_deref()
            .is_some_and(|id| id.trim().is_empty() || id.trim() != id || matches!(id, "." | ".."))
        {
            return Err(
                "NICo site_id must be a nonblank site ID without surrounding whitespace".into(),
            );
        }
        let timeout = Duration::from_secs(config.timeout_seconds);
        let client = client_builder(timeout)?
            .https_only(true)
            .build()
            .map_err(|_| "cannot initialize NICo HTTPS client")?;
        Ok(Self {
            config,
            machines_url: url,
            sites_url,
            token_url,
            client,
        })
    }

    async fn discover_inner(&self) -> Result<EndpointSnapshot> {
        let started = Instant::now();
        // Read mounted Secret files for every exchange. A new discovery never
        // reuses credentials or a bearer token across a Vault/VSO rotation.
        let client_id = read_client_credential(&self.config.oauth2.client_id_file).await?;
        let client_secret = read_client_credential(&self.config.oauth2.client_secret_file).await?;
        let authorization = self
            .request_access_token(&client_id, &client_secret)
            .await?;
        // A failed listing is not retried here: every collection cycle
        // rediscovers, so the next cycle is the retry.
        self.discover_pages(&authorization, started).await
    }

    /// OAuth2 client-credentials token request (RFC 6749 section 4.4) with
    /// HTTP Basic client authentication.
    fn token_request(&self, client_id: &str, client_secret: &str) -> reqwest::RequestBuilder {
        let mut form = vec![("grant_type", "client_credentials".to_string())];
        if !self.config.oauth2.scopes.is_empty() {
            form.push(("scope", self.config.oauth2.scopes.join(" ")));
        }
        // RFC 6749 section 2.3.1 form-encodes both values before Basic
        // encoding, so a `:` in the client ID cannot split the pair.
        // `basic_auth` marks the header sensitive.
        self.client
            .post(self.token_url.clone())
            .basic_auth(form_encode(client_id), Some(form_encode(client_secret)))
            .header(ACCEPT, "application/json")
            .form(&form)
    }

    /// Exchange the client credentials for a Bearer authorization header.
    async fn request_access_token(
        &self,
        client_id: &str,
        client_secret: &str,
    ) -> Result<HeaderValue> {
        let response = self
            .token_request(client_id, client_secret)
            .send()
            .await
            .map_err(|_| OAUTH2_FAILED)?;
        // A response arrived, so later errors keep its status; a send failure
        // above has none.
        let status = response.status();
        let body = read_bounded(response, MAX_TOKEN_RESPONSE_BYTES)
            .await
            .map_err(|error| match error {
                BodyError::TooLarge => format!(
                    "OAuth2 token response exceeds 128 KiB (HTTP {})",
                    status.as_u16()
                ),
                BodyError::Read => format!("{OAUTH2_FAILED} (HTTP {})", status.as_u16()),
            })?;
        token_authorization(status, &body)
    }

    async fn list_pages<T: DeserializeOwned>(
        &self,
        url: &Url,
        authorization: &HeaderValue,
        query: &[(&str, String)],
    ) -> Result<Vec<T>> {
        let mut rows = Vec::new();
        let mut total = None;
        for page in 1..=MAX_PAGES {
            let response = self
                .client
                .get(url.clone())
                .header(AUTHORIZATION, authorization.clone())
                .query(query)
                .query(&[("pageNumber", page), ("pageSize", PAGE_SIZE)])
                .send()
                .await
                .map_err(|_| "NICo request failed; check connectivity and CA trust")?;
            if !response.status().is_success() {
                return Err(format!(
                    "NICo returned HTTP {}; check OAuth2 scopes and provider/site permissions",
                    response.status().as_u16()
                )
                .into());
            }
            let pagination: Pagination = response
                .headers()
                .get("x-pagination")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| serde_json::from_str(value).ok())
                .ok_or("NICo response has no valid X-Pagination header")?;
            // NICo echoes the requested page and size; a different size, a
            // changed total, or a short page means the listing moved underneath us.
            if pagination.page_number != page
                || pagination.page_size != PAGE_SIZE
                || total.is_some_and(|previous| previous != pagination.total)
            {
                return Err(LISTING_CHANGED.into());
            }
            total = Some(pagination.total);
            let batch: Vec<T> = read_json(response).await?;
            let expected = pagination.total.saturating_sub(rows.len()).min(PAGE_SIZE);
            if batch.len() != expected {
                return Err(LISTING_CHANGED.into());
            }
            rows.extend(batch);
            if rows.len() == pagination.total {
                return Ok(rows);
            }
        }
        Err("NICo discovery exceeded the page limit".into())
    }

    async fn get_site(&self, site_id: &str, authorization: &HeaderValue) -> Result<Site> {
        let mut url = self.sites_url.clone();
        url.path_segments_mut()
            .map_err(|_| "invalid NICo site URL")?
            .pop_if_empty()
            .push(site_id);
        let response = self
            .client
            .get(url)
            .header(AUTHORIZATION, authorization.clone())
            .send()
            .await
            .map_err(|_| "NICo site request failed; check connectivity and CA trust")?;
        if !response.status().is_success() {
            return Err(format!(
                "NICo site {} returned HTTP {}; discovery requires access to the configured site",
                super::safe_source_reference(site_id),
                response.status().as_u16()
            )
            .into());
        }
        let site: Site = read_json(response).await?;
        if site.id != site_id {
            return Err(
                "NICo returned a site whose ID differs from endpoint_source.site_id".into(),
            );
        }
        Ok(site)
    }

    async fn discover_pages(
        &self,
        authorization: &HeaderValue,
        started: Instant,
    ) -> Result<EndpointSnapshot> {
        let sites: Vec<Site> = match &self.config.site_id {
            Some(site_id) => vec![self.get_site(site_id, authorization).await?],
            None => {
                self.list_pages(
                    &self.sites_url,
                    authorization,
                    &[("orderBy", "NAME_ASC".into())],
                )
                .await?
            }
        };
        // Without an explicit site, preserve org-scoped machine access rather
        // than querying every visible site, which can include tenant-only sites.
        let mut placements = HashMap::new();
        for site in &sites {
            if site.id.trim().is_empty() {
                return Err("NICo site has an empty ID".into());
            }
            if placements
                .insert(site.id.as_str(), site.placement())
                .is_some()
            {
                return Err(LISTING_CHANGED.into());
            }
        }
        let mut query = vec![
            ("includeMetadata", "true".into()),
            ("orderBy", "ID_ASC".into()),
        ];
        if let Some(site_id) = &self.config.site_id {
            query.push(("siteId", site_id.clone()));
        }
        let machines: Vec<Machine> = self
            .list_pages(&self.machines_url, authorization, &query)
            .await?;
        if let Some(site_id) = &self.config.site_id {
            if let Some(machine) = machines.iter().find(|machine| machine.site_id != *site_id) {
                return Err(format!(
                    "NICo machine {} has siteId {}, which differs from endpoint_source.site_id {}",
                    super::safe_source_reference(&machine.id),
                    super::safe_source_reference(&machine.site_id),
                    super::safe_source_reference(site_id)
                )
                .into());
            }
        } else {
            let machine_sites: BTreeSet<_> = machines
                .iter()
                .map(|machine| machine.site_id.as_str())
                .collect();
            if machine_sites.len() > 1 {
                let sites = machine_sites
                    .into_iter()
                    .map(super::safe_source_reference)
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(format!("NICo machines span multiple sites: {sites}; set endpoint_source.site_id to select one site").into());
            }
        }
        let mut candidates = Vec::new();
        let mut ids = HashSet::new();
        let mut skips = Skips::default();
        for machine in machines {
            let machine_id = super::safe_source_reference(&machine.id);
            if machine.id.trim().is_empty() {
                return Err("NICo machine has an empty ID".into());
            }
            if !ids.insert(machine.id.clone()) {
                return Err(LISTING_CHANGED.into());
            }
            // A machine on a site outside the site list has no placement.
            let (compute_zone, node_group) = placements
                .get(machine.site_id.as_str())
                .cloned()
                .unwrap_or_default();
            let mut candidate = machine.into_candidate(machine_id);
            if let Ok(endpoint) = &mut candidate.endpoint {
                endpoint.compute_zone = compute_zone;
                endpoint.node_group = node_group;
            }
            candidates.push(candidate);
        }
        let endpoints = drop_identity_conflicts(candidates, &mut skips);
        if endpoints.is_empty() {
            return Err("no usable BMC endpoints found in NICo endpoint source; check sites, metadata and provider permissions".into());
        }
        tracing::info!(
            sites = sites.len(),
            machines = ids.len(),
            endpoints = endpoints.len(),
            skipped_machines = skips.total(),
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "NICo discovery completed"
        );
        Ok(endpoints.into())
    }
}

/// Why a listed NICo machine is left out of the snapshot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SkipReason {
    Decommissioned,
    MissingBmcMetadata,
    InvalidBmcIp,
    InvalidBmcMac,
    InvalidHostname,
    DuplicateBmcMac,
    DuplicateBmcIp,
}

impl SkipReason {
    fn as_str(self) -> &'static str {
        match self {
            Self::Decommissioned => "decommissioned or decommissioning",
            Self::MissingBmcMetadata => "missing BMC metadata",
            Self::InvalidBmcIp => "missing, invalid, or unspecified BMC IP",
            Self::InvalidBmcMac => "missing or invalid BMC MAC",
            Self::InvalidHostname => "unusable hostname",
            Self::DuplicateBmcMac => "BMC MAC shared with another machine",
            Self::DuplicateBmcIp => "BMC IP shared with another machine",
        }
    }
}

/// Skipped-machine counts by reason. Each skip is logged as it happens.
#[derive(Default)]
struct Skips(std::collections::BTreeMap<SkipReason, usize>);

impl Skips {
    /// Log one line for the machine and count it. Decommissioning is expected
    /// lifecycle state, so it is logged at debug level; every other reason is a
    /// NICo record to fix. `shared_bmc` names the MAC or IP of a conflict.
    fn add(&mut self, reason: SkipReason, machine_id: &str, shared_bmc: Option<String>) {
        let reason_text = reason.as_str();
        match (reason, shared_bmc) {
            (SkipReason::Decommissioned, _) => {
                tracing::debug!(machine_id, reason = reason_text, "skipping NICo machine");
            }
            (_, Some(shared_bmc)) => {
                tracing::warn!(
                    machine_id,
                    reason = reason_text,
                    shared_bmc,
                    "skipping NICo machine"
                );
            }
            (_, None) => {
                tracing::warn!(machine_id, reason = reason_text, "skipping NICo machine");
            }
        }
        *self.0.entry(reason).or_default() += 1;
    }

    fn total(&self) -> usize {
        self.0.values().sum()
    }

    #[cfg(test)]
    fn count(&self, reason: SkipReason) -> usize {
        self.0.get(&reason).copied().unwrap_or_default()
    }
}

/// Drop every machine whose BMC MAC or IP is also claimed by another machine.
/// The MAC is the machine's identity, so neither record of a conflict can be
/// trusted; the rest of the fleet is still collected.
fn drop_identity_conflicts(candidates: Vec<Candidate>, skips: &mut Skips) -> Vec<Endpoint> {
    // Claims include machines that fail a later field check: a record with a
    // bad hostname or MAC still makes its BMC IP or MAC ambiguous.
    let mut macs: HashMap<MacAddress, usize> = HashMap::new();
    let mut ips: HashMap<IpAddr, usize> = HashMap::new();
    for candidate in &candidates {
        if let Some(mac) = candidate.mac {
            *macs.entry(mac).or_default() += 1;
        }
        if let Some(ip) = candidate.ip {
            *ips.entry(ip).or_default() += 1;
        }
    }
    // The shared value is logged so the other record can be found in NICo.
    let conflict = |endpoint: &Endpoint| {
        if macs[&endpoint.mac] > 1 {
            Some((SkipReason::DuplicateBmcMac, Some(endpoint.mac.to_string())))
        } else if ips[&endpoint.ip] > 1 {
            Some((SkipReason::DuplicateBmcIp, Some(endpoint.ip.to_string())))
        } else {
            None
        }
    };
    // A field-check reason takes precedence, so each machine is counted once.
    let skipped: Vec<_> = candidates
        .iter()
        .map(|candidate| match &candidate.endpoint {
            Ok(endpoint) => conflict(endpoint),
            Err(reason) => Some((*reason, None)),
        })
        .collect();
    let mut endpoints = Vec::with_capacity(candidates.len());
    for (candidate, skipped) in candidates.into_iter().zip(skipped) {
        match (skipped, candidate.endpoint) {
            (Some((reason, shared_bmc)), _) => {
                skips.add(reason, &candidate.machine_id, shared_bmc);
            }
            (None, Ok(endpoint)) => endpoints.push(endpoint),
            (None, Err(_)) => unreachable!("a skipped candidate always has a reason"),
        }
    }
    endpoints
}

/// One listed machine: the BMC identity it claims, and its endpoint or the
/// reason it is skipped.
struct Candidate {
    machine_id: String,
    mac: Option<MacAddress>,
    ip: Option<IpAddr>,
    endpoint: std::result::Result<Endpoint, SkipReason>,
}

/// Turn a token endpoint response into a Bearer authorization header. Errors
/// never include provider text, which could echo credentials.
fn token_authorization(status: reqwest::StatusCode, body: &[u8]) -> Result<HeaderValue> {
    #[derive(Deserialize)]
    struct TokenResponse {
        access_token: String,
        token_type: String,
    }
    #[derive(Deserialize)]
    struct ErrorResponse {
        error: String,
    }
    // RFC 6749 section 5.1: a successful token response is HTTP 200 exactly.
    if status != reqwest::StatusCode::OK {
        // Name only an error code registered by RFC 6749 section 5.2; anything
        // else could be provider text.
        let code = serde_json::from_slice::<ErrorResponse>(body)
            .ok()
            .and_then(|response| registered_oauth2_error(&response.error));
        return Err(match code {
            Some(code) => format!("{OAUTH2_FAILED} (HTTP {}, {code})", status.as_u16()),
            None => format!("{OAUTH2_FAILED} (HTTP {})", status.as_u16()),
        }
        .into());
    }
    let token: TokenResponse = serde_json::from_slice(body)
        .map_err(|_| "OAuth2 token response is not valid JSON with access_token and token_type")?;
    // RFC 6749 section 5.1: token_type is case-insensitive.
    if !token.token_type.eq_ignore_ascii_case("bearer") {
        return Err("OAuth2 token endpoint must issue a Bearer access token".into());
    }
    if token.access_token.is_empty() || token.access_token.len() > MAX_ACCESS_TOKEN_BYTES {
        return Err(
            "OAuth2 response must contain a nonempty access_token of at most 64 KiB".into(),
        );
    }
    let mut authorization = HeaderValue::from_str(&format!("Bearer {}", token.access_token))
        .map_err(|_| "invalid OAuth2 access token header")?;
    authorization.set_sensitive(true);
    Ok(authorization)
}

fn form_encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

/// RFC 6749 section 5.2 error codes for a token request. Only these fixed
/// values are surfaced; any other provider text is dropped.
fn registered_oauth2_error(code: &str) -> Option<&'static str> {
    [
        "invalid_request",
        "invalid_client",
        "invalid_grant",
        "unauthorized_client",
        "unsupported_grant_type",
        "invalid_scope",
    ]
    .into_iter()
    .find(|registered| *registered == code)
}

enum BodyError {
    Read,
    TooLarge,
}

async fn read_bounded(
    mut response: reqwest::Response,
    limit: usize,
) -> std::result::Result<Vec<u8>, BodyError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| BodyError::Read)? {
        if chunk.len() > limit.saturating_sub(bytes.len()) {
            return Err(BodyError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn read_client_credential(path: &std::path::Path) -> Result<String> {
    let value = tokio::fs::read_to_string(path)
        .await
        .map_err(|_| "cannot read OAuth2 client credential file")?;
    let value = value.trim();
    if value.is_empty() || value.len() > 65536 || value.contains(['\r', '\n']) {
        return Err(
            "OAuth2 client credential files must contain a nonempty single value of at most 64 KiB"
                .into(),
        );
    }
    Ok(value.into())
}

const LISTING_CHANGED: &str =
    "NICo listing changed during discovery or paginated inconsistently; the next cycle retries";

// Parse an endpoint URL that may receive credentials or bearer tokens. Errors
// name only the setting, never the configured value.
fn https_url(setting: &str, value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| format!("invalid {setting}"))?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(
            format!("{setting} must be HTTPS without credentials, query, or fragment").into(),
        );
    }
    Ok(url)
}

fn client_builder(timeout: Duration) -> Result<reqwest::ClientBuilder> {
    Ok(
        http_proxy::client_builder(http_proxy::ProxyScope::EndpointSource)?
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .connect_timeout(timeout.min(Duration::from_secs(10)))
            .user_agent(concat!("fleetint-oob-nico/", env!("CARGO_PKG_VERSION"))),
    )
}

#[async_trait]
impl EndpointSource for NicoRestEndpointSource {
    async fn discover(&self) -> Result<EndpointSnapshot> {
        self.discover_inner().await
    }
}

async fn read_json<T: DeserializeOwned>(response: reqwest::Response) -> Result<T> {
    let bytes = read_bounded(response, MAX_BODY_BYTES)
        .await
        .map_err(|error| match error {
            BodyError::TooLarge => "NICo response exceeds 8 MiB per page",
            BodyError::Read => "cannot read NICo response",
        })?;
    serde_json::from_slice(&bytes)
        .map_err(|_| "NICo response does not match the site/machine JSON contract".into())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pagination {
    page_number: usize,
    page_size: usize,
    total: usize,
}

#[derive(Deserialize)]
struct Site {
    id: String,
    name: String,
    #[serde(default)]
    location: Option<SiteLocation>,
}

#[derive(Deserialize)]
struct SiteLocation {
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    city: Option<String>,
}

impl Site {
    /// Site-derived compute zone and node group, the only placement source for
    /// discovered machines. An unusable value is dropped with one warning, so
    /// it never removes this site's machines from the snapshot.
    fn placement(&self) -> (Option<String>, Option<String>) {
        let site_id = super::safe_source_reference(&self.id);
        let usable = |field, value| {
            super::normalize_value(field, value)
                .inspect_err(|error| {
                    tracing::warn!(%site_id, reason = %error, "ignoring NICo site placement");
                })
                .ok()
                .flatten()
        };
        (
            usable("compute_zone", self.compute_zone()),
            usable("node_group", Some(self.name.clone())),
        )
    }

    fn compute_zone(&self) -> Option<String> {
        let location = self.location.as_ref()?;
        let raw = [&location.country, &location.state, &location.city]
            .into_iter()
            .filter_map(|part| part.as_deref())
            .collect::<Vec<_>>()
            .join("-");
        let mut zone = String::new();
        for ch in raw.chars().flat_map(char::to_lowercase) {
            if ch.is_alphanumeric() {
                zone.push(ch);
            } else if !zone.is_empty() && !zone.ends_with('-') {
                zone.push('-');
            }
        }
        let zone = zone.trim_end_matches('-');
        (!zone.is_empty()).then(|| zone.to_string())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Machine {
    id: String,
    site_id: String,
    #[serde(default)]
    hostname: Option<String>,
    #[serde(default)]
    metadata: Option<Metadata>,
    #[serde(default)]
    status: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Metadata {
    bmc_info: Option<BmcInfo>,
}

#[derive(Deserialize)]
struct BmcInfo {
    ip: Option<String>,
    mac: Option<String>,
}

impl Machine {
    /// Record the BMC identity this machine claims, then check its fields.
    /// Decommissioned machines and machines without BMC metadata claim nothing;
    /// otherwise each BMC IP and MAC that parses is claimed, even when another
    /// field makes the machine unusable.
    fn into_candidate(self, machine_id: String) -> Candidate {
        let mut candidate = Candidate {
            machine_id,
            mac: None,
            ip: None,
            endpoint: Err(SkipReason::Decommissioned),
        };
        if self
            .status
            .as_deref()
            .is_some_and(|status| matches!(status, "Decommissioned" | "Decommissioning"))
        {
            return candidate;
        }
        // Missing metadata usually means the identity lacks provider access.
        let Some(bmc) = self.metadata.and_then(|metadata| metadata.bmc_info) else {
            candidate.endpoint = Err(SkipReason::MissingBmcMetadata);
            return candidate;
        };
        candidate.ip = bmc
            .ip
            .and_then(|ip| ip.parse::<IpAddr>().ok())
            // `::ffff:a.b.c.d` is the IPv4 peer `a.b.c.d`. Canonicalize once so the
            // duplicate and placeholder checks and the Redfish address agree.
            .map(|ip| ip.to_canonical())
            // An unspecified address is a placeholder, never a reachable BMC.
            .filter(|ip| !ip.is_unspecified());
        candidate.mac = bmc.mac.and_then(|mac| mac.parse::<MacAddress>().ok());
        let (ip, mac, hostname) = (candidate.ip, candidate.mac, self.hostname);
        candidate.endpoint = (|| {
            let ip = ip.ok_or(SkipReason::InvalidBmcIp)?;
            let mac = mac.ok_or(SkipReason::InvalidBmcMac)?;
            // An unusable hostname skips only this machine, before the record
            // reaches the shared finalizer.
            let name =
                super::normalize_value("name", hostname.filter(|name| !name.trim().is_empty()))
                    .map_err(|_| SkipReason::InvalidHostname)?;
            Ok(Endpoint {
                kind: EndpointKind::Compute,
                name,
                ip,
                port: None,
                mac,
                credentials_profile: None,
                nvos: None,
                compute_zone: None,
                node_group: None,
                labels: BTreeMap::new(),
            })
        })();
        candidate
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct CredentialFiles(PathBuf);
    impl CredentialFiles {
        fn new(token: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "fleetint-nico-token-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::write(&path, token).unwrap();
            std::fs::write(path.with_extension("id"), "fixture-client").unwrap();
            Self(path)
        }
    }
    impl Drop for CredentialFiles {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
            let _ = std::fs::remove_file(self.0.with_extension("id"));
        }
    }

    fn config(path: PathBuf) -> NicoRestConfig {
        NicoRestConfig {
            api_url: "https://nico.example.com/v2/".into(),
            org: "example".into(),
            site_id: None,
            oauth2: OAuth2Config {
                token_url: "https://idp.example.com/token".into(),
                client_id_file: path.with_extension("id"),
                client_secret_file: path,
                scopes: vec!["test-scope".into()],
            },
            timeout_seconds: 2,
        }
    }

    #[test]
    fn discovery_config_needs_only_upstream_authentication() {
        let config: NicoRestConfig = serde_json::from_value(serde_json::json!({
            "api_url": "https://nico.example.com/v2",
            "org": "example",
            "oauth2": {
                "token_url": "https://idp.example.com/token",
                "client_id_file": "/unused/client-id",
                "client_secret_file": "/unused/client-secret"
            }
        }))
        .expect("discovery config without BMC credentials or proxy settings");
        assert!(NicoRestEndpointSource::new(config).is_ok());
    }

    fn machine(index: usize) -> serde_json::Value {
        serde_json::json!({
            "id":format!("machine-{index}"),"siteId":"site-id","hostname":format!("host-{index}"),
            "metadata":{"bmcInfo":{"ip":format!("192.0.2.{}",index + 1),"mac":format!("02:00:00:00:00:{index:02x}")}}
        })
    }

    // The exact decoded value of one query parameter in a recorded request line.
    fn query_value(request: &str, key: &str) -> String {
        let endpoint = request.split(' ').nth(1).unwrap();
        let query = endpoint.split_once('?').map_or("", |(_, query)| query);
        url::form_urlencoded::parse(query.as_bytes())
            .find(|(name, _)| name == key)
            .unwrap_or_else(|| panic!("{key} missing from {endpoint}"))
            .1
            .into_owned()
    }

    fn site_page() -> Reply {
        page(
            1,
            1,
            vec![serde_json::json!({
                "id":"site-id", "name":"test-cluster",
                "location":{"country":"USA", "state":"AZ", "city":"Phoenix"}
            })],
        )
    }

    #[derive(Clone)]
    struct Reply {
        status: u16,
        pagination: Option<String>,
        body: String,
        extra_header: String,
    }
    fn page(number: usize, total: usize, rows: Vec<serde_json::Value>) -> Reply {
        Reply {
            status: 200,
            pagination: Some(
                serde_json::json!({"pageNumber":number,"pageSize":100,"total":total}).to_string(),
            ),
            body: serde_json::to_string(&rows).unwrap(),
            extra_header: String::new(),
        }
    }

    // Local HTTP fixtures exercise requests/decoding. The production constructor
    // enforces HTTPS; only this private test setup permits loopback HTTP.
    async fn fixture(
        replies: Vec<Reply>,
    ) -> (
        NicoRestEndpointSource,
        CredentialFiles,
        tokio::task::JoinHandle<Vec<String>>,
    ) {
        fixture_with_oauth2(replies, None, vec!["test-scope".into()]).await
    }

    async fn fixture_with_oauth2(
        replies: Vec<Reply>,
        token_reply: Option<Reply>,
        scopes: Vec<String>,
    ) -> (
        NicoRestEndpointSource,
        CredentialFiles,
        tokio::task::JoinHandle<Vec<String>>,
    ) {
        fixture_with_sites(replies, token_reply, scopes, true).await
    }

    async fn fixture_with_sites(
        replies: Vec<Reply>,
        token_reply: Option<Reply>,
        scopes: Vec<String>,
        automatic_sites: bool,
    ) -> (
        NicoRestEndpointSource,
        CredentialFiles,
        tokio::task::JoinHandle<Vec<String>>,
    ) {
        let token = CredentialFiles::new("fixture-secret");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut source = NicoRestEndpointSource::new(config(token.0.clone())).unwrap();
        source.config.oauth2.scopes = scopes;
        source.machines_url = Url::parse(&format!(
            "http://{}/v2/org/example/nico/machine",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        source.token_url = source.machines_url.join("/token").unwrap();
        source.client = client_builder(Duration::from_secs(2))
            .unwrap()
            .no_proxy()
            .build()
            .unwrap();
        source.sites_url = source.machines_url.join("site").unwrap();
        let requested_scopes = source.config.oauth2.scopes.join(" ");
        let server = tokio::spawn(async move {
            let mut requests = Vec::new();
            let mut replies = replies.into_iter().peekable();
            // After an OAuth2 redirect, keep listening briefly so a followed
            // redirect would be recorded instead of failing on a closed port.
            let mut watch_for_redirect = false;
            while watch_for_redirect || replies.peek().is_some() {
                let (mut socket, _) = if watch_for_redirect {
                    match tokio::time::timeout(Duration::from_millis(300), listener.accept()).await
                    {
                        Ok(accepted) => accepted.unwrap(),
                        Err(_) => break,
                    }
                } else {
                    listener.accept().await.unwrap()
                };
                let mut bytes = Vec::new();
                loop {
                    let mut buffer = [0; 4096];
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert_ne!(count, 0);
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(header_end) =
                        bytes.windows(4).position(|value| value == b"\r\n\r\n")
                    {
                        let headers = String::from_utf8_lossy(&bytes[..header_end]);
                        let length = headers
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                            .unwrap_or(0);
                        if bytes.len() >= header_end + 4 + length {
                            break;
                        }
                    }
                }
                let request = String::from_utf8(bytes).unwrap();
                let token_request = request.starts_with("POST /token ");
                let reply = if token_request {
                    let (headers, body) = request.split_once("\r\n\r\n").unwrap();
                    let header = headers
                        .lines()
                        .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                        .unwrap();
                    assert!(
                        header.contains("Basic Zml4dHVyZS1jbGllbnQ6Zml4dHVyZS1zZWNyZXQ=")
                            || header.contains("Basic cm90YXRlZC1jbGllbnQ6cm90YXRlZC1zZWNyZXQ="),
                        "unexpected OAuth2 authentication"
                    );
                    let parameters: std::collections::BTreeMap<_, _> =
                        url::form_urlencoded::parse(body.as_bytes()).collect();
                    assert_eq!(parameters["grant_type"], "client_credentials");
                    if requested_scopes.is_empty() {
                        assert_eq!(parameters.len(), 1);
                        assert!(!parameters.contains_key("scope"));
                    } else {
                        assert_eq!(parameters.len(), 2);
                        assert_eq!(parameters["scope"], requested_scopes);
                    }
                    token_reply.clone().unwrap_or_else(|| Reply {
                        status: 200, pagination: None, extra_header: String::new(),
                        body: serde_json::json!({"access_token": if header.contains("cm90YXRlZC1jbGllbnQ6cm90YXRlZC1zZWNyZXQ=") {"rotated-token"} else {"fixture-token"}, "token_type": "Bearer", "expires_in": 900}).to_string(),
                    })
                } else {
                    assert!(!request.contains("Basic "));
                    requests.push(request.clone());
                    if automatic_sites && request.starts_with("GET /v2/org/example/nico/site?") {
                        site_page()
                    } else {
                        replies.next().unwrap()
                    }
                };
                let pagination = reply
                    .pagination
                    .map(|value| format!("X-Pagination: {value}\r\n"))
                    .unwrap_or_default();
                let response = format!(
                    "HTTP/1.1 {} Test\r\nContent-Type: application/json\r\n{pagination}{}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.status,
                    reply.extra_header,
                    reply.body.len(),
                    reply.body
                );
                // A bounded-body reader may stop before an oversized reply ends.
                let _ = socket.write_all(response.as_bytes()).await;
                if watch_for_redirect {
                    break;
                }
                if token_request && token_reply.is_some() {
                    if !(300..400).contains(&reply.status) {
                        break;
                    }
                    watch_for_redirect = true;
                }
            }
            requests
        });
        (source, token, server)
    }

    #[tokio::test]
    async fn pages_map_hosts_and_send_scoped_authenticated_requests() {
        let (source, _token, server) = fixture(vec![
            page(1, 101, (0..100).map(machine).collect()),
            page(2, 101, vec![machine(100)]),
        ])
        .await;
        let provider: &dyn EndpointSource = &source;
        let endpoints = provider.discover().await.unwrap();
        assert_eq!(endpoints.len(), 101);
        assert_eq!(endpoints[100].name.as_deref(), Some("host-100"));
        assert_eq!(endpoints[100].mac.to_string(), "02:00:00:00:00:64");
        assert_eq!(endpoints[0].kind, EndpointKind::Compute);
        assert_eq!(endpoints[0].port, None);
        assert!(endpoints[0].credentials_profile.is_none());
        assert!(endpoints[0].labels.is_empty());
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("GET /v2/org/example/nico/site?"));
        assert!(requests[0].contains("orderBy=NAME_ASC"));
        for (index, request) in requests[1..].iter().enumerate() {
            assert!(request.starts_with("GET /v2/org/example/nico/machine?"));
            // Org scope: NICo applies the caller's own scope, never a listed site.
            assert!(!request.contains("siteId="));
            for (key, value) in [
                ("includeMetadata", "true"),
                ("pageSize", "100"),
                ("orderBy", "ID_ASC"),
            ] {
                assert_eq!(query_value(request, key), value);
            }
            assert_eq!(query_value(request, "pageNumber"), (index + 1).to_string());
            assert!(!request.contains("isMissingOnSite="));
            assert!(!request.contains("status="));
            assert!(
                request
                    .to_lowercase()
                    .contains("authorization: bearer fixture-token")
            );
        }
    }

    #[tokio::test]
    async fn site_placement_comes_from_the_machine_site() {
        let (source, _files, server) = fixture(vec![page(1, 1, vec![machine(0)])]).await;
        let endpoints = source.discover().await.unwrap();
        assert_eq!(endpoints[0].compute_zone.as_deref(), Some("usa-az-phoenix"));
        assert_eq!(endpoints[0].node_group.as_deref(), Some("test-cluster"));
        server.await.unwrap();
    }

    #[test]
    fn token_request_form_encodes_basic_credentials_and_sends_scopes() {
        let files = CredentialFiles::new("fixture-secret");
        let mut source = NicoRestEndpointSource::new(config(files.0.clone())).unwrap();
        // RFC 6749 section 2.3.1: `:`, `%`, space, and non-ASCII are
        // form-encoded before Basic encoding.
        let request = source
            .token_request("client:a%b c", "s:\u{e9}")
            .build()
            .unwrap();
        let authorization = request.headers().get(AUTHORIZATION).unwrap();
        assert!(authorization.is_sensitive());
        assert_eq!(
            authorization.to_str().unwrap(),
            "Basic Y2xpZW50JTNBYSUyNWIrYzpzJTNBJUMzJUE5"
        );
        assert_eq!(request.headers()[ACCEPT], "application/json");
        let body = |request: &reqwest::Request| {
            String::from_utf8(request.body().unwrap().as_bytes().unwrap().to_vec()).unwrap()
        };
        assert_eq!(
            body(&request),
            "grant_type=client_credentials&scope=test-scope"
        );
        source.config.oauth2.scopes = vec![];
        let request = source.token_request("id", "secret").build().unwrap();
        assert_eq!(body(&request), "grant_type=client_credentials");
    }

    #[test]
    fn token_errors_name_only_registered_codes_and_bearer_is_case_insensitive() {
        use reqwest::StatusCode;
        for (status, body, expected) in [
            (
                StatusCode::UNAUTHORIZED,
                r#"{"error":"invalid_client","error_description":"sensitive"}"#,
                "(HTTP 401, invalid_client)",
            ),
            (
                StatusCode::BAD_REQUEST,
                r#"{"error":"sensitive_custom_code"}"#,
                "(HTTP 400)",
            ),
            (StatusCode::BAD_GATEWAY, "sensitive", "(HTTP 502)"),
            (
                StatusCode::PARTIAL_CONTENT,
                r#"{"access_token":"sensitive","token_type":"Bearer"}"#,
                "(HTTP 206)",
            ),
            (
                StatusCode::OK,
                r#"{"access_token":"sensitive"}"#,
                "not valid JSON",
            ),
            (
                StatusCode::OK,
                r#"{"access_token":"sensitive","token_type":"mac"}"#,
                "must issue a Bearer",
            ),
            (
                StatusCode::OK,
                r#"{"access_token":"","token_type":"Bearer"}"#,
                "nonempty access_token",
            ),
            (
                StatusCode::OK,
                r#"{"access_token":"bad\nsensitive","token_type":"Bearer"}"#,
                "invalid OAuth2 access token header",
            ),
        ] {
            let error = token_authorization(status, body.as_bytes())
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("sensitive"), "{error}");
        }
        // Lowercase `bearer` is accepted, and a string `expires_in` (sent by
        // some providers) is ignored rather than rejected.
        let header = token_authorization(
            StatusCode::OK,
            br#"{"access_token":"fixture-token","token_type":"bearer","expires_in":"900"}"#,
        )
        .unwrap();
        assert_eq!(header.to_str().unwrap(), "Bearer fixture-token");
        assert!(header.is_sensitive());
    }

    #[tokio::test]
    async fn reloads_oauth2_credentials_on_each_discovery_and_rejects_empty_secrets() {
        let (source, token, server) = fixture(vec![
            page(1, 1, vec![machine(0)]),
            page(1, 1, vec![machine(0)]),
        ])
        .await;
        source.discover().await.unwrap();
        tokio::fs::write(&token.0, "rotated-secret\n")
            .await
            .unwrap();
        tokio::fs::write(token.0.with_extension("id"), "rotated-client\n")
            .await
            .unwrap();
        source.discover().await.unwrap();
        let requests = server.await.unwrap();
        assert!(requests[2].contains("Bearer rotated-token"));
        assert!(!requests[2].contains("fixture-token"));
        tokio::fs::write(&token.0, " \n ").await.unwrap();
        assert!(
            source
                .discover()
                .await
                .unwrap_err()
                .to_string()
                .contains("OAuth2 client credential files")
        );
    }

    #[tokio::test]
    async fn oauth2_scopes_are_configurable_and_optional() {
        for scopes in [
            vec![],
            vec!["carbide".into()],
            vec!["inventory.read".into(), "site.read".into()],
        ] {
            let (source, _files, server) =
                fixture_with_oauth2(vec![page(1, 1, vec![machine(0)])], None, scopes).await;
            assert_eq!(source.discover().await.unwrap().len(), 1);
            assert_eq!(server.await.unwrap().len(), 2);
        }
    }

    #[tokio::test]
    async fn oauth2_failures_do_not_query_nico_or_expose_credentials() {
        for (status, body) in [
            (
                400,
                r#"{"error":"invalid_scope","error_description":"sensitive fixture-secret"}"#
                    .to_string(),
            ),
            (
                401,
                r#"{"error":"invalid_client","error_description":"sensitive fixture-secret"}"#
                    .into(),
            ),
            (500, "sensitive fixture-secret".into()),
            (302, "sensitive fixture-secret".into()),
            (200, "not JSON: sensitive fixture-secret".into()),
            (200, r#"{"access_token":"","token_type":"Bearer"}"#.into()),
            (
                200,
                r#"{"access_token":"sensitive","token_type":"MAC"}"#.into(),
            ),
            (200, "x".repeat(128 * 1024 + 1)),
            (502, "x".repeat(128 * 1024 + 1)),
        ] {
            let reply = Reply {
                status,
                body,
                pagination: None,
                extra_header: "Location: /must-not-follow\r\n".into(),
            };
            let (source, _files, server) = fixture_with_oauth2(
                vec![page(1, 1, vec![machine(0)])],
                Some(reply),
                vec!["test-scope".into()],
            )
            .await;
            let error = source.discover().await.unwrap_err().to_string();
            assert!(error.contains("OAuth2"), "{error}");
            // A failing status is kept even when its body cannot be used.
            if status != 200 {
                assert!(error.contains(&format!("HTTP {status}")), "{error}");
            }
            for sensitive in ["fixture-secret", "fixture-client", "sensitive", "http://"] {
                assert!(!error.contains(sensitive), "{error}");
            }
            assert!(
                server.await.unwrap().is_empty(),
                "no NICo query after failed OAuth2 exchange"
            );
        }
    }

    #[tokio::test]
    async fn errors_never_return_partial_pages_or_expose_response_bodies() {
        for scenario in [
            "401",
            "403",
            "500",
            "redirect",
            "short-page",
            "changed-total",
            "duplicate-id",
            "missing-pagination",
            "bad-json",
            "empty",
            "oversized",
        ] {
            let mut reply = page(1, 1, vec![machine(0)]);
            let mut prefix = Vec::new();
            let expected = match scenario {
                "401" | "403" | "500" => {
                    reply.status = scenario.parse().unwrap();
                    reply.body = "sensitive-upstream-message".into();
                    format!("HTTP {scenario}")
                }
                "redirect" => {
                    reply.status = 302;
                    reply.extra_header = "Location: /elsewhere\r\n".into();
                    "HTTP 302".into()
                }
                "short-page" => {
                    reply.body = "[]".into();
                    "listing changed".into()
                }
                "changed-total" | "duplicate-id" => {
                    prefix.push(page(1, 101, (0..100).map(machine).collect()));
                    reply = page(
                        2,
                        if scenario == "changed-total" {
                            102
                        } else {
                            101
                        },
                        vec![machine(0)],
                    );
                    "listing changed".into()
                }
                "missing-pagination" => {
                    reply.pagination = None;
                    "X-Pagination".into()
                }
                "bad-json" => {
                    reply.body = "sensitive-invalid-json".into();
                    "JSON contract".into()
                }
                "empty" => {
                    reply = page(1, 0, vec![]);
                    "no usable BMC endpoints".into()
                }
                _ => {
                    reply.body = "x".repeat(MAX_BODY_BYTES + 1);
                    "8 MiB".into()
                }
            };
            prefix.push(reply);
            let (source, _token, server) = fixture(prefix).await;
            let error = source.discover().await.unwrap_err();
            let error = error.to_string();
            assert!(error.contains(&expected), "{scenario}: {error}");
            assert!(!error.contains("sensitive"));
            assert!(!error.contains("fixture-token"));
            assert!(!error.contains("http://"));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn skips_invalid_and_decommissioned_machines_and_ignores_machine_labels() {
        let mut rows = vec![machine(0)];
        rows[0]["status"] = "FutureLifecycleState".into();
        rows[0]["isMissingOnSite"] = true.into();
        rows[0]["labels"] = serde_json::json!({
            "fleet-role": "NSV Device",
            "rack": "rack-12",
            "compute_zone": "zone-a",
            "node_group": "group-a"
        });
        for index in 1..=9 {
            let mut row = machine(index);
            match index {
                1 => row["metadata"] = serde_json::Value::Null,
                2 => row["metadata"]["bmcInfo"] = serde_json::Value::Null,
                3 => row["metadata"]["bmcInfo"]["ip"] = serde_json::Value::Null,
                4 => row["metadata"]["bmcInfo"]["mac"] = "invalid".into(),
                5 => row["metadata"]["bmcInfo"]["ip"] = "invalid".into(),
                6 => row["metadata"]["bmcInfo"]["ip"] = "0.0.0.0".into(),
                7 => row["metadata"]["bmcInfo"]["ip"] = "::".into(),
                8 => row["metadata"]["bmcInfo"]["ip"] = "::ffff:0.0.0.0".into(),
                _ => row["status"] = "Decommissioned".into(),
            }
            rows.push(row);
        }
        rows[0]["metadata"]["bmcInfo"]["ip"] = "::ffff:192.0.2.1".into();
        let (source, _token, server) = fixture(vec![page(1, rows.len(), rows)]).await;
        let endpoints = source.discover().await.unwrap();
        assert_eq!(endpoints.len(), 1);
        // IPv4-mapped addresses are stored, and sent to Redfish, as plain IPv4.
        assert_eq!(endpoints[0].address(), "192.0.2.1");
        assert!(endpoints[0].labels.is_empty());
        assert_eq!(endpoints[0].compute_zone.as_deref(), Some("usa-az-phoenix"));
        assert_eq!(endpoints[0].node_group.as_deref(), Some("test-cluster"));
        server.await.unwrap();
        let mut invalid = machine(1);
        invalid["metadata"] = serde_json::Value::Null;
        let (source, _token, server) = fixture(vec![page(1, 1, vec![invalid])]).await;
        assert!(
            source
                .discover()
                .await
                .unwrap_err()
                .to_string()
                .contains("no usable BMC endpoints")
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn paginates_sites_and_joins_machines_to_their_site() {
        let sites: Vec<_> = (0..101)
            .map(|index| {
                serde_json::json!({
                    "id":format!("site-{index}"), "name":format!(" cluster-{index} "),
                    "location":{"country":"USA", "state":"AZ", "city":"Phoenix"}
                })
            })
            .collect();
        let machines: Vec<_> = (0..101)
            .map(|index| {
                let mut row = machine(index);
                row["siteId"] = "site-100".into();
                row
            })
            .collect();
        let replies = vec![
            page(1, 101, sites[..100].to_vec()),
            page(2, 101, sites[100..].to_vec()),
            page(1, 101, machines[..100].to_vec()),
            page(2, 101, machines[100..].to_vec()),
        ];
        let (source, _files, server) = fixture_with_sites(replies, None, vec![], false).await;
        let endpoints = source.discover().await.unwrap();
        assert_eq!(endpoints.len(), 101);
        for endpoint in endpoints.iter() {
            assert_eq!(endpoint.node_group.as_deref(), Some("cluster-100"));
            assert_eq!(endpoint.compute_zone.as_deref(), Some("usa-az-phoenix"));
        }
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 4);
        assert!(requests[1].contains("/site?orderBy=NAME_ASC&pageNumber=2"));
        assert_eq!(query_value(&requests[3], "pageNumber"), "2");
    }

    #[tokio::test]
    async fn sites_without_machine_access_do_not_block_discovery() {
        // A dual-role identity's site list can include a tenant-visible site owned
        // by another provider; NICo returns 403 for machines filtered by that
        // site. Listing machines at org scope never asks for it. A machine whose
        // site is missing from the list keeps no site placement.
        let sites = page(
            1,
            3,
            vec![
                serde_json::json!({"id":"foreign-site", "name":"tenant-visible"}),
                serde_json::json!({"id":"site-id", "name":"own-cluster"}),
                serde_json::json!({"id":"empty", "name":"empty-cluster"}),
            ],
        );
        for (site_id, expected_group) in [("site-id", Some("own-cluster")), ("unlisted-site", None)]
        {
            let mut row = machine(0);
            row["siteId"] = site_id.into();
            let (source, _files, server) = fixture_with_sites(
                vec![sites.clone(), page(1, 1, vec![row])],
                None,
                vec![],
                false,
            )
            .await;
            let endpoints = source.discover().await.unwrap();
            assert_eq!(endpoints[0].node_group.as_deref(), expected_group);
            let requests = server.await.unwrap();
            assert_eq!(requests.len(), 2);
            assert!(!requests[1].contains("siteId="));
        }
    }

    fn site_reply(id: &str) -> Reply {
        Reply {
            status: 200, pagination: None, extra_header: String::new(),
            body: serde_json::json!({"id":id,"name":"scoped-cluster","location":{"country":"USA","city":"Phoenix"}}).to_string(),
        }
    }

    #[tokio::test]
    async fn explicit_site_uses_detail_placement_and_filters_every_machine_page() {
        let replies = vec![
            site_reply("site-id"),
            page(1, 101, (0..100).map(machine).collect()),
            page(2, 101, vec![machine(100)]),
        ];
        let (mut source, _files, server) = fixture_with_sites(replies, None, vec![], false).await;
        source.config.site_id = Some("site-id".into());
        let endpoints = source.discover().await.unwrap();
        assert_eq!(endpoints.len(), 101);
        assert!(
            endpoints
                .iter()
                .all(
                    |endpoint| endpoint.node_group.as_deref() == Some("scoped-cluster")
                        && endpoint.compute_zone.as_deref() == Some("usa-phoenix")
                )
        );
        let requests = server.await.unwrap();
        assert!(requests[0].starts_with("GET /v2/org/example/nico/site/site-id "));
        for request in &requests[1..] {
            assert_eq!(query_value(request, "siteId"), "site-id");
            assert_eq!(query_value(request, "includeMetadata"), "true");
        }
        assert_eq!(query_value(&requests[2], "pageNumber"), "2");
        let (mut empty, _files, server) = fixture_with_sites(
            vec![site_reply("site-id"), page(1, 0, vec![])],
            None,
            vec![],
            false,
        )
        .await;
        empty.config.site_id = Some("site-id".into());
        assert!(
            empty
                .discover()
                .await
                .unwrap_err()
                .to_string()
                .contains("no usable BMC endpoints")
        );
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn explicit_site_failures_abort_before_listing_machines() {
        let mut forbidden = site_reply("site-id");
        forbidden.status = 403;
        let mut missing = site_reply("site-id");
        missing.status = 404;
        let mut invalid = site_reply("site-id");
        invalid.body = "private-site-response".into();
        for (reply, expected) in [
            (forbidden, "HTTP 403"),
            (missing, "HTTP 404"),
            (site_reply("wrong-site"), "differs from"),
            (invalid, "JSON contract"),
        ] {
            let (mut source, _files, server) =
                fixture_with_sites(vec![reply], None, vec![], false).await;
            source.config.site_id = Some("site-id".into());
            let error = source.discover().await.unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("private-site-response"));
            assert_eq!(server.await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn explicit_site_rejects_mismatched_machines_even_if_they_would_be_skipped() {
        let mut other = machine(100);
        other["siteId"] = "other-site".into();
        other["metadata"] = serde_json::Value::Null;
        let (mut source, _files, server) = fixture_with_sites(
            vec![
                site_reply("site-id"),
                page(1, 101, (0..100).map(machine).collect()),
                page(2, 101, vec![other]),
            ],
            None,
            vec![],
            false,
        )
        .await;
        source.config.site_id = Some("site-id".into());
        let error = source.discover().await.unwrap_err().to_string();
        for expected in [
            "machine-100",
            "other-site",
            "endpoint_source.site_id",
            "site-id",
        ] {
            assert!(error.contains(expected), "{error}");
        }
        assert_eq!(server.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn unscoped_discovery_rejects_multiple_machine_sites_and_lists_safe_ids() {
        let mut other = machine(1);
        other["siteId"] = "site-b".into();
        other["metadata"] = serde_json::Value::Null;
        let sites = page(
            1,
            3,
            vec![
                serde_json::json!({"id":"site-id","name":"https://user:secret@example.com/?token=private"}),
                serde_json::json!({"id":"site-b","name":"Site Two"}),
                serde_json::json!({"id":"unused-site","name":"Unused Site"}),
            ],
        );
        let (source, _files, server) = fixture_with_sites(
            vec![sites, page(1, 2, vec![machine(0), other])],
            None,
            vec![],
            false,
        )
        .await;
        let error = source.discover().await.unwrap_err().to_string();
        for expected in ["site-id", "site-b", "endpoint_source.site_id"] {
            assert!(error.contains(expected), "{error}");
        }
        assert!(!error.contains("Unused Site"), "{error}");
        for private in ["secret", "token=private", "Site Two"] {
            assert!(!error.contains(private), "{error}");
        }
        let requests = server.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(!requests[1].contains("siteId="));
    }

    #[tokio::test]
    async fn machine_listing_failure_aborts_the_snapshot() {
        let failure = Reply {
            status: 403,
            pagination: None,
            body: "sensitive-site-response".into(),
            extra_header: String::new(),
        };
        let (source, _files, server) = fixture(vec![failure]).await;
        let error = source.discover().await.unwrap_err().to_string();
        assert!(error.contains("HTTP 403"));
        assert!(!error.contains("sensitive"));
        assert_eq!(server.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn rejects_invalid_and_duplicate_site_listings() {
        // Each case fails on the first site page with no retry and no machine query.
        for (rows, expected_error) in [
            (
                vec![serde_json::json!({"id":"", "name":"cluster"})],
                "empty ID",
            ),
            (
                vec![
                    serde_json::json!({"id":"site-id", "name":"one"}),
                    serde_json::json!({"id":"site-id", "name":"two"}),
                ],
                "listing changed",
            ),
        ] {
            let replies = vec![page(1, rows.len(), rows)];
            let (source, _files, server) = fixture_with_sites(replies, None, vec![], false).await;
            let error = source.discover().await.unwrap_err().to_string();
            assert!(error.contains(expected_error), "{error}");
            let requests = tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .expect("fixture expected another site request")
                .unwrap();
            assert_eq!(requests.len(), 1);
        }
    }

    #[test]
    fn normalizes_location_and_handles_missing_components_without_inventing_a_zone() {
        for (location, expected) in [
            (
                serde_json::json!({"country":" USA ", "state":"AZ", "city":"Phoenix"}),
                Some("usa-az-phoenix"),
            ),
            (
                serde_json::json!({"country":"USA", "city":"San  José / West"}),
                Some("usa-san-josé-west"),
            ),
            (
                serde_json::json!({"country":null, "state":"AZ"}),
                Some("az"),
            ),
            (serde_json::json!({"city":" --- "}), None),
            (serde_json::json!({}), None),
            (serde_json::Value::Null, None),
        ] {
            let site: Site = serde_json::from_value(
                serde_json::json!({"id":"site", "name":"cluster", "location":location}),
            )
            .unwrap();
            assert_eq!(site.compute_zone().as_deref(), expected);
        }
    }

    #[tokio::test]
    async fn identity_conflicts_skip_only_the_conflicting_machines() {
        // The second machine repeats the first's MAC, IP, or IPv4-mapped IP;
        // a third, unrelated machine is still collected.
        for (key, value, reason) in [
            ("mac", "02:00:00:00:00:00", SkipReason::DuplicateBmcMac),
            ("ip", "192.0.2.1", SkipReason::DuplicateBmcIp),
            ("ip", "::ffff:192.0.2.1", SkipReason::DuplicateBmcIp),
        ] {
            let first = machine(0);
            let mut second = machine(1);
            second["metadata"]["bmcInfo"][key] = value.into();
            let rows = vec![first, second, machine(2)];
            let (source, _token, server) = fixture(vec![page(1, 3, rows)]).await;
            let endpoints = source.discover().await.unwrap();
            let names: Vec<_> = endpoints.iter().map(|e| e.name.as_deref()).collect();
            assert_eq!(names, [Some("host-2")], "{reason:?}");
            server.await.unwrap();
        }
        // When every machine conflicts, nothing usable remains.
        let mut second = machine(1);
        second["metadata"]["bmcInfo"]["mac"] = "02:00:00:00:00:00".into();
        let (source, _token, server) = fixture(vec![page(1, 2, vec![machine(0), second])]).await;
        let error = source.discover().await.unwrap_err().to_string();
        assert!(error.contains("no usable BMC endpoints"), "{error}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn machines_failing_field_checks_still_claim_their_bmc_identity() {
        // Machine 1 has an unusable hostname and repeats machine 0's MAC or IP.
        // Neither claimant is collected; the unrelated machine 2 still is.
        for (key, value) in [("mac", "02:00:00:00:00:00"), ("ip", "192.0.2.1")] {
            let mut second = machine(1);
            second["hostname"] = "é".repeat(513).into();
            second["metadata"]["bmcInfo"][key] = value.into();
            let rows = vec![machine(0), second, machine(2)];
            let (source, _token, server) = fixture(vec![page(1, 3, rows)]).await;
            let endpoints = source.discover().await.unwrap();
            let names: Vec<_> = endpoints.iter().map(|e| e.name.as_deref()).collect();
            assert_eq!(names, [Some("host-2")], "{key}");
            server.await.unwrap();
        }
    }

    fn endpoint(index: usize, mac: &str, ip: &str) -> Candidate {
        let endpoint = Endpoint {
            kind: EndpointKind::Compute,
            name: None,
            ip: ip.parse().unwrap(),
            port: None,
            mac: mac.parse().unwrap(),
            credentials_profile: None,
            nvos: None,
            compute_zone: None,
            node_group: None,
            labels: BTreeMap::new(),
        };
        Candidate {
            machine_id: format!("machine-{index}"),
            mac: Some(endpoint.mac),
            ip: Some(endpoint.ip),
            endpoint: Ok(endpoint),
        }
    }

    fn failed(candidate: Candidate, reason: SkipReason) -> Candidate {
        Candidate {
            endpoint: Err(reason),
            ..candidate
        }
    }

    #[test]
    fn skips_are_counted_once_per_machine_by_reason() {
        let mut skips = Skips::default();
        for index in 0..5 {
            skips.add(
                SkipReason::MissingBmcMetadata,
                &format!("missing-{index}"),
                None,
            );
        }
        // machine-0 and machine-1 share a MAC and an IP; machine-2 and machine-3
        // share only an IP; machine-4 is unique.
        let candidates = vec![
            endpoint(0, "02:00:00:00:00:01", "192.0.2.1"),
            endpoint(1, "02:00:00:00:00:01", "192.0.2.1"),
            endpoint(2, "02:00:00:00:00:02", "192.0.2.2"),
            endpoint(3, "02:00:00:00:00:03", "192.0.2.2"),
            endpoint(4, "02:00:00:00:00:04", "192.0.2.4"),
            // machine-5 has a bad hostname and claims machine-6's MAC;
            // machine-7 has a bad MAC and claims machine-8's IP. Each failed
            // machine keeps its own reason; its partner is dropped as a conflict.
            failed(
                endpoint(5, "02:00:00:00:00:06", "192.0.2.5"),
                SkipReason::InvalidHostname,
            ),
            endpoint(6, "02:00:00:00:00:06", "192.0.2.6"),
            Candidate {
                mac: None,
                ..failed(
                    endpoint(7, "02:00:00:00:00:07", "192.0.2.8"),
                    SkipReason::InvalidBmcMac,
                )
            },
            endpoint(8, "02:00:00:00:00:08", "192.0.2.8"),
        ];
        let kept = drop_identity_conflicts(candidates, &mut skips);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].mac.to_string(), "02:00:00:00:00:04");
        assert_eq!(skips.count(SkipReason::MissingBmcMetadata), 5);
        assert_eq!(skips.count(SkipReason::InvalidHostname), 1);
        assert_eq!(skips.count(SkipReason::InvalidBmcMac), 1);
        assert_eq!(skips.count(SkipReason::DuplicateBmcMac), 3);
        assert_eq!(skips.count(SkipReason::DuplicateBmcIp), 3);
        assert_eq!(skips.total(), 13);
    }

    #[test]
    fn validates_secure_settings_and_keeps_org_in_one_path_segment() {
        let token = CredentialFiles::new("fixture-secret");
        let mut cfg = config(token.0.clone());
        cfg.org = "example/name".into();
        let source = NicoRestEndpointSource::new(cfg.clone()).unwrap();
        assert_eq!(
            source.machines_url.path(),
            "/v2/org/example%2Fname/nico/machine"
        );
        for url in [
            "http://nico.example.com/v2",
            "https://user:secret@nico.example.com/v2",
            "https://nico.example.com/v2?token=secret",
            "https://nico.example.com/v2#fragment",
        ] {
            cfg.api_url = url.into();
            let error = NicoRestEndpointSource::new(cfg.clone())
                .err()
                .unwrap()
                .to_string();
            assert!(!error.contains("secret"));
        }
        for site_id in ["", "   ", ".", "..", " site-id"] {
            let mut cfg = config(token.0.clone());
            cfg.site_id = Some(site_id.into());
            assert!(
                NicoRestEndpointSource::new(cfg)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("site_id")
            );
        }
        cfg = config(token.0.clone());
        cfg.timeout_seconds = 0;
        assert!(NicoRestEndpointSource::new(cfg).is_err());
        cfg = config(PathBuf::from("relative-token"));
        assert!(NicoRestEndpointSource::new(cfg).is_err());
    }

    #[tokio::test]
    async fn bad_hostnames_skip_machines_and_bad_site_placement_is_dropped() {
        for (site_name, expected_group) in [
            ("good-cluster".to_string(), Some("good-cluster")),
            ("é".repeat(513), None),
            (" ".into(), None),
        ] {
            let sites = page(
                1,
                1,
                vec![serde_json::json!({"id":"site-id", "name":site_name})],
            );
            let mut long_host = machine(1);
            long_host["hostname"] = "é".repeat(513).into();
            let (source, _files, server) = fixture_with_sites(
                vec![sites, page(1, 2, vec![machine(0), long_host])],
                None,
                vec![],
                false,
            )
            .await;
            let endpoints = source.discover().await.unwrap();
            assert_eq!(endpoints.len(), 1);
            assert_eq!(endpoints[0].name.as_deref(), Some("host-0"));
            assert_eq!(endpoints[0].node_group.as_deref(), expected_group);
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn rejects_a_page_size_other_than_requested() {
        // NICo echoes the requested pageSize, so any other value is inconsistent.
        for size in [0, 1, 101] {
            let mut reply = site_page();
            reply.pagination =
                Some(serde_json::json!({"pageNumber":1,"pageSize":size,"total":1}).to_string());
            let (source, _files, server) =
                fixture_with_sites(vec![reply], None, vec![], false).await;
            let error = source.discover().await.unwrap_err().to_string();
            assert!(error.contains("listing changed"), "{size}: {error}");
            assert_eq!(server.await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn paginated_discovery_can_exceed_one_request_timeout() {
        let token = CredentialFiles::new("fixture-secret");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut cfg = config(token.0.clone());
        cfg.timeout_seconds = 1;
        let mut source = NicoRestEndpointSource::new(cfg).unwrap();
        source.machines_url = Url::parse(&format!("http://{address}/machine")).unwrap();
        source.sites_url = source.machines_url.join("/site").unwrap();
        source.token_url = source.machines_url.join("/token").unwrap();
        source.client = client_builder(Duration::from_secs(1))
            .unwrap()
            .no_proxy()
            .build()
            .unwrap();
        let server = tokio::spawn(async move {
            for (path, reply) in [
                (
                    "/token",
                    Reply {
                        status: 200,
                        pagination: None,
                        extra_header: String::new(),
                        body: r#"{"access_token":"fixture-token","token_type":"Bearer"}"#.into(),
                    },
                ),
                ("/site?", site_page()),
                ("/machine?", page(1, 101, (0..100).map(machine).collect())),
                ("/machine?", page(2, 101, vec![machine(100)])),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut chunk = [0; 4096];
                    let read = socket.read(&mut chunk).await.unwrap();
                    assert!(read > 0);
                    request.extend_from_slice(&chunk[..read]);
                    if let Some(header_end) =
                        request.windows(4).position(|part| part == b"\r\n\r\n")
                    {
                        let headers = String::from_utf8_lossy(&request[..header_end]);
                        let length = headers
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                            .unwrap_or(0);
                        if request.len() >= header_end + 4 + length {
                            break;
                        }
                    }
                }
                assert!(String::from_utf8_lossy(&request).contains(path));
                tokio::time::sleep(Duration::from_millis(350)).await;
                let pagination = reply
                    .pagination
                    .map(|value| format!("X-Pagination: {value}\r\n"))
                    .unwrap_or_default();
                socket.write_all(format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n{pagination}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                    reply.body.len(), reply.body
                ).as_bytes()).await.unwrap();
            }
        });
        let endpoints = tokio::time::timeout(Duration::from_secs(10), source.discover())
            .await
            .expect("discovery finishes")
            .expect("each request is within its timeout");
        assert_eq!(endpoints.len(), 101);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn request_timeout_bounds_an_unresponsive_token_endpoint() {
        let token = CredentialFiles::new("fixture-secret");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut source = NicoRestEndpointSource::new(config(token.0.clone())).unwrap();
        source.machines_url =
            Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        source.token_url = source.machines_url.join("/token").unwrap();
        source.client = client_builder(Duration::from_millis(100))
            .unwrap()
            .no_proxy()
            .build()
            .unwrap();
        let error = tokio::time::timeout(Duration::from_secs(2), source.discover())
            .await
            .expect("HTTP request timeout bounds discovery")
            .unwrap_err()
            .to_string();
        assert!(error.contains(OAUTH2_FAILED), "{error}");
    }
}
