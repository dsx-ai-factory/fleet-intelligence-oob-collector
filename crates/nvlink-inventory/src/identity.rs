// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

use bmc_error::SanitizedErrorMessage;
use bmc_inventory::models::NodeInventory;

use crate::models::{
    ComponentKey, ComponentType, ComputeNode, FabricLocation, Membership, MembershipEvidence,
    MembershipState, PhysicalComputeNode, PhysicalDeviceEvidence, PhysicalEvidence, PhysicalGpu,
    PhysicalSwitchNode, SwitchNode, UnmatchedTarget,
};

type ParentLocation = (Option<String>, Option<u64>, Option<u64>, Option<u64>);

/// Normalize one 64-bit GUID without allowing truncation or padding.
pub fn parse_guid(value: &str) -> Result<u64, &'static str> {
    let compact = value
        .trim()
        .strip_prefix("0x")
        .or_else(|| value.trim().strip_prefix("0X"))
        .unwrap_or(value.trim())
        .replace(':', "");
    if compact.len() != 16 || !compact.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("GUID must contain exactly 16 hexadecimal digits");
    }
    let guid = u64::from_str_radix(&compact, 16).map_err(|_| "GUID is outside the 64-bit range")?;
    if guid == 0 {
        return Err("GUID must not be zero");
    }
    Ok(guid)
}

/// Redfish LsbIBGUID already has NMX-C byte order. IBBGUID is the same value in
/// the opposite byte order. When both are present they must agree.
pub fn normalize_gpu_guid(
    ib_guid: Option<&str>,
    lsb_ib_guid: Option<&str>,
) -> Result<Option<u64>, &'static str> {
    let lsb = lsb_ib_guid.map(parse_guid).transpose()?;
    let ib = ib_guid.map(parse_guid).transpose()?.map(u64::swap_bytes);
    match (ib, lsb) {
        (Some(ib), Some(lsb)) if ib != lsb => Err("IBGUID and LsbIBGUID disagree"),
        (Some(value), _) | (_, Some(value)) => Ok(Some(value)),
        (None, None) => Ok(None),
    }
}

/// Extract only the physical GPU identifiers needed by the fabric resolver.
/// The full Redfish inventory remains owned by bmc-inventory.
pub fn extract_compute_evidence(inventory: &NodeInventory) -> Option<PhysicalComputeNode> {
    if inventory.kind != bmc_inventory::models::TargetKind::Compute {
        return None;
    }
    let mut by_uid = BTreeMap::<u64, PhysicalGpu>::new();
    let mut identity_error = None;
    let mut parent_location: Option<ParentLocation> = None;
    for processor in inventory
        .systems
        .iter()
        .flat_map(|system| system.processors.iter())
    {
        let Some(topology) = processor
            .nvidia_gpu
            .as_ref()
            .and_then(|gpu| gpu.nvlink_topology.as_ref())
        else {
            continue;
        };
        let location = (
            topology.chassis_serial_number.clone(),
            topology
                .tray_slot_index
                .or(topology.tray_slot_number)
                .and_then(|value| u64::try_from(value).ok()),
            topology
                .tray_slot_number
                .and_then(|value| u64::try_from(value).ok()),
            topology.host_id.and_then(|value| u64::try_from(value).ok()),
        );
        if parent_location
            .as_ref()
            .is_some_and(|expected| expected != &location)
        {
            identity_error = Some(SanitizedErrorMessage::new(
                "Redfish GPU records disagree about their parent location",
            ));
        } else {
            parent_location.get_or_insert(location);
        }
        record_gpu_identity(
            &mut by_uid,
            &mut identity_error,
            normalize_gpu_guid(topology.ib_guid.as_deref(), topology.lsb_ib_guid.as_deref()),
            processor.uuid.as_deref(),
        );
    }
    if by_uid.is_empty() && identity_error.is_none() {
        identity_error = Some(SanitizedErrorMessage::new(
            "Redfish returned no valid GPU fabric GUIDs",
        ));
    }
    let (chassis_serial_number, tray_index, slot_id, host_id) = parent_location.unwrap_or_default();
    Some(PhysicalComputeNode {
        bmc_mac: inventory.source.mac.clone(),
        observed_at: inventory.collected_at.clone(),
        gpu_uids: by_uid.keys().copied().collect(),
        gpus: by_uid.into_values().collect(),
        chassis_serial_number,
        tray_index,
        slot_id,
        host_id,
        identity_error,
    })
}

