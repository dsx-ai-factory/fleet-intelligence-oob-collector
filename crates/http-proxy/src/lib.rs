// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Independent environment proxy selection for backend, BMC, and discovery traffic.

use std::error::Error;

use reqwest::{Client, ClientBuilder, NoProxy, Proxy};
use url::Url;

#[derive(Clone, Copy)]
pub enum ProxyScope {
    Backend,
    Bmc,
    EndpointSource,
}

impl ProxyScope {
    fn variables(self) -> [&'static str; 3] {
        match self {
            Self::Backend => [
                "FLEETINT_BACKEND_HTTP_PROXY",
                "FLEETINT_BACKEND_HTTPS_PROXY",
                "FLEETINT_BACKEND_NO_PROXY",
            ],
            Self::Bmc => [
                "FLEETINT_BMC_HTTP_PROXY",
                "FLEETINT_BMC_HTTPS_PROXY",
                "FLEETINT_BMC_NO_PROXY",
            ],
            Self::EndpointSource => [
                "FLEETINT_ENDPOINT_SOURCE_HTTP_PROXY",
                "FLEETINT_ENDPOINT_SOURCE_HTTPS_PROXY",
                "FLEETINT_ENDPOINT_SOURCE_NO_PROXY",
            ],
        }
    }
}

#[derive(Debug)]
pub struct ProxyConfigError(&'static str);

impl std::fmt::Display for ProxyConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "invalid {}: expected an absolute HTTP, HTTPS, or SOCKS proxy URL without credentials",
            self.0
        )
    }
}

impl Error for ProxyConfigError {}

/// Ignore ambient proxy discovery and use only the selected scope's variables.
pub fn client_builder(scope: ProxyScope) -> Result<ClientBuilder, ProxyConfigError> {
    builder_from(scope, |name| std::env::var(name).ok())
}

fn builder_from(
    scope: ProxyScope,
    get: impl Fn(&str) -> Option<String>,
) -> Result<ClientBuilder, ProxyConfigError> {
    let [http, https, no_proxy] = scope.variables();
    let bypass_list = get(no_proxy);
    // The dependency's wildcard matches domains only. Omit proxies for a
    // standalone '*' so that IPv4 and IPv6 literals are bypassed as well.
    let bypass_all = bypass_list
        .as_deref()
        .is_some_and(|list| list.split(',').any(|entry| entry.trim() == "*"));
    let bypass = bypass_list.and_then(|value| NoProxy::from_string(value.trim()));
    let mut builder = Client::builder().no_proxy();
    for (variable, https_only) in [(http, false), (https, true)] {
        let Some(value) = get(variable).filter(|value| !value.trim().is_empty()) else {
            continue;
        };
        let invalid = || ProxyConfigError(variable);
        let url = Url::parse(value.trim()).map_err(|_| invalid())?;
        if !matches!(url.scheme(), "http" | "https" | "socks5" | "socks5h")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.path() != "/" && !url.path().is_empty()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(invalid());
        }
        if bypass_all {
            continue;
        }
        let proxy = if https_only {
            Proxy::https(url)
        } else {
            Proxy::http(url)
        }
        .map_err(|_| invalid())?
        .no_proxy(bypass.clone());
        builder = builder.proxy(proxy);
    }
    Ok(builder)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCOPES: [ProxyScope; 3] = [
        ProxyScope::Backend,
        ProxyScope::Bmc,
        ProxyScope::EndpointSource,
    ];

    #[test]
    fn only_the_selected_scope_is_read() {
        for scope in SCOPES {
            let variables = scope.variables();
            builder_from(scope, |name| {
                assert!(variables.contains(&name));
                None
            })
            .unwrap()
            .build()
            .unwrap();
        }
    }

    #[test]
    fn rejects_invalid_proxies_without_echoing_credentials() {
        for scope in SCOPES {
            for variable in &scope.variables()[..2] {
                for value in [
                    "secret",
                    "ftp://user:secret@example.com",
                    "http://example.com/path?secret",
                ] {
                    let error =
                        builder_from(scope, |name| (name == *variable).then(|| value.into()))
                            .expect_err("invalid proxy")
                            .to_string();
                    assert!(error.contains(variable));
                    assert!(!error.contains("secret"));
                }
            }
        }
    }

    #[test]
    fn rejects_credentials_for_every_scope_and_protocol() {
        for scope in SCOPES {
            for variable in &scope.variables()[..2] {
                for scheme in ["http", "https", "socks5", "socks5h"] {
                    for userinfo in [
                        "fixture-user:fixture-secret",
                        "fixture-user",
                        ":fixture-secret",
                        "fixture%2Duser:fixture%2Dsecret",
                    ] {
                        let value = format!("{scheme}://{userinfo}@proxy.example.com:3128");
                        for bypass in ["", "*", "localhost, *, 192.0.2.0/24"] {
                            let error = builder_from(scope, |name| {
                                if name == *variable {
                                    Some(value.clone())
                                } else if name == scope.variables()[2] {
                                    Some(bypass.into())
                                } else {
                                    None
                                }
                            })
                            .expect_err(
                                "proxy URL credentials must be rejected even with wildcard bypass",
                            )
                            .to_string();
                            assert!(error.contains(variable));
                            assert!(!error.contains("fixture"));
                            assert!(!error.contains("proxy.example.com"));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn supports_empty_values_and_independent_http_and_https_settings() {
        for scope in SCOPES {
            let [http, https, bypass] = scope.variables();
            for value in [
                "",
                "  ",
                "http://proxy.example.com:3128",
                "socks5://proxy.example.com:1080",
            ] {
                builder_from(scope, |name| {
                    Some(
                        if name == http {
                            value
                        } else if name == https {
                            "https://other.example.com:3129"
                        } else if name == bypass {
                            "localhost,10.0.0.0/8"
                        } else {
                            unreachable!()
                        }
                        .into(),
                    )
                })
                .unwrap()
                .build()
                .unwrap();
            }
        }
    }
}
