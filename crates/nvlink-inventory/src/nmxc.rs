// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::net::IpAddr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use libnmxc::nmxc_model::nmx_controller_client::NmxControllerClient;
use libnmxc::nmxc_model::{
    self, ClientHello, GetComputeNodeCountRequest, GetComputeNodeInfoListRequest,
    GetGpuInfoListRequest, GetSwitchInfoListRequest, GetSwitchNodeCountRequest,
    GetSwitchNodeInfoListRequest, ProtoMsgMajorVersion, ProtoMsgMinorVersion, ServerHeader,
    StReturnCode,
};
use tonic::transport::Channel;
use uuid::Uuid;

use crate::identity::format_uid;
use crate::models::{
    CatalogState, CatalogStatus, ComputeNode, ControllerIdentity, FabricLocation, NmxcCatalog,
    SwitchNode,
};

const GATEWAY_ID_PREFIX: &str = "fleetint-oob";
const RPC_SETTLE_DELAY: Duration = Duration::from_millis(100);
pub const NMXC_GRPC_PORT: u16 = 9370;

pub struct ControllerSnapshot {
    pub controller: ControllerIdentity,
    pub catalog: NmxcCatalog,
    pub catalog_status: CatalogStatus,
}

pub async fn collect(
    ip: IpAddr,
    timeout: Duration,
) -> Result<ControllerSnapshot, Box<dyn std::error::Error + Send + Sync>> {
    let endpoint = match ip {
        IpAddr::V4(ip) => format!("http://{ip}:{NMXC_GRPC_PORT}"),
        IpAddr::V6(ip) => format!("http://[{ip}]:{NMXC_GRPC_PORT}"),
    };
    let mut client = connect(&endpoint, timeout).await?;
    let gateway_nonce = format!(
        "{}:{ip}:{}",
        std::process::id(),
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
    );
    let gateway_id = format!(
        "{GATEWAY_ID_PREFIX}-{}",
        Uuid::new_v5(&Uuid::NAMESPACE_OID, gateway_nonce.as_bytes())
    );
    let hello = hello(&mut client, timeout, &gateway_id).await?;
    let controller = map_hello(hello)?;
    tokio::time::sleep(RPC_SETTLE_DELAY).await;
    let first = read_catalog(&endpoint, timeout, &controller, &gateway_id).await?;
    tokio::time::sleep(RPC_SETTLE_DELAY).await;
    let second = read_catalog(&endpoint, timeout, &controller, &gateway_id).await?;
    let repeated_read_matched = first == second;
    let catalog = second;
    let count_matches = catalog.compute_node_count as usize == catalog.compute_nodes.len()
        && catalog.switch_node_count as usize == catalog.switch_nodes.len()
        && catalog
            .compute_nodes
            .iter()
            .all(|node| node.expected_gpu_count as usize == node.gpu_uids.len())
        && catalog
            .switch_nodes
            .iter()
            .all(|node| node.expected_asic_count as usize == node.switch_uids.len())
        && catalog
            .compute_nodes
            .iter()
            .map(|node| node.gpu_uids.len())
            .sum::<usize>()
            == catalog.gpu_records
        && catalog
            .switch_nodes
            .iter()
            .map(|node| node.switch_uids.len())
            .sum::<usize>()
            == catalog.switch_asic_records
        && switch_uids_are_unique(&catalog.switch_nodes);
    let state = if !repeated_read_matched {
        CatalogState::Unstable
    } else if !count_matches {
        CatalogState::Incomplete
    } else {
        CatalogState::Complete
    };
    let catalog_status = CatalogStatus {
        state,
        compute_node_count: catalog.compute_node_count,
        compute_node_records: catalog.compute_nodes.len(),
        gpu_records: catalog.gpu_records,
        switch_node_count: catalog.switch_node_count,
        switch_node_records: catalog.switch_nodes.len(),
        switch_asic_records: catalog.switch_asic_records,
        repeated_read_matched,
    };
    Ok(ControllerSnapshot {
        controller,
        catalog,
        catalog_status,
    })
}

async fn hello(
    client: &mut NmxControllerClient<Channel>,
    timeout: Duration,
    gateway_id: &str,
) -> Result<nmxc_model::ServerHello, Box<dyn std::error::Error + Send + Sync>> {
    let response = with_timeout(
        timeout,
        "Hello",
        client.hello(ClientHello {
            gateway_id: gateway_id.to_string(),
            major_version: ProtoMsgMajorVersion::ProtoMsgMajorVersion as i32,
            minor_version: ProtoMsgMinorVersion::ProtoMsgMinorVersion as i32,
        }),
    )
    .await?
    .into_inner();
    validate_header("Hello", response.server_header.as_ref(), None)?;
    Ok(response)
}