fn record_gpu_identity(
    by_uid: &mut BTreeMap<u64, PhysicalGpu>,
    identity_error: &mut Option<SanitizedErrorMessage>,
    normalized_uid: Result<Option<u64>, &'static str>,
    processor_uuid: Option<&str>,
) {
    let uid = match normalized_uid {
        Ok(Some(uid)) => uid,
        Ok(None) => {
            *identity_error = Some(SanitizedErrorMessage::new(
                "Redfish GPU topology record is missing a fabric GUID",
            ));
            return;
        }
        Err(error) => {
            *identity_error = Some(SanitizedErrorMessage::new(error));
            return;
        }
    };
    match by_uid.entry(uid) {
        Entry::Vacant(entry) => {
            entry.insert(PhysicalGpu {
                uid,
                processor_uuid: processor_uuid.map(str::to_string),
            });
        }
        Entry::Occupied(entry) if entry.get().processor_uuid.as_deref() != processor_uuid => {
            *identity_error = Some(SanitizedErrorMessage::new(
                "Redfish GPU fabric GUID maps to multiple processor UUIDs",
            ));
        }
        Entry::Occupied(_) => {}
    }
}

pub fn build_physical_evidence(inventories: &[NodeInventory]) -> PhysicalEvidence {
    PhysicalEvidence {
        compute_nodes: inventories
            .iter()
            .filter_map(extract_compute_evidence)
            .collect(),
    }
}

pub fn resolve_compute_memberships(
    physical_nodes: &[PhysicalComputeNode],
    nmx_nodes: &mut [ComputeNode],
) -> Vec<UnmatchedTarget> {
    let mut unmatched = Vec::new();
    for physical in physical_nodes {
        if physical.identity_error.is_some() || physical.gpu_uids.is_empty() {
            unmatched.push(unmatched_compute_target(
                physical,
                MembershipState::Unavailable,
                "invalid_redfish_gpu_identity",
            ));
            continue;
        }
        let exact = nmx_nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| {
                (!physical.gpu_uids.is_empty()
                    && uid_set(&node.gpu_uids)
                        .is_some_and(|uids| !uids.is_empty() && uids == physical.gpu_uids)
                    && compute_locations_compatible(physical, &node.location))
                .then_some(index)
            })
            .collect::<Vec<_>>();
        let overlaps = nmx_nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| {
                uid_set(&node.gpu_uids)
                    .is_some_and(|uids| !uids.is_disjoint(&physical.gpu_uids))
                    .then_some(index)
            })
            .collect::<Vec<_>>();

        let (indices, state, reason) = match exact.as_slice() {
            [_] => (
                exact,
                MembershipState::Verified,
                "exact_gpu_identity_set_match",
            ),
            [] if overlaps.is_empty() => {
                unmatched.push(unmatched_compute_target(
                    physical,
                    MembershipState::Unmatched,
                    "no_nmx_gpu_identity_overlap",
                ));
                continue;
            }
            [] => (
                overlaps,
                MembershipState::Unresolved,
                "incomplete_or_location_mismatched_gpu_identity_set",
            ),
            _ => (
                exact,
                MembershipState::Conflicting,
                "multiple_nmx_compute_nodes_match",
            ),
        };
        for index in indices {
            let membership = compute_membership(physical, state, reason);
            nmx_nodes[index].memberships.push(membership);
        }
    }
    unmatched
}

pub fn resolve_switch_memberships(
    observed_at: &str,
    physical_nodes: &[PhysicalSwitchNode],
    nmx_nodes: &mut [SwitchNode],
) -> Vec<UnmatchedTarget> {
    let mut unmatched = Vec::new();
    for physical in physical_nodes {
        let exact = nmx_nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| {
                (!physical.asic_uids.is_empty()
                    && uid_set(&node.switch_uids).is_some_and(|uids| uids == physical.asic_uids)
                    && locations_compatible(physical.location.as_ref(), &node.location))
                .then_some(index)
            })
            .collect::<Vec<_>>();
        let overlaps = nmx_nodes
            .iter()
            .enumerate()
            .filter_map(|(index, node)| {
                uid_set(&node.switch_uids)
                    .is_some_and(|uids| !uids.is_disjoint(&physical.asic_uids))
                    .then_some(index)
            })
            .collect::<Vec<_>>();

        let (indices, state, reason) = match exact.as_slice() {
            [_] => (
                exact,
                MembershipState::Verified,
                "exact_asic_identity_set_match",
            ),
            [] if physical.asic_uids.is_empty() => {
                unmatched.push(unmatched_switch_target(
                    physical,
                    observed_at,
                    MembershipState::Unavailable,
                    "invalid_nvue_asic_identity",
                ));
                continue;
            }
            [] if overlaps.is_empty() => {
                unmatched.push(unmatched_switch_target(
                    physical,
                    observed_at,
                    MembershipState::Unmatched,
                    "no_nmx_asic_identity_overlap",
                ));
                continue;
            }
            [] => (
                overlaps,
                MembershipState::Unresolved,
                "incomplete_or_location_mismatched_asic_identity_set",
            ),
            _ => (
                exact,
                MembershipState::Conflicting,
                "multiple_nmx_switch_nodes_match",
            ),
        };
        for index in indices {
            let membership = switch_membership(physical, observed_at, state, reason);
            nmx_nodes[index].memberships.push(membership);
        }
    }
    unmatched
}

