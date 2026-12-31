// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! BMC target discovery, source configuration, and credential resolution.
//!
//! A source returns a complete listing or an error. Callers must not interpret
//! a discovery error as an empty listing or remove existing targets on failure.
//! Sources own their scope and authentication; no provider-specific API types
//! or BMC passwords belong in the shared target model.

use std::error::Error;

use async_trait::async_trait;

mod http;
mod session;
mod session_client;
pub use session_client::{SessionAuth, SessionClient, SessionError, SessionRequest};
pub mod snapshot;
mod wire;

pub use http::Provider;
pub use snapshot::{RuntimeTargets, TargetDefaults};

pub mod credentials;
pub mod models;
pub mod nico_source;
pub mod static_source;
mod validation;

pub use credentials::{BasicAuthCredentials, CredentialStore, CredentialsConfig};
pub use models::{BmcEndpoint, OAuth2Config, Target, TargetKind, TargetSnapshot};
pub use static_source::{StaticTargetConfig, StaticTargetSource};

/// Longest name, placement, or label value accepted for a target.
pub const MAX_LABEL_VALUE_BYTES: usize = 1024;

/// Trim a name or placement value and enforce the shared value limits.
pub fn normalize_value(
    context: &str,
    value: Option<String>,
) -> Result<Option<String>, TargetSourceError> {
    let value = match value {
        Some(value) if value.trim().is_empty() => {
            return Err(format!("{context} cannot be blank").into());
        }
        Some(value) => Some(value.trim().to_string()),
        None => None,
    };
    if value
        .as_ref()
        .is_some_and(|value| value.len() > MAX_LABEL_VALUE_BYTES)
    {
        return Err(format!("{context} exceeds {MAX_LABEL_VALUE_BYTES} bytes").into());
    }
    Ok(value)
}

/// Shared error type for discovery, configuration, and credential resolution.
/// Safe to return across task boundaries. Errors must omit credentials,
/// response bodies, and sensitive URLs.
pub type TargetSourceError = Box<dyn Error + Send + Sync>;

/// Provider-independent discovery boundary for static configuration and future
/// API integrations. Implementations must be safe to share between Tokio tasks.
/// Credential resolution uses the credentials module; collection scheduling
/// and transport remain the consumer's responsibility.
#[async_trait]
pub trait TargetSource: Send + Sync {
    async fn discover(&self) -> Result<TargetSnapshot, TargetSourceError>;
}

/// Write the credential-free source listing for discovery diagnostics. Pass
/// targets with effective placement applied (the caller applies placement defaults); shared
/// labels and BMC credential resolution have not run yet.
pub fn write_discovery_json(
    targets: &[Target],
    mut output: impl std::io::Write,
) -> Result<(), TargetSourceError> {
    serde_json::to_writer_pretty(&mut output, targets)?;
    output.write_all(b"\n")?;
    Ok(())
}

// Check the original name before formatting can hide URL delimiters but
// leave userinfo or query values readable in a warning.
pub(crate) fn diagnostic_name(name: &str) -> Option<String> {
    if name.contains("//") || name.contains(r"\\") || name.contains(['@', '?']) {
        return None;
    }
    Some(safe_source_reference(name))
}

// Bound and sanitize provider identifiers before including them in diagnostics.
pub(crate) fn safe_source_reference(id: &str) -> String {
    id.chars()
        .take(128)
        .map(|c| {
            if c.is_ascii_alphanumeric() || "-_.:".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_groups_connection_details_under_bmc() {
        let config = serde_json::from_value(serde_json::json!([{
            "kind": "nvswitch", "name": "switch-1", "node_group": "row-1",
            "labels": {"rack": "a"}, "ip": "2001:db8::1", "port": 8443,
            "mac": "02-aB-00-00-00-01", "credentials_profile": "switch"
        }]))
        .unwrap();
        let source = StaticTargetSource::from_config(config, "targets").unwrap();
        let mut output = Vec::new();
        write_discovery_json(source.targets(), &mut output).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&output).unwrap(),
            serde_json::json!([{
                "kind": "nvswitch", "name": "switch-1", "node_group": "row-1",
                "compute_zone": null, "labels": {"rack": "a"},
                "bmc": {
                    "ip": "2001:db8::1", "port": 8443, "mac": "02:AB:00:00:00:01",
                    "credentials_profile": "switch"
                }
            }])
        );
    }

    #[test]
    fn identity_follows_the_bmc_mac_across_address_and_name_changes() {
        let config = serde_json::from_value(serde_json::json!([
            {"ip": "192.0.2.1", "mac": "00:11:22:33:44:55"},
            {"ip": "192.0.2.2", "mac": "001122334455", "name": "renamed", "port": 8443},
            {"ip": "192.0.2.1", "mac": "00:11:22:33:44:66"}
        ]))
        .unwrap();
        let source = StaticTargetSource::from_config(config, "targets").unwrap();
        let targets = source.targets();
        assert_eq!(targets[0].id(), targets[0].bmc.mac);
        assert_eq!(targets[0].id(), targets[1].id());
        assert_ne!(targets[0].id(), targets[2].id());
    }

    #[tokio::test]
    async fn provider_helpers_can_return_results_from_spawned_tasks() {
        let records = tokio::spawn(async {
            let name = normalize_value("name", Some(" node-01 ".into()))?;
            let config = serde_json::from_value(serde_json::json!([{
                "ip": "192.0.2.1", "mac": "00:11:22:33:44:55", "name": name
            }]))?;
            let source = StaticTargetSource::from_config(config, "targets")?;
            let targets = source.discover().await?;
            let mut output = Vec::new();
            write_discovery_json(&targets, &mut output)?;
            Ok::<_, TargetSourceError>(serde_json::from_slice::<serde_json::Value>(&output)?)
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(records[0]["name"], "node-01");

        let error = tokio::spawn(async { normalize_value("name", Some(" ".into())) })
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.to_string(), "name cannot be blank");
    }
}
