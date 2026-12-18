// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Static endpoint configuration parsing and discovery.

use std::collections::BTreeMap;
use std::net::IpAddr;

use async_trait::async_trait;
use mac_address::MacAddress;
use serde::Deserialize;

use super::{
    Endpoint, EndpointKind, EndpointSnapshot, EndpointSource, EndpointSourceError, NvosEndpoint,
};

const DEFAULT_NVOS_PORT: u16 = 443;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NvosEndpointConfig {
    ip: IpAddr,
    #[serde(default = "default_nvos_port")]
    port: u16,
    credentials_profile: String,
}

const fn default_nvos_port() -> u16 {
    DEFAULT_NVOS_PORT
}

/// Static discovery settings for one endpoint, without resolved BMC credentials.
/// Deserialize these records from the endpoint section of a caller's configuration.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StaticEndpointConfig {
    #[serde(default)]
    kind: Option<EndpointKind>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    compute_zone: Option<String>,
    #[serde(default)]
    node_group: Option<String>,
    ip: IpAddr,
    #[serde(default)]
    port: Option<u16>,
    mac: String,
    #[serde(default)]
    credentials_profile: Option<String>,
    #[serde(default)]
    nvos: Option<NvosEndpointConfig>,
    #[serde(default)]
    labels: BTreeMap<String, String>,
}

impl StaticEndpointConfig {
    fn into_endpoint(self, context: &str) -> Result<Endpoint, EndpointSourceError> {
        let mac = self.mac;
        if mac.trim().is_empty() {
            return Err(format!("{context}.mac cannot be blank").into());
        }
        let mac = mac
            .trim()
            .parse::<MacAddress>()
            .map_err(|error| format!("{context}.mac is invalid: {error}"))?;
        let nvos = self
            .nvos
            .map(|nvos| -> Result<NvosEndpoint, EndpointSourceError> {
                if nvos.port == 0 {
                    return Err(format!("{context}.nvos.port must be greater than zero").into());
                }
                let credentials_profile = nvos.credentials_profile.trim();
                if credentials_profile.is_empty() {
                    return Err(
                        format!("{context}.nvos.credentials_profile cannot be blank").into(),
                    );
                }
                Ok(NvosEndpoint {
                    ip: nvos.ip,
                    port: nvos.port,
                    credentials_profile: credentials_profile.to_string(),
                })
            })
            .transpose()?;
        Ok(Endpoint {
            kind: self.kind.unwrap_or_default(),
            name: self.name,
            compute_zone: self.compute_zone,
            node_group: self.node_group,
            ip: self.ip,
            port: self.port,
            mac,
            credentials_profile: self.credentials_profile,
            nvos,
            labels: self.labels,
        })
    }
}

/// A single parsed static configuration snapshot. File reloads are owned by
/// the caller, so inventory and attestation share the same endpoint listing.
#[derive(Clone, Debug)]
pub struct StaticEndpointSource {
    endpoints: EndpointSnapshot,
}

impl StaticEndpointSource {
    pub fn new(endpoints: Vec<Endpoint>) -> Self {
        Self {
            endpoints: endpoints.into(),
        }
    }

    /// Parse static definitions using the caller's field name for diagnostics.
    /// File loading and configuration reload remain the caller's responsibility.
    pub fn from_config(
        endpoints: Vec<StaticEndpointConfig>,
        context: &str,
    ) -> Result<Self, EndpointSourceError> {
        let endpoints = endpoints
            .into_iter()
            .enumerate()
            .map(|(index, endpoint)| endpoint.into_endpoint(&format!("{context}[{index}]")))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::new(endpoints))
    }

    /// Borrow the configured definitions for synchronous configuration tools.
    pub fn endpoints(&self) -> &[Endpoint] {
        &self.endpoints
    }
}

