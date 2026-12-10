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

use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use mac_address::MacAddress;
use serde::Deserialize;

use super::{NicoHealthSettings, TargetKind};
use endpoint_provider::MAX_LABEL_VALUE_BYTES as MAX_NICO_LABEL_VALUE_BYTES;
use endpoint_provider::credentials::{CredentialStore, CredentialsConfig};
use endpoint_provider::nico_source::{NicoRestConfig, NicoRestEndpointSource};
use endpoint_provider::normalize_value as normalize_config_value;
use endpoint_provider::static_source::StaticEndpointConfig;
use endpoint_provider::{Endpoint, EndpointSource, StaticEndpointSource};

const MAX_NICO_LABELS: usize = 32;
const OOB_LABEL_NAME: &str = "oob";
const OOB_LABEL_VALUE: &str = "true";
const MACHINE_NAME_LABEL_NAME: &str = "machine_name";
const COMPUTE_ZONE_LABEL_NAME: &str = "compute_zone";
const NODE_GROUP_LABEL_NAME: &str = "node_group";
const RESERVED_NICO_LABELS: &[&str] = &[
    "bmc_endpoint",
    "bmc_ip",
    "collector_type",
    "component_type",
    "driver_version",
    "endpoint_ip",
    "endpoint_key",
    "endpoint_mac",
    "gpu_chassis_serial",
    "gpu_model",
    "gpu_serial",
    "gpu_uuid",
    "machine_id",
    "machine_serial",
    "machine_slot_number",
    "machine_tray_index",
    MACHINE_NAME_LABEL_NAME,
    COMPUTE_ZONE_LABEL_NAME,
    NODE_GROUP_LABEL_NAME,
    "nvlink_domain_uuid",
    OOB_LABEL_NAME,
    "power_shelf_id",
    "power_shelf_serial_number",
    "rack_id",
    "serial_number",
    "switch_endpoint",
    "switch_endpoint_role",
    "switch_id",
    "switch_ip",
    "switch_is_primary",
    "switch_serial_number",
    "switch_slot_number",
    "switch_tray_index",
    "system_uuid",
];

#[derive(Clone, Debug)]
pub struct CollectorConfig {
    pub targets: Vec<Target>,
    pub credentials_file: Option<PathBuf>,
    pub bmc_proxy: Option<bmc_dispatch::proxy::BmcProxyConfig>,
    pub nico_health: NicoHealthSettings,
}

/// Selected endpoint source paired with shared settings, before discovery.
pub struct SourceConfig {
    pub source: Box<dyn EndpointSource>,
    pub settings: EndpointConfig,
}

impl SourceConfig {
    /// Discover endpoints with effective placement applied, without reading BMC
    /// credentials. Use this for diagnostics such as the `discover` command.
    pub async fn discover(&self) -> Result<Vec<Endpoint>, Box<dyn Error>> {
        let endpoints = self
            .source
            .discover()
            .await
            .map_err(|error| error as Box<dyn Error>)?;
        endpoints
            .iter()
            .enumerate()
            .map(|(index, endpoint)| {
                let (name, compute_zone, node_group) = self
                    .settings
                    .defaults
                    .effective(endpoint, &format!("targets[{index}]"))?;
                Ok(Endpoint {
                    name,
                    compute_zone,
                    node_group,
                    ..endpoint.clone()
                })
            })
            .collect()
    }

    /// Discover endpoints for the endpoint API: effective placement and
    /// shared labels merged with each endpoint's own. Labels are served as
    /// configured; consumers apply their own label rules. Records whose
    /// placement cannot be normalized are skipped without hiding healthy peers.
    pub async fn discover_endpoints(&self) -> Result<Vec<Endpoint>, Box<dyn Error>> {
        let endpoints = self
            .source
            .discover()
            .await
            .map_err(|error| error as Box<dyn Error>)?;
        let defaults = &self.settings.defaults;
        let mut valid = Vec::new();
        for endpoint in endpoints.iter() {
            match defaults.effective(endpoint, "endpoint") {
                Ok((name, compute_zone, node_group)) => {
                    let mut labels = defaults.labels.clone();
                    labels.extend(endpoint.labels.clone());
                    valid.push(Endpoint {
                        name,
                        compute_zone,
                        node_group,
                        labels,
                        ..endpoint.clone()
                    });
                }
                Err(error) => {
                    tracing::warn!(bmc_mac = %endpoint.mac, %error, "skipping invalid endpoint");
                }
            }
        }
        Ok(valid)
    }
}

/// Static endpoint definitions paired with provider-independent settings.
struct StaticConfig {
    source: StaticEndpointSource,
    settings: EndpointConfig,
}

/// Shared collection settings, independent of static targets or provider type.
#[derive(Clone, Debug)]
pub struct EndpointConfig {
    // Absolute and rooted at the config directory. Private so a relative path
    // cannot be substituted and accidentally resolved from the working directory.
    credentials_file: Option<PathBuf>,
    bmc_proxy: Option<bmc_dispatch::proxy::BmcProxyConfig>,
    pub nico_health: NicoHealthSettings,
    defaults: EndpointDefaults,
}

/// Normalized `(name, compute_zone, node_group)` for one target.
type EffectivePlacement = (Option<String>, Option<String>, Option<String>);

#[derive(Clone, Debug)]
struct EndpointDefaults {
    compute_zone: Option<String>,
    node_group: Option<String>,
    labels: BTreeMap<String, String>,
}

impl EndpointDefaults {
    /// Effective compute zone and node group, chosen independently: the
    /// endpoint's own value, else the configured default. Discovery sources
    /// reject configured defaults, so discovered placement is used as is.
    fn placement(&self, endpoint: &Endpoint) -> (Option<String>, Option<String>) {
        (
            endpoint
                .compute_zone
                .clone()
                .or_else(|| self.compute_zone.clone()),
            endpoint
                .node_group
                .clone()
                .or_else(|| self.node_group.clone()),
        )
    }

    /// Normalized name, compute zone, and node group that collection uses.
    /// The `discover` command shares this so its output matches collection.
    fn effective(
        &self,
        endpoint: &Endpoint,
        context: &str,
    ) -> Result<EffectivePlacement, Box<dyn Error>> {
        let (compute_zone, node_group) = self.placement(endpoint);
        Ok((
            normalize_config_value(&format!("{context}.name"), endpoint.name.clone())
                .map_err(|error| error as Box<dyn Error>)?,
            normalize_config_value(&format!("{context}.compute_zone"), compute_zone)
                .map_err(|error| error as Box<dyn Error>)?,
            normalize_config_value(&format!("{context}.node_group"), node_group)
                .map_err(|error| error as Box<dyn Error>)?,
        ))
    }
}

impl EndpointConfig {
    /// Absolute credential-file path for consumers of the selected source.
    pub fn credentials_file(&self) -> Option<&Path> {
        self.credentials_file.as_deref()
    }

    /// Discover from any provider and apply shared Fleet normalization and
    /// credentials. No static target definitions are needed.
    pub async fn resolve_from(
        &self,
        source: &dyn EndpointSource,
    ) -> Result<CollectorConfig, Box<dyn Error>> {
        let endpoints = source
            .discover()
            .await
            .map_err(|error| error as Box<dyn Error>)?;
        require_endpoints(&endpoints)?;
        let credentials = match &self.credentials_file {
            Some(file) => Some(
                CredentialStore::load_async(file)
                    .await
                    .map_err(|error| error as Box<dyn Error>)?,
            ),
            None => None,
        };
        self.resolve_endpoints(&endpoints, credentials.as_ref())
    }

    fn resolve_endpoints(
        &self,
        endpoints: &[Endpoint],
        credentials: Option<&CredentialStore>,
    ) -> Result<CollectorConfig, Box<dyn Error>> {
        Ok(CollectorConfig {
            targets: resolve_endpoints(endpoints, credentials, &self.defaults)?,
            credentials_file: self.credentials_file.clone(),
            bmc_proxy: self.bmc_proxy.clone(),
            nico_health: self.nico_health.clone(),
        })
    }
}

#[derive(Clone)]
pub struct Target {
    pub kind: TargetKind,
    pub name: Option<String>,
    pub compute_zone: Option<String>,
    pub node_group: Option<String>,
    pub ip: IpAddr,
    pub port: Option<u16>,
    pub mac: MacAddress,
    pub address: String,
    pub credentials_profile: Option<String>,
    pub username: String,
    pub password: String,
    pub labels: BTreeMap<String, String>,
}

impl fmt::Debug for Target {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Target")
            .field("kind", &self.kind)
            .field("name", &self.name)
            .field("compute_zone", &self.compute_zone)
            .field("node_group", &self.node_group)
            .field("mac", &self.mac)
            .field("address", &self.address)
            .field("username", &self.username)
            .field("labels", &self.labels)
            .field("password", &"[REDACTED]")
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    nico_health: Option<NicoHealthSettings>,
    #[serde(default)]
    compute_zone: Option<String>,
    #[serde(default)]
    node_group: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
    #[serde(default)]
    credentials: Option<CredentialsConfig>,
    #[serde(default)]
    targets: Vec<StaticEndpointConfig>,
    #[serde(default)]
    endpoint_source: SourceSelection,
}

