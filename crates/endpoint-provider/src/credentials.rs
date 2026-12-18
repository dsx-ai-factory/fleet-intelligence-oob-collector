// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! BMC credential configuration, loading, and Basic Auth resolution.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use mac_address::MacAddress;
use serde::Deserialize;

use crate::EndpointSourceError;

/// Location of the shared BMC credentials file, separate from endpoint metadata.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialsConfig {
    pub file: PathBuf,
}

impl CredentialsConfig {
    /// Root the file at the enclosing config directory without resolving symlinks.
    pub fn resolve_path(self, config_dir: &Path) -> Result<PathBuf, std::io::Error> {
        std::path::absolute(config_dir.join(self.file))
    }
}

// Same JSON schema and field precedence as NICo health's static endpoint credentials.
// No Debug implementation: credential values must never appear in diagnostics.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CredentialFields {
    username: Option<String>,
    password: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct CredentialFile {
    profiles: BTreeMap<String, CredentialFields>,
    overrides: BTreeMap<String, CredentialFields>,
}

/// One validated credential snapshot. Reload the file to observe rotated secrets.
/// Values are deliberately excluded from Debug and serialization.
pub struct CredentialStore {
    profiles: BTreeMap<String, CredentialFields>,
    overrides: BTreeMap<String, CredentialFields>,
}

impl CredentialStore {
    /// Read the supplied path as-is; use CredentialsConfig::resolve_path for config-relative paths.
    pub fn load(path: &Path) -> Result<Self, EndpointSourceError> {
        let content = std::fs::read_to_string(path).map_err(|error| {
            format!(
                "failed to read credentials.file {}: {error}",
                path.display()
            )
        })?;
        Self::parse(&content, path)
    }

    /// Async equivalent of load, using exactly the same path interpretation.
    pub async fn load_async(path: &Path) -> Result<Self, EndpointSourceError> {
        let content = tokio::fs::read_to_string(path).await.map_err(|error| {
            format!(
                "failed to read credentials.file {}: {error}",
                path.display()
            )
        })?;
        Self::parse(&content, path)
    }

    fn parse(content: &str, path: &Path) -> Result<Self, EndpointSourceError> {
        let credentials: CredentialFile = serde_json::from_str(content).map_err(|error| {
            // serde errors can contain secrets (for example, an invalid field type).
            format!(
                "invalid credentials JSON {} at line {}, column {}",
                path.display(),
                error.line(),
                error.column()
            )
        })?;
        let mut normalized = BTreeMap::new();
        for (key, fields) in credentials.overrides {
            let mac = key
                .parse::<MacAddress>()
                .map_err(|_| "invalid MAC key in credentials.file overrides")?;
            if normalized.insert(mac.to_string(), fields).is_some() {
                return Err("duplicate MAC key in credentials.file overrides".into());
            }
        }
        Ok(Self {
            profiles: credentials.profiles,
            overrides: normalized,
        })
    }

    pub fn resolve(
        &self,
        mac: MacAddress,
        profile: Option<&str>,
    ) -> Result<BasicAuthCredentials, EndpointSourceError> {
        let profile = profile
            .map(|name| {
                self.profiles
                    .get(name)
                    .ok_or_else(|| format!("unknown credentials_profile {name:?}"))
            })
            .transpose()?;
        let entry = self.overrides.get(&mac.to_string());
        let username = entry
            .and_then(|fields| fields.username.clone())
            .or_else(|| profile.and_then(|fields| fields.username.clone()))
            .ok_or_else(|| format!("no username configured for BMC {mac}"))?;
        let password = entry
            .and_then(|fields| fields.password.clone())
            .or_else(|| profile.and_then(|fields| fields.password.clone()))
            .unwrap_or_default();
        Ok(BasicAuthCredentials { username, password })
    }

    /// Resolve a named profile without applying BMC-MAC overrides. Use this for
    /// a management endpoint, such as NVOS, that shares a target record with a
    /// distinct BMC account.
    pub fn resolve_profile(
        &self,
        profile: &str,
    ) -> Result<BasicAuthCredentials, EndpointSourceError> {
        let fields = self
            .profiles
            .get(profile)
            .ok_or_else(|| format!("unknown credentials_profile {profile:?}"))?;
        let username = fields
            .username
            .clone()
            .ok_or_else(|| format!("no username configured in profile {profile:?}"))?;
        Ok(BasicAuthCredentials {
            username,
            password: fields.password.clone().unwrap_or_default(),
        })
    }
}

/// BMC credentials resolved from the shared JSON secret file.
pub struct BasicAuthCredentials {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for BasicAuthCredentials {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BasicAuthCredentials")
            .field("username", &"[REDACTED]")
            .field("password", &"[REDACTED]")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: &str = "00:11:22:33:44:55";

