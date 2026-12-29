// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::process::Command;

struct ConfigDirectory(PathBuf);
impl ConfigDirectory {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "fleetint-discover-cli-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        Self(directory)
    }
    fn nico_config(&self) -> PathBuf {
        let config = self.0.join("config.toml");
        std::fs::write(&config, include_str!("../config.nico.example.toml")).unwrap();
        config
    }
}
impl Drop for ConfigDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn discover_needs_neither_passwords_nor_hardware_access() {
    let directory = ConfigDirectory::new();
    let config = directory.0.join("config.toml");
    std::fs::write(
        &config,
        r#"
        node_group = "configured-group"
        [credentials]
        file = "missing-credentials.json"

        [[targets]]
        ip = "192.0.2.10"
        port = 8443
        mac = "02:00:00:00:00:01"
        name = "fixture-host"
        credentials_profile = "bmc"

        [[targets]]
        ip = "2001:db8::1"
        mac = "02:00:00:00:00:02"
        "#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
        .env("FLEETINT_TARGET_SOURCE_HTTPS_PROXY", "invalid-unused-proxy")
        .arg("discover")
        .arg("--config")
        .arg(config)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let targets: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        targets,
        serde_json::json!([
            {
                "kind": "unknown", "name": "fixture-host", "node_group": "configured-group",
                "compute_zone": null, "labels": {},
                "bmc": {
                    "ip": "192.0.2.10", "port": 8443, "mac": "02:00:00:00:00:01",
                    "credentials_profile": "bmc"
                }
            },
            {
                "kind": "unknown", "name": null, "node_group": "configured-group",
                "compute_zone": null, "labels": {},
                "bmc": {
                    "ip": "2001:db8::1", "port": null, "mac": "02:00:00:00:00:02",
                    "credentials_profile": null
                }
            }
        ])
    );
}

#[tokio::test]
async fn static_discovery_keeps_healthy_targets_and_writes_only_json_to_stdout() {
    let directory = ConfigDirectory::new();
    let config = directory.0.join("config.toml");
    let invalid = r#"
        [credentials]
        file = "missing.json"
        [[targets]]
        ip = "192.0.2.1"
        mac = "00:11:22:33:4:5:6"
        [[targets]]
        ip = "private-invalid-address"
        mac = "02:00:00:00:00:02"
        [[targets]]
        ip = "192.0.2.3"
        mac = "02-00-00-00-00-02"
    "#;
    let valid = r#"
        [[targets]]
        ip = "2001:db8::4"
        mac = "02:00:00:00:00:04"
        [[targets]]
        ip = "192.0.2.5"
        mac = "02:00:00:00:00:05"
    "#;
    let mut command = Command::new(env!("CARGO_BIN_EXE_bmc-collector"));
    command
        .env("RUST_LOG", "info")
        .args(["discover", "--config"])
        .arg(&config);
    std::fs::write(&config, format!("{invalid}{valid}")).unwrap();
    let output = command.output().await.unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let targets: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0]["bmc"]["ip"], "2001:db8::4");
    assert_eq!(targets[1]["bmc"]["ip"], "192.0.2.5");
    assert_eq!(stderr.matches("skipping static target").count(), 3);
    for field in ["targets[0].mac", "targets[1].ip", "targets[2].mac"] {
        assert!(stderr.contains(field), "{stderr}");
    }
    assert!(!stderr.contains("private-invalid-address"));

    for input in [invalid, "[[targets]", &format!("unknown = true\n{valid}")] {
        std::fs::write(&config, input).unwrap();
        let output = command.output().await.unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(!stderr.contains("private-invalid-address"));
        if input == invalid {
            assert!(stderr.contains("no usable BMC targets"), "{stderr}");
        } else {
            assert!(stderr.contains("invalid TOML config"), "{stderr}");
        }
    }
}

#[tokio::test]
async fn static_discovery_checks_effective_ports_and_drops_invalid_optional_placement() {
    let directory = ConfigDirectory::new();
    let config = directory.0.join("config.toml");
    std::fs::write(
        &config,
        r#"
        node_group = "fallback"
        [credentials]
        file = "unused.json"

        [[targets]]
        ip = "192.0.2.1"
        [[targets]]
        mac = "02:00:00:00:00:02"
        [[targets]]
        ip = "192.0.2.3"
        mac = "02:00:00:00:00:03"
        port = 0
        [[targets]]
        ip = "192.0.2.4"
        mac = "02:00:00:00:00:04"
        [[targets]]
        ip = "::ffff:192.0.2.4"
        port = 443
        mac = "02:00:00:00:00:05"
        [[targets]]
        ip = "192.0.2.4"
        port = 8443
        mac = "02:00:00:00:00:06"
        name = " "
        node_group = ""
        compute_zone = "  "
        [[targets]]
        ip = "192.0.2.4"
        port = 9443
        mac = "02:00:00:00:00:07"
    "#,
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
        .env("RUST_LOG", "info")
        .args(["discover", "--config"])
        .arg(config)
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        stderr.matches("skipping static target").count(),
        5,
        "{stderr}"
    );
    let targets: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0]["bmc"]["port"], 8443);
    assert_eq!(targets[1]["bmc"]["port"], 9443);
    assert_eq!(targets[0]["node_group"], "fallback");
    assert!(targets[0]["name"].is_null());
    assert!(targets[0]["compute_zone"].is_null());
}

