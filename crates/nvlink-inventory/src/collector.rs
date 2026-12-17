// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::time::Duration;

use bmc_error::SanitizedErrorMessage;
use bmc_inventory::config::Target;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::identity::{resolve_compute_memberships, resolve_switch_memberships};
use crate::models::{
    BATCH_SCHEMA_VERSION, CatalogState, CollectionError, CollectorIdentity, FABRIC_SCHEMA_VERSION,
    FabricSnapshot, NvlinkBatch, PhysicalEvidence,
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

    let controllers = collect_controllers(&nvos_targets, timeout).await;
    let (switches, nvue_errors) =
        collect_switch_evidence(nvos_targets, insecure_tls, timeout).await?;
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

    let data = by_domain
        .into_values()
        .map(|controller| {
            let domain_uuid = controller.controller.domain_uuid.clone();
            let source_id = format!("nmxc:{domain_uuid}");
            let snapshot_id = Uuid::new_v5(
                &SNAPSHOT_NAMESPACE,
                format!("{source_id}:{collected_at}").as_bytes(),
            )
            .to_string();
            let mut errors = nvue_errors.clone();
            let mut memberships = Vec::new();
            if matches!(controller.catalog_status.state, CatalogState::Complete) {
                memberships.extend(resolve_compute_memberships(
                    &domain_uuid,
                    &physical_evidence.compute_nodes,
                    &controller.catalog.compute_nodes,
                ));
                memberships.extend(resolve_switch_memberships(
                    &domain_uuid,
                    &collected_at,
                    &switches,
                    &controller.catalog.switch_nodes,
                ));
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
                memberships,
                errors,
            }
        })
        .collect();
    Ok(NvlinkBatch {
        schema_version: BATCH_SCHEMA_VERSION,
        collector: CollectorIdentity {
            version: bmc_inventory::COLLECTOR_VERSION,
        },
        data,
    })
}

fn empty_batch() -> NvlinkBatch {
    NvlinkBatch {
        schema_version: BATCH_SCHEMA_VERSION,
        collector: CollectorIdentity {
            version: bmc_inventory::COLLECTOR_VERSION,
        },
        data: Vec::new(),
    }
}

async fn collect_controllers(
    targets: &[Target],
    timeout: Duration,
) -> Vec<nmxc::ControllerSnapshot> {
    let ips = targets
        .iter()
        .filter_map(|target| target.nvos.as_ref().map(|nvos| nvos.ip))
        .collect::<BTreeSet<_>>();
    let mut tasks = tokio::task::JoinSet::new();
    for ip in ips {
        tasks.spawn(async move {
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
) -> Result<
    (Vec<crate::models::PhysicalSwitchNode>, Vec<CollectionError>),
    Box<dyn Error + Send + Sync>,
> {
    let client = NvueClient::new(insecure_tls, timeout)?;
    let mut tasks = tokio::task::JoinSet::new();
    for target in targets {
        let client = client.clone();
        tasks.spawn(async move {
            let mac = target.mac.to_string();
            (mac, client.collect_switch(&target).await)
        });
    }
    let mut switches = Vec::new();
    let mut errors = Vec::new();
    while let Some(result) = tasks.join_next().await {
        match result {
            Ok((_mac, Ok(switch))) => switches.push(switch),
            Ok((mac, Err(error))) => errors.push(CollectionError {
                operation: format!("NVUE switch identity for {mac}"),
                message: SanitizedErrorMessage::new(error.to_string()),
            }),
            Err(error) => errors.push(CollectionError {
                operation: "NVUE switch identity".to_string(),
                message: SanitizedErrorMessage::new(error.to_string()),
            }),
        }
    }
    Ok((switches, errors))
}