#[derive(Default, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum SourceSelection {
    #[default]
    Static,
    Nico(Box<NicoSourceConfig>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NicoSourceConfig {
    #[serde(flatten)]
    discovery: NicoRestConfig,
    bmc_proxy: bmc_dispatch::proxy::BmcProxyConfig,
}

/// Load the selected source without resolving BMC credentials or contacting it.
pub async fn load_source_config(path: &str) -> Result<SourceConfig, Box<dyn Error>> {
    let contents = tokio::fs::read_to_string(path).await?;
    parse_config_parts(&contents, path)?.into_source()
}

/// Load the source for HTTP serving and collection alongside it, allowing an
/// explicitly empty static listing. Other loaders retain nonempty validation.
pub async fn load_provider_source_config(path: &str) -> Result<SourceConfig, Box<dyn Error>> {
    let contents = tokio::fs::read_to_string(path).await?;
    let parsed = prepare_config_with(
        parse_raw_config(&contents, path)?,
        path,
        LabelRules::Unchecked,
    )?;
    if matches!(parsed.source, SourceSelection::Static) && parsed.targets.is_empty() {
        let config = parsed.into_static()?;
        return Ok(SourceConfig {
            source: Box::new(config.source),
            settings: config.settings,
        });
    }
    parsed.into_source()
}

/// Collection beside the endpoint API skips unusable records individually so
/// one missing account or duplicate endpoint cannot stop the shared service.
pub async fn load_provider_collection_config(
    path: &str,
) -> Result<CollectorConfig, Box<dyn Error>> {
    let selected = load_provider_source_config(path).await?;
    // Resolve raw records independently. Collection never reads target labels,
    // so NICo label rules must not skip targets here.
    let endpoints = selected
        .source
        .discover()
        .await
        .map_err(|error| error as Box<dyn Error>)?;
    let credentials = match selected.settings.credentials_file() {
        Some(path) => Some(
            CredentialStore::load_async(path)
                .await
                .map_err(|error| error as Box<dyn Error>)?,
        ),
        None => None,
    };
    let mut macs = HashSet::new();
    let mut addresses = HashSet::new();
    let mut targets = Vec::new();
    for endpoint in endpoints.iter() {
        if endpoint.port == Some(0)
            || macs.contains(&endpoint.mac)
            || addresses.contains(&(endpoint.ip, endpoint.port.unwrap_or(443)))
        {
            tracing::warn!(bmc_mac = %endpoint.mac, "skipping invalid or duplicate collection endpoint");
            continue;
        }
        match resolve_endpoints_with(
            std::slice::from_ref(endpoint),
            credentials.as_ref(),
            &selected.settings.defaults,
            LabelRules::Unchecked,
        ) {
            Ok(resolved) => {
                macs.insert(endpoint.mac);
                addresses.insert((endpoint.ip, endpoint.port.unwrap_or(443)));
                targets.extend(resolved);
            }
            Err(error) => {
                tracing::warn!(bmc_mac = %endpoint.mac, %error, "skipping unavailable collection endpoint")
            }
        }
    }
    Ok(CollectorConfig {
        targets,
        credentials_file: selected.settings.credentials_file,
        bmc_proxy: selected.settings.bmc_proxy,
        nico_health: selected.settings.nico_health,
    })
}

/// Synchronous static-only loader for configuration tools such as
/// `render-nico-config`; the runtime uses `load_config_async`.
pub fn load_config(path: &str) -> Result<CollectorConfig, Box<dyn Error>> {
    let contents = std::fs::read_to_string(path)?;
    parse_config(&contents, path)
}

/// Reload credentials for an existing target without changing its configuration.
pub fn load_target_credentials(
    file: &Path,
    mac: &str,
    profile: Option<&str>,
) -> Result<(String, String), Box<dyn Error>> {
    let credentials = CredentialStore::load(file).map_err(|error| error as Box<dyn Error>)?;
    let resolved = credentials
        .resolve(mac.parse()?, profile)
        .map_err(|error| error as Box<dyn Error>)?;
    Ok((resolved.username, resolved.password))
}

/// Runtime loader: use async file I/O and preserve static configuration's
/// credentials-file-before-target-validation error precedence.
pub async fn load_config_async(path: &str) -> Result<CollectorConfig, Box<dyn Error>> {
    let contents = tokio::fs::read_to_string(path).await?;
    let raw = parse_raw_config(&contents, path)?;
    if !matches!(raw.endpoint_source, SourceSelection::Static) {
        let selected = prepare_config(raw, path)?.into_source()?;
        return selected
            .settings
            .resolve_from(selected.source.as_ref())
            .await;
    }
    require_static_targets(&raw, path)?;
    let parsed = prepare_config(raw, path)?;
    let credentials = CredentialStore::load_async(
        parsed
            .settings
            .credentials_file
            .as_deref()
            .ok_or("static targets require [credentials].file")?,
    )
    .await
    .map_err(|error| error as Box<dyn Error>)?;
    let config = parsed.into_static()?;
    let endpoints = config
        .source
        .discover()
        .await
        .map_err(|error| error as Box<dyn Error>)?;
    config
        .settings
        .resolve_endpoints(&endpoints, Some(&credentials))
}

pub(super) fn parse_config(contents: &str, path: &str) -> Result<CollectorConfig, Box<dyn Error>> {
    let parsed = parse_static_parts(contents, path)?;
    let credentials = CredentialStore::load(
        parsed
            .settings
            .credentials_file
            .as_deref()
            .ok_or("static targets require [credentials].file")?,
    )
    .map_err(|error| error as Box<dyn Error>)?;
    let config = parsed.into_static()?;
    config
        .settings
        .resolve_endpoints(config.source.endpoints(), Some(&credentials))
}

struct ParsedConfig {
    targets: Vec<StaticEndpointConfig>,
    settings: EndpointConfig,
    source: SourceSelection,
}

fn parse_static_parts(contents: &str, path: &str) -> Result<ParsedConfig, Box<dyn Error>> {
    let config = parse_raw_config(contents, path)?;
    require_static_targets(&config, path)?;
    prepare_config(config, path)
}

fn require_static_targets(config: &Config, path: &str) -> Result<(), Box<dyn Error>> {
    if !matches!(config.endpoint_source, SourceSelection::Static) {
        return Err("this configuration tool supports static targets only; use the collector or discover command for NICo REST".into());
    }
    if config.targets.is_empty() {
        return Err(format!("no BMC targets found in {path}; configure [[targets]]").into());
    }
    Ok(())
}

impl ParsedConfig {
    fn into_source(self) -> Result<SourceConfig, Box<dyn Error>> {
        match self.source {
            SourceSelection::Nico(config) => Ok(SourceConfig {
                source: Box::new(
                    NicoRestEndpointSource::new(config.discovery)
                        .map_err(|error| error as Box<dyn Error>)?,
                ),
                settings: self.settings,
            }),
            SourceSelection::Static => {
                if self.targets.is_empty() {
                    return Err("no BMC targets found; configure [[targets]] for the static endpoint source".into());
                }
                let config = self.into_static()?;
                Ok(SourceConfig {
                    source: Box::new(config.source),
                    settings: config.settings,
                })
            }
        }
    }

    fn into_static(self) -> Result<StaticConfig, Box<dyn Error>> {
        Ok(StaticConfig {
            source: StaticEndpointSource::from_config(self.targets, "targets")
                .map_err(|error| error as Box<dyn Error>)?,
            settings: self.settings,
        })
    }
}

fn parse_config_parts(contents: &str, path: &str) -> Result<ParsedConfig, Box<dyn Error>> {
    prepare_config(parse_raw_config(contents, path)?, path)
}

fn parse_raw_config(contents: &str, path: &str) -> Result<Config, Box<dyn Error>> {
    toml::from_str(contents).map_err(|error: toml::de::Error| {
        // Invalid input may contain secrets; never echo TOML input or value-bearing messages.
        let location = error
            .span()
            .and_then(|span| contents.get(..span.start))
            .map(|before| format!(" at line {}", before.matches('\n').count() + 1))
            .unwrap_or_default();
        // serde's missing-field message names only the field, never a value.
        let detail = error
            .message()
            .strip_prefix("missing field ")
            .map(|field| format!(": missing field {field}"))
            .unwrap_or_default();
        format!("invalid TOML config {path}{location}{detail}; expected static targets with [credentials].file or a NICo endpoint_source with [endpoint_source.oauth2] and [endpoint_source.bmc_proxy]").into()
    })
}

/// Whether labels must satisfy NICo's rules. Only static NICo rendering needs
/// them; the endpoint API and collection beside it leave labels to consumers.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LabelRules {
    Nico,
    Unchecked,
}

fn prepare_config(config: Config, path: &str) -> Result<ParsedConfig, Box<dyn Error>> {
    prepare_config_with(config, path, LabelRules::Nico)
}

fn prepare_config_with(
    mut config: Config,
    path: &str,
    rules: LabelRules,
) -> Result<ParsedConfig, Box<dyn Error>> {
    if matches!(config.endpoint_source, SourceSelection::Nico(_)) {
        if !config.targets.is_empty() {
            return Err("NICo REST endpoint_source cannot be combined with [[targets]]".into());
        }
        // Each discovered machine takes placement from its NICo site. A single
        // configured value would put every site in one group.
        if config.compute_zone.is_some() || config.node_group.is_some() {
            return Err("NICo REST endpoint_source takes compute_zone and node_group from NICo sites; remove the top-level compute_zone and node_group".into());
        }
    }
    match &config.endpoint_source {
        SourceSelection::Nico(_) => {
            if config.credentials.is_some() {
                return Err("NICo mode uses bmc_proxy mTLS; remove [credentials]".into());
            }
            if config.nico_health.is_some() {
                return Err(
                    "NICo mode uses the site's existing health service; remove [nico_health]"
                        .into(),
                );
            }
        }
        SourceSelection::Static => {
            if config.credentials.is_none() {
                return Err("static targets require [credentials].file".into());
            }
        }
    }
    let nico_health = config.nico_health.unwrap_or_default();
    nico_health.validate()?;
    if rules == LabelRules::Nico {
        validate_nico_labels("labels", &config.labels)?;
    }
    let defaults = EndpointDefaults {
        compute_zone: normalize_config_value("compute_zone", config.compute_zone)
            .map_err(|error| error as Box<dyn Error>)?,
        node_group: normalize_config_value("node_group", config.node_group)
            .map_err(|error| error as Box<dyn Error>)?,
        labels: config.labels,
    };
    let config_dir = Path::new(path).parent().unwrap_or_else(|| Path::new("."));
    let bmc_proxy = if let SourceSelection::Nico(source) = &mut config.endpoint_source {
        for path in [
            &mut source.discovery.oauth2.client_id_file,
            &mut source.discovery.oauth2.client_secret_file,
        ] {
            if path.as_os_str().is_empty() {
                return Err("OAuth2 client credential paths must not be empty".into());
            }
            *path = std::path::absolute(config_dir.join(&*path))?;
        }
        source.bmc_proxy.resolve_paths(config_dir)?;
        Some(source.bmc_proxy.clone())
    } else {
        None
    };
    // Keep symlinks intact so atomic credential-file replacement still works.
    let credentials_file = config
        .credentials
        .map(|credentials| credentials.resolve_path(config_dir))
        .transpose()?;
    Ok(ParsedConfig {
        targets: config.targets,
        source: config.endpoint_source,
        settings: EndpointConfig {
            credentials_file,
            bmc_proxy,
            nico_health,
            defaults,
        },
    })
}

