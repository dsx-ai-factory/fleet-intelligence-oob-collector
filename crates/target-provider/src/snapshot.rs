// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Placement and label rules shared by discovery consumers.

use std::collections::{BTreeMap, HashSet};

use crate::{
    CredentialStore, MAX_LABEL_VALUE_BYTES, Target, TargetSource, TargetSourceError,
    normalize_value,
};

const MAX_NICO_LABELS: usize = 32;
pub const OOB_LABEL_NAME: &str = "oob";
pub const MACHINE_NAME_LABEL_NAME: &str = "machine_name";
pub const COMPUTE_ZONE_LABEL_NAME: &str = "compute_zone";
pub const NODE_GROUP_LABEL_NAME: &str = "node_group";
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

/// Defaults for fields omitted by individual devices.
#[derive(Clone, Debug, Default)]
pub struct TargetDefaults {
    compute_zone: Option<String>,
    node_group: Option<String>,
    labels: BTreeMap<String, String>,
}

impl TargetDefaults {
    pub fn new(
        compute_zone: Option<String>,
        node_group: Option<String>,
        labels: BTreeMap<String, String>,
    ) -> Result<Self, TargetSourceError> {
        validate_nico_labels(&labels)?;
        Ok(Self {
            compute_zone: normalize_value("compute_zone", compute_zone)?,
            node_group: normalize_value("node_group", node_group)?,
            labels,
        })
    }

    fn apply_placement(&self, target: &Target) -> Result<Target, TargetSourceError> {
        let normalize = |field, value| {
            normalize_value(field, value).map_err(|error| format!("BMC {}: {error}", target.id()))
        };
        Ok(Target {
            name: normalize("name", target.name.clone())?,
            compute_zone: normalize(
                "compute_zone",
                target
                    .compute_zone
                    .clone()
                    .or_else(|| self.compute_zone.clone()),
            )?,
            node_group: normalize(
                "node_group",
                target
                    .node_group
                    .clone()
                    .or_else(|| self.node_group.clone()),
            )?,
            bmc: target.bmc.clone(),
            kind: target.kind,
            labels: target.labels.clone(),
        })
    }

    /// Diagnostic discovery applies placement without merging shared labels or reading credentials.
    pub async fn discover_for_diagnostics(
        &self,
        source: &dyn TargetSource,
    ) -> Result<Vec<Target>, TargetSourceError> {
        source
            .discover()
            .await?
            .iter()
            .map(|target| self.apply_placement(target))
            .collect()
    }
}

/// One validated listing for publication and collection. The credential store
/// remains separate from device records and profiles are resolved by each consumer.
pub struct RuntimeTargets {
    targets: Vec<Target>,
    credentials: Option<CredentialStore>,
}

impl RuntimeTargets {
    /// Discover and validate one nonempty listing for a collection cycle.
    pub async fn discover(
        source: &dyn TargetSource,
        defaults: &TargetDefaults,
    ) -> Result<Self, TargetSourceError> {
        let targets = source.discover().await?;
        if targets.is_empty() {
            return Err("no BMC targets found in target source".into());
        }
        Self::new(&targets, defaults)
    }

    /// Prepare an explicit listing. Only an authoritative empty list may clear
    /// all targets. A failed discovery must never be converted to an empty list.
    pub fn new(targets: &[Target], defaults: &TargetDefaults) -> Result<Self, TargetSourceError> {
        let mut macs = HashSet::new();
        let mut validated = Vec::with_capacity(targets.len());
        for target in targets {
            let mac = target.id();
            if !macs.insert(mac) {
                return Err(format!("target duplicates BMC MAC {mac}").into());
            }
            let mut placed = defaults.apply_placement(target)?;
            let mut labels = defaults.labels.clone();
            labels.append(&mut placed.labels);
            validate_nico_labels(&labels).map_err(|error| format!("BMC {mac}: {error}"))?;
            let internal_label_count = 1
                + usize::from(placed.name.is_some())
                + usize::from(placed.compute_zone.is_some())
                + usize::from(placed.node_group.is_some());
            if labels.len() + internal_label_count > MAX_NICO_LABELS {
                return Err(format!(
                    "BMC {mac}: labels supports at most {} user-defined NICo labels because {internal_label_count} labels are added internally",
                    MAX_NICO_LABELS - internal_label_count
                ).into());
            }
            placed.labels = labels;
            validated.push(placed);
        }
        Ok(Self {
            targets: validated,
            credentials: None,
        })
    }