#[async_trait]
impl EndpointSource for StaticEndpointSource {
    async fn discover(&self) -> Result<EndpointSnapshot, EndpointSourceError> {
        Ok(self.endpoints.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn static_config_discovers_endpoints_without_collector_settings_or_credentials() {
        let config = serde_json::from_value(json!([
            {
                "kind": "compute",
                "name": "node-01",
                "ip": "2001:db8::1",
                "port": 8443,
                "mac": " aa-bb-cc-dd-ee-ff ",
                "compute_zone": "zone-01",
                "node_group": "group-01",
                "credentials_profile": "compute",
                "labels": { "rack": "rack-01" }
            },
            { "ip": "192.0.2.2", "mac": "001122334455" }
        ]))
        .unwrap();
        let source = StaticEndpointSource::from_config(config, "endpoints").unwrap();
        let endpoints = source.discover().await.unwrap();
        assert_eq!(endpoints.len(), 2);
        let endpoint = &endpoints[0];
        assert_eq!(endpoint.kind, EndpointKind::Compute);
        assert_eq!(endpoint.name.as_deref(), Some("node-01"));
        assert_eq!(endpoint.mac.to_string(), "AA:BB:CC:DD:EE:FF");
        assert_eq!(endpoint.address(), "[2001:db8::1]:8443");
        assert_eq!(endpoint.compute_zone.as_deref(), Some("zone-01"));
        assert_eq!(endpoint.node_group.as_deref(), Some("group-01"));
        assert_eq!(endpoint.credentials_profile.as_deref(), Some("compute"));
        assert_eq!(
            endpoint.labels,
            BTreeMap::from([("rack".into(), "rack-01".into())])
        );
        assert_eq!(endpoints[1].kind, EndpointKind::Unknown);
        assert_eq!(endpoints[1].mac.to_string(), "00:11:22:33:44:55");
        assert!(endpoints[1].credentials_profile.is_none());
        assert!(std::sync::Arc::ptr_eq(
            &endpoints,
            &source.discover().await.unwrap()
        ));
    }

    #[test]
    fn static_config_requires_mac_during_deserialization() {
        for mac in [None, Some(serde_json::Value::Null)] {
            let mut endpoint = json!({"ip": "192.0.2.1"});
            if let Some(mac) = mac {
                endpoint["mac"] = mac;
            }
            assert!(serde_json::from_value::<StaticEndpointConfig>(endpoint).is_err());
        }
    }

    #[test]
    fn invalid_mac_errors_identify_the_configured_endpoint() {
        for (mac, expected) in [(" ", "blank"), ("invalid", "invalid")] {
            let endpoint = json!({ "ip": "192.0.2.1", "mac": mac });
            let config = serde_json::from_value(json!([endpoint])).unwrap();
            let error = StaticEndpointSource::from_config(config, "endpoints")
                .unwrap_err()
                .to_string();
            assert!(error.contains("endpoints[0].mac"), "{error}");
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn static_config_rejects_collector_settings_and_inline_credentials() {
        for field in [
            "username",
            "password",
            "interval_seconds",
            "bmc_proxy",
            "nico_health",
        ] {
            let mut endpoint = json!({ "ip": "192.0.2.1", "mac": "00:11:22:33:44:55" });
            endpoint[field] = json!("unused");
            assert!(
                serde_json::from_value::<StaticEndpointConfig>(endpoint).is_err(),
                "{field}"
            );
        }
    }

    #[test]
    fn static_config_parses_optional_nvos_endpoint() {
        let config = serde_json::from_value(serde_json::json!([{
            "kind": "nvswitch",
            "ip": "192.0.2.10",
            "mac": "00:11:22:33:44:55",
            "nvos": {
                "ip": "192.0.2.20",
                "credentials_profile": "switch-nvos"
            }
        }]))
        .unwrap();
        let source = StaticEndpointSource::from_config(config, "targets").unwrap();
        let nvos = source.endpoints()[0].nvos.as_ref().unwrap();
        assert_eq!(nvos.ip, "192.0.2.20".parse::<IpAddr>().unwrap());
        assert_eq!(nvos.port, 443);
        assert_eq!(nvos.credentials_profile, "switch-nvos");
    }

    #[test]
    fn static_config_rejects_invalid_nvos_endpoint() {
        for nvos in [
            serde_json::json!({
                "ip": "192.0.2.20",
                "port": 0,
                "credentials_profile": "switch-nvos"
            }),
            serde_json::json!({
                "ip": "192.0.2.20",
                "credentials_profile": " "
            }),
        ] {
            let config = serde_json::from_value(serde_json::json!([{
                "kind": "nvswitch",
                "ip": "192.0.2.10",
                "mac": "00:11:22:33:44:55",
                "nvos": nvos
            }]))
            .unwrap();
            assert!(StaticEndpointSource::from_config(config, "targets").is_err());
        }
    }
}
