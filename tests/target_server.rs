// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

#![cfg(unix)]

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "target-cli-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn run_serves_metadata_during_enrollment_and_collection_then_shuts_down() {
    for (signal, enroll) in [("-TERM", false), ("-INT", true)] {
        let directory = Directory::new();
        let config = directory.0.join("config.toml");
        let credentials = directory.0.join("credentials.json");
        let socket = directory.0.join("targets.sock");
        let origin = "http://localhost";
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bmc = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bmc_port = bmc.local_addr().unwrap().port();
        std::fs::write(
            &config,
            format!(
                r#"
compute_zone = "fixture-zone"
node_group = "fixture-group"
labels = {{site = "shared-site", rack = "shared-rack"}}
[credentials]
file = "credentials.json"
[[targets]]
kind = "compute"
name = "fixture-node"
ip = "127.0.0.1"
port = {bmc_port}
mac = "001122334455"
credentials_profile = "fixture"
labels = {{rack = "fixture-rack"}}

# Both conflicting targets must be removed before credential resolution.
[[targets]]
ip = "192.0.2.11"
mac = "001122334466"
[[targets]]
ip = "192.0.2.11"
port = 443
mac = "001122334477"
"#
            ),
        )
        .unwrap();
        std::fs::write(
            &credentials,
            r#"{"profiles":{"fixture":{"username":"fixture-user","password":"fixture-password"}}}"#,
        )
        .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
            .args(["run", "--server-mode", "unix", "--config"])
            .arg(&config)
            .arg("--server-socket")
            .arg(&socket)
            .args([
                "--disable-latency-probe",
                "--insecure-tls",
                "--target-retry-delay-seconds",
                "0",
            ])
            .args([
                "--backend-url",
                &format!("http://{}", backend.local_addr().unwrap()),
            ])
            .env("FLEETINT_SERVICE_KEY", "fixture-service-key")
            .env("NO_PROXY", "*")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (mut enrollment, _) = tokio::time::timeout(Duration::from_secs(5), backend.accept())
            .await
            .unwrap()
            .unwrap();
        let _pending_redfish = if enroll {
            let mut request = Vec::new();
            loop {
                let mut buffer = [0; 4096];
                let length = enrollment.read(&mut buffer).await.unwrap();
                assert!(length > 0);
                request.extend_from_slice(&buffer[..length]);
                if let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..end]);
                    let body_length = headers
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                        .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
                    if request.len() >= end + 4 + body_length {
                        break;
                    }
                }
            }
            let body = r#"{"jwtAssertion":"fixture-jwt"}"#;
            enrollment.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            Some(
                tokio::time::timeout(Duration::from_secs(5), bmc.accept())
                    .await
                    .unwrap()
                    .unwrap(),
            )
        } else {
            None
        };
        let client = reqwest::Client::builder()
            .unix_socket(socket.as_path())
            .no_proxy()
            .timeout(Duration::from_secs(1))
            .build()
            .unwrap();
        let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "server exited before responding"
                );
                if let Ok(response) = client.get(format!("{origin}/v1/targets")).send().await {
                    assert_eq!(response.status(), reqwest::StatusCode::OK);
                    assert_eq!(response.headers()["cache-control"], "no-store");
                    let text = response.text().await.unwrap();
                    assert!(!text.contains("fixture-user"));
                    assert!(!text.contains("fixture-password"));
                    break serde_json::from_str::<Value>(&text).unwrap();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let targets = snapshot["targets"].as_array().unwrap();
        assert_eq!(targets.len(), 1);
        let target = &targets[0];
        assert!(target["bmc"].get("credentials_profile").is_none());
        assert_eq!(target["id"], "00:11:22:33:44:55");
        assert_eq!(target["name"], "fixture-node");
        assert_eq!(
            target["labels"],
            serde_json::json!({
                "rack": "fixture-rack",
                "site": "shared-site",
            }),
            "labels contain only configured values"
        );
        assert_eq!(target["compute_zone"], "fixture-zone");
        assert_eq!(target["node_group"], "fixture-group");
        assert_eq!(
            target["bmc"],
            serde_json::json!({
                "ip": "127.0.0.1", "mac": "00:11:22:33:44:55", "port": bmc_port
            })
        );
        assert!(target.get("ip").is_none());
        let status = Command::new("kill")
            .args([signal, &child.id().unwrap().to_string()])
            .status()
            .await
            .unwrap();
        assert!(status.success());
        assert!(
            tokio::time::timeout(Duration::from_secs(3), child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        assert!(
            tokio::net::UnixStream::connect(&socket).await.is_err(),
            "shutdown closes the listener"
        );
    }
}

#[tokio::test]
async fn serving_preserves_collection_startup_validation() {
    let directory = Directory::new();
    let config = directory.0.join("config.toml");
    let socket = directory.0.join("targets.sock");
    std::fs::write(directory.0.join("credentials.json"), "{}").unwrap();
    std::fs::write(
        &config,
        r#"
[credentials]
file = "credentials.json"
[[targets]]
ip = "192.0.2.1"
mac = "001122334455"
credentials_profile = "missing"
"#,
    )
    .unwrap();

    for serving in [false, true] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_bmc-collector"));
        command
            .args(["run", "--config"])
            .arg(&config)
            .env_remove("FLEETINT_SERVICE_KEY")
            .kill_on_drop(true);
        if serving {
            command
                .args(["--server-mode", "unix", "--server-socket"])
                .arg(&socket);
        }
        let output = tokio::time::timeout(Duration::from_secs(5), command.output())
            .await
            .unwrap()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("unknown credentials_profile"), "{error}");
        assert!(!socket.exists());
    }
}

#[tokio::test]
async fn startup_failure_stops_both_runtime_tasks() {
    for fail_server in [false, true] {
        let directory = Directory::new();
        let config = directory.0.join("config.toml");
        std::fs::write(&config, "[credentials]\nfile = 'credentials.json'\n[[targets]]\nip = '192.0.2.10'\nmac = '001122334455'\ncredentials_profile = 'fixture'\n").unwrap();
        std::fs::write(
            directory.0.join("credentials.json"),
            r#"{"profiles":{"fixture":{"username":"fixture-user","password":"fixture-password"}}}"#,
        )
        .unwrap();
        let backend = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let socket = directory.0.join("targets.sock");
        let _occupied = if fail_server {
            Some(std::os::unix::net::UnixListener::bind(&socket).unwrap())
        } else {
            None
        };
        let child = Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
            .args([
                "run",
                "--server-mode",
                "unix",
                "--server-socket",
                socket.to_str().unwrap(),
                "--config",
            ])
            .arg(config)
            .args([
                "--backend-url",
                &format!("http://{}", backend.local_addr().unwrap()),
            ])
            .env(
                "FLEETINT_SERVICE_KEY",
                if fail_server {
                    "fixture-service-key"
                } else {
                    ""
                },
            )
            .env("NO_PROXY", "*")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let output = tokio::time::timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            if fail_server {
                error.contains("already listening")
            } else {
                error.contains("service key is required")
            },
            "{error}"
        );
        if !fail_server {
            assert!(tokio::net::UnixStream::connect(&socket).await.is_err());
        }
    }
}