#[tokio::test]
async fn overlong_names_warn_without_leaking_values_or_skipping_devices() {
    let directory = ConfigDirectory::new();
    let config = directory.0.join("config.toml");
    let limit = "é".repeat(512);
    std::fs::write(
        &config,
        format!(
            r#"
        [credentials]
        file = "unused.json"
        [[targets]]
        ip = "192.0.2.1"
        mac = "02:00:00:00:00:01"
        name = " {limit} "
        [[targets]]
        ip = "192.0.2.2"
        mac = "02:00:00:00:00:02"
        name = "{limit}x"
    "#
        ),
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
        .env("RUST_LOG", "warn")
        .args(["discover", "--config"])
        .arg(config)
        .output()
        .await
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(stderr.matches("ignoring invalid target name").count(), 1);
    assert!(stderr.contains("02:00:00:00:00:02"));
    assert!(!stderr.contains('é'));
    let targets: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(targets.len(), 2);
    assert_eq!(targets[0]["name"], limit);
    assert_eq!(targets[1]["name"], serde_json::Value::Null);
    assert_eq!(targets[1]["bmc"]["mac"], "02:00:00:00:00:02");
}

#[tokio::test]
async fn renderer_rejects_discovery_config_before_writing_or_contacting_the_api() {
    let directory = ConfigDirectory::new();
    let output_path = directory.0.join("health.toml");
    let result = Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
        .arg("render-nico-config")
        .arg("--config")
        .arg(directory.nico_config())
        .arg("--output")
        .arg(&output_path)
        .output()
        .await
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("static targets only"));
    assert!(!output_path.exists());
}

#[tokio::test]
async fn target_source_proxy_is_independent_and_has_its_own_bypass_list() {
    use std::process::Stdio;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::time::timeout;

    for (proxy_enabled, bypass) in [
        (true, ""),
        (true, "127.0.0.0/8"),
        (true, "*"),
        (true, "localhost,  *  ,192.0.2.0/24"),
        (false, ""),
    ] {
        let directory = ConfigDirectory::new();
        let token_server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let token_port = token_server.local_addr().unwrap().port();
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
        let ambient_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ambient_url = format!("http://{}", ambient_proxy.local_addr().unwrap());
        let config = directory.nico_config();
        let mut contents = std::fs::read_to_string(&config).unwrap();
        contents = contents.replace(
            "https://idp.example.com/token",
            &format!("https://127.0.0.1:{token_port}/token"),
        );
        for (key, value) in [
            ("client_id", "fixture-client"),
            ("client_secret", "fixture-secret"),
        ] {
            let file = directory.0.join(key);
            std::fs::write(&file, value).unwrap();
            contents = contents.replace(
                &format!("/run/secrets/nico-oauth2/{key}"),
                file.to_str().unwrap(),
            );
        }
        std::fs::write(&config, contents).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_bmc-collector"));
        command.args(["discover", "--config"]).arg(config);
        // Neither ambient proxies nor the other two scopes may select the route.
        for name in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "FLEETINT_BACKEND_HTTP_PROXY",
            "FLEETINT_BACKEND_HTTPS_PROXY",
            "FLEETINT_BMC_HTTP_PROXY",
            "FLEETINT_BMC_HTTPS_PROXY",
        ] {
            command.env(name, &ambient_url);
        }
        command
            .env("NO_PROXY", "")
            .env("no_proxy", "")
            .env("FLEETINT_BACKEND_NO_PROXY", "")
            .env("FLEETINT_BMC_NO_PROXY", "")
            // Leave both scoped proxies empty in the default-direct case.
            // An explicit HTTP proxy would also suppress reqwest's ambient discovery.
            .env(
                "FLEETINT_TARGET_SOURCE_HTTP_PROXY",
                if proxy_enabled { &ambient_url } else { "" },
            )
            .env(
                "FLEETINT_TARGET_SOURCE_HTTPS_PROXY",
                if proxy_enabled { &proxy_url } else { "" },
            )
            .env("FLEETINT_TARGET_SOURCE_NO_PROXY", bypass)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = command.spawn().unwrap();
        if proxy_enabled && bypass.is_empty() {
            let (mut stream, _) = timeout(Duration::from_secs(5), proxy.accept())
                .await
                .unwrap()
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut request = String::new();
            reader.read_line(&mut request).await.unwrap();
            assert_eq!(
                request.trim(),
                format!("CONNECT 127.0.0.1:{token_port} HTTP/1.1")
            );
            loop {
                request.clear();
                reader.read_line(&mut request).await.unwrap();
                if request == "\r\n" {
                    break;
                }
            }
            stream
                .write_all(
                    b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        } else {
            let (mut stream, _) = timeout(Duration::from_secs(5), token_server.accept())
                .await
                .unwrap()
                .unwrap();
            let mut first_byte = [0];
            stream.read_exact(&mut first_byte).await.unwrap();
            assert_eq!(first_byte[0], 22, "direct OAuth2 connection uses TLS");
            stream
                .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
                .await
                .unwrap();
        }
        let output = timeout(Duration::from_secs(5), child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            !output.status.success(),
            "TLS/proxy fixture deliberately rejects discovery"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("OAuth2"), "{stderr}");
        assert!(!stderr.contains("fixture-secret"));
        let unused = if proxy_enabled && bypass.is_empty() {
            &token_server
        } else {
            &proxy
        };
        assert!(
            timeout(Duration::from_millis(50), unused.accept())
                .await
                .is_err(),
            "no fallback or cross-scope routing"
        );
        assert!(
            timeout(Duration::from_millis(50), ambient_proxy.accept())
                .await
                .is_err(),
            "target source must never connect to another scope's or an ambient proxy"
        );
    }
}
