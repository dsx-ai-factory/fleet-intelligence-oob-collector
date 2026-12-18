// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use bmc_error::SanitizedErrorMessage;
use bmc_inventory::config::Target;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::identity::{
    resolve_compute_memberships, resolve_switch_memberships, unavailable_switch_target,
};
use crate::models::{
    BATCH_SCHEMA_VERSION, CatalogState, CollectionError, CollectorIdentity, FABRIC_SCHEMA_VERSION,
    FabricSnapshot, MembershipState, NvlinkBatch, PhysicalEvidence, UnmatchedTarget,
};
use crate::{nmxc, nvue::NvueClient};

const SNAPSHOT_NAMESPACE: Uuid = Uuid::from_u128(0x44cc_dd6e_484a_49b9_9b8c_47d3_3c98_a70d);
const CONTROLLER_DISCOVERY_RETRY_DELAY: Duration = Duration::from_secs(1);

pub async fn collect_batch(
    targets: &[Target],
    physical_evidence: &PhysicalEvidence,
    insecure_tls: bool,
    timeout: Duration,
    validity: Duration,
    concurrency: usize,
) -> Result<NvlinkBatch, Box<dyn Error + Send + Sync>> {
    if validity.is_zero() {
        return Err("NVLink snapshot validity must be greater than zero".into());
    }
    let nvos_targets = targets
        .iter()
        .filter(|target| target.nvos.is_some())
        .cloned()
        .collect::<Vec<_>>();
    if nvos_targets.is_empty() {
        return Ok(empty_batch());
    }

    let controllers = collect_controllers(&nvos_targets, timeout, concurrency).await;
    let (switches, nvue_errors, failed_nvue_targets) =
        collect_switch_evidence(nvos_targets, insecure_tls, timeout, concurrency).await?;
    let now = OffsetDateTime::now_utc();
    let collected_at = now.format(&Rfc3339)?;
    let valid_until = (now + validity).format(&Rfc3339)?;
    let mut by_domain = BTreeMap::new();
    for controller in controllers {
        let domain_uuid = controller.controller.domain_uuid.clone();
        match by_domain.entry(domain_uuid) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(controller);
            }
            std::collections::btree_map::Entry::Occupied(mut entry)
                if entry.get().catalog_status.state != CatalogState::Complete
                    && controller.catalog_status.state == CatalogState::Complete =>
            {
                entry.insert(controller);
            }
            std::collections::btree_map::Entry::Occupied(_) => {}
        }
    }

    let mut data = by_domain
        .into_values()
        .map(|mut controller| {
            let domain_uuid = controller.controller.domain_uuid.clone();
            let source_id = format!("nmxc:{domain_uuid}");
            let snapshot_id = Uuid::new_v5(
                &SNAPSHOT_NAMESPACE,
                format!("{source_id}:{collected_at}").as_bytes(),
            )
            .to_string();
            let mut errors = nvue_errors.clone();
            if matches!(controller.catalog_status.state, CatalogState::Complete) {
                let _ = resolve_compute_memberships(
                    &physical_evidence.compute_nodes,
                    &mut controller.catalog.compute_nodes,
                );
                let _ = resolve_switch_memberships(
                    &collected_at,
                    &switches,
                    &mut controller.catalog.switch_nodes,
                );
            } else {
                errors.push(CollectionError {
                    operation: "NMX-C catalog validation".to_string(),
                    message: SanitizedErrorMessage::new(
                        "membership resolution skipped because the repeated catalog is not complete and stable",
                    ),
                });
            }
            FabricSnapshot {
                schema_version: FABRIC_SCHEMA_VERSION,
                source_id,
                snapshot_id,
                collected_at: collected_at.clone(),
                valid_until: valid_until.clone(),
                controller: controller.controller,
                catalog_status: controller.catalog_status,
                compute_nodes: controller.catalog.compute_nodes,
                switch_nodes: controller.catalog.switch_nodes,
                errors,
            }
        })
        .collect::<Vec<_>>();
    reconcile_cross_domain_memberships(&mut data);
    let attached_targets = attached_target_macs(&data);

    let mut no_compute_nodes = Vec::new();
    let mut unmatched_targets =
        resolve_compute_memberships(&physical_evidence.compute_nodes, &mut no_compute_nodes);
    let mut no_switch_nodes = Vec::new();
    unmatched_targets.extend(resolve_switch_memberships(
        &collected_at,
        &switches,
        &mut no_switch_nodes,
    ));
    unmatched_targets.extend(failed_nvue_targets.iter().map(|mac| {
        unavailable_switch_target(mac, &collected_at, "nvue_identity_collection_failed")
    }));
    let unmatched_targets = unique_unattached_targets(unmatched_targets, &attached_targets);

    Ok(NvlinkBatch {
        schema_version: BATCH_SCHEMA_VERSION,
        collector: CollectorIdentity {
            version: bmc_inventory::COLLECTOR_VERSION,
        },
        data,
        unmatched_targets,
    })
}

