// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Static target configuration parsing and discovery.

use crate::validation::{self, Candidate, Rejection};
use std::collections::BTreeMap;

use async_trait::async_trait;
use serde::Deserialize;

use super::{
    BmcEndpoint, Target, TargetKind, TargetSnapshot, TargetSource, TargetSourceError,
    normalize_value,
};

/// Static discovery settings for one target, without resolved BMC credentials.
/// Deserialize these records from the target section of a caller's configuration.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticTargetConfig {
    #[serde(default)]
    kind: Option<TargetKind>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    compute_zone: Option<String>,
    #[serde(default)]
    node_group: Option<String>,
    // Parse values per record so one malformed address cannot abort TOML decoding.
    ip: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    mac: Option<String>,
    #[serde(default)]
    credentials_profile: Option<String>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

impl StaticTargetConfig {
    /// Strict tools report missing fields with the original TOML line.
    pub fn missing_field(&self) -> Option<&'static str> {
        if self.ip.is_none() {
            Some("ip")
        } else if self.mac.is_none() {
            Some("mac")
        } else {
            None
        }
    }

    fn into_candidate(self, index: usize) -> Candidate {
        let mut candidate = Candidate::new(
            self.kind.unwrap_or_default(),
            self.name,
            self.ip.as_deref(),
            self.port,
            self.mac.as_deref(),
        );
        if let Ok(target) = &mut candidate.target {
            let context = format!("targets[{index}]");
            target.compute_zone =
                validation::placement(&context, "compute_zone", self.compute_zone);
            target.node_group = validation::placement(&context, "node_group", self.node_group);
            target.labels = self.labels;
            target.bmc.credentials_profile = self.credentials_profile;
        }
        candidate
    }

    fn into_target(self, context: &str) -> Result<Target, TargetSourceError> {
        let mac = self
            .mac
            .as_deref()
            .ok_or_else(|| format!("{context}.mac is missing"))?
            .trim();
        if mac.is_empty() {
            return Err(format!("{context}.mac cannot be blank").into());
        }
        let mac =
            super::models::parse_bmc_mac(mac).ok_or_else(|| format!("{context}.mac is invalid"))?;
        if self.port == Some(0) {
            return Err(format!("{context}.port cannot be zero").into());
        }
        Ok(Target {
            kind: self.kind.unwrap_or_default(),
            name: normalize_value(&format!("{context}.name"), self.name)?,
            compute_zone: normalize_value(&format!("{context}.compute_zone"), self.compute_zone)?,
            node_group: normalize_value(&format!("{context}.node_group"), self.node_group)?,
            bmc: BmcEndpoint {
                ip: self
                    .ip
                    .as_deref()
                    .and_then(validation::parse_ip)
                    .ok_or_else(|| format!("{context}.ip is invalid"))?,
                port: self.port,
                mac,
                credentials_profile: self.credentials_profile,
            },
            labels: self.labels,
        })
    }
}

/// Keep original configuration indices for downstream validation errors.
/// Configuration tools use the strict `StaticTargetSource::from_config` instead.
pub fn discover_static_targets(
    entries: Vec<StaticTargetConfig>,
) -> Result<Vec<(usize, Target)>, TargetSourceError> {
    let configured = entries.len();
    let candidates = entries
        .into_iter()
        .enumerate()
        .map(|(index, entry)| (index, entry.into_candidate(index)))
        .collect();
    let targets = validation::validate(candidates, |index, reason, _| {
        let field = match reason {
            Rejection::Mac | Rejection::DuplicateMac => "mac",
            Rejection::Ip | Rejection::DuplicateAddress => "ip",
            Rejection::Port => "port",
        };
        tracing::warn!(
            "skipping static target: targets[{index}].{field}: {}",
            reason.message()
        );
    });
    let discovered = targets.len();
    tracing::info!(
        configured,
        discovered,
        skipped = configured - discovered,
        "static discovery completed"
    );
    if targets.is_empty() {
        return Err("no usable BMC targets in static configuration".into());
    }
    Ok(targets)
}

/// A single parsed static configuration snapshot. File reloads are owned by
/// the caller, so inventory and attestation share the same target listing.
#[derive(Clone, Debug)]
pub struct StaticTargetSource {
    targets: TargetSnapshot,
}

impl StaticTargetSource {
    pub fn new(targets: Vec<Target>) -> Self {
        Self {
            targets: targets.into(),
        }
    }

