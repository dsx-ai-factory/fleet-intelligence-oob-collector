// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0
#![cfg(unix)]

use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use bmc_attestation::source::RedfishAttestationSource;
use bmc_dispatch::proxy::BmcProxyConfig;
use bmc_dispatch::{Dispatcher, DispatcherConfig};
use bmc_inventory::source::RedfishSource;

struct MtlsIdentity(PathBuf);

impl MtlsIdentity {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "fleetint-mtls-constructor-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&directory)
            .unwrap();
        let identity = Self(directory);
        // Generate disposable test keys; no private key is stored in the repository.
        let output = Command::new("openssl")
            .args([
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-days",
                "1",
                "-subj",
                "/CN=fleetint-test-client",
                "-addext",
                "basicConstraints=critical,CA:TRUE",
                "-keyout",
            ])
            .arg(identity.0.join("client.key"))
            .arg("-out")
            .arg(identity.0.join("client.pem"))
            .output()
            .expect("OpenSSL CLI is required for mTLS constructor tests");
        assert!(
            output.status.success(),
            "test identity generation failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        identity
    }
}

impl Drop for MtlsIdentity {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn isolated(name: &str, check: impl FnOnce(&BmcProxyConfig)) {
    if std::env::var("FLEETINT_MTLS_CONSTRUCTOR_TEST").as_deref() == Ok(name) {
        let directory = PathBuf::from(std::env::var_os("FLEETINT_MTLS_TEST_DIRECTORY").unwrap());
        check(&BmcProxyConfig {
            url: "https://proxy.example.test".into(),
            ca_cert_file: directory.join("client.pem"),
            client_cert_file: directory.join("client.pem"),
            client_key_file: directory.join("client.key"),
        });
        return;
    }
    let identity = MtlsIdentity::new();
    for (http, https) in [
        ("", "not-a-url"),
        ("not-a-url", ""),
        ("http://fixture-user:fixture-secret@proxy.example.test", ""),
    ] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture"])
            .env("FLEETINT_MTLS_CONSTRUCTOR_TEST", name)
            .env("FLEETINT_MTLS_TEST_DIRECTORY", &identity.0)
            .env("FLEETINT_BMC_HTTP_PROXY", http)
            .env("FLEETINT_BMC_HTTPS_PROXY", https)
            .env("FLEETINT_BMC_NO_PROXY", "")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[tokio::test]
async fn inventory_mtls_ignores_unused_forward_proxy_settings() {
    isolated(
        "inventory_mtls_ignores_unused_forward_proxy_settings",
        |proxy| {
            let dispatcher = Arc::new(
                Dispatcher::start(
                    DispatcherConfig {
                        global_max_in_flight: 1,
                        bmc_max_in_flight: 1,
                        bmc_requests_per_second: 10,
                        bmc_burst: 10,
                        workflow_queue_capacity: 8,
                    },
                    ["00:11:22:33:44:55".into()],
                )
                .unwrap(),
            );
            let timeout = Duration::from_secs(2);
            for insecure in [false, true] {
                let source = RedfishSource::new_with_proxy(
                    insecure,
                    timeout,
                    dispatcher.clone(),
                    Some(proxy),
                )
                .expect("valid mTLS must ignore unused forward-proxy settings");
                source
                    .with_reloaded_proxy(proxy)
                    .expect("mTLS reload must also ignore forward-proxy settings");
                let Err(error) = RedfishSource::new(insecure, timeout, dispatcher.clone()) else {
                    panic!("static BMC transport must validate its forward proxy");
                };
                assert!(error.to_string().contains("FLEETINT_BMC_"));
            }
            let mut missing_tls = proxy.clone();
            missing_tls.ca_cert_file = proxy.ca_cert_file.with_file_name("missing-ca.pem");
            let Err(error) = RedfishSource::new_with_proxy(
                false,
                timeout,
                dispatcher.clone(),
                Some(&missing_tls),
            ) else {
                panic!("invalid selected mTLS configuration must fail");
            };
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::NotFound
            );
            let Err(error) =
                RedfishSource::new_with_proxy(false, Duration::ZERO, dispatcher, Some(proxy))
            else {
                panic!("mTLS selection must preserve timeout validation");
            };
            assert!(error.to_string().contains("request timeout"));
        },
    );
}

#[tokio::test]
async fn attestation_mtls_ignores_unused_forward_proxy_settings() {
    isolated(
        "attestation_mtls_ignores_unused_forward_proxy_settings",
        |proxy| {
            let timeout = Duration::from_secs(2);
            for insecure in [false, true] {
                RedfishAttestationSource::new_with_proxy(
                    443,
                    insecure,
                    timeout,
                    timeout,
                    Duration::from_millis(10),
                    Some(proxy),
                )
                .expect("valid mTLS must ignore unused forward-proxy settings");
                let Err(error) = RedfishAttestationSource::new(
                    443,
                    insecure,
                    timeout,
                    timeout,
                    Duration::from_millis(10),
                ) else {
                    panic!("static BMC transport must validate its forward proxy");
                };
                assert!(error.to_string().contains("FLEETINT_BMC_"));
            }
            let mut missing_tls = proxy.clone();
            missing_tls.ca_cert_file = proxy.ca_cert_file.with_file_name("missing-ca.pem");
            let Err(error) = RedfishAttestationSource::new_with_proxy(
                443,
                false,
                timeout,
                timeout,
                Duration::from_millis(10),
                Some(&missing_tls),
            ) else {
                panic!("invalid selected mTLS configuration must fail");
            };
            assert_eq!(
                error.downcast_ref::<std::io::Error>().unwrap().kind(),
                std::io::ErrorKind::NotFound
            );
            for (request_timeout, task_timeout, poll, message) in [
                (
                    Duration::ZERO,
                    timeout,
                    Duration::from_millis(10),
                    "request timeout",
                ),
                (
                    timeout,
                    Duration::ZERO,
                    Duration::from_millis(10),
                    "task timeout",
                ),
                (timeout, timeout, Duration::ZERO, "task poll interval"),
            ] {
                let Err(error) = RedfishAttestationSource::new_with_proxy(
                    443,
                    false,
                    request_timeout,
                    task_timeout,
                    poll,
                    Some(proxy),
                ) else {
                    panic!("mTLS selection must preserve timeout validation");
                };
                assert!(error.to_string().contains(message));
            }
        },
    );
}