fn map_hello(
    hello: nmxc_model::ServerHello,
) -> Result<ControllerIdentity, Box<dyn std::error::Error + Send + Sync>> {
    let header = hello
        .server_header
        .ok_or("Hello response missing server_header")?;
    let domain_uuid = Uuid::parse_str(&header.domain_uuid)
        .map_err(|_| "Hello response contains an invalid domain UUID")?
        .to_string();
    let application_uuid = Uuid::parse_str(&header.app_uuid)
        .map_err(|_| "Hello response contains an invalid application UUID")?
        .to_string();
    Ok(ControllerIdentity {
        domain_uuid,
        application_uuid,
        application_version: header.app_ver,
        protocol_major: hello.major_version,
        protocol_minor: hello.minor_version,
        capabilities: hello.capabilities,
    })
}

async fn read_catalog(
    endpoint: &str,
    timeout: Duration,
    controller: &ControllerIdentity,
    gateway_id: &str,
) -> Result<NmxcCatalog, Box<dyn std::error::Error + Send + Sync>> {
    // The deployed NMX-C closes a transport session after a small number of
    // requests. Keep the logical gateway session, but use a fresh transport
    // connection for each RPC as the official protocol permits.
    let mut client = connect(endpoint, timeout).await?;
    let compute_count = with_timeout(
        timeout,
        "GetComputeNodeCount",
        client.get_compute_node_count(GetComputeNodeCountRequest {
            context: None,
            gateway_id: gateway_id.to_string(),
            ..Default::default()
        }),
    )
    .await?
    .into_inner();
    validate_header(
        "GetComputeNodeCount",
        compute_count.server_header.as_ref(),
        Some(controller),
    )?;
    tokio::time::sleep(RPC_SETTLE_DELAY).await;
    let mut client = connect(endpoint, timeout).await?;
    let compute_nodes = with_timeout(
        timeout,
        "GetComputeNodeInfoList",
        client.get_compute_node_info_list(GetComputeNodeInfoListRequest {
            context: None,
            gateway_id: gateway_id.to_string(),
            ..Default::default()
        }),
    )
    .await?
    .into_inner();
    validate_header(
        "GetComputeNodeInfoList",
        compute_nodes.server_header.as_ref(),
        Some(controller),
    )?;
    tokio::time::sleep(RPC_SETTLE_DELAY).await;
    let mut client = connect(endpoint, timeout).await?;
    let gpus = with_timeout(
        timeout,
        "GetGpuInfoList",
        client.get_gpu_info_list(GetGpuInfoListRequest {
            context: None,
            gateway_id: gateway_id.to_string(),
            ..Default::default()
        }),
    )
    .await?
    .into_inner();
    validate_header(
        "GetGpuInfoList",
        gpus.server_header.as_ref(),
        Some(controller),
    )?;
    tokio::time::sleep(RPC_SETTLE_DELAY).await;
    let mut client = connect(endpoint, timeout).await?;
    let switch_count = with_timeout(
        timeout,
        "GetSwitchNodeCount",
        client.get_switch_node_count(GetSwitchNodeCountRequest {
            context: None,
            gateway_id: gateway_id.to_string(),
            ..Default::default()
        }),
    )
    .await?
    .into_inner();
    validate_header(
        "GetSwitchNodeCount",
        switch_count.server_header.as_ref(),
        Some(controller),
    )?;
    tokio::time::sleep(RPC_SETTLE_DELAY).await;
    let mut client = connect(endpoint, timeout).await?;
    let switch_nodes = with_timeout(
        timeout,
        "GetSwitchNodeInfoList",
        client.get_switch_node_info_list(GetSwitchNodeInfoListRequest {
            context: None,
            gateway_id: gateway_id.to_string(),
            ..Default::default()
        }),
    )
    .await?
    .into_inner();
    validate_header(
        "GetSwitchNodeInfoList",
        switch_nodes.server_header.as_ref(),
        Some(controller),
    )?;
    // libnmxc's generated client contains this official RPC, although its
    // hand-written Nmxc convenience trait does not currently expose it.
    tokio::time::sleep(RPC_SETTLE_DELAY).await;
    let mut client = connect(endpoint, timeout).await?;
    let switches = with_timeout(
        timeout,
        "GetSwitchInfoList",
        client.get_switch_info_list(GetSwitchInfoListRequest {
            context: None,
            gateway_id: gateway_id.to_string(),
            ..Default::default()
        }),
    )
    .await?
    .into_inner();
    validate_header(
        "GetSwitchInfoList",
        switches.server_header.as_ref(),
        Some(controller),
    )?;

    map_catalog(
        compute_count.num_nodes,
        compute_nodes.node_info_list,
        gpus.gpu_info_list,
        switch_count.num_nodes,
        switch_nodes.node_info_list,
        switches.switch_info_list,
    )
}

