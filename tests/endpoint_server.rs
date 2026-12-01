// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

#![cfg(unix)]

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use tokio::process::Command;

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "ep-cli-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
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
async fn standalone_cli_serves_metadata_and_empty_static_populations_then_shuts_down() {
    for empty in [false, true] {
        let directory = Directory::new();
        let config = directory.0.join("config.toml");
        let credentials = directory.0.join("credentials.json");
        let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = reservation.local_addr().unwrap();
        drop(reservation);
        let origin = format!("http://{address}");
        let entries = if empty {
            ""
        } else {
            "[[targets]]\nkind = 'compute'\nname = 'fixture-node'\nip = '192.0.2.10'\nmac = '001122334455'\ncredentials_profile = 'fixture'\nlabels = {rack = 'fixture-rack'}\n"
        };
        std::fs::write(&config, format!("compute_zone = 'fixture-zone'\nnode_group = 'fixture-group'\n[credentials]\nfile = 'credentials.json'\n{entries}")).unwrap();
        std::fs::write(
            &credentials,
            r#"{"profiles":{"fixture":{"username":"fixture-user","password":"fixture-password"}}}"#,
        )
        .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
            .args(["serve-endpoints", "--server-mode", "tcp", "--config"])
            .arg(&config)
            .arg("--server-address")
            .arg(address.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let client = reqwest::Client::builder()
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
                if let Ok(response) = client.get(format!("{origin}/v1/endpoints")).send().await {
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
        if empty {
            assert!(snapshot["endpoints"].as_array().unwrap().is_empty());
        } else {
            let endpoint = &snapshot["endpoints"][0];
            assert_eq!(endpoint["id"], "00:11:22:33:44:55");
            assert_eq!(endpoint["name"], "fixture-node");
            assert_eq!(endpoint["compute_zone"], "fixture-zone");
            assert_eq!(endpoint["node_group"], "fixture-group");
            assert_eq!(endpoint["labels"]["rack"], "fixture-rack");
        }
        let status = Command::new("kill")
            .args(["-TERM", &child.id().unwrap().to_string()])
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
            tokio::net::TcpStream::connect(address).await.is_err(),
            "shutdown closes the listener"
        );
    }
}

#[test]
fn disabled_cli_does_not_read_configuration() {
    assert!(
        std::process::Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
            .args(["serve-endpoints", "--config", "/nonexistent/config.toml"])
            .status()
            .unwrap()
            .success()
    );
}
