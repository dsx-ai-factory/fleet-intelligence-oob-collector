// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Shared data and authentication configuration for endpoint sources.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;

use mac_address::MacAddress;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointKind {
    #[default]
    Unknown,
    Compute,
    #[serde(rename = "nvswitch")]
    NvSwitch,
    PowerShelf,
}

/// Credential-free BMC connection and placement information. The BMC MAC remains
/// the Fleet Intelligence identity, regardless of where the endpoint came from.
#[derive(Clone, Debug)]
pub struct Endpoint {
    pub kind: EndpointKind,
    pub name: Option<String>,
    pub compute_zone: Option<String>,
    pub node_group: Option<String>,
    pub ip: IpAddr,
    pub port: Option<u16>,
    pub mac: MacAddress,
    /// A reference into the separate credential store, never credential values.
    pub credentials_profile: Option<String>,
    /// Source adapters supply user labels. Health-serving snapshots include the
    /// effective NICo labels added by collector configuration.
    pub labels: BTreeMap<String, String>,
}

impl Endpoint {
    /// Address expected by the Redfish transport, with brackets around IPv6.
    pub fn address(&self) -> String {
        match (self.ip, self.port) {
            (IpAddr::V4(ip), Some(port)) => format!("{ip}:{port}"),
            (IpAddr::V6(ip), Some(port)) => format!("[{ip}]:{port}"),
            (IpAddr::V4(ip), None) => ip.to_string(),
            (IpAddr::V6(ip), None) => format!("[{ip}]"),
        }
    }
}

/// Shared immutable listing. Cloning a snapshot does not copy its endpoints.
pub type EndpointSnapshot = Arc<[Endpoint]>;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OAuth2Config {
    pub token_url: String,
    pub client_id_file: PathBuf,
    pub client_secret_file: PathBuf,
    /// Scopes requested from the identity provider; empty omits the scope parameter.
    #[serde(default)]
    pub scopes: Vec<String>,
}