fn compute_membership(
    physical: &PhysicalComputeNode,
    state: MembershipState,
    reason_code: &str,
) -> Membership {
    membership(
        &physical.bmc_mac,
        &physical.observed_at,
        &physical.gpu_uids,
        state,
        reason_code,
        physical
            .gpus
            .iter()
            .map(|gpu| PhysicalDeviceEvidence {
                uid: format_uid(gpu.uid),
                canonical_component_uuid: gpu.processor_uuid.clone(),
            })
            .collect(),
    )
}

fn switch_membership(
    physical: &PhysicalSwitchNode,
    observed_at: &str,
    state: MembershipState,
    reason_code: &str,
) -> Membership {
    Membership {
        component_key: ComponentKey {
            bmc_mac: physical.bmc_mac.clone(),
        },
        state,
        reason_code: reason_code.to_string(),
        observed_at: observed_at.to_string(),
        evidence: MembershipEvidence {
            fabric_location: None,
            expected_device_count: physical.asic_uids.len(),
            physical_devices: physical
                .asic_uids
                .iter()
                .copied()
                .map(|uid| PhysicalDeviceEvidence {
                    uid: format_uid(uid),
                    canonical_component_uuid: None,
                })
                .collect(),
        },
    }
}

fn membership(
    bmc_mac: &str,
    observed_at: &str,
    physical_uids: &BTreeSet<u64>,
    state: MembershipState,
    reason_code: &str,
    physical_devices: Vec<PhysicalDeviceEvidence>,
) -> Membership {
    Membership {
        component_key: ComponentKey {
            bmc_mac: bmc_mac.to_string(),
        },
        state,
        reason_code: reason_code.to_string(),
        observed_at: observed_at.to_string(),
        evidence: MembershipEvidence {
            fabric_location: None,
            expected_device_count: physical_uids.len(),
            physical_devices,
        },
    }
}

fn unmatched_compute_target(
    physical: &PhysicalComputeNode,
    state: MembershipState,
    reason_code: &str,
) -> UnmatchedTarget {
    UnmatchedTarget {
        component_type: ComponentType::ComputeNode,
        membership: membership(
            &physical.bmc_mac,
            &physical.observed_at,
            &physical.gpu_uids,
            state,
            reason_code,
            physical
                .gpus
                .iter()
                .map(|gpu| PhysicalDeviceEvidence {
                    uid: format_uid(gpu.uid),
                    canonical_component_uuid: gpu.processor_uuid.clone(),
                })
                .collect(),
        ),
    }
}

fn unmatched_switch_target(
    physical: &PhysicalSwitchNode,
    observed_at: &str,
    state: MembershipState,
    reason_code: &str,
) -> UnmatchedTarget {
    UnmatchedTarget {
        component_type: ComponentType::NvlinkSwitch,
        membership: Membership {
            component_key: ComponentKey {
                bmc_mac: physical.bmc_mac.clone(),
            },
            state,
            reason_code: reason_code.to_string(),
            observed_at: observed_at.to_string(),
            evidence: MembershipEvidence {
                fabric_location: physical.location.clone(),
                expected_device_count: physical.asic_uids.len(),
                physical_devices: physical
                    .asic_uids
                    .iter()
                    .copied()
                    .map(|uid| PhysicalDeviceEvidence {
                        uid: format_uid(uid),
                        canonical_component_uuid: None,
                    })
                    .collect(),
            },
        },
    }
}

