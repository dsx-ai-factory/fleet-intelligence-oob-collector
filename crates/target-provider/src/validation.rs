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

/// Only retain printable device fields for rejected records.
pub(crate) struct Skipped {
    pub(crate) reason: Rejection,
    name: Option<String>,
    mac: Option<String>,
    ip: Option<String>,
    port: Option<u16>,
}

impl Skipped {
    fn conflict(target: Target, reason: Rejection) -> Self {
        Self {
            reason,
            name: target.name,
            mac: Some(target.bmc.mac.to_string()),
            ip: Some(target.bmc.ip.to_string()),
            port: target.bmc.port,
        }
    }

    pub(crate) fn warn(self, machine_id: Option<&str>) {
        tracing::warn!(
            source = if machine_id.is_some() {
                "nico"
            } else {
                "static"
            },
            machine_id,
            name = self.name.as_deref().map(crate::safe_source_reference),
            mac = self.mac,
            ip = self.ip,
            port = self.port,
            reason = self.reason.message(),
            "skipping target"
        );
    }
}

// Allow malformed address literals, but never echo arbitrary text or URLs.
fn address_literal(value: &str) -> Option<String> {
    let value = value.trim();
    (value.len() <= 45
        && value.contains(['.', ':', '-'])
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b".:-".contains(&b)))
    .then(|| value.to_owned())
}

/// Keep both claims even if another field fails. A bad MAC must not make
/// another device at the same address safe to contact, or vice versa.
pub(crate) struct Candidate {
    /// NICo diagnostic context, discarded after validation.
    pub(crate) machine_id: Option<String>,
    mac: Option<MacAddress>,
    address: Option<SocketAddr>,
    pub(crate) target: Result<Target, Skipped>,
}

impl Candidate {
    pub(crate) fn new(
        kind: TargetKind,
        mut name: Option<String>,
        raw_ip: Option<&str>,
        port: Option<u16>,
        raw_mac: Option<&str>,
    ) -> Self {
        let ip = raw_ip.and_then(parse_ip);
        let mac = raw_mac.and_then(|value| parse_bmc_mac(value.trim()));
        // Discovery reports the configured port. Only the conflict key uses
        // the Redfish HTTPS default when the source omits it.
        let address = ip.map(|ip| SocketAddr::new(ip, port.unwrap_or(443)));
        let target = (|| {
            let ip = ip.ok_or(Rejection::Ip)?;
            let mac = mac.ok_or(Rejection::Mac)?;
            if port == Some(0) {
                return Err(Rejection::Port);
            }
            let name = normalize_value("name", name.take().filter(|s| !s.trim().is_empty()))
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
        })()
        .map_err(|reason| Skipped {
            reason,
            name,
            mac: mac
                .map(|m| m.to_string())
                .or_else(|| raw_mac.and_then(address_literal)),
            ip: raw_ip.and_then(address_literal),
            port,
        });
        Self {
            machine_id: None,
            mac,
            address,
            target,
        }
    }
}

/// Preserve source order and report at most one rejection per device.
pub(crate) fn validate(
    candidates: Vec<Candidate>,
    mut skip: impl FnMut(Skipped, Option<&str>),
) -> Vec<Target> {
    let mut macs = HashMap::new();
    let mut addresses = HashMap::new();
    for candidate in &candidates {
        if let Some(mac) = candidate.mac {
            *macs.entry(mac).or_insert(0usize) += 1;
        }
        if let Some(address) = candidate.address {
            *addresses.entry(address).or_insert(0usize) += 1;
        }
    }
    let mut targets = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let skipped = match candidate.target {
            Err(skipped) => skipped,
            Ok(target) if macs[&target.id()] > 1 => {
                Skipped::conflict(target, Rejection::DuplicateMac)
            }
            Ok(target) if candidate.address.is_some_and(|addr| addresses[&addr] > 1) => {
                Skipped::conflict(target, Rejection::DuplicateAddress)
            }
            Ok(target) => {
                targets.push(target);
                continue;
            }
        };
        skip(skipped, candidate.machine_id.as_deref());
    }
    targets
}