    #[test]
    fn resolves_profiles_and_per_mac_overrides_without_collector_configuration() {
        let store = CredentialStore::parse(
            r#"{
                "profiles": {"compute": {"username": "fixture-user", "password": "fixture-password"}},
                "overrides": {
                    "001122334455": {"password": "fixture-override"},
                    "00-11-22-33-44-66": {"username": "fixture-override-user"}
                }
            }"#,
            Path::new("credentials.json"),
        ).unwrap();
        let credentials = store
            .resolve(MAC.parse().unwrap(), Some("compute"))
            .unwrap();
        assert_eq!(credentials.username, "fixture-user");
        assert_eq!(credentials.password, "fixture-override");
        let credentials = store
            .resolve("00:11:22:33:44:77".parse().unwrap(), Some("compute"))
            .unwrap();
        assert_eq!(credentials.username, "fixture-user");
        assert_eq!(credentials.password, "fixture-password");
        let credentials = store
            .resolve("00:11:22:33:44:66".parse().unwrap(), None)
            .unwrap();
        assert_eq!(credentials.username, "fixture-override-user");
        assert!(credentials.password.is_empty());
        assert!(
            store
                .resolve(MAC.parse().unwrap(), Some("missing"))
                .unwrap_err()
                .to_string()
                .contains("unknown credentials_profile")
        );
        assert!(
            store
                .resolve(MAC.parse().unwrap(), None)
                .unwrap_err()
                .to_string()
                .contains("no username configured")
        );
        let profile = store.resolve_profile("compute").unwrap();
        assert_eq!(profile.username, "fixture-user");
        assert_eq!(profile.password, "fixture-password");
    }

    #[test]
    fn invalid_credential_files_do_not_expose_values() {
        for input in [
            r#"{"profiles":{"compute":{"password":["fixture-secret"]}}}"#,
            r#"{"profiles":{"compute":{"pasword":"fixture-secret"}}}"#,
            r#"{"overrides":{"fixture-secret":{"username":"fixture-secret"}}}"#,
            r#"{"overrides":{"00:11:22:33:44:55":{},"001122334455":{}}}"#,
            r#"{"profiles":{"compute":{"password":"fixture-secret"}}"#,
        ] {
            let error = CredentialStore::parse(input, Path::new("credentials.json"))
                .err()
                .expect("invalid credentials");
            assert!(!error.to_string().contains("fixture-secret"), "{error}");
        }
    }

    #[tokio::test]
    async fn file_loading_observes_atomic_rotation_and_keeps_existing_snapshots() {
        struct TemporaryDirectory(PathBuf);
        impl Drop for TemporaryDirectory {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = TemporaryDirectory(std::env::temp_dir().join(format!(
            "endpoint-provider-credentials-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )));
        std::fs::create_dir(&directory.0).unwrap();
        let config: CredentialsConfig =
            serde_json::from_str(r#"{"file":"credentials.json"}"#).unwrap();
        let path = config.resolve_path(&directory.0).unwrap();
        std::fs::write(
            &path,
            r#"{"profiles":{"compute":{"username":"fixture-user","password":"first"}}}"#,
        )
        .unwrap();
        let original_path = path.clone();
        let original = tokio::spawn(async move { CredentialStore::load(&original_path) })
            .await
            .unwrap()
            .unwrap();
        let replacement = directory.0.join("replacement.json");
        std::fs::write(
            &replacement,
            r#"{"profiles":{"compute":{"username":"fixture-user","password":"second"}}}"#,
        )
        .unwrap();
        std::fs::rename(replacement, &path).unwrap();
        let rotated = tokio::spawn(async move { CredentialStore::load_async(&path).await })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            original
                .resolve(MAC.parse().unwrap(), Some("compute"))
                .unwrap()
                .password,
            "first"
        );
        assert_eq!(
            rotated
                .resolve(MAC.parse().unwrap(), Some("compute"))
                .unwrap()
                .password,
            "second"
        );
    }

    #[tokio::test]
    async fn resolved_basic_auth_is_redacted_and_excluded_from_discovery_output() {
        let source = crate::StaticEndpointSource::from_config(
            serde_json::from_value(serde_json::json!([{
                "ip": "192.0.2.1", "mac": MAC, "credentials_profile": "compute"
            }]))
            .unwrap(),
            "endpoints",
        )
        .unwrap();
        let endpoints = crate::EndpointSource::discover(&source).await.unwrap();
        let store = CredentialStore::parse(
            r#"{"profiles":{"compute":{"username":"fixture-private-user","password":"fixture-private-password"}}}"#,
            Path::new("credentials.json")
        ).unwrap();
        let endpoint = endpoints[0].clone();
        let credentials = tokio::spawn(async move {
            store.resolve(endpoint.mac, endpoint.credentials_profile.as_deref())
        })
        .await
        .unwrap()
        .unwrap();
        let debug = format!("{credentials:?}");
        let mut output = Vec::new();
        crate::write_discovery_json(&endpoints, &mut output).unwrap();
        let json = String::from_utf8(output).unwrap();
        for secret in [&credentials.username, &credentials.password] {
            assert!(!debug.contains(secret));
            assert!(!json.contains(secret));
        }
        let records: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(records[0]["credentials_profile"], "compute");
        assert!(records[0].get("username").is_none());
        assert!(records[0].get("password").is_none());
    }
}