    /// Attach a credential store after successful source discovery.
    pub fn with_credentials(mut self, credentials: Option<CredentialStore>) -> Self {
        self.credentials = credentials;
        self
    }

    pub fn targets(&self) -> &[Target] {
        &self.targets
    }

    pub fn credentials(&self) -> Option<&CredentialStore> {
        self.credentials.as_ref()
    }

    pub fn into_parts(self) -> (Vec<Target>, Option<CredentialStore>) {
        (self.targets, self.credentials)
    }
}

fn validate_nico_labels(labels: &BTreeMap<String, String>) -> Result<(), TargetSourceError> {
    for (name, value) in labels {
        let mut chars = name.chars();
        let valid_start = chars
            .next()
            .is_some_and(|character| character.is_ascii_alphabetic() || character == '_');
        let valid_rest =
            chars.all(|character| character.is_ascii_alphanumeric() || character == '_');
        if !valid_start || !valid_rest {
            return Err(format!("labels key {name:?} must match [a-zA-Z_][a-zA-Z0-9_]*").into());
        }
        if RESERVED_NICO_LABELS.contains(&name.as_str()) {
            return Err(format!("labels key {name:?} is reserved by NICo").into());
        }
        if value.len() > MAX_LABEL_VALUE_BYTES {
            return Err(
                format!("labels value for {name:?} exceeds {MAX_LABEL_VALUE_BYTES} bytes").into(),
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StaticTargetSource;

    fn source() -> StaticTargetSource {
        let config = serde_json::from_value(serde_json::json!([{
            "ip": "192.0.2.1", "mac": "00:11:22:33:44:55",
            "name": "node", "node_group": "group-a", "credentials_profile": "unresolved",
            "labels": {"rack": "local"}
        }]))
        .unwrap();
        StaticTargetSource::from_config(config, "targets").unwrap()
    }

    #[tokio::test]
    async fn runtime_and_diagnostics_share_placement_but_only_runtime_merges_labels() {
        let source = source();
        let defaults = TargetDefaults::new(
            Some(" zone-a ".into()),
            Some("default-group".into()),
            BTreeMap::from([
                ("rack".into(), "shared".into()),
                ("site".into(), "east".into()),
            ]),
        )
        .unwrap();
        let snapshot = RuntimeTargets::discover(&source, &defaults).await.unwrap();
        let diagnostic = defaults.discover_for_diagnostics(&source).await.unwrap();
        let target = &snapshot.targets()[0];
        assert_eq!(target.compute_zone.as_deref(), Some("zone-a"));
        assert_eq!(target.node_group.as_deref(), Some("group-a"));
        assert_eq!(target.compute_zone, diagnostic[0].compute_zone);
        assert_eq!(target.node_group, diagnostic[0].node_group);
        assert_eq!(
            target.labels,
            BTreeMap::from([
                ("rack".into(), "local".into()),
                ("site".into(), "east".into())
            ])
        );
        assert_eq!(diagnostic[0].labels, source.targets()[0].labels);
        assert_eq!(diagnostic[0].labels.len(), 1);
        assert!(snapshot.credentials().is_none());
    }

    #[test]
    fn merged_labels_reserve_space_for_effective_placement() {
        let source = source();
        // OOB, name, group and the default zone leave room for 28 user labels.
        for count in [27, 28] {
            let labels = (0..count)
                .map(|i| (format!("key_{i}"), "value".into()))
                .collect();
            let defaults = TargetDefaults::new(Some("zone".into()), None, labels).unwrap();
            let snapshot = RuntimeTargets::new(source.targets(), &defaults);
            if count == 27 {
                assert_eq!(snapshot.unwrap().targets()[0].labels.len(), 28);
            } else {
                assert!(snapshot.err().unwrap().to_string().contains("at most 28"));
            }
        }
    }
}
