// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

mod support;

use std::path::PathBuf;
use std::process::Output;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::process::Command;
use tokio::time::timeout;

use support::unavailable_bmc;

const MAC: &str = "02:00:00:00:00:01";
const PASSWORD: &str = "diagnose-cli-secret";

struct ConfigDirectory(PathBuf);

impl ConfigDirectory {
    /// A configuration with one target, whose BMC listens at `bmc_port`.
    fn new(bmc_port: u16) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "fleetint-diagnose-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("credentials.json"),
            format!(r#"{{"profiles":{{"bmc":{{"username":"user","password":"{PASSWORD}"}}}}}}"#),
        )
        .unwrap();
        std::fs::write(
            directory.join("config.toml"),
            format!("[credentials]\nfile = 'credentials.json'\n[[targets]]\nbmc.ip = '127.0.0.1'\nbmc.port = {bmc_port}\nbmc.mac = '{MAC}'\nbmc.credentials_profile = 'bmc'\n"),
        )
        .unwrap();
        Self(directory)
    }

    /// Runs `diagnose` with a backend configured in the environment, as in
    /// the collector's pod.
    async fn diagnose(&self, mac: &str, backend_port: u16, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
            .arg("diagnose")
            .arg("--config")
            .arg(self.0.join("config.toml"))
            .args(["--bmc-mac", mac])
            .args(["--timeout-seconds", "2"])
            .args(args)
            .env(
                "FLEETINT_BACKEND_URL",
                format!("http://127.0.0.1:{backend_port}"),
            )
            .env("FLEETINT_SERVICE_KEY", "example-service-key")
            .env("NO_PROXY", "*")
            .env_remove("RUST_LOG")
            .env_remove("FLEETINT_BMC_HTTP_PROXY")
            .env_remove("FLEETINT_BMC_HTTPS_PROXY")
            .output()
            .await
            .unwrap()
    }
}

impl Drop for ConfigDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

async fn assert_no_connection(listener: &TcpListener) {
    assert!(
        timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn diagnose_prints_a_cleaned_report_and_uploads_nothing() {
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unavailable = unavailable_bmc().await;
    let directory = ConfigDirectory::new(unavailable.port());

    let output = directory
        .diagnose(
            MAC,
            backend.local_addr().unwrap().port(),
            &["--disable-latency-probe"],
        )
        .await;

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = String::from_utf8(output.stdout).unwrap();
    for expected in [
        format!(r#""bmcMac": "{MAC}""#),
        r#""path": "/redfish/v1""#.to_string(),
        r#""outcome": "transportError""#.to_string(),
        r#""inventory": {"#.to_string(),
    ] {
        assert!(report.contains(&expected), "{expected} missing: {report}");
    }
    assert!(!report.contains(PASSWORD));
    assert!(!report.contains("127.0.0.1"), "{report}");
    assert!(!report.contains("diagnostics collection"), "{report}");
    let log = String::from_utf8(output.stderr).unwrap();
    for progress in [
        "diagnostics collection started",
        "diagnostics collection finished",
    ] {
        assert!(log.contains(progress), "{progress} missing: {log}");
    }
    assert_no_connection(&backend).await;
}

#[tokio::test]
async fn diagnose_attestation_reports_a_bmc_connection_failure_without_contacting_backend() {
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unavailable = unavailable_bmc().await;
    let directory = ConfigDirectory::new(unavailable.port());

    let output = directory
        .diagnose(
            MAC,
            backend.local_addr().unwrap().port(),
            &["--attestation"],
        )
        .await;

    let logs = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{logs}");
    let report = String::from_utf8(output.stdout).unwrap();
    let mut lines = logs.lines();
    for progress in [
        "attestation diagnostics started",
        "checking BMC Redfish access via ComponentIntegrity",
        "attestation diagnostics finished",
    ] {
        assert!(
            lines.any(|line| line.contains(progress) && line.contains(MAC)),
            "missing progress for {MAC}: {progress}\n{logs}"
        );
        assert!(!report.contains(progress), "{report}");
    }
    assert!(
        !logs.contains("GPU IRoT attestation check started"),
        "{logs}"
    );
    assert!(
        !logs.contains("checking ComponentIntegrity members for GPU IRoTs"),
        "{logs}"
    );
    for expected in [
        format!(r#""bmcMac": "{MAC}""#),
        r#""success": false"#.to_string(),
        r#""checks": ["#.to_string(),
        r#""stage": "componentIntegrity""#.to_string(),
        r#""method": "GET""#.to_string(),
        r#""path": "/redfish/v1/ComponentIntegrity""#.to_string(),
        r#""outcome": "connectionError""#.to_string(),
    ] {
        assert!(report.contains(&expected), "{expected} missing: {report}");
    }
    assert!(!report.contains(r#""inventory""#), "{report}");
    assert!(!report.contains(PASSWORD));
    assert!(!report.contains("127.0.0.1"), "{report}");
    assert_no_connection(&backend).await;
}

#[tokio::test]
async fn diagnose_rejects_an_unconfigured_mac_before_reading_any_bmc() {
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bmc = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let directory = ConfigDirectory::new(bmc.local_addr().unwrap().port());

    let output = directory
        .diagnose(
            "02:00:00:00:00:02",
            backend.local_addr().unwrap().port(),
            &["--disable-latency-probe"],
        )
        .await;

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("02:00:00:00:00:02"));
    assert_no_connection(&bmc).await;
    assert_no_connection(&backend).await;
}
