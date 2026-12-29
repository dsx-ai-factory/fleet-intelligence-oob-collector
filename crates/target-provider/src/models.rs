// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Shared data and authentication configuration for target sources.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;

use mac_address::MacAddress;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    #[default]
    Unknown,
    Compute,
    #[serde(rename = "nvswitch")]
    NvSwitch,
    PowerShelf,
}

/// One managed device with its placement and credential-free management connection.
#[derive(Clone, Debug, Serialize)]
pub struct Target {
    pub kind: TargetKind,
    pub name: Option<String>,
    pub compute_zone: Option<String>,
    pub node_group: Option<String>,
    /// The management connection used for Redfish collection.
    pub bmc: BmcEndpoint,
    /// User labels only. The collector adds derived labels during resolution.
    pub labels: BTreeMap<String, String>,
}

impl Target {
    /// Fleet Intelligence identifies a device by its BMC MAC across address changes.
    pub fn id(&self) -> MacAddress {
        self.bmc.mac
    }
}

/// Connection details for a target's BMC. The MAC identifies the device to Fleet Intelligence.
#[derive(Clone, Debug, Serialize)]
pub struct BmcEndpoint {
    pub ip: IpAddr,
    pub port: Option<u16>,
    #[serde(serialize_with = "serialize_mac")]
    pub mac: MacAddress,
    /// A reference into the separate credential store, never credential values.
    pub credentials_profile: Option<String>,
}

fn serialize_mac<S: serde::Serializer>(mac: &MacAddress, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(mac)
}

/// Validate the full identity before parsing. The MAC parser can silently
/// ignore trailing groups when the input is 17 bytes long.
pub(crate) fn parse_bmc_mac(value: &str) -> Option<MacAddress> {
    let valid = match value.len() {
        12 => value.bytes().all(|byte| byte.is_ascii_hexdigit()),
        17 => value.bytes().enumerate().all(|(i, byte)| {
            if i % 3 == 2 {
                matches!(byte, b':' | b'-')
            } else {
                byte.is_ascii_hexdigit()
            }
        }),
        _ => false,
    };
    if !valid {
        return None;
    }
    value.parse().ok()
}

impl BmcEndpoint {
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

/// Shared immutable listing. Cloning a snapshot does not copy its targets.
pub type TargetSnapshot = Arc<[Target]>;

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

#[cfg(test)]
mod tests {
    use super::parse_bmc_mac;

    #[test]
    fn rejects_extra_mac_group_even_at_the_expected_length() {
        let malformed = "00:11:22:33:4:5:6";
        assert_eq!(malformed.len(), 17);
        assert_eq!(parse_bmc_mac(malformed), None);
    }
}
