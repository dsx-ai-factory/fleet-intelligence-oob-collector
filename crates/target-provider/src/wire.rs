// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::net::IpAddr;

use crate::{Target as DiscoveredTarget, TargetKind};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize)]
pub(super) struct Snapshot {
    pub targets: Vec<Target>,
}

#[derive(Clone, Serialize, PartialEq)]
pub(super) struct Target {
    pub id: String,
    pub kind: TargetKind,
    pub name: Option<String>,
    pub compute_zone: Option<String>,
    pub node_group: Option<String>,
    pub labels: BTreeMap<String, String>,
    pub bmc: Bmc,
}

#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Bmc {
    pub mac: String,
    pub ip: IpAddr,
    pub port: u16,
}

impl Target {
    pub(super) fn new(target: &DiscoveredTarget, bmc_https: bool) -> Self {
        Self {
            id: target.id().to_string(),
            kind: target.kind,
            name: target.name.clone(),
            compute_zone: target.compute_zone.clone(),
            node_group: target.node_group.clone(),
            labels: target.labels.clone(),
            bmc: Bmc {
                mac: target.bmc.mac.to_string(),
                ip: target.bmc.ip,
                port: target.bmc.port.unwrap_or(if bmc_https { 443 } else { 80 }),
            },
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SessionRequest {
    pub expected_bmc: Option<Bmc>,
    pub rejected_token: Option<String>,
}

// Intentionally no Debug: this is the only secret-bearing API response.
#[derive(Serialize)]
pub(super) struct SessionGrant {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub token: String,
}
