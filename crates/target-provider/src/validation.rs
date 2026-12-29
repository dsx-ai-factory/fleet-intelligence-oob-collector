// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Validation shared by discovery sources before credential resolution.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use mac_address::MacAddress;

use crate::{BmcEndpoint, Target, TargetKind, models::parse_bmc_mac, normalize_value};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Rejection {
    Ip,
    Mac,
    Port,
    DuplicateMac,
    DuplicateAddress,
}

impl Rejection {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Ip => "missing, invalid, or unspecified BMC IP",
            Self::Mac => "missing or invalid BMC MAC",
            Self::Port => "BMC port cannot be zero",
            Self::DuplicateMac => "BMC MAC shared with another machine",
            Self::DuplicateAddress => "BMC address shared with another machine",
        }
    }
}

pub(crate) fn parse_ip(value: &str) -> Option<IpAddr> {
    let ip = value.parse::<IpAddr>().ok()?.to_canonical();
    (!ip.is_unspecified()).then_some(ip)
}

/// Placement is optional. A bad value should not remove an otherwise usable device.
pub(crate) fn placement(context: &str, field: &str, value: Option<String>) -> Option<String> {
    normalize_value(field, value)
        .inspect_err(|error| tracing::warn!(context, reason = %error, "ignoring invalid placement"))
        .ok()
        .flatten()
}

/// Keep both claims even if another field fails. A bad MAC must not make
/// another device at the same address safe to contact, or vice versa.
pub(crate) struct Candidate {
    mac: Option<MacAddress>,
    address: Option<SocketAddr>,
    pub(crate) target: Result<Target, Rejection>,
}

impl Candidate {
    pub(crate) fn new(
        kind: TargetKind,
        name: Option<String>,
        ip: Option<&str>,
        port: Option<u16>,
        mac: Option<&str>,
    ) -> Self {
        let ip = ip.and_then(parse_ip);
        let mac = mac.and_then(|value| parse_bmc_mac(value.trim()));
        // Discovery reports the configured port. Only the conflict key uses
        // the Redfish HTTPS default when the source omits it.
        let address = ip.map(|ip| SocketAddr::new(ip, port.unwrap_or(443)));
        let target = (|| {
            let ip = ip.ok_or(Rejection::Ip)?;
            let mac = mac.ok_or(Rejection::Mac)?;
            if port == Some(0) {
                return Err(Rejection::Port);
            }
            let name = normalize_value("name", name.filter(|s| !s.trim().is_empty()))
                .inspect_err(|error| {
                    tracing::warn!(bmc_mac = %mac, reason = %error, "ignoring invalid target name");
                })
                .ok()
                .flatten();
            Ok(Target {
                kind,
                name,
                compute_zone: None,
                node_group: None,
                labels: Default::default(),
                bmc: BmcEndpoint {
                    ip,
                    port,
                    mac,
                    credentials_profile: None,
                },
            })
        })();
        Self {
            mac,
            address,
            target,
        }
    }
}

/// Preserve source order and source-specific identifiers for diagnostics.
/// Reject every claimant, reporting at most one reason per record.
pub(crate) fn validate<K>(
    candidates: Vec<(K, Candidate)>,
    mut skip: impl FnMut(K, Rejection, Option<String>),
) -> Vec<(K, Target)> {
    let mut macs = HashMap::new();
    let mut addresses = HashMap::new();
    for (_, candidate) in &candidates {
        if let Some(mac) = candidate.mac {
            *macs.entry(mac).or_insert(0usize) += 1;
        }
        if let Some(address) = candidate.address {
            *addresses.entry(address).or_insert(0usize) += 1;
        }
    }
    let mut targets = Vec::with_capacity(candidates.len());
    for (key, candidate) in candidates {
        match candidate.target {
            Err(reason) => skip(key, reason, None),
            Ok(target) if macs[&target.id()] > 1 => {
                skip(key, Rejection::DuplicateMac, Some(target.id().to_string()));
            }
            Ok(target) => {
                if let Some(address) = candidate.address.filter(|addr| addresses[addr] > 1) {
                    skip(key, Rejection::DuplicateAddress, Some(address.to_string()));
                } else {
                    targets.push((key, target));
                }
            }
        }
    }
    targets
}