fn empty_batch() -> NvlinkBatch {
    NvlinkBatch {
        schema_version: BATCH_SCHEMA_VERSION,
        collector: CollectorIdentity {
            version: bmc_inventory::COLLECTOR_VERSION,
        },
        data: Vec::new(),
        unmatched_targets: Vec::new(),
    }
}

fn reconcile_cross_domain_memberships(snapshots: &mut [FabricSnapshot]) {
    let mut verified_counts = BTreeMap::<String, usize>::new();
    for snapshot in snapshots.iter() {
        for membership in snapshot
            .compute_nodes
            .iter()
            .flat_map(|node| &node.memberships)
            .chain(
                snapshot
                    .switch_nodes
                    .iter()
                    .flat_map(|node| &node.memberships),
            )
            .filter(|membership| membership.state == MembershipState::Verified)
        {
            *verified_counts
                .entry(membership.component_key.bmc_mac.clone())
                .or_default() += 1;
        }
    }

    for snapshot in snapshots {
        for memberships in snapshot
            .compute_nodes
            .iter_mut()
            .map(|node| &mut node.memberships)
            .chain(
                snapshot
                    .switch_nodes
                    .iter_mut()
                    .map(|node| &mut node.memberships),
            )
        {
            memberships.retain(|membership| {
                verified_counts
                    .get(&membership.component_key.bmc_mac)
                    .is_none_or(|_| membership.state == MembershipState::Verified)
            });
            for membership in memberships {
                if verified_counts
                    .get(&membership.component_key.bmc_mac)
                    .is_some_and(|count| *count > 1)
                {
                    membership.state = MembershipState::Conflicting;
                    membership.reason_code =
                        "multiple_nmx_domains_match_component_identity".to_string();
                }
            }
        }
    }
}

fn attached_target_macs(snapshots: &[FabricSnapshot]) -> BTreeSet<String> {
    snapshots
        .iter()
        .flat_map(|snapshot| {
            snapshot
                .compute_nodes
                .iter()
                .flat_map(|node| &node.memberships)
                .chain(
                    snapshot
                        .switch_nodes
                        .iter()
                        .flat_map(|node| &node.memberships),
                )
        })
        .map(|membership| membership.component_key.bmc_mac.clone())
        .collect()
}

fn unique_unattached_targets(
    candidates: Vec<UnmatchedTarget>,
    attached_targets: &BTreeSet<String>,
) -> Vec<UnmatchedTarget> {
    candidates
        .into_iter()
        .filter(|target| {
            !attached_targets.contains(target.membership.component_key.bmc_mac.as_str())
        })
        .map(|target| (target.membership.component_key.bmc_mac.clone(), target))
        .collect::<BTreeMap<_, _>>()
        .into_values()
        .collect()
}

async fn collect_controllers(
    targets: &[Target],
    timeout: Duration,
    concurrency: usize,
) -> Vec<nmxc::ControllerSnapshot> {
    let ips = targets
        .iter()
        .filter_map(|target| target.nvos.as_ref().map(|nvos| nvos.ip))
        .collect::<BTreeSet<_>>();
    let mut tasks = tokio::task::JoinSet::new();
    let permits = Arc::new(tokio::sync::Semaphore::new(concurrency.max(1)));
    for ip in ips {
        let permits = Arc::clone(&permits);
        tasks.spawn(async move {
            let _permit = permits
                .acquire_owned()
                .await
                .expect("NVLink collection semaphore remains open");
            let mut result = nmxc::collect(ip, timeout).await;
            if result.is_err() {
                tokio::time::sleep(CONTROLLER_DISCOVERY_RETRY_DELAY).await;
                result = nmxc::collect(ip, timeout).await;
            }
            (ip, result)
        });
    }
    let mut controllers = Vec::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok((_ip, Ok(controller))) => controllers.push(controller),
            Ok((ip, Err(error))) => tracing::debug!(
                endpoint = %ip,
                error = %SanitizedErrorMessage::new(error.to_string()),
                "NVOS endpoint did not provide a complete NMX-C identity catalog"
            ),
            Err(error) => tracing::warn!(
                error = %SanitizedErrorMessage::new(error.to_string()),
                "NMX-C discovery task failed"
            ),
        }
    }
    controllers
}