pub fn unavailable_switch_target(
    bmc_mac: &str,
    observed_at: &str,
    reason_code: &str,
) -> UnmatchedTarget {
    UnmatchedTarget {
        component_type: ComponentType::NvlinkSwitch,
        membership: Membership {
            component_key: ComponentKey {
                bmc_mac: bmc_mac.to_string(),
            },
            state: MembershipState::Unavailable,
            reason_code: reason_code.to_string(),
            observed_at: observed_at.to_string(),
            evidence: MembershipEvidence {
                fabric_location: None,
                expected_device_count: 0,
                physical_devices: Vec::new(),
            },
        },
    }
}

fn uid_set(values: &[String]) -> Option<BTreeSet<u64>> {
    values
        .iter()
        .map(|value| parse_guid(value))
        .collect::<Result<BTreeSet<_>, _>>()
        .ok()
}

fn locations_compatible(physical: Option<&FabricLocation>, fabric: &FabricLocation) -> bool {
    physical.is_none_or(|physical| {
        physical.chassis_serial_number == fabric.chassis_serial_number
            && physical.tray_index == fabric.tray_index
            && physical.slot_id == fabric.slot_id
    })
}

fn compute_locations_compatible(physical: &PhysicalComputeNode, fabric: &FabricLocation) -> bool {
    physical
        .chassis_serial_number
        .as_ref()
        .is_none_or(|serial| serial == &fabric.chassis_serial_number)
        && physical
            .tray_index
            .is_none_or(|tray| tray == fabric.tray_index)
        && physical.slot_id.is_none_or(|slot| slot == fabric.slot_id)
        && physical.host_id.is_none_or(|host| host == fabric.host_id)
}

