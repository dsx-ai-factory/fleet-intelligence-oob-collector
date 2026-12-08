// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! BMC endpoint discovery, source configuration, and credential resolution.
//!
//! A source returns a complete listing or an error. Callers must not interpret
//! a discovery error as an empty listing or remove existing endpoints on failure.
//! Sources own their scope and authentication; no provider-specific API types
//! or BMC passwords belong in the shared endpoint model.

use std::error::Error;

use async_trait::async_trait;

pub mod http;
mod session;
mod transport;
mod wire;

pub use http::{Config, ServerMode, serve};
pub use transport::TlsConfig;

pub mod credentials;
pub mod models;
pub mod nico_source;
pub mod static_source;

pub use credentials::{BasicAuthCredentials, CredentialStore, CredentialsConfig};
pub use models::{Endpoint, EndpointKind, EndpointSnapshot, OAuth2Config};
pub use static_source::{StaticEndpointConfig, StaticEndpointSource};

/// Longest name, placement, or label value accepted for an endpoint.
pub const MAX_LABEL_VALUE_BYTES: usize = 1024;

/// Trim a name or placement value and enforce the shared value limits.
pub fn normalize_value(
    context: &str,
    value: Option<String>,
) -> Result<Option<String>, EndpointSourceError> {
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
pub type EndpointSourceError = Box<dyn Error + Send + Sync>;

/// Provider-independent discovery boundary for static configuration and future
/// API integrations. Implementations must be safe to share between Tokio tasks.
/// Credential resolution uses the credentials module; collection scheduling
/// and transport remain the consumer's responsibility.
#[async_trait]
pub trait EndpointSource: Send + Sync {
    async fn discover(&self) -> Result<EndpointSnapshot, EndpointSourceError>;
}

/// Write the credential-free source listing for discovery diagnostics. Pass
/// endpoints with effective placement applied (the caller applies placement defaults); shared
/// labels and BMC credential resolution have not run yet.
pub fn write_discovery_json(
    endpoints: &[Endpoint],
    mut output: impl std::io::Write,
) -> Result<(), EndpointSourceError> {
    let records: Vec<_> = endpoints
        .iter()
        .map(|endpoint| {
            serde_json::json!({
                "ip": endpoint.ip,
                "mac": endpoint.mac.to_string().to_uppercase(),
                "name": endpoint.name,
                "kind": endpoint.kind,
                "compute_zone": endpoint.compute_zone,
                "node_group": endpoint.node_group,
                "labels": endpoint.labels,
                "credentials_profile": endpoint.credentials_profile,
            })
        })
        .collect();
    serde_json::to_writer_pretty(&mut output, &records)?;
    output.write_all(b"\n")?;
    Ok(())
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

    #[tokio::test]
    async fn provider_helpers_can_return_results_from_spawned_tasks() {
        let records = tokio::spawn(async {
            let name = normalize_value("name", Some(" node-01 ".into()))?;
            let config = serde_json::from_value(serde_json::json!([{
                "ip": "192.0.2.1", "mac": "00:11:22:33:44:55", "name": name
            }]))?;
            let source = StaticEndpointSource::from_config(config, "endpoints")?;
            let endpoints = source.discover().await?;
            let mut output = Vec::new();
            write_discovery_json(&endpoints, &mut output)?;
            Ok::<_, EndpointSourceError>(serde_json::from_slice::<serde_json::Value>(&output)?)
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