fn require_endpoints(endpoints: &[Endpoint]) -> Result<(), Box<dyn Error>> {
    if endpoints.is_empty() {
        return Err("no BMC targets found in endpoint source".into());
    }
    Ok(())
}

// The single discovery-to-target boundary for every provider. Endpoints contain
// only raw/user labels; normalized fields and derived labels exist on Target.
fn resolve_endpoints(
    endpoints: &[Endpoint],
    credentials: Option<&CredentialStore>,
    defaults: &EndpointDefaults,
) -> Result<Vec<Target>, Box<dyn Error>> {
    resolve_endpoints_with(endpoints, credentials, defaults, LabelRules::Nico)
}

fn resolve_endpoints_with(
    endpoints: &[Endpoint],
    credentials: Option<&CredentialStore>,
    defaults: &EndpointDefaults,
    rules: LabelRules,
) -> Result<Vec<Target>, Box<dyn Error>> {
    require_endpoints(endpoints)?;
    let mut macs = HashSet::new();
    let mut targets = Vec::with_capacity(endpoints.len());
    for (index, endpoint) in endpoints.iter().enumerate() {
        let context = format!("targets[{index}]");
        let identity = format!("{context} (BMC {})", endpoint.mac);
        let (username, password) = if let Some(credentials) = credentials {
            let resolved = credentials
                .resolve(endpoint.mac, endpoint.credentials_profile.as_deref())
                .map_err(|error| format!("{identity}: {error}"))?;
            (resolved.username, resolved.password)
        } else {
            if endpoint.credentials_profile.is_some() {
                return Err(format!(
                    "{identity}: NICo proxy targets cannot specify credentials_profile"
                )
                .into());
            }
            (String::new(), String::new())
        };
        let (name, compute_zone, node_group) = defaults.effective(endpoint, &context)?;
        let mut labels = defaults.labels.clone();
        labels.extend(endpoint.labels.clone());
        if rules == LabelRules::Unchecked {
            if !macs.insert(endpoint.mac) {
                return Err(format!("{identity}: duplicates BMC MAC {}", endpoint.mac).into());
            }
            targets.push(Target {
                kind: endpoint.kind,
                name,
                compute_zone,
                node_group,
                ip: endpoint.ip,
                port: endpoint.port,
                mac: endpoint.mac,
                address: endpoint.address(),
                credentials_profile: endpoint.credentials_profile.clone(),
                username,
                password,
                labels,
            });
            continue;
        }
        validate_nico_labels(&format!("{context}.labels"), &labels)?;
        let internal_label_count = 1
            + usize::from(name.is_some())
            + usize::from(compute_zone.is_some())
            + usize::from(node_group.is_some());
        if labels.len() + internal_label_count > MAX_NICO_LABELS {
            return Err(format!(
                "{context}.labels supports at most {} user-defined NICo labels because {internal_label_count} labels are added internally",
                MAX_NICO_LABELS - internal_label_count
            ).into());
        }
        labels.insert(OOB_LABEL_NAME.into(), OOB_LABEL_VALUE.into());
        for (key, value) in [
            (MACHINE_NAME_LABEL_NAME, &name),
            (COMPUTE_ZONE_LABEL_NAME, &compute_zone),
            (NODE_GROUP_LABEL_NAME, &node_group),
        ] {
            if let Some(value) = value {
                labels.insert(key.into(), value.clone());
            }
        }
        if !macs.insert(endpoint.mac) {
            return Err(format!("{identity}: duplicates BMC MAC {}", endpoint.mac).into());
        }
        targets.push(Target {
            kind: endpoint.kind,
            name,
            compute_zone,
            node_group,
            ip: endpoint.ip,
            port: endpoint.port,
            mac: endpoint.mac,
            address: endpoint.address(),
            credentials_profile: endpoint.credentials_profile.clone(),
            username,
            password,
            labels,
        });
    }
    Ok(targets)
}

