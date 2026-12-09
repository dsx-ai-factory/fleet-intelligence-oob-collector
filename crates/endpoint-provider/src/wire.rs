// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::net::IpAddr;

use crate::{Endpoint as DiscoveredEndpoint, EndpointKind};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize)]
pub(super) struct Snapshot {
    pub endpoints: Vec<Endpoint>,
}

#[derive(Clone, Serialize, PartialEq)]
pub(super) struct Endpoint {
    pub id: String,
    pub mac: String,
    pub ip: IpAddr,
    pub port: u16,
    pub kind: EndpointKind,
    pub name: Option<String>,
    pub compute_zone: Option<String>,
    pub node_group: Option<String>,
    pub labels: BTreeMap<String, String>,
}

impl Endpoint {
    pub(super) fn new(endpoint: &DiscoveredEndpoint, bmc_https: bool) -> Self {
        let mac = endpoint.mac.to_string().to_uppercase();
        Self {
            id: mac.clone(),
            mac,
            ip: endpoint.ip,
            port: endpoint.port.unwrap_or(if bmc_https { 443 } else { 80 }),
            kind: endpoint.kind,
            name: endpoint.name.clone(),
            compute_zone: endpoint.compute_zone.clone(),
            node_group: endpoint.node_group.clone(),
            labels: endpoint.labels.clone(),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionRequest {
    pub rejected_token: Option<String>,
}

// Intentionally no Debug: this is the only secret-bearing API response.
#[derive(Serialize)]
pub(super) struct SessionGrant {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub token: String,
}
