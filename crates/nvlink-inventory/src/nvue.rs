// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::time::Duration;

use bmc_inventory::config::Target;
use reqwest::StatusCode;
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::identity::parse_guid;
use crate::models::{FabricLocation, PhysicalSwitchNode};

const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

#[derive(Clone)]
pub struct NvueClient {
    client: reqwest::Client,
}

impl NvueClient {
    pub fn new(
        insecure_tls: bool,
        timeout: Duration,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        if timeout.is_zero() {
            return Err("NVUE request timeout must be greater than zero".into());
        }
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(timeout)
                .connect_timeout(timeout.min(Duration::from_secs(10)))
                .redirect(reqwest::redirect::Policy::none())
                .danger_accept_invalid_certs(insecure_tls)
                .no_proxy()
                .build()?,
        })
    }

    pub async fn collect_switch(
        &self,
        target: &Target,
    ) -> Result<PhysicalSwitchNode, Box<dyn Error + Send + Sync>> {
        let nvos = target.nvos.as_ref().ok_or("target has no NVOS endpoint")?;
        let authority = match nvos.ip {
            std::net::IpAddr::V4(ip) => format!("{ip}:{}", nvos.port),
            std::net::IpAddr::V6(ip) => format!("[{ip}]:{}", nvos.port),
        };
        let base = url::Url::parse(&format!("https://{authority}/"))?;
        let devices: BTreeMap<String, NvueDevice> = self
            .get(
                base.join("nvue_v1/ib/device")?,
                &nvos.username,
                &nvos.password,
            )
            .await?;
        let mut asic_uids = BTreeSet::new();
        for (name, device) in devices {
            if !is_physical_asic_name(&name) {
                continue;
            }
            if !asic_uids.insert(physical_asic_guid(&device)?) {
                return Err("NVUE returned duplicate physical ASIC GUIDs".into());
            }
        }
        if asic_uids.is_empty() {
            return Err("NVUE returned no physical ASIC GUIDs".into());
        }
        let chassis: NvueChassisLocation = self
            .get(
                base.join("nvue_v1/platform/chassis-location")?,
                &nvos.username,
                &nvos.password,
            )
            .await?;
        let location = FabricLocation {
            chassis_serial_number: chassis.chassis_serial_number,
            tray_index: chassis.tray_index.as_u64("tray-index")?,
            chassis_id: 0,
            slot_id: chassis.slot_number.as_u64("slot-number")?,
            host_id: 0,
        };
        Ok(PhysicalSwitchNode {
            bmc_mac: target.mac.to_string(),
            location: Some(location),
            asic_uids,
        })
    }

    async fn get<T: DeserializeOwned>(
        &self,
        endpoint: url::Url,
        username: &str,
        password: &str,
    ) -> Result<T, Box<dyn Error + Send + Sync>> {
        let mut response = self
            .client
            .get(endpoint)
            .basic_auth(username, Some(password))
            .send()
            .await?;
        if response.status() != StatusCode::OK {
            return Err(format!("NVUE request failed with HTTP {}", response.status()).into());
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
        {
            return Err("NVUE response exceeds the one MiB limit".into());
        }
        let mut bytes = Vec::with_capacity(
            response
                .content_length()
                .unwrap_or_default()
                .min(MAX_RESPONSE_BYTES as u64) as usize,
        );
        while let Some(chunk) = response.chunk().await? {
            if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err("NVUE response exceeds the one MiB limit".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| "NVUE response contains invalid JSON".into())
    }
}

fn is_physical_asic_name(name: &str) -> bool {
    name.strip_prefix("ASIC").is_some_and(|suffix| {
        suffix
            .parse::<u64>()
            .is_ok_and(|index| index > 0 && suffix.bytes().all(|byte| byte.is_ascii_digit()))
    })
}

fn physical_asic_guid(device: &NvueDevice) -> Result<u64, Box<dyn Error + Send + Sync>> {
    if !matches!(
        device.device_type.as_deref(),
        Some("NVLink-5 switch" | "NVLink-6 Switch")
    ) {
        return Err("NVUE physical ASIC record has an unsupported type".into());
    }
    let candidates = device
        .guid
        .iter()
        .chain(
            device
                .ib_subnets
                .values()
                .filter_map(|subnet| subnet.guid.as_ref()),
        )
        .map(|guid| parse_guid(guid))
        .collect::<Result<BTreeSet<_>, _>>()?;
    match candidates.len() {
        1 => Ok(*candidates.iter().next().expect("one GUID candidate")),
        0 => Err("NVUE physical ASIC record is missing guid".into()),
        _ => Err("NVUE physical ASIC GUID candidates disagree".into()),
    }
}

#[derive(Deserialize)]
struct NvueDevice {
    #[serde(rename = "type", default)]
    device_type: Option<String>,
    #[serde(default)]
    guid: Option<String>,
    #[serde(rename = "ib-subnet", default)]
    ib_subnets: BTreeMap<String, NvueIbSubnet>,
}

#[derive(Deserialize)]
struct NvueIbSubnet {
    #[serde(default)]
    guid: Option<String>,
}

#[derive(Deserialize)]
struct NvueChassisLocation {
    #[serde(rename = "chassis-sn")]
    chassis_serial_number: String,
    #[serde(rename = "tray-index")]
    tray_index: JsonInteger,
    #[serde(rename = "slot-number")]
    slot_number: JsonInteger,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum JsonInteger {
    Number(u64),
    String(String),
}

impl JsonInteger {
    fn as_u64(&self, field: &str) -> Result<u64, Box<dyn Error + Send + Sync>> {
        match self {
            Self::Number(value) => Ok(*value),
            Self::String(value) => value
                .parse()
                .map_err(|_| format!("NVUE {field} is not an unsigned integer").into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_numbered_physical_asic_names() {
        for name in ["ASIC1", "ASIC2", "ASIC99"] {
            assert!(is_physical_asic_name(name), "{name}");
        }
        for name in ["SYSTEM", "ASIC", "ASIC0", "ASIC-A", "asic1"] {
            assert!(!is_physical_asic_name(name), "{name}");
        }
    }

    #[test]
    fn physical_asic_requires_supported_type_and_agreeing_guid_candidates() {
        let valid: NvueDevice = serde_json::from_value(serde_json::json!({
            "type": "NVLink-5 switch",
            "guid": "64:33:AA:03:00:D6:7C:80",
            "ib-subnet": {
                "infiniband-default": {
                    "guid": "64:33:AA:03:00:D6:7C:80"
                }
            }
        }))
        .unwrap();
        assert_eq!(physical_asic_guid(&valid).unwrap(), 0x6433_aa03_00d6_7c80);

        let disagreement: NvueDevice = serde_json::from_value(serde_json::json!({
            "type": "NVLink-6 Switch",
            "guid": "64:33:AA:03:00:D6:7C:80",
            "ib-subnet": {
                "default": {
                    "guid": "64:33:AA:03:00:D6:7C:A0"
                }
            }
        }))
        .unwrap();
        assert!(physical_asic_guid(&disagreement).is_err());

        let unsupported: NvueDevice = serde_json::from_value(serde_json::json!({
            "type": "InfiniBand adapter",
            "guid": "64:33:AA:03:00:D6:7C:80"
        }))
        .unwrap();
        assert!(physical_asic_guid(&unsupported).is_err());
    }
}
