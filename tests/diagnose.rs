// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::process::Command;

const MAC: &str = "02:00:00:00:00:01";
const PASSWORD: &str = "diagnose-cli-secret";

struct ConfigDirectory(PathBuf);

impl ConfigDirectory {
    /// A configuration with one target at `bmc_port`.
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
            format!(
                r#"{{"profiles":{{"bmc":{{"username":"example-user","password":"{PASSWORD}"}}}}}}"#
            ),
        )
        .unwrap();
        std::fs::write(
            directory.join("config.toml"),
            format!("[credentials]\nfile = 'credentials.json'\n[[targets]]\nip = '127.0.0.1'\nport = {bmc_port}\nmac = '{MAC}'\ncredentials_profile = 'bmc'\n"),
        )
        .unwrap();
        Self(directory)
    }

    fn command(&self, subcommand: &str) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bmc-collector"));
        command
            .arg(subcommand)
            .arg("--config")
            .arg(self.0.join("config.toml"))
            .args(["--timeout-seconds", "2"])
            .env("NO_PROXY", "*")
            .env("NO_COLOR", "1")
            .env_remove("FLEETINT_DIAGNOSTICS_DIR");
        command
    }

    async fn diagnose(&self, extra: &[&str]) -> std::process::Output {
        self.command("diagnose").args(extra).output().await.unwrap()
    }
}

impl Drop for ConfigDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn closed_port() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

/// Checks a report on the unreachable fixture BMC: inventory, attestation
/// when it ran, the interface probe, and the survey when it ran each
/// recorded their failed requests, and the BMC's address is not in it.
fn assert_report(report: &str, attestation: bool, survey: bool) {
    for expected in [
        format!("\"bmcMac\": \"{MAC}\""),
        "\"collectorVersion\"".into(),
        "\"credentialsProfile\": \"bmc\"".into(),
        "\"kind\": \"targetError\"".into(),
        "\"kind\": \"requestFailed\"".into(),
        "\"subject\": \"GET /redfish/v1\"".into(),
        "\"path\": \"/redfish/v1/Managers\"".into(),
        "\"outcome\": \"transportError\"".into(),
        "\"expandComparisonSkipped\": \"inventory could not read the service root\"".into(),
        "\"bmcInterfaceMacs\": null".into(),
    ] {
        assert!(
            report.contains(&expected),
            "{expected} missing from {report}"
        );
    }
    assert_eq!(
        report.contains("\"subject\": \"GET /redfish/v1/ComponentIntegrity\""),
        attestation,
        "{report}"
    );
    assert_eq!(
        report.contains("\"attestationSkipped\": \"skipped with --skip-attestation\""),
        !attestation,
        "{report}"
    );
    assert_eq!(
        report.contains("\"subject\": \"/redfish/v1/Chassis\""),
        survey,
        "{report}"
    );
    assert_eq!(
        report.contains("\"surveySkipped\": \"skipped with --skip-survey\""),
        !survey,
        "{report}"
    );
    assert!(!report.contains(PASSWORD));
    assert!(!report.contains("127.0.0.1"), "{report}");
}

#[tokio::test]
async fn diagnose_prints_or_writes_a_private_report_and_never_overwrites_it() {
    let directory = ConfigDirectory::new(closed_port());

    let printed = directory
        .diagnose(&["--bmc-mac", MAC, "--path", "/redfish/v1/Chassis?$skip=50"])
        .await;
    assert!(
        printed.status.success(),
        "{}",
        String::from_utf8_lossy(&printed.stderr)
    );
    let report = String::from_utf8(printed.stdout).unwrap();
    assert_report(&report, true, true);
    assert!(
        report.contains("\"path\": \"/redfish/v1/Chassis?$skip=50\""),
        "{report}"
    );

    let output = directory.0.join("diagnostics.json");
    let output_arg = output.to_str().unwrap();
    let written = directory
        .diagnose(&[
            "--bmc-mac",
            MAC,
            "--output",
            output_arg,
            "--skip-attestation",
            "--skip-survey",
        ])
        .await;
    assert!(
        written.status.success(),
        "{}",
        String::from_utf8_lossy(&written.stderr)
    );
    assert!(written.stdout.is_empty());
    let report = std::fs::read_to_string(&output).unwrap();
    assert_report(&report, false, false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&output).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let again = directory
        .diagnose(&["--bmc-mac", MAC, "--output", output_arg])
        .await;
    assert!(!again.status.success());
    assert!(String::from_utf8_lossy(&again.stderr).contains("already exists"));
    assert_eq!(std::fs::read_to_string(&output).unwrap(), report);
}

#[tokio::test]
async fn diagnose_rejects_an_unknown_mac_before_contacting_any_bmc() {
    let bmc = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let directory = ConfigDirectory::new(bmc.local_addr().unwrap().port());
    let output = directory.0.join("diagnostics.json");

    let result = directory
        .diagnose(&[
            "--bmc-mac",
            "02:00:00:00:00:02",
            "--output",
            output.to_str().unwrap(),
        ])
        .await;

    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr)
            .contains("no configured target has BMC MAC 02:00:00:00:00:02")
    );
    assert!(!Path::new(&output).exists());
    assert!(
        tokio::time::timeout(Duration::from_millis(200), bmc.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn diagnose_rejects_a_path_that_is_not_a_redfish_path_before_contacting_any_bmc() {
    let bmc = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let directory = ConfigDirectory::new(bmc.local_addr().unwrap().port());

    let result = directory
        .diagnose(&[
            "--bmc-mac",
            MAC,
            "--path",
            "https://elsewhere.example/redfish/v1",
        ])
        .await;

    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("is not a Redfish path"));
    assert!(
        tokio::time::timeout(Duration::from_millis(200), bmc.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn failed_collections_are_saved_and_diagnose_includes_them() {
    let directory = ConfigDirectory::new(closed_port());
    let reports = directory.0.join("failures");

    let inventory = directory
        .command("inventory")
        .args(["--format", "json", "--disable-latency-probe"])
        .env("FLEETINT_DIAGNOSTICS_DIR", &reports)
        .output()
        .await
        .unwrap();
    assert!(
        inventory.status.success(),
        "{}",
        String::from_utf8_lossy(&inventory.stderr)
    );
    let saved: Vec<_> = std::fs::read_dir(&reports).unwrap().collect();
    assert_eq!(saved.len(), 1);

    let diagnose = directory
        .command("diagnose")
        .args(["--bmc-mac", MAC, "--skip-attestation", "--skip-survey"])
        .env("FLEETINT_DIAGNOSTICS_DIR", &reports)
        .output()
        .await
        .unwrap();
    assert!(
        diagnose.status.success(),
        "{}",
        String::from_utf8_lossy(&diagnose.stderr)
    );
    let report = String::from_utf8(diagnose.stdout).unwrap();
    for expected in [
        "\"savedFailureReports\": [",
        // Only a report saved during collection says this.
        "\"attestationSkipped\": \"not collected during inventory collection\"",
    ] {
        assert!(
            report.contains(expected),
            "{expected} missing from {report}"
        );
    }
    assert!(!report.contains(PASSWORD));

    let without = directory
        .diagnose(&["--bmc-mac", MAC, "--skip-attestation", "--skip-survey"])
        .await;
    assert!(String::from_utf8_lossy(&without.stdout).contains("\"savedFailureReports\": null"));
}