async fn connect(
    endpoint: &str,
    timeout: Duration,
) -> Result<NmxControllerClient<Channel>, Box<dyn std::error::Error + Send + Sync>> {
    with_timeout(
        timeout,
        "connect",
        NmxControllerClient::connect(endpoint.to_string()),
    )
    .await
}

fn map_catalog(
    compute_node_count: u32,
    compute_infos: Vec<nmxc_model::ComputeNodeInfo>,
    gpu_infos: Vec<nmxc_model::GpuInfo>,
    switch_node_count: u32,
    switch_node_infos: Vec<nmxc_model::SwitchNodeInfo>,
    switch_infos: Vec<nmxc_model::SwitchInfo>,
) -> Result<NmxcCatalog, Box<dyn std::error::Error + Send + Sync>> {
    let mut gpu_uids = BTreeMap::<LocationKey, BTreeSet<u64>>::new();
    for gpu in &gpu_infos {
        let location = gpu
            .loc
            .as_ref()
            .ok_or("GetGpuInfoList record missing loc")?;
        gpu_uids
            .entry(LocationKey::from_info(location)?)
            .or_default()
            .insert(gpu.gpu_uid);
    }
    let mut compute_nodes = compute_infos
        .into_iter()
        .map(|node| {
            let location = node
                .loc
                .as_ref()
                .ok_or("GetComputeNodeInfoList record missing loc")?;
            let key = LocationKey::from_info(location)?;
            Ok(ComputeNode {
                location: key.to_location(),
                expected_gpu_count: node.num_gpus,
                gpu_uids: gpu_uids
                    .remove(&key)
                    .unwrap_or_default()
                    .into_iter()
                    .map(format_uid)
                    .collect(),
                memberships: Vec::new(),
            })
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error + Send + Sync>>>()?;
    compute_nodes
        .sort_by(|left, right| location_key(&left.location).cmp(&location_key(&right.location)));

    let mut switch_uids = BTreeMap::<LocationKey, BTreeSet<u64>>::new();
    for switch in &switch_infos {
        let location = switch
            .loc
            .as_ref()
            .ok_or("GetSwitchInfoList record missing loc")?;
        switch_uids
            .entry(LocationKey::from_position(location))
            .or_default()
            .insert(switch.switch_uid);
    }
    let mut switch_nodes = switch_node_infos
        .into_iter()
        .map(|node| {
            let location = node
                .loc
                .as_ref()
                .ok_or("GetSwitchNodeInfoList record missing loc")?;
            let key = LocationKey::from_info(location)?;
            let uids = take_switch_uids(&mut switch_uids, &key);
            Ok(SwitchNode {
                location: key.to_location(),
                expected_asic_count: node.num_switches,
                switch_uids: uids.into_iter().map(format_uid).collect(),
                memberships: Vec::new(),
            })
        })
        .collect::<Result<Vec<_>, Box<dyn std::error::Error + Send + Sync>>>()?;
    switch_nodes
        .sort_by(|left, right| location_key(&left.location).cmp(&location_key(&right.location)));

    Ok(NmxcCatalog {
        compute_node_count,
        compute_nodes,
        gpu_records: gpu_infos.len(),
        switch_node_count,
        switch_nodes,
        switch_asic_records: switch_infos.len(),
    })
}

fn switch_uids_are_unique(nodes: &[SwitchNode]) -> bool {
    let mut unique = BTreeSet::new();
    nodes
        .iter()
        .flat_map(|node| &node.switch_uids)
        .all(|uid| unique.insert(uid))
}

fn take_switch_uids(
    buckets: &mut BTreeMap<LocationKey, BTreeSet<u64>>,
    node: &LocationKey,
) -> BTreeSet<u64> {
    let bucket = buckets
        .keys()
        .find(|candidate| candidate.same_position(node))
        .cloned();
    bucket
        .and_then(|bucket| buckets.remove(&bucket))
        .unwrap_or_default()
}

fn location_key(location: &FabricLocation) -> (&str, u64, u64, u64, u64) {
    (
        &location.chassis_serial_number,
        location.tray_index,
        location.chassis_id,
        location.slot_id,
        location.host_id,
    )
}

fn validate_header(
    operation: &str,
    header: Option<&ServerHeader>,
    expected_controller: Option<&ControllerIdentity>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let header = header.ok_or_else(|| format!("{operation} response missing server_header"))?;
    if header.return_code != StReturnCode::NmxStSuccess as i32 {
        return Err(format!(
            "{operation} returned {} ({})",
            StReturnCode::try_from(header.return_code)
                .map(|code| code.as_str_name())
                .unwrap_or("unknown status"),
            header.return_code,
        )
        .into());
    }
    let domain = Uuid::parse_str(&header.domain_uuid)
        .map_err(|_| format!("{operation} response contains an invalid domain UUID"))?
        .to_string();
    let application = Uuid::parse_str(&header.app_uuid)
        .map_err(|_| format!("{operation} response contains an invalid application UUID"))?
        .to_string();
    if let Some(expected) = expected_controller {
        if expected.domain_uuid != domain {
            return Err(
                format!("{operation} response domain UUID changed during collection").into(),
            );
        }
        if expected.application_uuid != application {
            return Err(
                format!("{operation} response application UUID changed during collection").into(),
            );
        }
        if expected.application_version != header.app_ver {
            return Err(format!(
                "{operation} response application version changed during collection"
            )
            .into());
        }
    }
    Ok(())
}

async fn with_timeout<T, E>(
    timeout: Duration,
    operation: &str,
    future: impl Future<Output = Result<T, E>>,
) -> Result<T, Box<dyn std::error::Error + Send + Sync>>
where
    E: std::error::Error + Send + Sync + 'static,
{
    tokio::time::timeout(timeout, future)
        .await
        .map_err(|_| format!("{operation} timed out after {} seconds", timeout.as_secs()))?
        .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct LocationKey {
    chassis_serial_number: String,
    tray_index: u64,
    chassis_id: u64,
    slot_id: u64,
    host_id: u64,
}

impl LocationKey {
    fn from_info(
        info: &nmxc_model::LocationInfo,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let position = info
            .location
            .as_ref()
            .ok_or("NMX-C location record missing physical position")?;
        Ok(Self {
            chassis_serial_number: info.chassis_serial_number.clone(),
            tray_index: info.tray_index,
            chassis_id: position.chassis_id,
            slot_id: position.slot_id,
            host_id: position.host_id,
        })
    }

    fn from_position(position: &nmxc_model::Location) -> Self {
        Self {
            chassis_serial_number: String::new(),
            tray_index: 0,
            chassis_id: position.chassis_id,
            slot_id: position.slot_id,
            host_id: position.host_id,
        }
    }

    fn same_position(&self, other: &Self) -> bool {
        self.chassis_id == other.chassis_id
            && self.slot_id == other.slot_id
            && self.host_id == other.host_id
    }

    fn to_location(&self) -> FabricLocation {
        FabricLocation {
            chassis_serial_number: self.chassis_serial_number.clone(),
            tray_index: self.tray_index,
            chassis_id: self.chassis_id,
            slot_id: self.slot_id,
            host_id: self.host_id,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn controller() -> ControllerIdentity {
        ControllerIdentity {
            domain_uuid: "9f4b45ec-705a-4af4-89f7-a112bc9c8f4e".into(),
            application_uuid: "11d7dbb0-6708-4ee5-a701-63024860e25c".into(),
            application_version: "2.57.0".into(),
            protocol_major: 2,
            protocol_minor: 20,
            capabilities: Vec::new(),
        }
    }

    fn header() -> ServerHeader {
        let controller = controller();
        ServerHeader {
            domain_uuid: controller.domain_uuid,
            app_uuid: controller.application_uuid,
            app_ver: controller.application_version,
            return_code: StReturnCode::NmxStSuccess as i32,
        }
    }

    #[test]
    fn response_headers_must_preserve_complete_controller_identity() {
        validate_header("test", Some(&header()), Some(&controller())).unwrap();

        let mut changed_application = header();
        changed_application.app_uuid = "21d7dbb0-6708-4ee5-a701-63024860e25c".into();
        assert!(
            validate_header("test", Some(&changed_application), Some(&controller()))
                .unwrap_err()
                .to_string()
                .contains("application UUID changed")
        );

        let mut changed_version = header();
        changed_version.app_ver = "2.58.0".into();
        assert!(
            validate_header("test", Some(&changed_version), Some(&controller()))
                .unwrap_err()
                .to_string()
                .contains("application version changed")
        );
    }

    #[test]
    fn switch_asic_buckets_are_consumed_once_and_uids_are_globally_unique() {
        let position = |slot_id| LocationKey {
            chassis_serial_number: "serial".into(),
            tray_index: 1,
            chassis_id: 1,
            slot_id,
            host_id: 1,
        };
        let mut buckets = BTreeMap::from([
            (position(1), BTreeSet::from([10])),
            (position(2), BTreeSet::from([20])),
        ]);
        assert_eq!(
            take_switch_uids(&mut buckets, &position(1)),
            BTreeSet::from([10])
        );
        assert!(take_switch_uids(&mut buckets, &position(1)).is_empty());
        assert_eq!(buckets.len(), 1);

        let node = |slot_id| SwitchNode {
            location: position(slot_id).to_location(),
            expected_asic_count: 1,
            switch_uids: vec![format_uid(10)],
            memberships: Vec::new(),
        };
        assert!(!switch_uids_are_unique(&[node(1), node(2)]));
    }
}
