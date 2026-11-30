// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Authenticated NICo BMC proxy transport shared by inventory and attestation.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use url::Url;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BmcProxyConfig {
    pub url: String,
    pub ca_cert_path: PathBuf,
    pub client_cert_path: PathBuf,
    pub client_key_path: PathBuf,
}

impl BmcProxyConfig {
    pub fn endpoint(&self) -> Result<Url, Box<dyn Error>> {
        let url = Url::parse(&self.url).map_err(|_| "invalid bmc_proxy.url")?;
        if url.scheme() != "https"
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err("bmc_proxy.url must be an HTTPS origin without credentials, path, query, or fragment".into());
        }
        Ok(url)
    }

    /// Resolve paths without canonicalizing symlinks used for Secret rotation.
    pub fn resolve_paths(&mut self, directory: &Path) -> Result<(), Box<dyn Error>> {
        self.endpoint()?;
        for path in [
            &mut self.ca_cert_path,
            &mut self.client_cert_path,
            &mut self.client_key_path,
        ] {
            if path.as_os_str().is_empty() {
                return Err("bmc_proxy TLS file paths must not be empty".into());
            }
            *path = std::path::absolute(directory.join(&*path))?;
        }
        Ok(())
    }

    /// Always verify the proxy, regardless of the direct-BMC insecure TLS flag.
    pub fn client(&self, timeout: Duration) -> Result<reqwest::Client, Box<dyn Error>> {
        self.endpoint()?;
        let ca = read_tls_file(&self.ca_cert_path, "CA bundle")?;
        let certificates = reqwest::Certificate::from_pem_bundle(&ca).map_err(|error| {
            format!(
                "invalid bmc_proxy CA bundle {}: {}",
                self.ca_cert_path.display(),
                error_chain(&error)
            )
        })?;
        if certificates.is_empty() {
            return Err(format!(
                "bmc_proxy CA bundle {} contains no certificates",
                self.ca_cert_path.display()
            )
            .into());
        }
        let mut identity = read_tls_file(&self.client_cert_path, "client certificate")?;
        identity.push(b'\n');
        identity.extend(read_tls_file(&self.client_key_path, "client key")?);
        let identity = reqwest::Identity::from_pem(&identity).map_err(|error| {
            format!(
                "invalid bmc_proxy client certificate {} or key {}: {}",
                self.client_cert_path.display(),
                self.client_key_path.display(),
                error_chain(&error)
            )
        })?;
        let mut builder = reqwest::Client::builder()
            .https_only(true)
            .no_proxy()
            .tls_built_in_root_certs(false)
            .identity(identity)
            .timeout(timeout)
            .connect_timeout(timeout.min(Duration::from_secs(10)))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("fleet-intelligence-oob-collector");
        for certificate in certificates {
            builder = builder.add_root_certificate(certificate);
        }
        builder.build().map_err(|error| {
            format!(
                "failed to build bmc_proxy TLS client: {}",
                error_chain(&error)
            )
            .into()
        })
    }
}

fn read_tls_file(path: &Path, description: &str) -> Result<Vec<u8>, std::io::Error> {
    std::fs::read(path).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!(
                "failed to read bmc_proxy {description} {} ({:?}): {error}",
                path.display(),
                error.kind()
            ),
        )
    })
}

fn error_chain(error: &dyn Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
}

/// MAC routing preserves the configured Fleet identity even if the BMC IP changes.
pub fn forwarded_header(mac: &str) -> Result<http::HeaderValue, Box<dyn Error>> {
    if mac.len() != 17
        || !mac.bytes().enumerate().all(|(i, byte)| {
            if i % 3 == 2 {
                byte == b':'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        return Err("invalid BMC MAC for proxy routing".into());
    }
    Ok(format!("mac=\"{mac}\"").parse()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(url: &str) -> BmcProxyConfig {
        BmcProxyConfig {
            url: url.into(),
            ca_cert_path: "ca.pem".into(),
            client_cert_path: "client.pem".into(),
            client_key_path: "client.key".into(),
        }
    }

    #[test]
    fn tls_file_diagnostics_preserve_path_kind_and_parse_cause() {
        let directory =
            std::env::temp_dir().join(format!("fleetint-proxy-errors-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut config = config("https://proxy.example.com");
        config.ca_cert_path = directory.join("missing.pem");
        let missing = config.client(Duration::from_secs(1)).unwrap_err();
        assert_eq!(
            missing.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );
        assert!(
            missing
                .to_string()
                .contains(config.ca_cert_path.to_str().unwrap())
        );
        assert!(missing.to_string().contains("NotFound"));
        let directory_error = read_tls_file(&directory, "CA bundle").unwrap_err();
        assert!(
            directory_error
                .to_string()
                .contains(directory.to_str().unwrap())
        );
        assert!(
            directory_error
                .to_string()
                .contains(&format!("{:?}", directory_error.kind()))
        );
        config.ca_cert_path = directory.join("invalid.pem");
        std::fs::write(
            &config.ca_cert_path,
            "-----BEGIN CERTIFICATE-----\nnot-base64-sensitive-value\n-----END CERTIFICATE-----",
        )
        .unwrap();
        let invalid = config
            .client(Duration::from_secs(1))
            .unwrap_err()
            .to_string();
        assert!(
            invalid.contains(config.ca_cert_path.to_str().unwrap()),
            "{invalid}"
        );
        assert!(invalid.contains("invalid bmc_proxy CA bundle"), "{invalid}");
        let parser_error =
            reqwest::Certificate::from_pem_bundle(&std::fs::read(&config.ca_cert_path).unwrap())
                .unwrap_err();
        let cause = parser_error.source().unwrap().to_string();
        assert!(invalid.contains(&cause), "{invalid}");
        assert!(!invalid.contains("sensitive-value"), "{invalid}");
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn proxy_requires_an_https_origin_and_nonempty_tls_paths() {
        for url in [
            "http://proxy.example.com",
            "https://user:secret@proxy.example.com",
            "https://proxy.example.com/path",
            "https://proxy.example.com?token=secret",
            "https://proxy.example.com#secret",
            "not a URL",
        ] {
            let error = config(url).endpoint().unwrap_err().to_string();
            assert!(!error.contains("secret"));
        }
        let mut valid = config("https://proxy.example.com:1079");
        valid.resolve_paths(Path::new("/tmp/config")).unwrap();
        assert_eq!(valid.client_key_path, Path::new("/tmp/config/client.key"));
        valid.client_key_path = "".into();
        assert!(valid.resolve_paths(Path::new("/tmp/config")).is_err());
    }
}