    /// Parse static definitions using the caller's field name for diagnostics.
    /// File loading and configuration reload remain the caller's responsibility.
    pub fn from_config(
        targets: Vec<StaticTargetConfig>,
        context: &str,
    ) -> Result<Self, TargetSourceError> {
        let targets = targets
            .into_iter()
            .enumerate()
            .map(|(index, target)| target.into_target(&format!("{context}[{index}]")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::new(targets))
    }

    /// Borrow the configured definitions for synchronous configuration tools.
    pub fn targets(&self) -> &[Target] {
        &self.targets
    }
}

#[async_trait]
impl TargetSource for StaticTargetSource {
    async fn discover(&self) -> Result<TargetSnapshot, TargetSourceError> {
        Ok(self.targets.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn static_config_discovers_targets_without_collector_settings_or_credentials() {
        let config = serde_json::from_value(json!([
            {
                "kind": "compute",
                "name": "node-01",
                "ip": "2001:db8::1",
                "port": 8443,
                "mac": " aa-bb-cc-dd-ee-ff ",
                "compute_zone": "zone-01",
                "node_group": "group-01",
                "credentials_profile": "compute",
                "labels": { "rack": "rack-01" }
            },
            { "ip": "192.0.2.2", "mac": "001122334455" }
        ]))
        .unwrap();
        let source = StaticTargetSource::from_config(config, "targets").unwrap();
        let targets = source.discover().await.unwrap();
        assert_eq!(targets.len(), 2);
        let target = &targets[0];
        assert_eq!(target.kind, TargetKind::Compute);
        assert_eq!(target.name.as_deref(), Some("node-01"));
        assert_eq!(target.bmc.mac.to_string(), "AA:BB:CC:DD:EE:FF");
        assert_eq!(target.bmc.address(), "[2001:db8::1]:8443");
        assert_eq!(target.compute_zone.as_deref(), Some("zone-01"));
        assert_eq!(target.node_group.as_deref(), Some("group-01"));
        assert_eq!(target.bmc.credentials_profile.as_deref(), Some("compute"));
        assert_eq!(
            target.labels,
            BTreeMap::from([("rack".into(), "rack-01".into())])
        );
        assert_eq!(targets[1].kind, TargetKind::Unknown);
        assert_eq!(targets[1].bmc.mac.to_string(), "00:11:22:33:44:55");
        assert!(targets[1].bmc.credentials_profile.is_none());
        assert!(std::sync::Arc::ptr_eq(
            &targets,
            &source.discover().await.unwrap()
        ));
    }

    #[test]
    fn discovery_skips_every_duplicate_and_keeps_original_indices() {
        let config = serde_json::from_value(json!([
            { "ip": "192.0.2.1", "mac": "AA:BB:CC:DD:EE:FF" },
            { "ip": "192.0.2.2", "mac": "02:00:00:00:00:02", "name": "x".repeat(1025) },
            { "ip": "192.0.2.3", "mac": "02:00:00:00:00:03" },
            { "ip": "192.0.2.4", "mac": "aabbccddeeff" },
            { "ip": "192.0.2.5", "mac": "aa-bb-cc-dd-ee-ff" }
        ]))
        .unwrap();
        let targets = discover_static_targets(config).unwrap();
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].0, 1);
        assert_eq!(targets[0].1.name, None);
        assert_eq!(targets[1].0, 2);
        assert_eq!(targets[1].1.id().to_string(), "02:00:00:00:00:03");
    }

    #[test]
    fn missing_mac_is_rejected_by_strict_tools_and_discovery() {
        for mac in [None, Some(serde_json::Value::Null)] {
            let mut target = json!({"ip": "192.0.2.1"});
            if let Some(mac) = mac {
                target["mac"] = mac;
            }
            let entry: StaticTargetConfig = serde_json::from_value(target.clone()).unwrap();
            assert!(StaticTargetSource::from_config(vec![entry], "targets").is_err());
            assert!(
                discover_static_targets(vec![serde_json::from_value(target).unwrap()]).is_err()
            );
        }
    }

    #[test]
    fn invalid_mac_errors_identify_the_configured_target() {
        for (mac, expected) in [
            (" ", "blank"),
            ("invalid", "invalid"),
            ("00:11:22:33:4:5:6", "invalid"),
        ] {
            let target = json!({ "ip": "192.0.2.1", "mac": mac });
            let config = serde_json::from_value(json!([target])).unwrap();
            let error = StaticTargetSource::from_config(config, "targets")
                .unwrap_err()
                .to_string();
            assert!(error.contains("targets[0].mac"), "{error}");
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn static_config_rejects_collector_settings_and_inline_credentials() {
        for field in [
            "username",
            "password",
            "interval_seconds",
            "bmc_proxy",
            "nico_health",
        ] {
            let mut target = json!({ "ip": "192.0.2.1", "mac": "00:11:22:33:44:55" });
            target[field] = json!("unused");
            assert!(
                serde_json::from_value::<StaticTargetConfig>(target).is_err(),
                "{field}"
            );
        }
    }
}