async fn collect_switch_evidence(
    targets: Vec<Target>,
    insecure_tls: bool,
    timeout: Duration,
    concurrency: usize,
) -> Result<
    (
        Vec<crate::models::PhysicalSwitchNode>,
        Vec<CollectionError>,
        Vec<String>,
    ),
    Box<dyn Error + Send + Sync>,
> {
    let client = NvueClient::new(insecure_tls, timeout)?;
    let mut tasks = tokio::task::JoinSet::new();
    let permits = Arc::new(tokio::sync::Semaphore::new(concurrency.max(1)));
    for target in targets {
        let client = client.clone();
        let permits = Arc::clone(&permits);
        tasks.spawn(async move {
            let _permit = permits
                .acquire_owned()
                .await
                .expect("NVLink collection semaphore remains open");
            let mac = target.mac.to_string();
            (mac, client.collect_switch(&target).await)
        });
    }
    let mut switches = Vec::new();
    let mut errors = Vec::new();
    let mut failed_targets = Vec::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok((_mac, Ok(switch))) => switches.push(switch),
            Ok((mac, Err(error))) => {
                errors.push(CollectionError {
                    operation: format!("NVUE switch identity for {mac}"),
                    message: SanitizedErrorMessage::new(error.to_string()),
                });
                failed_targets.push(mac);
            }
            Err(error) => errors.push(CollectionError {
                operation: "NVUE switch identity".to_string(),
                message: SanitizedErrorMessage::new(error.to_string()),
            }),
        }
    }
    Ok((switches, errors, failed_targets))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{
        CatalogStatus, ComponentKey, ComputeNode, ControllerIdentity, FabricLocation, Membership,
        MembershipEvidence,
    };

    fn snapshot(domain: &str, state: MembershipState) -> FabricSnapshot {
        FabricSnapshot {
            schema_version: FABRIC_SCHEMA_VERSION,
            source_id: format!("nmxc:{domain}"),
            snapshot_id: format!("snapshot:{domain}"),
            collected_at: "2026-01-01T00:00:00Z".into(),
            valid_until: "2026-01-02T00:00:00Z".into(),
            controller: ControllerIdentity {
                domain_uuid: domain.into(),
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
                gpu_records: 1,
                switch_node_count: 0,
                switch_node_records: 0,
                switch_asic_records: 0,
                repeated_read_matched: true,
            },
            compute_nodes: vec![ComputeNode {
                location: FabricLocation {
                    chassis_serial_number: "serial".into(),
                    tray_index: 1,
                    chassis_id: 1,
                    slot_id: 1,
                    host_id: 1,
                },
                expected_gpu_count: 1,
                gpu_uids: vec!["0x0000000000000001".into()],
                memberships: vec![Membership {
                    component_key: ComponentKey {
                        bmc_mac: "00:11:22:33:44:55".into(),
                    },
                    state,
                    reason_code: "fixture".into(),
                    observed_at: "2026-01-01T00:00:00Z".into(),
                    evidence: MembershipEvidence {
                        fabric_location: None,
                        expected_device_count: 1,
                        physical_devices: Vec::new(),
                    },
                }],
            }],
            switch_nodes: Vec::new(),
            errors: Vec::new(),
        }
    }

    #[test]
    fn unique_cross_domain_exact_match_discards_weaker_candidates() {
        let mut snapshots = vec![
            snapshot("domain-a", MembershipState::Verified),
            snapshot("domain-b", MembershipState::Unresolved),
        ];
        reconcile_cross_domain_memberships(&mut snapshots);

        assert_eq!(snapshots[0].compute_nodes[0].memberships.len(), 1);
        assert_eq!(
            snapshots[0].compute_nodes[0].memberships[0].state,
            MembershipState::Verified
        );
        assert!(snapshots[1].compute_nodes[0].memberships.is_empty());
    }

    #[test]
    fn duplicate_cross_domain_exact_matches_are_conflicting() {
        let mut snapshots = vec![
            snapshot("domain-a", MembershipState::Verified),
            snapshot("domain-b", MembershipState::Verified),
        ];
        reconcile_cross_domain_memberships(&mut snapshots);

        for snapshot in snapshots {
            let membership = &snapshot.compute_nodes[0].memberships[0];
            assert_eq!(membership.state, MembershipState::Conflicting);
            assert_eq!(
                membership.reason_code,
                "multiple_nmx_domains_match_component_identity"
            );
        }
    }
}