fn validate_nico_labels(
    context: &str,
    labels: &BTreeMap<String, String>,
) -> Result<(), Box<dyn Error>> {
    for (name, value) in labels {
        let mut chars = name.chars();
        let valid_start = chars
            .next()
            .is_some_and(|character| character.is_ascii_alphabetic() || character == '_');
        let valid_rest =
            chars.all(|character| character.is_ascii_alphanumeric() || character == '_');
        if !valid_start || !valid_rest {
            return Err(format!("{context} key {name:?} must match [a-zA-Z_][a-zA-Z0-9_]*").into());
        }
        if RESERVED_NICO_LABELS.contains(&name.as_str()) {
            return Err(format!("{context} key {name:?} is reserved by NICo").into());
        }
        if value.len() > MAX_NICO_LABEL_VALUE_BYTES {
            return Err(format!(
                "{context} value for {name:?} exceeds {MAX_NICO_LABEL_VALUE_BYTES} bytes"
            )
            .into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_static_config(contents: &str, path: &str) -> Result<StaticConfig, Box<dyn Error>> {
        parse_static_parts(contents, path)?.into_static()
    }

    #[tokio::test]
    async fn served_endpoints_merge_shared_labels_and_skip_only_invalid_placement() {
        let path = write_test_config(
            "served-endpoint-labels",
            r#"
            compute_zone = "zone-default"
            labels = { site = "shared", owner = "default-owner" }
            [[targets]]
            name = "node-01"
            ip = "192.0.2.1"
            mac = "00:11:22:33:44:55"
            labels = { owner = "target-owner", "rack-id" = "r1" }
            [[targets]]
            ip = "192.0.2.2"
            mac = "00:11:22:33:44:66"
            name = " "
        "#,
        );
        let _cleanup = TestFileCleanup(path.clone());
        let selected = load_provider_source_config(path.to_str().unwrap())
            .await
            .unwrap();
        let served = selected.discover_endpoints().await.unwrap();
        assert_eq!(served.len(), 1);
        assert_eq!(served[0].name.as_deref(), Some("node-01"));
        assert_eq!(served[0].compute_zone.as_deref(), Some("zone-default"));
        assert_eq!(
            served[0].labels,
            BTreeMap::from([
                ("owner".into(), "target-owner".into()),
                ("rack-id".into(), "r1".into()),
                ("site".into(), "shared".into()),
            ])
        );
    }

    #[tokio::test]
    async fn provider_loaders_leave_label_rules_to_consumers() {
        let path = write_test_config(
            "provider-label-rules",
            r#"
            labels = { "rack-id" = "shared", site = "s1" }
            [[targets]]
            ip = "192.0.2.1"
            mac = "00:11:22:33:44:55"
            credentials_profile = "bmc"
            labels = { "rack-id" = "target" }
            [[targets]]
            ip = "192.0.2.2"
            mac = "00:11:22:33:44:66"
            credentials_profile = "bmc"
        "#,
        );
        let _cleanup = TestFileCleanup(path.clone());
        let path = path.to_str().unwrap();
        assert!(
            load_source_config(path).await.is_err(),
            "NICo rendering keeps its label rules"
        );
        let served = load_provider_source_config(path)
            .await
            .unwrap()
            .discover_endpoints()
            .await
            .unwrap();
        assert_eq!(served[0].labels["rack-id"], "target");
        assert_eq!(served[1].labels["rack-id"], "shared");
        let collection = load_provider_collection_config(path).await.unwrap();
        assert_eq!(collection.targets.len(), 2);
    }

    #[tokio::test]
    async fn health_collection_skips_bad_names_and_reserves_duplicate_keys_only_after_resolution() {
        let path = write_test_config(
            "health-invalid-records",
            r#"
            [[targets]]
            ip = "192.0.2.1"
            mac = "00:11:22:33:44:55"
            credentials_profile = "bmc"
            [[targets]]
            ip = "192.0.2.1"
            mac = "00:11:22:33:44:66"
            credentials_profile = "bmc"
            [[targets]]
            ip = "192.0.2.2"
            mac = "00:11:22:33:44:66"
            credentials_profile = "missing"
            [[targets]]
            ip = "192.0.2.3"
            mac = "00:11:22:33:44:66"
            credentials_profile = "bmc"
            [[targets]]
            ip = "192.0.2.2"
            mac = "00:11:22:33:44:77"
            credentials_profile = "bmc"
            [[targets]]
            ip = "192.0.2.4"
            mac = "00:11:22:33:44:88"
            credentials_profile = "bmc"
            name = " "
        "#,
        );
        let _cleanup = TestFileCleanup(path.clone());
        let selected = load_provider_source_config(path.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(selected.discover_endpoints().await.unwrap().len(), 5);
        let config = load_provider_collection_config(path.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(
            config
                .targets
                .iter()
                .map(|target| target.ip.to_string())
                .collect::<Vec<_>>(),
            ["192.0.2.1", "192.0.2.3", "192.0.2.2"]
        );
    }

    #[test]
    fn parses_target_kinds() {
        let config = parse_test_config(
            r#"
            [[targets]]
            ip = "10.0.0.1"
            mac = "02:00:0a:00:00:01"
            credentials_profile = "bmc"

            [[targets]]
            kind = "compute"
            ip = "10.0.0.2"
            mac = "02:00:0a:00:00:02"
            credentials_profile = "bmc"

            [[targets]]
            kind = "nvswitch"
            ip = "10.0.0.3"
            mac = "02:00:0a:00:00:03"
            credentials_profile = "bmc"

            [[targets]]
            kind = "power_shelf"
            ip = "10.0.0.4"
            mac = "02:00:0a:00:00:04"
            credentials_profile = "bmc"
            "#,
            "test.toml",
        )
        .expect("config");

        assert_eq!(
            config
                .targets
                .iter()
                .map(|target| target.kind)
                .collect::<Vec<_>>(),
            vec![
                TargetKind::Unknown,
                TargetKind::Compute,
                TargetKind::NvSwitch,
                TargetKind::PowerShelf,
            ]
        );
    }

    #[test]
    fn omitted_target_kind_defaults_to_unknown() {
        let config = parse_test_config(
            r#"
            [[targets]]
            ip = "10.0.0.1"
            mac = "02:00:0a:00:00:01"
            credentials_profile = "bmc"
            "#,
            "test.toml",
        )
        .expect("target kind should be optional");
        assert_eq!(config.targets[0].kind, TargetKind::Unknown);
    }

    #[test]
    fn applies_shared_placement_and_target_label_overrides() {
        let path = write_test_config(
            "valid",
            r#"
            compute_zone = "us-west-dc1"
            node_group = "gb200-training"

            [labels]
            site = "shared"

            [[targets]]
            name = "node-01"
            compute_zone = "us-west-dc2"
            ip = "10.0.0.1"
            port = 8443
            mac = "00:11:22:33:44:55"
            credentials_profile = "bmc"
            labels = { site = "dev", environment = "development" }

            [[targets]]
            ip = "2001:db8::1"
            mac = "00:11:22:33:44:66"
            credentials_profile = "bmc"
            "#,
        );

        let config = load_config(path.to_str().expect("path")).expect("config");

        assert_eq!(config.targets.len(), 2);
        assert_eq!(config.targets[0].name.as_deref(), Some("node-01"));
        assert_eq!(
            config.targets[0].compute_zone.as_deref(),
            Some("us-west-dc2")
        );
        assert_eq!(
            config.targets[0].node_group.as_deref(),
            Some("gb200-training")
        );
        assert_eq!(config.targets[0].mac.to_string(), "00:11:22:33:44:55");
        assert_eq!(config.targets[0].address, "10.0.0.1:8443");
        assert_eq!(
            config.targets[0].labels.get("oob"),
            Some(&"true".to_string())
        );
        assert_eq!(
            config.targets[0].labels.get("site"),
            Some(&"dev".to_string())
        );
        assert_eq!(
            config.targets[0].labels.get("environment"),
            Some(&"development".to_string())
        );
        assert_eq!(
            config.targets[0].labels.get("machine_name"),
            Some(&"node-01".to_string())
        );
        assert_eq!(
            config.targets[0].labels.get("compute_zone"),
            Some(&"us-west-dc2".to_string())
        );
        assert_eq!(config.targets[1].mac.to_string(), "00:11:22:33:44:66");
        assert_eq!(config.targets[1].address, "[2001:db8::1]");
        assert_eq!(
            config.targets[1].compute_zone.as_deref(),
            Some("us-west-dc1")
        );
        assert_eq!(
            config.targets[1].node_group.as_deref(),
            Some("gb200-training")
        );
        assert_eq!(
            config.targets[1].labels.get("oob"),
            Some(&"true".to_string())
        );
        assert_eq!(
            config.targets[1].labels.get("site"),
            Some(&"shared".to_string())
        );
        assert_eq!(
            config.targets[1].labels.get("node_group"),
            Some(&"gb200-training".to_string())
        );
    }

    #[test]
    fn reports_missing_target_fields_by_name_and_line() {
        for (field, entry) in [
            ("mac", r#"ip = "10.0.0.10""#),
            ("mac", r#"ip = "2001:db8::102:304""#),
            ("ip", r#"mac = "00:11:22:33:44:55""#),
        ] {
            for prefix in [
                "",
                "[[targets]]\nip = \"192.0.2.1\"\nmac = \"00:11:22:33:44:66\"\n\n",
            ] {
                let input =
                    format!("{prefix}[[targets]]\n{entry}\ncredentials_profile = \"bmc\"\n");
                let error = parse_test_config(&input, "test.toml")
                    .expect_err("required field")
                    .to_string();
                assert!(
                    error.contains(&format!("missing field `{field}`")),
                    "{error}"
                );
                let line = prefix.matches('\n').count() + 1;
                assert!(error.contains(&format!(" at line {line}:")), "{error}");
            }
        }
    }

    #[test]
    fn parses_mac_formats_to_the_same_bytes_and_uppercase_text() {
        for mac in [
            "AA:BB:CC:DD:EE:FF",
            " aa-bb-cc-dd-ee-ff ",
            "aabbccddeeff",
            "AaBbCcDdEeFf",
        ] {
            let input = format!(
                r#"
                [[targets]]
                ip = "10.0.0.10"
                mac = "{mac}"
                credentials_profile = "bmc"
                "#
            );
            let config = parse_test_config(&input, "test.toml").expect("valid MAC");
            assert_eq!(
                config.targets[0].mac.bytes(),
                [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]
            );
            assert_eq!(config.targets[0].mac.to_string(), "AA:BB:CC:DD:EE:FF");
        }
    }

    #[test]
    fn rejects_invalid_macs_with_entry_context() {
        for mac in [
            "",
            "aa:bb:cc:dd:ee",
            "aa:bb:cc:dd:ee:ff:00",
            "gg:bb:cc:dd:ee:ff",
            "not-a-mac",
        ] {
            let input = format!(
                r#"
                [[targets]]
                ip = "10.0.0.10"
                mac = "{mac}"
                credentials_profile = "bmc"
                "#
            );
            let error = parse_test_config(&input, "test.toml").expect_err("invalid MAC");
            assert!(error.to_string().contains("targets[0].mac"), "{error}");
        }
    }

    #[test]
    fn mac_validation_checks_syntax_only() {
        for mac in [
            "00:00:00:00:00:00",
            "FF:FF:FF:FF:FF:FF",
            "01:00:5E:00:00:01",
        ] {
            let input = format!(
                r#"
                [[targets]]
                ip = "10.0.0.10"
                mac = "{mac}"
                credentials_profile = "bmc"
                "#
            );
            assert!(parse_test_config(&input, "test.toml").is_ok(), "{mac}");
        }
    }

    #[test]
    fn explicit_mac_is_formatted_and_blank_mac_is_rejected() {
        let explicit = parse_test_config(
            r#"
            [[targets]]
            ip = "10.0.0.10"
            mac = " AA-BB-CC-DD-EE-FF "
            credentials_profile = "bmc"
            "#,
            "test.toml",
        )
        .expect("config");
        assert_eq!(explicit.targets[0].mac.to_string(), "AA:BB:CC:DD:EE:FF");

        let error = parse_test_config(
            r#"
            [[targets]]
            ip = "10.0.0.10"
            mac = " "
            credentials_profile = "bmc"
            "#,
            "test.toml",
        )
        .expect_err("blank MAC should fail")
        .to_string();
        assert!(error.contains("mac cannot be blank"));
    }

    #[test]
    fn trims_named_fields_and_rejects_blank_values() {
        let config = parse_test_config(
            r#"
            compute_zone = "  us-west-dc1  "
            node_group = "  shared-group  "

            [[targets]]
            name = "  node-01  "
            node_group = "  gb200-training  "
            ip = "10.0.0.10"
            mac = "02:00:0a:00:00:0a"
            credentials_profile = "bmc"
            "#,
            "test.toml",
        )
        .expect("config");
        assert_eq!(config.targets[0].name.as_deref(), Some("node-01"));
        assert_eq!(
            config.targets[0].compute_zone.as_deref(),
            Some("us-west-dc1")
        );
        assert_eq!(
            config.targets[0].node_group.as_deref(),
            Some("gb200-training")
        );
        assert_eq!(
            config.targets[0]
                .labels
                .get("machine_name")
                .map(String::as_str),
            Some("node-01")
        );

        let error = parse_test_config(
            r#"
            [[targets]]
            name = "   "
            ip = "10.0.0.10"
            mac = "02:00:0a:00:00:0a"
            credentials_profile = "bmc"
            "#,
            "test.toml",
        )
        .expect_err("blank name should fail")
        .to_string();
        assert!(error.contains("name cannot be blank"));

        for field in ["compute_zone", "node_group"] {
            let error = parse_test_config(
                &format!(
                    r#"
                    {field} = "   "

                    [[targets]]
                    ip = "10.0.0.10"
                    mac = "02:00:0a:00:00:0a"
                    credentials_profile = "bmc"
                    "#
                ),
                "test.toml",
            )
            .expect_err("blank placement should fail")
            .to_string();
            assert!(error.contains(&format!("{field} cannot be blank")));
        }
    }

    #[test]
    fn repository_oob_config_example_is_valid() {
        let nico = parse_config_parts(
            include_str!("../../../../config.nico.example.toml"),
            "config.nico.example.toml",
        )
        .expect("local NICo proxy config example");
        assert!(nico.settings.credentials_file.is_none());
        assert!(nico.settings.bmc_proxy.is_some());
        assert!(nico.into_source().is_ok());
        let credentials = write_credential(
            "example-json",
            include_str!("../../../../credentials.example.json"),
        );
        let contents = include_str!("../../../../config.example.toml").replace(
            "/run/secrets/bmc/credentials.json",
            credentials.to_str().unwrap(),
        );
        let config = parse_config(&contents, "config.example.toml").expect("OOB config example");

        assert_eq!(config.targets.len(), 3);
        assert_eq!(config.targets[0].kind, TargetKind::Compute);
        assert_eq!(config.targets[0].name.as_deref(), Some("node-01"));
        assert_eq!(
            config.targets[0].compute_zone.as_deref(),
            Some("us-west-dc1")
        );
        assert_eq!(
            config.targets[0].node_group.as_deref(),
            Some("gb200-training")
        );
        assert_eq!(config.targets[0].mac.to_string(), "AA:BB:CC:DD:EE:FF");
        assert_eq!(
            config.targets[0].labels.get("compute_zone"),
            Some(&"us-west-dc1".to_string())
        );
        assert_eq!(
            config.targets[0].labels.get("node_group"),
            Some(&"gb200-training".to_string())
        );
        assert_eq!(config.targets[1].kind, TargetKind::NvSwitch);
        assert_eq!(config.targets[1].name.as_deref(), Some("switch-tray-01"));
        assert_eq!(config.targets[1].mac.to_string(), "02:00:0A:00:00:0B");
        assert_eq!(config.targets[1].username, "switch-admin");
        assert_eq!(config.targets[2].kind, TargetKind::PowerShelf);
        assert_eq!(config.targets[2].name.as_deref(), Some("power-shelf-01"));
        assert_eq!(config.targets[2].mac.to_string(), "02:00:0A:00:00:0C");
        assert_eq!(config.targets[1].password, "replace-with-target-password");
        std::fs::remove_file(credentials).unwrap();
    }

    #[test]
    fn rejects_empty_target_list() {
        let path = write_test_config("empty", "targets = []");

        let error = load_config(path.to_str().expect("path"))
            .expect_err("empty config should fail")
            .to_string();

        assert!(error.contains("[[targets]]"));
    }

    #[test]
    fn rejects_duplicate_macs_across_formats() {
        for second_mac in ["aa:bb:cc:dd:ee:ff", "AA-BB-CC-DD-EE-FF", "aabbccddeeff"] {
            let input = format!(
                r#"
                [[targets]]
                ip = "10.0.0.1"
                mac = "AA:BB:CC:DD:EE:FF"
                credentials_profile = "bmc"

                [[targets]]
                ip = "10.0.0.2"
                mac = "{second_mac}"
                credentials_profile = "bmc"
                "#
            );
            let error = parse_test_config(&input, "test.toml").expect_err("duplicate MAC");
            assert!(error.to_string().contains("duplicates BMC MAC"), "{error}");
            assert!(error.to_string().contains("targets[1]"), "{error}");
        }
    }

    #[test]
    fn loading_config_keeps_original_mac_text() {
        let path = write_test_config(
            "mac-original-text",
            r#"
            [[targets]]
            ip = "10.0.0.1"
            mac = "aabbccddeeff"
            credentials_profile = "bmc"
            "#,
        );
        let original = std::fs::read_to_string(&path).expect("original config");
        let config = load_config(path.to_str().unwrap()).expect("config");
        assert_eq!(config.targets[0].mac.to_string(), "AA:BB:CC:DD:EE:FF");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::remove_file(path).expect("remove config");
    }

    #[test]
    fn rejects_unknown_fields() {
        let path = write_test_config(
            "unknown",
            r#"
            unexpected = true

            [[targets]]
            ip = "10.0.0.1"
            mac = "00:11:22:33:44:55"
            credentials_profile = "bmc"
            "#,
        );

        let error = load_config(path.to_str().expect("path"))
            .expect_err("unknown field should fail")
            .to_string();

        assert!(error.contains("invalid TOML config"));
    }

    #[test]
    fn rejects_labels_that_override_internal_labels() {
        for label in [
            "compute_zone",
            "gpu_chassis_serial",
            "gpu_model",
            "gpu_serial",
            "gpu_uuid",
            "machine_name",
            "node_group",
            "oob",
            "system_uuid",
        ] {
            let error = parse_test_config(
                &format!(
                    r#"
                    labels = {{ {label} = "override" }}

                    [[targets]]
                    ip = "10.0.0.1"
                    mac = "00:11:22:33:44:55"
                    credentials_profile = "bmc"
                    "#
                ),
                "test.toml",
            )
            .expect_err("reserved label should fail")
            .to_string();

            assert!(error.contains(label));
        }
    }
    #[test]
    fn shared_json_credentials_follow_nico_profile_and_mac_precedence() {
        let path = write_credential(
            "shared-json-precedence",
            r#"{
            "profiles": {
                "bmc": {"username":"admin","password":"shared"},
                "switch": {"username":"switch-admin","password":"switch-pass"}
            },
            "overrides": {
                "aa:bb:cc:dd:ee:01": {"password":"individual"},
                "aa:bb:cc:dd:ee:02": {"username":"standalone"},
                "aa:bb:cc:dd:ee:03": {"password":""},
                "aa:bb:cc:dd:ee:04": {"username":null,"password":null},
                "aa:bb:cc:dd:ee:05": {"username":""},
                "aa:bb:cc:dd:ee:06": {"username":"node-admin","password":"node-pass"}
            }
        }"#,
        );
        for (mac, profile, username, password) in [
            (
                "AA:BB:CC:DD:EE:00",
                Some("switch"),
                "switch-admin",
                "switch-pass",
            ),
            ("AA:BB:CC:DD:EE:01", Some("bmc"), "admin", "individual"),
            ("AA:BB:CC:DD:EE:02", None, "standalone", ""),
            ("AA:BB:CC:DD:EE:02", Some("bmc"), "standalone", "shared"),
            ("AA:BB:CC:DD:EE:03", Some("bmc"), "admin", ""),
            ("AA:BB:CC:DD:EE:04", Some("bmc"), "admin", "shared"),
            ("AA:BB:CC:DD:EE:05", Some("bmc"), "", "shared"),
            ("AA:BB:CC:DD:EE:06", Some("bmc"), "node-admin", "node-pass"),
            ("AA:BB:CC:DD:EE:06", None, "node-admin", "node-pass"),
        ] {
            let profile = profile
                .map(|name| format!("credentials_profile = {name:?}"))
                .unwrap_or_default();
            let config = parse_config(
                &format!(
                    r#"
                [credentials]
                file = {:?}
                [[targets]]
                ip = "192.0.2.1"
                mac = {mac:?}
                {profile}
            "#,
                    path.to_str().unwrap()
                ),
                "test.toml",
            )
            .expect("shared JSON config");
            assert_eq!(config.targets[0].username, username);
            assert_eq!(config.targets[0].password, password);
            assert!(!format!("{:?}", config.targets[0]).contains("individual"));
        }
        for (profile, expected) in [
            ("", "no username configured"),
            (
                "credentials_profile = 'missing'",
                "unknown credentials_profile",
            ),
        ] {
            let error = parse_config(
                &format!(
                    r#"
                [credentials]
                file = {:?}
                [[targets]]
                ip = "192.0.2.1"
                mac = "AA:BB:CC:DD:EE:00"
                {profile}
            "#,
                    path.to_str().unwrap()
                ),
                "test.toml",
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains(expected), "{error}");
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn shared_json_credentials_reject_invalid_snapshots_without_leaking_values() {
        let path = write_credential("shared-json-invalid", "{}");
        for input in [
            r#"{"profiles":{"bmc":{"password":["sensitive-value"]}}}"#,
            r#"{"profiles":{"bmc":{"pasword":"sensitive-value"}}}"#,
            r#"{"overrides":{"sensitive-value":{"password":"sensitive-value"}}}"#,
            r#"{"overrides":{"AA:BB:CC:DD:EE:FF":{},"aa:bb:cc:dd:ee:ff":{}}}"#,
            r#"{"profiles":{"bmc":{"password":"sensitive-value"}}"#,
            r#"{"unexpected":"sensitive-value"}"#,
        ] {
            std::fs::write(&path, input).unwrap();
            let error = CredentialStore::load(&path)
                .err()
                .expect("invalid snapshot");
            assert!(!error.to_string().contains("sensitive-value"));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn shared_json_credentials_reload_atomic_replacements_and_relative_paths() {
        let path = write_credential(
            "shared-json-rotation",
            r#"{"profiles":{"bmc":{"username":"admin","password":"first"}}}"#,
        );
        let config = write_config(
            "shared-json-rotation",
            &format!(
                r#"
            [credentials]
            file = {:?}
            [[targets]]
            ip = "192.0.2.1"
            mac = "00:11:22:33:44:55"
            credentials_profile = "bmc"
        "#,
                path.file_name().unwrap().to_str().unwrap()
            ),
        );
        assert_eq!(
            load_config(config.to_str().unwrap()).unwrap().targets[0].password,
            "first"
        );
        let replacement = path.with_extension("next");
        std::fs::write(
            &replacement,
            r#"{"profiles":{"bmc":{"username":"admin","password":"second"}}}"#,
        )
        .unwrap();
        std::fs::rename(replacement, &path).unwrap();
        assert_eq!(
            load_config(config.to_str().unwrap()).unwrap().targets[0].password,
            "second"
        );
        std::fs::remove_file(config).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn credential_refresh_keeps_profile_and_mac_override_precedence() {
        let file = write_credential(
            "refresh-credentials",
            r#"{"profiles":{"bmc":{"username":"old","password":"old"}}}"#,
        );
        assert_eq!(
            load_target_credentials(&file, "00:11:22:33:44:55", Some("bmc")).unwrap(),
            ("old".into(), "old".into())
        );
        let replacement = file.with_extension("next");
        std::fs::write(
            &replacement,
            r#"{
            "profiles":{"bmc":{"username":"new","password":"shared"}},
            "overrides":{"00:11:22:33:44:55":{"password":"individual"}}
        }"#,
        )
        .unwrap();
        std::fs::rename(replacement, &file).unwrap();
        assert_eq!(
            load_target_credentials(&file, "00:11:22:33:44:55", Some("bmc")).unwrap(),
            ("new".into(), "individual".into())
        );
        std::fs::write(
            &file,
            r#"{"profiles":{"bmc":{"password":["private-value"]}}}"#,
        )
        .unwrap();
        let error = load_target_credentials(&file, "00:11:22:33:44:55", Some("bmc")).unwrap_err();
        assert!(!error.to_string().contains("private-value"));
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn requires_secret_file_and_rejects_unsupported_config_fields() {
        for field in ["username", "password", "username_file", "password_file"] {
            let input = format!(
                "[credentials]\nfile = 'unused.json'\n[[targets]]\nip = '192.0.2.1'\nmac = '00:11:22:33:44:55'\n{field} = 'sensitive-value'"
            );
            let error = parse_config(&input, "test.toml").unwrap_err().to_string();
            assert!(error.contains("invalid TOML config"), "{error}");
            assert!(!error.contains("sensitive-value"));
        }
        for input in [
            "[credentials]\nfile = 'unused.json'\nusername_file = 'sensitive-value'\npassword_file = 'sensitive-value'",
            "[credentials]\nfile = 'unused.json'\n[[machines]]\nip = '192.0.2.1'\nmac = '00:11:22:33:44:55'",
        ] {
            let error = parse_config(input, "test.toml").unwrap_err().to_string();
            assert!(error.contains("invalid TOML config"), "{error}");
            assert!(!error.contains("sensitive-value"));
        }
        let input = "[credentials]\nfile = 'missing-secret-file.json'\n[[targets]]\nip = '192.0.2.1'\nmac = '00:11:22:33:44:55'";
        assert!(
            parse_config(input, "test.toml")
                .unwrap_err()
                .to_string()
                .contains("failed to read credentials.file")
        );
    }

    #[tokio::test]
    async fn static_source_preserves_resolved_configuration() {
        let contents = with_test_credentials(
            r#"
            compute_zone = "zone"
            node_group = "group"
            labels = { site = "example" }
            [[targets]]
            kind = "compute"
            name = "host"
            ip = "2001:db8::1"
            port = 8443
            mac = "aa:bb:cc:dd:ee:01"
            credentials_profile = "bmc"
            [[targets]]
            kind = "nvswitch"
            ip = "192.0.2.2"
            mac = "aa:bb:cc:dd:ee:02"
            credentials_profile = "bmc"
            node_group = "switches"
            "#,
        );
        let expected = parse_config(&contents, "config.toml").unwrap();
        let config = parse_static_config(&contents, "config.toml").unwrap();
        let actual = config.settings.resolve_from(&config.source).await.unwrap();
        assert_eq!(actual.credentials_file, expected.credentials_file);
        assert_eq!(actual.targets.len(), expected.targets.len());
        for (actual, expected) in actual.targets.iter().zip(&expected.targets) {
            assert_eq!(actual.kind, expected.kind);
            assert_eq!(actual.name, expected.name);
            assert_eq!(actual.compute_zone, expected.compute_zone);
            assert_eq!(actual.node_group, expected.node_group);
            assert_eq!(actual.ip, expected.ip);
            assert_eq!(actual.port, expected.port);
            assert_eq!(actual.mac, expected.mac);
            assert_eq!(actual.address, expected.address);
            assert_eq!(actual.labels, expected.labels);
            assert_eq!(actual.credentials_profile, expected.credentials_profile);
            assert_eq!(actual.username, expected.username);
            assert_eq!(actual.password, expected.password);
        }
    }

    #[tokio::test]
    async fn discovery_precedes_credentials_and_source_errors_abort_resolution() {
        struct FailedSource;
        #[async_trait::async_trait]
        impl EndpointSource for FailedSource {
            async fn discover(
                &self,
            ) -> Result<endpoint_provider::EndpointSnapshot, endpoint_provider::EndpointSourceError>
            {
                Err("discovery unavailable".into())
            }
        }

        let contents = "[credentials]\nfile = 'unavailable-credentials.json'\n[[targets]]\nip = '192.0.2.1'\nmac = '00:11:22:33:44:55'";
        let config = parse_static_config(contents, "config.toml").unwrap();
        let source: &dyn EndpointSource = &config.source;
        let mut first = source.discover().await.unwrap();
        let second = source.discover().await.unwrap();
        assert!(std::sync::Arc::ptr_eq(&first, &second));
        std::sync::Arc::make_mut(&mut first)[0].name = Some("changed".into());
        assert!(source.discover().await.unwrap()[0].name.is_none());
        let error = config
            .settings
            .resolve_from(&FailedSource)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "discovery unavailable");
        assert!(
            config
                .settings
                .resolve_from(&config.source)
                .await
                .unwrap_err()
                .to_string()
                .contains("failed to read credentials.file")
        );
    }

    #[tokio::test]
    async fn provider_listing_uses_shared_credential_overrides_and_duplicate_validation() {
        let file = write_credential(
            "endpoint-provider",
            r#"{"profiles":{"bmc":{"username":"shared","password":"shared"}},"overrides":{"00:11:22:33:44:66":{"password":"individual"}}}"#,
        );
        let _cleanup = TestFileCleanup(file.clone());
        let input = format!(
            "[credentials]\nfile = {:?}\n[[targets]]\nip = '192.0.2.1'\nmac = '00:11:22:33:44:55'\ncredentials_profile = 'bmc'",
            file.to_str().unwrap()
        );
        let config = parse_static_config(&input, "config.toml").unwrap();
        let mut endpoint = config.source.endpoints()[0].clone();
        endpoint.mac = "00:11:22:33:44:66".parse().unwrap();
        endpoint.ip = "192.0.2.2".parse().unwrap();
        let provider = StaticEndpointSource::new(vec![endpoint.clone()]);
        let resolved = config.settings.resolve_from(&provider).await.unwrap();
        assert_eq!(resolved.targets.len(), 1);
        assert_eq!(resolved.targets[0].ip, endpoint.ip);
        assert_eq!(resolved.targets[0].username, "shared");
        assert_eq!(resolved.targets[0].password, "individual");
        let duplicate = StaticEndpointSource::new(vec![endpoint.clone(), endpoint]);
        assert!(
            config
                .settings
                .resolve_from(&duplicate)
                .await
                .unwrap_err()
                .to_string()
                .contains("duplicates BMC MAC")
        );
    }

    // This intentionally implements the interface independently of the static
    // adapter so provider tests exercise the shared boundary, not TOML mapping.
    struct ProviderSource(endpoint_provider::EndpointSnapshot);

    #[async_trait::async_trait]
    impl EndpointSource for ProviderSource {
        async fn discover(
            &self,
        ) -> Result<endpoint_provider::EndpointSnapshot, endpoint_provider::EndpointSourceError>
        {
            Ok(self.0.clone())
        }
    }

    fn provider_endpoint() -> Endpoint {
        Endpoint {
            kind: TargetKind::Compute,
            name: Some("original".into()),
            compute_zone: Some("original-zone".into()),
            node_group: Some("original-group".into()),
            ip: "192.0.2.1".parse().unwrap(),
            port: None,
            mac: "00:11:22:33:44:55".parse().unwrap(),
            credentials_profile: Some("bmc".into()),
            labels: BTreeMap::from([("rack".into(), "rack-1".into())]),
        }
    }

    #[tokio::test]
    async fn discover_output_normalizes_like_collection() {
        let target = "[[targets]]\nip='192.0.2.1'\nmac='00:11:22:33:44:55'\ncredentials_profile='bmc'\nname=' host-a '\n";
        let contents = with_test_credentials(&format!("{target}compute_zone=' zone-a '\n"));
        let selected = parse_config_parts(&contents, "config.toml")
            .unwrap()
            .into_source()
            .unwrap();
        let discovered = selected.discover().await.unwrap();
        let resolved = selected
            .settings
            .resolve_from(selected.source.as_ref())
            .await
            .unwrap();
        let target = &resolved.targets[0];
        assert_eq!(discovered[0].name.as_deref(), Some("host-a"));
        assert_eq!(discovered[0].compute_zone.as_deref(), Some("zone-a"));
        assert_eq!(discovered[0].name, target.name);
        assert_eq!(discovered[0].compute_zone, target.compute_zone);
        // A blank value fails both paths the same way instead of only collection.
        let blank = with_test_credentials(
            "[[targets]]\nip='192.0.2.1'\nmac='00:11:22:33:44:55'\ncredentials_profile='bmc'\nnode_group='  '\n",
        );
        let selected = parse_config_parts(&blank, "config.toml")
            .unwrap()
            .into_source()
            .unwrap();
        let discover_error = selected.discover().await.unwrap_err().to_string();
        let collection_error = selected
            .settings
            .resolve_from(selected.source.as_ref())
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(discover_error, "targets[0].node_group cannot be blank");
        assert_eq!(collection_error, discover_error);
    }

    #[tokio::test]
    async fn provider_placement_is_used_as_is_and_gaps_stay_unset() {
        // NICo configuration has no defaults, so a site value passes through and
        // a missing one stays unset instead of being filled.
        let settings = parse_config_parts(&with_test_credentials(""), "config.toml")
            .unwrap()
            .settings;
        let mut placed = provider_endpoint();
        placed.compute_zone = Some(" site-zone ".into());
        placed.node_group = Some("site-group".into());
        let mut unplaced = provider_endpoint();
        unplaced.mac = "00:11:22:33:44:66".parse().unwrap();
        unplaced.ip = "192.0.2.2".parse().unwrap();
        unplaced.compute_zone = None;
        unplaced.node_group = None;
        let selected = SourceConfig {
            source: Box::new(ProviderSource(vec![placed, unplaced].into())),
            settings,
        };
        let expected = [(Some("site-zone"), Some("site-group")), (None, None)];
        // Collection and the discover command agree on effective placement.
        let resolved = selected
            .settings
            .resolve_from(selected.source.as_ref())
            .await
            .unwrap();
        let discovered = selected.discover().await.unwrap();
        for (index, expected) in expected.into_iter().enumerate() {
            let target = &resolved.targets[index];
            assert_eq!(
                (target.compute_zone.as_deref(), target.node_group.as_deref()),
                expected
            );
            assert_eq!(
                (
                    discovered[index].compute_zone.as_deref(),
                    discovered[index].node_group.as_deref()
                ),
                expected
            );
        }
    }

    #[tokio::test]
    async fn newly_discovered_macs_resolve_through_the_shared_profile_with_overrides_preserved() {
        let credentials_path = write_credential(
            "newly-discovered-profile",
            r#"{
            "profiles":{"bmc":{"username":"fixture-user","password":"fixture-password"}},
            "overrides":{"00:11:22:33:44:55":{"username":"override-user"}}
        }"#,
        );
        let _cleanup = TestFileCleanup(credentials_path.clone());
        let contents = format!(
            "[credentials]\nfile={:?}",
            credentials_path.to_str().unwrap()
        );
        let config = parse_config_parts(&contents, "config.toml")
            .unwrap()
            .settings;
        let existing = provider_endpoint();
        let mut newly_discovered = existing.clone();
        newly_discovered.mac = "00:11:22:33:44:56".parse().unwrap();
        newly_discovered.ip = "192.0.2.2".parse().unwrap();
        let resolved = config
            .resolve_from(&ProviderSource(vec![existing, newly_discovered].into()))
            .await
            .unwrap();
        assert_eq!(resolved.targets.len(), 2);
        assert_eq!(resolved.targets[0].username, "override-user");
        assert_eq!(resolved.targets[1].username, "fixture-user");
        assert_eq!(resolved.targets[1].password, "fixture-password");
    }

    #[tokio::test]
    async fn provider_only_config_applies_shared_settings_and_finalization() {
        let contents = with_test_credentials(
            r#"
            compute_zone = "default-zone"
            node_group = "default-group"
            labels = { site = "shared", facility = "dc1" }
            [nico_health]
            sensor_fetch_interval_seconds = 120
            "#,
        );
        let path = write_config("provider-only", &contents);
        let _cleanup = TestFileCleanup(path.clone());
        let path = path.to_str().unwrap();
        // Shared settings load with no [[targets]]; the static tools still need them.
        let config = parse_config_parts(&contents, path).unwrap().settings;
        assert!(config.credentials_file.as_ref().unwrap().is_absolute());
        assert!(
            load_config(path)
                .unwrap_err()
                .to_string()
                .contains("no BMC targets")
        );
        let original = provider_endpoint();
        assert!(!original.labels.contains_key("oob"));
        assert!(!original.labels.contains_key("machine_name"));
        let mut endpoint = original.clone();
        endpoint.name = Some(" new-name ".into());
        endpoint.compute_zone = Some(" new-zone ".into());
        endpoint.node_group = None;
        endpoint.labels.insert("site".into(), "provider".into());
        let source = ProviderSource(vec![endpoint.clone()].into());
        let resolved = config.resolve_from(&source).await.unwrap();
        assert_eq!(
            resolved
                .nico_health
                .sensor_fetch_interval_seconds
                .unwrap()
                .get(),
            120
        );
        let target = &resolved.targets[0];
        assert_eq!(target.name.as_deref(), Some("new-name"));
        assert_eq!(target.compute_zone.as_deref(), Some("new-zone"));
        assert_eq!(target.node_group.as_deref(), Some("default-group"));
        for (key, value) in [
            ("oob", "true"),
            ("machine_name", "new-name"),
            ("compute_zone", "new-zone"),
            ("node_group", "default-group"),
            ("site", "provider"),
            ("facility", "dc1"),
            ("rack", "rack-1"),
        ] {
            assert_eq!(target.labels.get(key).map(String::as_str), Some(value));
        }
        // Clearing the name on the next snapshot cannot retain a derived label.
        endpoint.name = None;
        let source = ProviderSource(vec![endpoint].into());
        let resolved = config.resolve_from(&source).await.unwrap();
        assert!(!resolved.targets[0].labels.contains_key("machine_name"));
        assert_eq!(original.name.as_deref(), Some("original"));
    }

    #[tokio::test]
    async fn provider_label_validation_and_credential_errors_have_target_context() {
        let contents = with_test_credentials("");
        let config = parse_config_parts(&contents, "config.toml")
            .unwrap()
            .settings;
        let endpoint = provider_endpoint();
        let cases = [
            (BTreeMap::from([("oob".into(), "false".into())]), "reserved"),
            (
                BTreeMap::from([("invalid-key".into(), "value".into())]),
                "must match",
            ),
            (
                BTreeMap::from([("key".into(), "x".repeat(1025))]),
                "exceeds",
            ),
            (
                (0..32)
                    .map(|i| (format!("key_{i}"), "value".into()))
                    .collect(),
                "at most",
            ),
        ];
        for (labels, expected) in cases {
            let mut endpoint = endpoint.clone();
            endpoint.labels = labels;
            let source = ProviderSource(vec![endpoint].into());
            let error = config.resolve_from(&source).await.unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
            assert!(error.contains("targets[0].labels"), "{error}");
        }
        let mut endpoint = endpoint.clone();
        endpoint.credentials_profile = Some("missing".into());
        let source = ProviderSource(vec![endpoint].into());
        let error = config.resolve_from(&source).await.unwrap_err().to_string();
        assert!(error.contains("targets[0]"));
        assert!(error.contains("00:11:22:33:44:55"));
        assert!(error.contains("unknown credentials_profile"));
    }

    #[tokio::test]
    async fn empty_provider_is_rejected_before_reading_credentials() {
        let config = parse_config_parts(
            "[credentials]\nfile='nonexistent-endpoint-credentials.json'",
            "config.toml",
        )
        .unwrap()
        .settings;
        let empty = ProviderSource(Vec::new().into());
        let error = config.resolve_from(&empty).await.unwrap_err().to_string();
        assert!(error.contains("no BMC targets"));
    }

    #[tokio::test]
    async fn provider_and_static_identity_errors_use_the_same_mac_context() {
        for profile in ["missing", "bmc"] {
            let mut contents = format!(
                "[[targets]]\nip='192.0.2.1'\nmac='00:11:22:33:44:55'\ncredentials_profile='{profile}'\n"
            );
            if profile == "bmc" {
                contents.push_str(&contents.clone());
            }
            let contents = with_test_credentials(&contents);
            let config = parse_static_config(&contents, "config.toml").unwrap();
            let provider = ProviderSource(config.source.discover().await.unwrap());
            let provider_error = config
                .settings
                .resolve_from(&provider)
                .await
                .unwrap_err()
                .to_string();
            let static_error = parse_config(&contents, "config.toml")
                .unwrap_err()
                .to_string();
            assert_eq!(provider_error, static_error);
            assert!(
                provider_error.contains("(BMC 00:11:22:33:44:55):"),
                "{provider_error}"
            );
            let expected = if profile == "bmc" {
                "duplicates BMC MAC"
            } else {
                "unknown credentials_profile"
            };
            assert!(provider_error.contains(expected), "{provider_error}");
        }
    }

    #[tokio::test]
    async fn async_loading_roots_relative_credentials_at_the_config_directory() {
        let directory =
            std::env::temp_dir().join(format!("fleetint-endpoint-path-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let _cleanup = TestDirectoryCleanup(directory.clone());
        std::fs::write(
            directory.join("credentials.json"),
            r#"{"profiles":{"bmc":{"username":"user","password":"secret"}}}"#,
        )
        .unwrap();
        let path = directory.join("config.toml");
        std::fs::write(&path, "[credentials]\nfile='credentials.json'\n[[targets]]\nip='192.0.2.1'\nmac='00:11:22:33:44:55'\ncredentials_profile='bmc'").unwrap();
        let path = path.to_str().unwrap();
        let parsed = parse_static_config(&std::fs::read_to_string(path).unwrap(), path).unwrap();
        assert!(
            parsed
                .settings
                .credentials_file
                .as_ref()
                .unwrap()
                .is_absolute()
        );
        let provider = ProviderSource(parsed.source.discover().await.unwrap());
        for config in [
            load_config_async(path).await.unwrap(),
            parsed.settings.resolve_from(&provider).await.unwrap(),
        ] {
            assert_eq!(config.targets[0].username, "user");
            assert_eq!(config.targets[0].password, "secret");
            assert_eq!(
                config.credentials_file,
                Some(directory.join("credentials.json"))
            );
        }
    }

    #[tokio::test]
    async fn static_loaders_preserve_credentials_file_error_precedence() {
        for (index, fields) in [
            "mac='invalid'",
            "mac='00:11:22:33:44:55'\nname=' '",
            "mac='00:11:22:33:44:55'\nlabels={oob='false'}",
        ]
        .iter()
        .enumerate()
        {
            let input = format!(
                "[credentials]\nfile='missing-precedence-credentials.json'\n[[targets]]\nip='192.0.2.1'\n{fields}"
            );
            let path = write_config(&format!("endpoint-precedence-{index}"), &input);
            let _cleanup = TestFileCleanup(path.clone());
            let path = path.to_str().unwrap();
            let sync_error = load_config(path).unwrap_err().to_string();
            let async_error = load_config_async(path).await.unwrap_err().to_string();
            assert!(
                sync_error.contains("failed to read credentials.file"),
                "{sync_error}"
            );
            assert_eq!(async_error, sync_error);
        }
    }

    #[tokio::test]
    async fn nico_selection_roots_client_credential_paths_and_needs_no_static_targets_or_bmc_passwords_for_discovery()
     {
        let directory =
            std::env::temp_dir().join(format!("fleetint-nico-config-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let _cleanup = TestDirectoryCleanup(directory.clone());
        let path = directory.join("config.toml");
        let input = NICO_PROXY_CONFIG
            .replace("oauth-id", "client_id")
            .replace("oauth-secret", "client_secret");
        std::fs::write(&path, &input).unwrap();
        // An invalid client ID proves the rooted credential file was read. No request is
        // sent and the nonexistent BMC credential file must not be consulted.
        std::fs::write(directory.join("client_id"), "invalid\nheader-value").unwrap();
        let path = path.to_str().unwrap();
        let parsed = parse_config_parts(&input, path).unwrap();
        let SourceSelection::Nico(config) = parsed.source else {
            panic!("NICo source not selected")
        };
        assert_eq!(
            config.discovery.oauth2.client_id_file,
            directory.join("client_id")
        );
        assert_eq!(
            config.discovery.oauth2.client_secret_file,
            directory.join("client_secret")
        );
        let selected = load_source_config(path).await.unwrap();
        let discovery_error = selected.source.discover().await.unwrap_err().to_string();
        assert!(discovery_error.contains("OAuth2 client credential files"));
        assert!(!discovery_error.contains("header-value"));
        let runtime_error = load_config_async(path).await.unwrap_err().to_string();
        assert_eq!(runtime_error, discovery_error);
        assert!(
            load_config(path)
                .unwrap_err()
                .to_string()
                .contains("supports static targets only")
        );
    }

    const NICO_PROXY_CONFIG: &str = r#"
        [labels]
        environment = "production"
        [endpoint_source]
        type = "nico"
        api_url = "https://nico.example.com/v2"
        org = "example"
        [endpoint_source.oauth2]
        token_url = "https://idp.example.com/token"
        client_id_file = "oauth-id"
        client_secret_file = "oauth-secret"
        [endpoint_source.bmc_proxy]
        url = "https://proxy.example.com:1079"
        ca_cert_file = "proxy-ca.pem"
        client_cert_file = "client.pem"
        client_key_file = "client.key"
    "#;

    #[tokio::test]
    async fn nico_proxy_resolution_needs_no_bmc_credentials() {
        let path = std::env::temp_dir().join("fleetint-proxy-config/config.toml");
        let parsed = parse_config_parts(NICO_PROXY_CONFIG, path.to_str().unwrap()).unwrap();
        assert!(parsed.settings.credentials_file.is_none());
        let proxy = parsed.settings.bmc_proxy.as_ref().unwrap();
        assert_eq!(
            proxy.client_key_file,
            path.parent().unwrap().join("client.key")
        );
        let mut endpoint = provider_endpoint();
        endpoint.credentials_profile = None;
        let resolved = parsed
            .settings
            .resolve_from(&ProviderSource(vec![endpoint.clone()].into()))
            .await
            .unwrap();
        assert!(resolved.targets[0].username.is_empty());
        assert!(resolved.targets[0].password.is_empty());
        assert!(resolved.targets[0].credentials_profile.is_none());
        assert_eq!(
            resolved.targets[0]
                .labels
                .get("environment")
                .map(String::as_str),
            Some("production")
        );
        assert!(resolved.credentials_file.is_none());
        assert!(resolved.bmc_proxy.is_some());
        endpoint.credentials_profile = Some("bmc".into());
        let mac = endpoint.mac;
        let error = parsed
            .settings
            .resolve_from(&ProviderSource(vec![endpoint].into()))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with(&format!("targets[0] (BMC {mac}):")),
            "{error}"
        );
        assert!(
            error.contains("cannot specify credentials_profile"),
            "{error}"
        );
    }

    #[test]
    fn nico_requires_nested_auth_and_rejects_static_or_health_settings() {
        for (input, expected) in [
            (
                NICO_PROXY_CONFIG
                    .split("[endpoint_source.bmc_proxy]")
                    .next()
                    .unwrap()
                    .to_string(),
                "invalid TOML",
            ),
            (
                NICO_PROXY_CONFIG.replace("[endpoint_source.oauth2]", "[oauth2]"),
                "invalid TOML",
            ),
            (
                NICO_PROXY_CONFIG.replace("[endpoint_source.bmc_proxy]", "[bmc_proxy]"),
                "invalid TOML",
            ),
            (
                format!("{NICO_PROXY_CONFIG}\n[credentials]\nfile='never-read.json'"),
                "remove [credentials]",
            ),
            (
                format!("{NICO_PROXY_CONFIG}\n[nico_health]"),
                "remove [nico_health]",
            ),
            (
                format!("{NICO_PROXY_CONFIG}\n[nico_health]\nsensors_enabled=false"),
                "remove [nico_health]",
            ),
            (
                format!(
                    "{NICO_PROXY_CONFIG}\n[[targets]]\nip='192.0.2.1'\nmac='00:11:22:33:44:55'"
                ),
                "cannot be combined",
            ),
            (
                format!("credentials_profile='bmc'\n{NICO_PROXY_CONFIG}"),
                "invalid TOML",
            ),
            (
                NICO_PROXY_CONFIG.replace(
                    "org = \"example\"",
                    "org = \"example\"\ncredentials_profile = \"bmc\"",
                ),
                "invalid TOML",
            ),
            (
                "[[targets]]\nip='192.0.2.1'\nmac='00:11:22:33:44:55'".into(),
                "require [credentials].file",
            ),
            (
                "[credentials]\nfile='unused.json'\n[bmc_proxy]\nurl='https://proxy.example.com'"
                    .into(),
                "invalid TOML",
            ),
        ] {
            let error = parse_config_parts(&input, "config.toml")
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn source_selection_keeps_static_default_and_rejects_ambiguous_or_unknown_config() {
        let contents = with_test_credentials(
            "[[targets]]\nip='192.0.2.1'\nmac='00:11:22:33:44:55'\ncredentials_profile='bmc'",
        );
        let path = write_config("selected-static", &contents);
        let _cleanup = TestFileCleanup(path.clone());
        let selected = load_source_config(path.to_str().unwrap()).await.unwrap();
        let snapshot = selected.source.discover().await.unwrap();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].mac.to_string(), "00:11:22:33:44:55");
        let resolved = load_config_async(path.to_str().unwrap()).await.unwrap();
        assert_eq!(resolved.targets[0].username, "admin");
        let explicit_static = format!("{contents}\n[endpoint_source]\ntype='static'\n");
        std::fs::write(&path, explicit_static).unwrap();
        assert_eq!(
            load_config_async(path.to_str().unwrap())
                .await
                .unwrap()
                .targets
                .len(),
            1
        );
        let nico = NICO_PROXY_CONFIG;
        let mixed = format!("{nico}\n[[targets]]\nip='192.0.2.1'\nmac='00:11:22:33:44:55'");
        assert!(
            parse_config_parts(&mixed, "config.toml")
                .err()
                .unwrap()
                .to_string()
                .contains("cannot be combined")
        );
        // Placement for discovered machines comes only from NICo sites.
        for placement in ["compute_zone='zone'\n", "node_group='group'\n"] {
            let error = parse_config_parts(&format!("{placement}{nico}"), "config.toml")
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains("from NICo sites"), "{error}");
        }
        for invalid in [
            nico.replace("type = \"nico\"", "type = \"netbox\""),
            nico.replace(
                "[endpoint_source.oauth2]",
                "[endpoint_source.oauth2]\npassword='private-value'",
            ),
            nico.replace("client_id_file = \"oauth-id\"", "client_id_file = \"\""),
        ] {
            let error = parse_config_parts(&invalid, "config.toml")
                .err()
                .unwrap()
                .to_string();
            assert!(!error.contains("private-value"));
        }
        let invalid = nico.replace("https://nico.example.com/v2", "http://nico.example.com/v2");
        assert!(
            parse_config_parts(&invalid, "config.toml")
                .unwrap()
                .into_source()
                .err()
                .unwrap()
                .to_string()
                .contains("HTTPS")
        );
    }

    struct TestDirectoryCleanup(PathBuf);

    impl Drop for TestDirectoryCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct TestFileCleanup(PathBuf);

    impl Drop for TestFileCleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    // Metadata tests use the same file-only credential path as production.
    fn with_test_credentials(content: &str) -> String {
        static SECRET: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        let path = SECRET.get_or_init(|| {
            write_credential(
                "metadata-credentials",
                r#"{"profiles":{"bmc":{"username":"admin","password":"secret"}}}"#,
            )
        });
        format!(
            "{content}\n[credentials]\nfile = {:?}",
            path.to_str().unwrap()
        )
    }

    fn parse_test_config(contents: &str, path: &str) -> Result<CollectorConfig, Box<dyn Error>> {
        parse_config(&with_test_credentials(contents), path)
    }

    fn write_test_config(name: &str, content: &str) -> PathBuf {
        write_config(name, &with_test_credentials(content))
    }

    fn write_config(name: &str, content: &str) -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "fleet-intelligence-oob-{name}-{}.toml",
            std::process::id()
        ));
        std::fs::write(&path, unindent(content)).expect("write config");
        path
    }

    fn write_credential(name: &str, content: &str) -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "fleet-intelligence-oob-{name}-{}",
            std::process::id()
        ));
        std::fs::write(&path, content).expect("write credential");
        path
    }

    fn unindent(content: &str) -> String {
        content
            .lines()
            .map(str::trim)
            .collect::<Vec<_>>()
            .join("\n")
    }
}