pub fn format_uid(uid: u64) -> String {
    format!("0x{uid:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_fep_guid_forms_without_fuzzy_matching() {
        assert_eq!(
            parse_guid("64:33:AA:03:00:D6:7C:80").unwrap(),
            0x6433_aa03_00d6_7c80
        );
        assert_eq!(
            normalize_gpu_guid(
                Some("80:7c:d6:00:03:aa:33:64"),
                Some("64:33:aa:03:00:d6:7c:80")
            )
            .unwrap(),
            Some(0x6433_aa03_00d6_7c80)
        );
        assert!(parse_guid("6433aa0300d67c8").is_err());
        assert!(parse_guid("0000000000000000").is_err());
        assert!(
            normalize_gpu_guid(
                Some("80:7c:d6:00:03:aa:33:64"),
                Some("64:33:aa:03:00:d6:7c:a0")
            )
            .is_err()
        );
    }

    #[test]
    fn incomplete_or_conflicting_gpu_records_mark_identity_invalid() {
        let mut by_uid = BTreeMap::new();
        let mut error = None;
        record_gpu_identity(&mut by_uid, &mut error, Ok(Some(1)), Some("gpu-1"));
        record_gpu_identity(&mut by_uid, &mut error, Ok(None), Some("gpu-2"));
        assert!(error.is_some());

        let mut by_uid = BTreeMap::new();
        let mut error = None;
        record_gpu_identity(&mut by_uid, &mut error, Ok(Some(1)), Some("gpu-1"));
        record_gpu_identity(&mut by_uid, &mut error, Ok(Some(1)), Some("gpu-2"));
        assert!(error.is_some());
        assert_eq!(
            by_uid.get(&1).and_then(|gpu| gpu.processor_uuid.as_deref()),
            Some("gpu-1")
        );

        let mut by_uid = BTreeMap::new();
        let mut error = None;
        record_gpu_identity(&mut by_uid, &mut error, Ok(Some(1)), Some("gpu-1"));
        record_gpu_identity(&mut by_uid, &mut error, Ok(Some(1)), Some("gpu-1"));
        assert!(error.is_none());
    }

    fn location() -> FabricLocation {
        FabricLocation {
            chassis_serial_number: "serial".into(),
            tray_index: 1,
            chassis_id: 2,
            slot_id: 3,
            host_id: 4,
        }
    }

    #[test]
    fn exact_complete_gpu_set_verifies_membership() {
        let physical = PhysicalComputeNode {
            bmc_mac: "00:11:22:33:44:55".into(),
            observed_at: "now".into(),
            gpu_uids: BTreeSet::from([1, 2]),
            gpus: vec![
                PhysicalGpu {
                    uid: 1,
                    processor_uuid: Some("gpu-1".into()),
                },
                PhysicalGpu {
                    uid: 2,
                    processor_uuid: Some("gpu-2".into()),
                },
            ],
            chassis_serial_number: Some("serial".into()),
            tray_index: Some(1),
            slot_id: Some(3),
            host_id: Some(4),
            identity_error: None,
        };
        let nmx = ComputeNode {
            location: location(),
            expected_gpu_count: 2,
            gpu_uids: vec![format_uid(1), format_uid(2)],
            memberships: Vec::new(),
        };
        let mut nodes = vec![nmx.clone()];
        let unmatched = resolve_compute_memberships(std::slice::from_ref(&physical), &mut nodes);
        assert!(unmatched.is_empty());
        assert_eq!(nodes[0].memberships.len(), 1);
        assert_eq!(nodes[0].memberships[0].state, MembershipState::Verified);
        let json = serde_json::to_value(&nodes[0]).unwrap();
        assert!(json.get("location").is_some());
        assert!(json.get("gpuUids").is_some());
        assert!(json["memberships"][0].get("domainUuid").is_none());
        assert!(
            json["memberships"][0]["evidence"]
                .get("fabricLocation")
                .is_none()
        );
        assert!(json["memberships"][0]["evidence"].get("nmxUids").is_none());
        assert!(
            json["memberships"][0]["evidence"]
                .get("physicalUids")
                .is_none()
        );
        assert!(json["memberships"][0]["evidence"].get("matches").is_none());
        assert_eq!(
            json["memberships"][0]["evidence"]["physicalDevices"][0]["canonicalComponentUuid"],
            "gpu-1"
        );

        let mut invalid = physical.clone();
        invalid.identity_error = Some(SanitizedErrorMessage::new("incomplete GPU evidence"));
        let mut invalid_nodes = vec![nmx.clone()];
        let unmatched = resolve_compute_memberships(&[invalid], &mut invalid_nodes);
        assert_eq!(unmatched.len(), 1);
        assert_eq!(unmatched[0].membership.state, MembershipState::Unavailable);
        assert!(invalid_nodes[0].memberships.is_empty());

        let mut partial = vec![ComputeNode {
            gpu_uids: vec![format_uid(1)],
            ..nmx
        }];
        let unmatched = resolve_compute_memberships(&[physical], &mut partial);
        assert!(unmatched.is_empty());
        assert_eq!(partial[0].memberships[0].state, MembershipState::Unresolved);
    }

    #[test]
    fn switch_membership_requires_exact_set_and_parent_location() {
        let physical = PhysicalSwitchNode {
            bmc_mac: "00:11:22:33:44:66".into(),
            location: Some(location()),
            asic_uids: BTreeSet::from([10, 20]),
        };
        let fabric = SwitchNode {
            location: location(),
            expected_asic_count: 2,
            switch_uids: vec![format_uid(10), format_uid(20)],
            memberships: Vec::new(),
        };
        let mut nodes = vec![fabric.clone()];
        let unmatched =
            resolve_switch_memberships("now", std::slice::from_ref(&physical), &mut nodes);
        assert!(unmatched.is_empty());
        assert_eq!(nodes[0].memberships.len(), 1);
        assert_eq!(nodes[0].memberships[0].state, MembershipState::Verified);

        let mut wrong_location = fabric;
        wrong_location.location.slot_id += 1;
        let mut nodes = vec![wrong_location];
        let unmatched = resolve_switch_memberships("now", &[physical], &mut nodes);
        assert!(unmatched.is_empty());
        assert_eq!(nodes[0].memberships[0].state, MembershipState::Unresolved);
    }

    #[test]
    fn empty_gpu_sets_never_verify_membership() {
        let physical = PhysicalComputeNode {
            bmc_mac: "00:11:22:33:44:55".into(),
            observed_at: "now".into(),
            gpu_uids: BTreeSet::new(),
            gpus: Vec::new(),
            chassis_serial_number: None,
            tray_index: None,
            slot_id: None,
            host_id: None,
            identity_error: None,
        };
        let nmx = ComputeNode {
            location: location(),
            expected_gpu_count: 0,
            gpu_uids: Vec::new(),
            memberships: Vec::new(),
        };
        let mut nodes = vec![nmx];
        let unmatched = resolve_compute_memberships(&[physical], &mut nodes);
        assert_eq!(unmatched.len(), 1);
        assert_eq!(unmatched[0].membership.state, MembershipState::Unavailable);
        assert!(nodes[0].memberships.is_empty());
    }
}
