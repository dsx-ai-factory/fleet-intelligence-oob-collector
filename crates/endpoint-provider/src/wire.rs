// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::net::IpAddr;

use crate::{Endpoint as DiscoveredEndpoint, EndpointKind};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize)]
pub(super) struct Snapshot {
    pub generation: String,
    pub valid_until: u64,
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

impl From<&DiscoveredEndpoint> for Endpoint {
    fn from(endpoint: &DiscoveredEndpoint) -> Self {
        let mac = endpoint.mac.to_string().to_uppercase();
        Self {
            id: mac.clone(),
            mac,
            ip: endpoint.ip,
            port: endpoint.port.unwrap_or(443),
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
    pub rejected_generation: Option<String>,
}

// Intentionally no Debug: this is the only secret-bearing API response.
#[derive(Serialize)]
pub(super) struct SessionGrant {
    pub endpoint_id: String,
    pub scheme: &'static str,
    pub token: String,
    pub generation: String,
    pub expires_at: u64,
}
