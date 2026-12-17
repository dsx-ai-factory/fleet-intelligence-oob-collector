// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeSet;

use bmc_error::SanitizedErrorMessage;
use serde::Serialize;

pub const BATCH_SCHEMA_VERSION: &str = "oob-nvlink-batch.v1alpha1";
pub const FABRIC_SCHEMA_VERSION: &str = "nvlink-fabric.v1alpha1";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NvlinkBatch {
    pub schema_version: &'static str,
    pub collector: CollectorIdentity,
    pub data: Vec<FabricSnapshot>,
    pub unmatched_targets: Vec<UnmatchedTarget>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectorIdentity {
    pub version: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FabricSnapshot {
    pub schema_version: &'static str,
    pub source_id: String,
    pub snapshot_id: String,
    pub collected_at: String,
    pub valid_until: String,
    pub controller: ControllerIdentity,
    pub catalog_status: CatalogStatus,
    pub compute_nodes: Vec<ComputeNode>,
    pub switch_nodes: Vec<SwitchNode>,
    pub errors: Vec<CollectionError>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ControllerIdentity {
    pub domain_uuid: String,
    pub application_uuid: String,
    pub application_version: String,
    pub protocol_major: i32,
    pub protocol_minor: i32,
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogStatus {
    pub state: CatalogState,
    pub compute_node_count: u32,
    pub compute_node_records: usize,
    pub gpu_records: usize,
    pub switch_node_count: u32,
    pub switch_node_records: usize,
    pub switch_asic_records: usize,
    pub repeated_read_matched: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogState {
    Complete,
    Incomplete,
    Unstable,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FabricLocation {
    pub chassis_serial_number: String,
    pub tray_index: u64,
    pub chassis_id: u64,
    pub slot_id: u64,
    pub host_id: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComputeNode {
    pub location: FabricLocation,
    pub expected_gpu_count: u32,
    pub gpu_uids: Vec<String>,
    pub memberships: Vec<Membership>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SwitchNode {
    pub location: FabricLocation,
    pub expected_asic_count: u32,
    pub switch_uids: Vec<String>,
    pub memberships: Vec<Membership>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Membership {
    pub component_key: ComponentKey,
    pub domain_uuid: Option<String>,
    pub state: MembershipState,
    pub reason_code: String,
    pub observed_at: String,
    pub evidence: MembershipEvidence,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnmatchedTarget {
    pub component_type: ComponentType,
    #[serde(flatten)]
    pub membership: Membership,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ComponentType {
    ComputeNode,
    NvlinkSwitch,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentKey {
    pub bmc_mac: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MembershipState {
    Verified,
    Unavailable,
    Unresolved,
    Conflicting,
    Unmatched,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MembershipEvidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fabric_location: Option<FabricLocation>,
    pub expected_device_count: usize,
    pub physical_uids: Vec<String>,
    pub nmx_uids: Vec<String>,
    pub matches: Vec<DeviceIdentityMatch>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceIdentityMatch {
    pub physical_uid: String,
    pub nmx_uid: String,
    pub match_rule: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_component_uuid: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionError {
    pub operation: String,
    pub message: SanitizedErrorMessage,
}

/// Minimal physical evidence retained from the latest successful OOB inventory.
#[derive(Clone, Debug, Default)]
pub struct PhysicalEvidence {
    pub compute_nodes: Vec<PhysicalComputeNode>,
}

#[derive(Clone, Debug)]
pub struct PhysicalComputeNode {
    pub bmc_mac: String,
    pub observed_at: String,
    pub gpu_uids: BTreeSet<u64>,
    pub gpus: Vec<PhysicalGpu>,
    pub chassis_serial_number: Option<String>,
    pub tray_index: Option<u64>,
    pub slot_id: Option<u64>,
    pub host_id: Option<u64>,
    pub identity_error: Option<SanitizedErrorMessage>,
}

#[derive(Clone, Debug)]
pub struct PhysicalGpu {
    pub uid: u64,
    pub processor_uuid: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PhysicalSwitchNode {
    pub bmc_mac: String,
    pub location: Option<FabricLocation>,
    pub asic_uids: BTreeSet<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NmxcCatalog {
    pub compute_node_count: u32,
    pub compute_nodes: Vec<ComputeNode>,
    pub gpu_records: usize,
    pub switch_node_count: u32,
    pub switch_nodes: Vec<SwitchNode>,
    pub switch_asic_records: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reduced_phase_payload_omits_deferred_inventory() {
        let batch = NvlinkBatch {
            schema_version: BATCH_SCHEMA_VERSION,
            collector: CollectorIdentity { version: "fixture" },
            unmatched_targets: Vec::new(),
            data: vec![FabricSnapshot {
                schema_version: FABRIC_SCHEMA_VERSION,
                source_id: "nmxc:domain".into(),
                snapshot_id: "snapshot".into(),
                collected_at: "2026-01-01T00:00:00Z".into(),
                valid_until: "2026-01-01T00:15:00Z".into(),
                controller: ControllerIdentity {
                    domain_uuid: "domain".into(),
                    application_uuid: "application".into(),
                    application_version: "1.0.0".into(),
                    protocol_major: 2,
                    protocol_minor: 20,
                    capabilities: Vec::new(),
                },
                catalog_status: CatalogStatus {
                    state: CatalogState::Complete,
                    compute_node_count: 1,
                    compute_node_records: 1,
                    gpu_records: 0,
                    switch_node_count: 0,
                    switch_node_records: 0,
                    switch_asic_records: 0,
                    repeated_read_matched: true,
                },
                compute_nodes: vec![ComputeNode {
                    location: FabricLocation {
                        chassis_serial_number: "compute-1".into(),
                        tray_index: 1,
                        chassis_id: 1,
                        slot_id: 1,
                        host_id: 1,
                    },
                    expected_gpu_count: 0,
                    gpu_uids: Vec::new(),
                    memberships: Vec::new(),
                }],
                switch_nodes: Vec::new(),
                errors: Vec::new(),
            }],
        };
        let json = serde_json::to_value(batch).unwrap();
        assert_eq!(json["schemaVersion"], BATCH_SCHEMA_VERSION);
        assert_eq!(json["data"][0]["controller"]["domainUuid"], "domain");
        assert!(json["data"][0].get("memberships").is_none());
        assert!(
            json["data"][0]["computeNodes"][0]["memberships"]
                .as_array()
                .is_some_and(Vec::is_empty)
        );
        assert!(
            json["unmatchedTargets"]
                .as_array()
                .is_some_and(Vec::is_empty)
        );
        for deferred in [
            "racks",
            "partitions",
            "topology",
            "domainState",
            "properties",
        ] {
            assert!(json["data"][0].get(deferred).is_none(), "{deferred}");
        }
    }
}
