// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0
#![cfg(unix)]

mod support;

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};
use tokio::time::timeout;

use support::unavailable_bmc;

static NEXT_CONFIG: AtomicU64 = AtomicU64::new(0);

struct Runtime {
    child: Child,
    config: PathBuf,
    credentials: PathBuf,
}

impl Runtime {
    fn start(backend_port: u16, bmc_port: u16) -> Self {
        Self::start_with_interval(backend_port, bmc_port, 86400)
    }

    fn start_with_interval(backend_port: u16, bmc_port: u16, interval_seconds: u64) -> Self {
        Self::launch_with_env(backend_port, &[bmc_port], interval_seconds, 1, 0, &[])
    }

    async fn start_with_targets(
        backend_port: u16,
        interval_seconds: u64,
        target_count: usize,
        concurrency: usize,
    ) -> (Self, Vec<support::UnavailableBmc>) {
        // Each identity needs a unique BMC address. Keep all listeners alive
        // so another test cannot claim an unavailable device's port.
        let mut devices = Vec::new();
        for _ in 0..target_count {
            devices.push(unavailable_bmc().await);
        }
        let ports: Vec<_> = devices.iter().map(|device| device.port()).collect();
        let runtime =
            Self::launch_with_env(backend_port, &ports, interval_seconds, concurrency, 0, &[]);
        (runtime, devices)
    }

    fn start_with_target_retry(backend_port: u16, bmc_port: u16, delay_seconds: u64) -> Self {
        Self::launch_with_env(backend_port, &[bmc_port], 86400, 1, delay_seconds, &[])
    }

    fn launch_with_env(
        backend_port: u16,
        bmc_ports: &[u16],
        interval_seconds: u64,
        concurrency: usize,
        target_retry_delay_seconds: u64,
        environment: &[(&str, String)],
    ) -> Self {
        let config = std::env::temp_dir().join(format!(
            "fleetint-shutdown-{}-{}.toml",
            std::process::id(),
            NEXT_CONFIG.fetch_add(1, Ordering::Relaxed)
        ));
        let credentials = config.with_extension("json");
        std::fs::write(
            &credentials,
            r#"{"profiles":{"bmc":{"username":"example-user","password":"example-password"}}}"#,
        )
        .expect("write test credentials");
        let targets = (1..).zip(bmc_ports).map(|(index, bmc_port)| format!(
            "[[targets]]\nip = \"127.0.0.1\"\nport = {bmc_port}\nmac = \"02:00:00:00:00:{index:02X}\"\ncredentials_profile = \"bmc\"\n"
        )).collect::<String>();
        std::fs::write(
            &config,
            format!(
                "[credentials]\nfile = {:?}\n{targets}",
                credentials.to_str().unwrap()
            ),
        )
        .expect("write test configuration");
        let child = Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
            .args(["run", "--config"])
            .arg(&config)
            .args([
                "--disable-latency-probe",
                "--target-concurrency",
                &concurrency.to_string(),
                "--timeout-seconds",
                "30",
            ])
            .args(["--interval-seconds", &interval_seconds.to_string()])
            .args([
                "--target-retry-delay-seconds",
                &target_retry_delay_seconds.to_string(),
            ])
            .env(
                "FLEETINT_BACKEND_URL",
                format!("http://127.0.0.1:{backend_port}"),
            )
            .env("FLEETINT_SERVICE_KEY", "example-service-key")
            .env("FLEETINT_NICO_ENABLED", "true")
            .env("NO_PROXY", "*")
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "info")
            .envs(environment.iter().map(|(key, value)| (*key, value)))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("start collector");
        Self {
            child,
            config,
            credentials,
        }
    }

    async fn signal(&self, signal: &str) {
        let result = Command::new("kill")
            .args([
                signal,
                &self.child.id().expect("running collector").to_string(),
            ])
            .status()
            .await
            .expect("send signal to test child");
        assert!(result.success());
    }

    async fn expect_clean_exit(&mut self) {
        let status = timeout(Duration::from_secs(3), self.child.wait())
            .await
            .expect("collector should stop promptly")
            .expect("wait for collector");
        assert!(
            status.success(),
            "collector did not shut down cleanly: {status}"
        );
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.config);
        let _ = std::fs::remove_file(&self.credentials);
    }
}

#[tokio::test]
async fn sigterm_cancels_pending_nico_discovery_before_enrollment() {
    let token_server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = token_server.local_addr().unwrap().port();
    let config = std::env::temp_dir().join(format!(
        "fleetint-discovery-shutdown-{}-{}.toml",
        std::process::id(),
        NEXT_CONFIG.fetch_add(1, Ordering::Relaxed)
    ));
    let credentials = config.with_extension("secret");
    std::fs::write(&credentials, "fixture-client-credential").unwrap();
    std::fs::write(
        &config,
        format!(
            r#"
        [target_source]
        type = "nico"
        api_url = "https://nico.example.com/v2"
        org = "example"
        timeout_seconds = 60
        [target_source.oauth2]
        token_url = "https://127.0.0.1:{port}/token"
        client_id_file = {credentials:?}
        client_secret_file = {credentials:?}
        [target_source.bmc_proxy]
        url = "https://proxy.example.com"
        ca_cert_file = "unused-ca.pem"
        client_cert_file = "unused-client.pem"
        client_key_file = "unused-client.key"
    "#
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
        .arg("run")
        .arg("--config")
        .arg(&config)
        .args(["--backend-url", "https://api.example.com"])
        .env("FLEETINT_SERVICE_KEY", "example-service-key")
        .env("NO_PROXY", "*")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut runtime = Runtime {
        child,
        config,
        credentials,
    };
    // Hold the local TLS handshake open so discovery cannot reach NICo or enrollment.
    let (_pending_token, _) = timeout(Duration::from_secs(5), token_server.accept())
        .await
        .unwrap()
        .unwrap();
    runtime.signal("-TERM").await;
    runtime.expect_clean_exit().await;
}

#[tokio::test]
async fn inventory_reports_nico_overrides_from_each_configuration_snapshot() {
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unavailable = unavailable_bmc().await;
    let bmc_port = unavailable.port();
    let mut runtime =
        Runtime::start_with_interval(backend.local_addr().unwrap().port(), bmc_port, 1);
    let original = std::fs::read_to_string(&runtime.config).unwrap();
    let (mut enrollment, _) = accept_request(&backend).await;
    reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
    for interval in [None, Some(120), None] {
        let (mut inventory, request) =
            accept_request_within(&backend, Duration::from_secs(10)).await;
        assert!(request.starts_with("PUT /v1/agent/oob_nodes "));
        let body = request.split_once("\r\n\r\n").unwrap().1;
        assert!(body.contains(r#""nicoHealth":{"enabled":true"#));
        if let Some(interval) = interval {
            assert!(body.contains(&format!(r#""sensorFetchIntervalSeconds":{interval}"#)));
            assert!(body.contains(r#""bmcRequestConcurrency":2"#));
            assert!(
                body.contains(
                    r#""leakDetectorEnabled":false,"leakDetectorPollIntervalSeconds":180"#
                )
            );
            assert!(body.contains(r#""logsMode":"sse","logsSseMaxBackoffSeconds":60"#));
        } else {
            assert!(!body.contains("sensorFetchIntervalSeconds"));
            assert!(!body.contains("bmcRequestConcurrency"));
            assert!(!body.contains("leakDetectorEnabled"));
            assert!(!body.contains("logsSseMaxBackoffSeconds"));
        }
        let next = if interval.is_none() {
            format!(
                "[nico_health]\nsensor_fetch_interval_seconds = 120\nbmc_request_concurrency = 2\nleak_detector_enabled = false\nleak_detector_poll_interval_seconds = 180\nlogs_mode = 'sse'\nlogs_sse_max_backoff_seconds = 60\n{original}"
            )
        } else {
            original.clone()
        };
        std::fs::write(&runtime.config, next).unwrap();
        reply(&mut inventory, r#"{"results":[{"status":"OK"}]}"#).await;
        complete_attestation(&backend, "02:00:00:00:00:01", "OK").await;
    }
    runtime.signal("-TERM").await;
    runtime.expect_clean_exit().await;
}

async fn accept_request(listener: &TcpListener) -> (TcpStream, String) {
    accept_request_within(listener, Duration::from_secs(5)).await
}

async fn accept_request_within(listener: &TcpListener, wait: Duration) -> (TcpStream, String) {
    timeout(wait, async {
        let (mut stream, _) = listener.accept().await.expect("accept request");
        let mut bytes = Vec::new();
        loop {
            let mut buffer = [0; 4096];
            let length = stream.read(&mut buffer).await.expect("read request");
            assert!(length > 0, "request ended before its body");
            bytes.extend_from_slice(&buffer[..length]);
            if let Some(end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                let headers = String::from_utf8_lossy(&bytes[..end]);
                let body_length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                    .map_or(0, |(_, value)| {
                        value.trim().parse::<usize>().expect("length")
                    });
                if bytes.len() >= end + 4 + body_length {
                    return (stream, String::from_utf8(bytes).expect("UTF-8 request"));
                }
            }
        }
    })
    .await
    .expect("collector request timeout")
}

async fn reply(stream: &mut TcpStream, body: &str) {
    reply_status(stream, 200, body).await;
}

async fn reply_status(stream: &mut TcpStream, status: u16, body: &str) {
    stream
        .write_all(
            format!(
                "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .expect("reply to collector");
    stream.shutdown().await.expect("close response");
}

#[tokio::test]
async fn backend_uses_proxy_while_inventory_and_attestation_connect_directly() {
    check_proxy_routes(true, false, None, None).await;
}

#[tokio::test]
async fn backend_and_bmc_use_different_proxies() {
    check_proxy_routes(true, true, None, None).await;
}

#[tokio::test]
async fn bmc_proxy_does_not_proxy_backend_requests() {
    check_proxy_routes(false, true, None, None).await;
}

#[tokio::test]
async fn backend_no_proxy_does_not_bypass_bmc_proxy() {
    check_proxy_routes(true, true, Some("127.0.0.1"), None).await;
}

#[tokio::test]
async fn bmc_no_proxy_does_not_bypass_backend_proxy() {
    check_proxy_routes(true, true, None, Some("127.0.0.0/8")).await;
}

#[tokio::test]
async fn unprefixed_proxies_are_ignored_by_collector_clients() {
    check_proxy_routes(false, false, None, None).await;
}

#[tokio::test]
async fn wildcard_bmc_bypass_includes_ip_destinations() {
    check_proxy_routes(true, true, None, Some("*")).await;
}

#[tokio::test]
async fn wildcard_backend_bypass_includes_ip_destinations() {
    check_proxy_routes(true, true, Some("unused.example,  *  ,192.0.2.0/24"), None).await;
}

async fn count_bmc_tls_connections(
    listener: TcpListener,
    counter: std::sync::Arc<AtomicU64>,
    connect_proxy: bool,
) {
    while let Ok((mut stream, _)) = listener.accept().await {
        if connect_proxy {
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("CONNECT 127.0.0.1:"), "{line}");
            loop {
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await
                .unwrap();
        }
        // Observe the direct or tunneled TLS handshake, then fail collection.
        // Backend uploads still exercise the complete runtime workflow.
        let mut first_byte = [0];
        stream.read_exact(&mut first_byte).await.unwrap();
        assert_eq!(first_byte[0], 22, "BMC connection starts with TLS");
        counter.fetch_add(1, Ordering::SeqCst);
        stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
            .await
            .unwrap();
    }
}

async fn check_proxy_routes(
    backend_proxy: bool,
    bmc_proxy: bool,
    backend_bypass: Option<&str>,
    bmc_bypass: Option<&str>,
) {
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy.local_addr().unwrap().port();
    let bmc = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bmc_port = bmc.local_addr().unwrap().port();
    let forward_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let forward_url = format!("http://{}", forward_proxy.local_addr().unwrap());
    let direct = std::sync::Arc::new(AtomicU64::new(0));
    let forwarded = std::sync::Arc::new(AtomicU64::new(0));
    let bmc_task = tokio::spawn(count_bmc_tls_connections(bmc, direct.clone(), false));
    let proxy_task = tokio::spawn(count_bmc_tls_connections(
        forward_proxy,
        forwarded.clone(),
        true,
    ));
    let proxy_url = format!("http://127.0.0.1:{proxy_port}");
    let ambient_proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ambient_url = format!("http://{}", ambient_proxy.local_addr().unwrap());
    let mut environment = [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .map(|key| (key, ambient_url.clone()))
    .to_vec();
    let backend_url = if backend_proxy && backend_bypass.is_none() {
        "http://backend.example.test".to_string()
    } else {
        format!("http://127.0.0.1:{proxy_port}")
    };
    let routed_base = if backend_proxy && backend_bypass.is_none() {
        backend_url.as_str()
    } else {
        ""
    };
    environment.extend([
        // An ambient bypass must not mask accidental proxy discovery.
        ("NO_PROXY", String::new()),
        ("no_proxy", String::new()),
        ("FLEETINT_BACKEND_URL", backend_url.clone()),
        (
            "FLEETINT_BACKEND_HTTP_PROXY",
            if backend_proxy {
                proxy_url.clone()
            } else {
                String::new()
            },
        ),
        ("FLEETINT_BACKEND_HTTPS_PROXY", String::new()),
        (
            "FLEETINT_BACKEND_NO_PROXY",
            backend_bypass.unwrap_or("").into(),
        ),
        ("FLEETINT_BMC_HTTP_PROXY", String::new()),
        (
            "FLEETINT_BMC_HTTPS_PROXY",
            if bmc_proxy {
                forward_url
            } else {
                String::new()
            },
        ),
        ("FLEETINT_BMC_NO_PROXY", bmc_bypass.unwrap_or("").into()),
    ]);
    let mut runtime = Runtime::launch_with_env(proxy_port, &[bmc_port], 86400, 1, 0, &environment);

    let (mut enrollment, request) = accept_request(&proxy).await;
    assert!(
        request.starts_with(&format!("POST {routed_base}/v1/agent/enroll ")),
        "{request}"
    );
    reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
    let (mut inventory, request) = accept_request_within(&proxy, Duration::from_secs(15)).await;
    assert!(
        request.starts_with(&format!("PUT {routed_base}/v1/agent/oob_nodes ")),
        "{request}"
    );
    let connections = if bmc_proxy && bmc_bypass.is_none() {
        &forwarded
    } else {
        &direct
    };
    let other = if bmc_proxy && bmc_bypass.is_none() {
        &direct
    } else {
        &forwarded
    };
    let inventory_connections = connections.load(Ordering::SeqCst);
    assert!(
        inventory_connections > 0,
        "inventory must use the selected BMC transport"
    );
    reply(&mut inventory, r#"{"results":[{"status":"OK"}]}"#).await;
    let (mut nonce, request) = accept_request(&proxy).await;
    assert!(
        request.starts_with(&format!(
            "POST {routed_base}/v1/agent/oob_nodes/02:00:00:00:00:01/nonce "
        )),
        "{request}"
    );
    reply(&mut nonce, r#"{"nonce":"example-nonce"}"#).await;
    let (mut attestation, request) = accept_request_within(&proxy, Duration::from_secs(15)).await;
    assert!(
        request.starts_with(&format!(
            "POST {routed_base}/v1/agent/oob_nodes/attestation "
        )),
        "{request}"
    );
    assert!(
        connections.load(Ordering::SeqCst) > inventory_connections,
        "attestation must also use the selected BMC transport"
    );
    assert_eq!(
        other.load(Ordering::SeqCst),
        0,
        "BMC transport must not cross over or fall back"
    );
    reply(
        &mut attestation,
        r#"{"results":[{"bmcMac":"02:00:00:00:00:01","status":"OK"}]}"#,
    )
    .await;
    runtime.signal("-TERM").await;
    runtime.expect_clean_exit().await;
    assert!(
        timeout(Duration::from_millis(50), ambient_proxy.accept())
            .await
            .is_err(),
        "collector must never connect to an ambient proxy"
    );
    bmc_task.abort();
    proxy_task.abort();
}

#[tokio::test]
async fn startup_and_collection_failure_are_visible_before_retry_and_upload() {
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let unavailable = unavailable_bmc().await;
    let bmc_port = unavailable.port();
    let mut runtime =
        Runtime::start_with_target_retry(backend.local_addr().unwrap().port(), bmc_port, 300);
    let mut stderr = BufReader::new(runtime.child.stderr.take().unwrap());
    let (mut enrollment, _) = accept_request(&backend).await;
    reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
    let mut logs = String::new();
    timeout(Duration::from_secs(10), async {
        loop {
            let mut line = String::new();
            assert!(stderr.read_line(&mut line).await.unwrap() > 0, "{logs}");
            logs.push_str(&line);
            if line.contains("retrying failed inventory targets after a delay") {
                break;
            }
        }
    })
    .await
    .expect("diagnostics must be emitted before the five-minute retry delay");
    let lines = logs.lines().collect::<Vec<_>>();
    let positions = [
        "starting OOB collector",
        "collector configuration validated",
        "backend enrollment started",
        "backend enrollment succeeded",
        "inventory collection started",
        "inventory target collection failed",
        "retrying failed inventory targets after a delay",
    ]
    .map(|milestone| {
        let matches = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.contains(milestone))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        assert_eq!(matches.len(), 1, "{milestone}: {logs}");
        matches[0]
    });
    assert!(positions.windows(2).all(|pair| pair[0] < pair[1]), "{logs}");
    let version = Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
        .arg("--version")
        .output()
        .await
        .expect("read collector CLI version");
    assert!(version.status.success());
    let version = String::from_utf8(version.stdout).unwrap();
    let (_, version) = version
        .trim()
        .split_once(' ')
        .expect("collector name and version");
    assert!(
        lines[positions[0]]
            .split_whitespace()
            .any(|field| field.strip_prefix("version=") == Some(version)),
        "startup log must report --version ({version}): {logs}"
    );
    let failure = logs
        .lines()
        .find(|line| line.contains("inventory target collection failed"))
        .unwrap();
    assert!(failure.contains("bmc_mac=02:00:00:00:00:01"), "{logs}");
    assert!(
        failure.contains(&format!("bmc_address=127.0.0.1:{bmc_port}")),
        "{logs}"
    );
    assert!(failure.contains("error="), "{logs}");
    assert!(!logs.contains("first inventory upload accepted"), "{logs}");
    assert!(
        timeout(Duration::from_millis(250), backend.accept())
            .await
            .is_err(),
        "inventory must remain held throughout the retry-wait observation window"
    );

    runtime.signal("-TERM").await;
    let (mut upload, _) = accept_request(&backend).await;
    reply(&mut upload, r#"{"results":[{"status":"OK"}]}"#).await;
    runtime.expect_clean_exit().await;
    stderr.read_to_string(&mut logs).await.unwrap();
    assert!(
        logs.contains("first inventory upload accepted in this cycle"),
        "{logs}"
    );
    for secret in [
        "example-service-key",
        "example-jwt",
        "example-user",
        "example-password",
    ] {
        assert!(!logs.contains(secret), "{logs}");
    }
}

#[tokio::test]
async fn target_api_shares_collection_snapshot_and_shutdown() {
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let bmc = unavailable_bmc().await;
    use std::os::unix::fs::DirBuilderExt;
    struct TestDir(PathBuf);
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let dir = std::env::temp_dir().join(format!("api-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let dir = TestDir(dir);
    let config = dir.0.join("test.toml");
    let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let credentials = config.with_extension("json");
    let socket = config.with_extension("sock");
    std::fs::write(
        &credentials,
        r#"{"profiles":{"fixture":{"username":"fixture-user","password":"fixture-password"}}}"#,
    )
    .unwrap();
    let contents = format!(
        r#"
compute_zone = "fixture-zone"
labels = {{ site = "shared", rack = "default" }}
[credentials]
file = {credentials:?}
[[targets]]
ip = "127.0.0.1"
port = {}
mac = "001122334455"
credentials_profile = "fixture"
labels = {{ rack = "local" }}
"#,
        bmc.port()
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_bmc-collector"));
    command
        .args(["run", "--config"])
        .arg(&config)
        .args(["--server-mode", "unix", "--server-socket"])
        .arg(&socket)
        .args([
            "--interval-seconds",
            "1",
            "--target-retry-delay-seconds",
            "0",
            "--disable-latency-probe",
        ])
        .env_remove("FLEETINT_SERVICE_KEY")
        .env(
            "FLEETINT_BMC_HTTPS_PROXY",
            format!("http://{}", proxy.local_addr().unwrap()),
        )
        .env_remove("FLEETINT_BMC_NO_PROXY")
        .env(
            "FLEETINT_BACKEND_URL",
            format!("http://{}", backend.local_addr().unwrap()),
        )
        .env("NO_PROXY", "*")
        .env("RUST_LOG", "info")
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    std::fs::write(
        &config,
        contents.replace(
            r#"credentials_profile = "fixture""#,
            r#"credentials_profile = "missing""#,
        ),
    )
    .unwrap();
    let invalid = timeout(Duration::from_secs(5), command.output())
        .await
        .unwrap()
        .unwrap();
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("unknown credentials_profile"));
    assert!(!socket.exists());

    std::fs::write(&config, &contents).unwrap();
    // Startup validation must not replace a stale socket before reporting the missing key.
    drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
    let missing_key = timeout(Duration::from_secs(5), command.output())
        .await
        .unwrap()
        .unwrap();
    assert!(!missing_key.status.success());
    assert!(String::from_utf8_lossy(&missing_key.stderr).contains("service key is required"));
    assert!(socket.exists());
    std::fs::remove_file(&socket).unwrap();
    command.env("FLEETINT_SERVICE_KEY", "fixture-key");
    let mut runtime = Runtime {
        child: command.spawn().unwrap(),
        config,
        credentials,
    };
    let (mut enrollment, _) = accept_request(&backend).await;
    timeout(Duration::from_secs(5), async {
        while !socket.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("target socket ready");
    let client = reqwest::Client::builder()
        .unix_socket(socket.as_path())
        .no_proxy()
        .build()
        .unwrap();
    let list = || async {
        client
            .get("http://localhost/v1/targets")
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<serde_json::Value>()
            .await
            .unwrap()
    };
    let snapshot = list().await;
    let target = &snapshot["targets"][0];
    assert_eq!(target["compute_zone"], "fixture-zone");
    assert_eq!(
        target["labels"],
        serde_json::json!({"site":"shared","rack":"local"})
    );
    assert_eq!(
        target["bmc"],
        serde_json::json!({"ip":"127.0.0.1","port":bmc.port(),"mac":"00:11:22:33:44:55"})
    );
    let token = client
        .post("http://localhost/v1/targets/00:11:22:33:44:55/bmc/token")
        .json(&serde_json::json!({}))
        .send();
    let (response, ()) = tokio::join!(token, async {
        let (mut stream, request) = accept_request(&proxy).await;
        assert!(request.starts_with(&format!("CONNECT 127.0.0.1:{} ", bmc.port())));
        reply_status(&mut stream, 502, "").await;
    });
    assert_eq!(response.unwrap().status(), reqwest::StatusCode::BAD_GATEWAY);
    drop(proxy);
    // A failed discovery must leave the last published snapshot available.
    // A syntactically valid reload must pass per-target label validation
    // before it can replace the snapshot or retire any sessions.
    let invalid = contents
        .replace("001122334455", "001122334466")
        .replace("rack = \"local\"", "oob = \"reserved\"");
    std::fs::write(&runtime.config, invalid).unwrap();
    let mut logs = BufReader::new(runtime.child.stderr.take().unwrap()).lines();
    reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
    for mac in ["00:11:22:33:44:55", "00:11:22:33:44:66"] {
        let (mut inventory, request) = accept_request(&backend).await;
        assert!(request.contains(mac));
        assert_eq!(list().await["targets"][0]["id"], mac);
        reply(&mut inventory, r#"{"results":[{"status":"OK"}]}"#).await;
        complete_attestation(&backend, mac, "OK").await;
        if mac == "00:11:22:33:44:55" {
            timeout(Duration::from_secs(10), async {
                while !logs
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap()
                    .contains("collection cycle failed")
                {}
            })
            .await
            .expect("failed discovery cycle");
            assert_eq!(list().await, snapshot);
            std::fs::write(
                &runtime.config,
                contents.replace("001122334455", "001122334466"),
            )
            .unwrap();
        }
    }
    runtime.signal("-TERM").await;
    runtime.expect_clean_exit().await;
    assert!(!socket.exists());
}

#[tokio::test]
async fn signals_stop_during_pending_enrollment() {
    for signal in ["-INT", "-TERM"] {
        let backend = TcpListener::bind("127.0.0.1:0").await.expect("backend");
        let mut runtime = Runtime::start(backend.local_addr().unwrap().port(), 1);
        let (_request, headers) = accept_request(&backend).await;
        assert!(headers.starts_with("POST /v1/agent/enroll "));
        runtime.signal(signal).await;
        runtime.expect_clean_exit().await;
    }
}

#[tokio::test]
async fn sigint_stops_during_pending_redfish_collection() {
    let backend = TcpListener::bind("127.0.0.1:0").await.expect("backend");
    let bmc = TcpListener::bind("127.0.0.1:0").await.expect("mock BMC");
    let mut runtime = Runtime::start(
        backend.local_addr().unwrap().port(),
        bmc.local_addr().unwrap().port(),
    );
    let (mut enrollment, _) = accept_request(&backend).await;
    reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
    let (_pending_redfish, _) = timeout(Duration::from_secs(5), bmc.accept())
        .await
        .expect("collector should start Redfish collection")
        .expect("accept mock Redfish connection");
    runtime.signal("-INT").await;
    runtime.expect_clean_exit().await;
}

#[tokio::test]
async fn sigterm_during_target_retry_uploads_held_failure_before_exiting() {
    let backend = TcpListener::bind("127.0.0.1:0").await.expect("backend");
    // A BMC that drops every connection, so its target fails transiently.
    let bmc = TcpListener::bind("127.0.0.1:0").await.expect("mock BMC");
    let mut runtime = Runtime::start_with_target_retry(
        backend.local_addr().unwrap().port(),
        bmc.local_addr().unwrap().port(),
        300,
    );
    let (mut enrollment, _) = accept_request(&backend).await;
    reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
    // The first request and its two retries; the failed target is then held
    // back while the collector waits to retry it.
    for _ in 0..3 {
        let (connection, _) = timeout(Duration::from_secs(10), bmc.accept())
            .await
            .expect("collector should retry the failed request")
            .expect("accept mock Redfish connection");
        drop(connection);
    }
    assert!(
        timeout(Duration::from_millis(500), backend.accept())
            .await
            .is_err(),
        "a transiently failed target is held back for a retry, not uploaded"
    );

    runtime.signal("-TERM").await;
    let (mut upload, request) = accept_request(&backend).await;
    assert!(request.starts_with("PUT /v1/agent/oob_nodes "));
    assert!(
        timeout(Duration::from_millis(100), runtime.child.wait())
            .await
            .is_err()
    );
    reply(&mut upload, r#"{"results":[{"status":"OK"}]}"#).await;
    runtime.expect_clean_exit().await;
}

#[tokio::test]
async fn sigterm_during_attestation_retry_pass_exits_promptly() {
    let backend = TcpListener::bind("127.0.0.1:0").await.expect("backend");
    // An unreachable BMC fails every request transiently, so both workflows
    // retry it after the one-second delay.
    let unavailable = unavailable_bmc().await;
    let bmc_port = unavailable.port();
    let mut runtime =
        Runtime::start_with_target_retry(backend.local_addr().unwrap().port(), bmc_port, 1);
    let (mut enrollment, _) = accept_request(&backend).await;
    reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
    // Request retries make each pass take a few seconds.
    let wait = Duration::from_secs(20);
    let (mut upload, request) = accept_request_within(&backend, wait).await;
    assert!(request.starts_with("PUT /v1/agent/oob_nodes "));
    reply(&mut upload, r#"{"results":[{"status":"OK"}]}"#).await;
    let (mut nonce, request) = accept_request_within(&backend, wait).await;
    assert!(request.contains("/nonce "));
    reply(&mut nonce, r#"{"nonce":"example-nonce"}"#).await;

    // The retry pass asks for a new nonce; leave it unanswered.
    let (_pending, request) = accept_request_within(&backend, wait).await;
    assert!(request.contains("/nonce "), "the retry pass started");
    runtime.signal("-TERM").await;
    runtime.expect_clean_exit().await;
}

#[tokio::test]
async fn nonce_unauthorized_in_attestation_retry_pass_reenrolls_before_collecting() {
    let backend = TcpListener::bind("127.0.0.1:0").await.expect("backend");
    // An unreachable BMC fails every request transiently, so attestation
    // retries it after the one-second delay.
    let unavailable = unavailable_bmc().await;
    let bmc_port = unavailable.port();
    let mut runtime =
        Runtime::start_with_target_retry(backend.local_addr().unwrap().port(), bmc_port, 1);
    let (mut enrollment, _) = accept_request(&backend).await;
    reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
    // Request retries make each pass take a few seconds.
    let wait = Duration::from_secs(20);
    let (mut upload, request) = accept_request_within(&backend, wait).await;
    assert!(request.starts_with("PUT /v1/agent/oob_nodes "));
    reply(&mut upload, r#"{"results":[{"status":"OK"}]}"#).await;
    let (mut nonce, request) = accept_request_within(&backend, wait).await;
    assert!(request.contains("/nonce "));
    reply(&mut nonce, r#"{"nonce":"example-nonce"}"#).await;

    let (mut nonce, request) = accept_request_within(&backend, wait).await;
    assert!(request.contains("/nonce "), "the retry pass started");
    reply_status(&mut nonce, 401, r#"{"error":"expired"}"#).await;
    let (mut reenrollment, request) = accept_request(&backend).await;
    assert!(request.starts_with("POST /v1/agent/enroll "), "{request}");
    reply(&mut reenrollment, r#"{"jwtAssertion":"renewed-jwt"}"#).await;
    let (mut nonce, request) = accept_request(&backend).await;
    assert!(request.contains("/nonce "));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer renewed-jwt")
    );
    reply(&mut nonce, r#"{"nonce":"example-nonce"}"#).await;

    let (mut upload, request) = accept_request_within(&backend, wait).await;
    assert!(request.starts_with("POST /v1/agent/oob_nodes/attestation "));
    reply(
        &mut upload,
        r#"{"results":[{"bmcMac":"02:00:00:00:00:01","status":"OK"}]}"#,
    )
    .await;
    runtime.signal("-TERM").await;
    runtime.expect_clean_exit().await;
}

async fn finish_attestation(backend: &TcpListener, runtime: &mut Runtime) {
    complete_attestation(backend, "02:00:00:00:00:01", "OK").await;
    runtime.signal("-TERM").await;
    runtime.expect_clean_exit().await;
}

async fn complete_attestation(backend: &TcpListener, mac: &str, upload_status: &str) {
    let (mut nonce, request) = accept_request(backend).await;
    assert!(request.starts_with(&format!("POST /v1/agent/oob_nodes/{mac}/nonce ")));
    reply(
        &mut nonce,
        r#"{"nonce":"example-nonce","jwtAssertion":"rotated-jwt","nonceRefreshTimestamp":"2026-01-01T00:00:00Z"}"#,
    )
    .await;
    let (mut upload, request) = accept_request(backend).await;
    assert!(request.starts_with("POST /v1/agent/oob_nodes/attestation "));
    assert!(request.contains(mac));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer rotated-jwt")
    );
    reply(
        &mut upload,
        &format!(r#"{{"results":[{{"bmcMac":"{mac}","status":"{upload_status}","message":"invalid evidence at https://fixture-user:fixture-password@bmc/path?token=private"}}]}}"#),
    )
    .await;
}

#[tokio::test]
async fn cycle_uses_one_target_and_credential_snapshot_without_inventory_uuid() {
    let backend = TcpListener::bind("127.0.0.1:0").await.expect("backend");
    let unavailable = unavailable_bmc().await;
    let bmc_port = unavailable.port();
    let mut runtime = Runtime::start(backend.local_addr().unwrap().port(), bmc_port);
    let (mut enrollment, _) = accept_request(&backend).await;
    reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
    let (mut inventory, request) = accept_request(&backend).await;
    assert!(request.starts_with("PUT /v1/agent/oob_nodes "));
    // Rotate targets while the inventory upload is pending, then remove the
    // credential file. Attestation must use the snapshot already registered
    // with the dispatcher, rather than reload either file mid-cycle.
    let config = std::fs::read_to_string(&runtime.config).unwrap();
    std::fs::write(
        &runtime.config,
        config.replace("02:00:00:00:00:01", "02:00:00:00:00:02"),
    )
    .unwrap();
    std::fs::remove_file(&runtime.credentials).unwrap();
    reply(&mut inventory, r#"{"results":[{"status":"OK"}]}"#).await;
    finish_attestation(&backend, &mut runtime).await;
}

#[tokio::test]
async fn inventory_reenrollment_failure_does_not_skip_attestation_for_existing_sources() {
    for status in [403, 503] {
        let backend = TcpListener::bind("127.0.0.1:0").await.expect("backend");
        let unavailable = unavailable_bmc().await;
        let bmc_port = unavailable.port();
        let mut runtime = Runtime::start(backend.local_addr().unwrap().port(), bmc_port);
        let (mut enrollment, _) = accept_request(&backend).await;
        reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
        let (mut inventory, request) = accept_request(&backend).await;
        assert!(request.starts_with("PUT /v1/agent/oob_nodes "));
        reply_status(&mut inventory, 401, r#"{"error":"expired"}"#).await;
        let (mut reenrollment, request) = accept_request(&backend).await;
        assert!(request.starts_with("POST /v1/agent/enroll "));
        reply_status(&mut reenrollment, status, r#"{"error":"unavailable"}"#).await;
        // The nonce endpoint may still serve an enrolled source with the retained
        // token. An inventory-phase error must not suppress the attempt.
        finish_attestation(&backend, &mut runtime).await;
        let mut logs = String::new();
        runtime
            .child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut logs)
            .await
            .unwrap();
        let failure = logs
            .lines()
            .find(|line| line.contains("inventory backend sync failed"))
            .expect(&logs);
        assert!(
            failure.contains(&format!("http_status={status}")),
            "{failure}"
        );
    }
}

#[tokio::test]
async fn next_cycle_reloads_targets_and_dispatcher_membership() {
    let backend = TcpListener::bind("127.0.0.1:0").await.expect("backend");
    let unavailable = unavailable_bmc().await;
    let bmc_port = unavailable.port();
    let mut runtime =
        Runtime::start_with_interval(backend.local_addr().unwrap().port(), bmc_port, 1);
    let (mut enrollment, _) = accept_request(&backend).await;
    reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
    let (mut inventory, _) = accept_request(&backend).await;
    let config = std::fs::read_to_string(&runtime.config).unwrap();
    std::fs::write(
        &runtime.config,
        config.replace("02:00:00:00:00:01", "02:00:00:00:00:02"),
    )
    .unwrap();
    reply(&mut inventory, r#"{"results":[{"status":"OK"}]}"#).await;
    complete_attestation(&backend, "02:00:00:00:00:01", "OK").await;

    let (mut inventory, request) = accept_request(&backend).await;
    assert!(request.starts_with("PUT /v1/agent/oob_nodes "));
    assert!(request.contains("02:00:00:00:00:02"));
    assert!(!request.contains("02:00:00:00:00:01"));
    reply(&mut inventory, r#"{"results":[{"status":"OK"}]}"#).await;
    complete_attestation(&backend, "02:00:00:00:00:02", "OK").await;
    runtime.signal("-TERM").await;
    runtime.expect_clean_exit().await;
}

#[tokio::test]
async fn rejected_attestation_item_is_not_logged_as_successful_sync() {
    let backend = TcpListener::bind("127.0.0.1:0").await.expect("backend");
    let unavailable = unavailable_bmc().await;
    let bmc_port = unavailable.port();
    let mut runtime = Runtime::start(backend.local_addr().unwrap().port(), bmc_port);
    let (mut enrollment, _) = accept_request(&backend).await;
    reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
    let (mut inventory, _) = accept_request(&backend).await;
    reply(&mut inventory, r#"{"results":[{"status":"OK"}]}"#).await;
    complete_attestation(&backend, "02:00:00:00:00:01", "INTERNAL_ERROR").await;
    runtime.signal("-TERM").await;
    runtime.expect_clean_exit().await;
    let mut logs = String::new();
    runtime
        .child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut logs)
        .await
        .unwrap();
    assert!(
        logs.contains("attestation target export rejected"),
        "{logs}"
    );
    for message in [
        "attestation target collection failed",
        "attestation target export rejected",
    ] {
        let line = logs
            .lines()
            .find(|line| line.contains(message))
            .expect(&logs);
        assert!(line.contains("bmc_mac=02:00:00:00:00:01"), "{line}");
        assert!(
            line.contains(&format!("bmc_address=127.0.0.1:{bmc_port}")),
            "{line}"
        );
        assert!(line.contains("phase=\"attestation\""), "{line}");
    }
    let rejection = logs
        .lines()
        .find(|line| line.contains("attestation target export rejected"))
        .unwrap();
    assert!(
        rejection.contains("reason=\"invalid evidence at [URL_REDACTED]\""),
        "{rejection}"
    );
    for secret in ["fixture-user", "fixture-password", "token=private"] {
        assert!(!logs.contains(secret), "{logs}");
    }
    assert!(
        !logs
            .lines()
            .any(|line| line.contains("attestation backend sync completed")
                && !line.contains("with upload failures")),
        "{logs}"
    );
}

#[tokio::test]
async fn partial_uploads_report_each_target_and_continue_later_batches() {
    for malformed in [false, true] {
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut runtime, _devices) =
            Runtime::start_with_targets(backend.local_addr().unwrap().port(), 86400, 4, 3).await;
        let (mut enrollment, _) = accept_request(&backend).await;
        reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
        let mut nonces = 0;
        while nonces < 4 {
            let (mut stream, request) = accept_request(&backend).await;
            if request.starts_with("PUT /v1/agent/oob_nodes ") {
                let body = request.split_once("\r\n\r\n").unwrap().1;
                // The fixture serializes one source object per inventory observation.
                let count = body.matches(r#""source":"#).count();
                assert!((1..=3).contains(&count));
                let results = vec![r#"{"status":"OK"}"#; count].join(",");
                reply(&mut stream, &format!(r#"{{"results":[{results}]}}"#)).await;
            } else {
                assert!(request.contains("/nonce "));
                nonces += 1;
                reply(&mut stream, r#"{"nonce":"example-nonce"}"#).await;
            }
        }
        let (mut upload, request) = accept_request(&backend).await;
        assert!(request.starts_with("POST /v1/agent/oob_nodes/attestation "));
        if malformed {
            reply(&mut upload, "not JSON").await;
        } else {
            reply(
                &mut upload,
                r#"{"results":[
                {"bmcMac":"02:00:00:00:00:02","status":"INTERNAL_ERROR"},
                {"bmcMac":"02:00:00:00:00:01","status":"OK"}
            ]}"#,
            )
            .await;
        }
        let (mut upload, request) = accept_request(&backend).await;
        assert!(request.contains("02:00:00:00:00:04"));
        assert!(!request.contains("02:00:00:00:00:01"));
        if !malformed {
            reply_status(&mut upload, 401, r#"{"error":"expired"}"#).await;
            let (mut reenrollment, request) = accept_request(&backend).await;
            assert!(request.starts_with("POST /v1/agent/enroll "));
            reply(&mut reenrollment, r#"{"jwtAssertion":"renewed-jwt"}"#).await;
            let (retry, request) = accept_request(&backend).await;
            assert!(request.contains("02:00:00:00:00:04"));
            assert!(!request.contains("02:00:00:00:00:01"));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer renewed-jwt")
            );
            upload = retry;
        }
        reply(
            &mut upload,
            r#"{"results":[{"bmcMac":"02:00:00:00:00:04","status":"OK"}]}"#,
        )
        .await;
        // Observe the completed summary before requesting shutdown.
        let mut stderr = BufReader::new(runtime.child.stderr.take().unwrap());
        let mut logs = String::new();
        timeout(Duration::from_secs(3), async {
            loop {
                let mut line = String::new();
                assert!(stderr.read_line(&mut line).await.unwrap() > 0);
                let completed = line.contains("sleeping until next cycle");
                logs.push_str(&line);
                if completed {
                    break;
                }
            }
        })
        .await
        .expect("upload summary");
        runtime.signal("-TERM").await;
        runtime.expect_clean_exit().await;
        assert!(
            !logs.contains("attestation target export accepted"),
            "{logs}"
        );
        let summary = logs
            .lines()
            .find(|line| line.contains("attestation backend sync completed with upload failures"))
            .expect(&logs);
        if malformed {
            let failure = logs
                .lines()
                .find(|line| line.contains("attestation mini-batch export failed"))
                .expect(&logs);
            for mac in [
                "02:00:00:00:00:01",
                "02:00:00:00:00:02",
                "02:00:00:00:00:03",
            ] {
                assert!(failure.contains(mac), "{failure}");
            }
            assert!(failure.contains("omitted_bmc_count=0"), "{failure}");
        }
        if malformed {
            assert!(
                summary.contains("accepted_count=1") && summary.contains("unconfirmed_count=3"),
                "{summary}"
            );
        } else {
            assert!(
                summary.contains("accepted_count=2")
                    && summary.contains("rejected_count=1")
                    && summary.contains("unconfirmed_count=1"),
                "{summary}"
            );
            assert!(
                logs.contains("attestation target export rejected"),
                "{logs}"
            );
        }
    }
}

#[tokio::test]
async fn nonce_errors_skip_uploads_and_targets_are_retried_next_cycle() {
    for all_skipped in [false, true] {
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut runtime, _devices) =
            Runtime::start_with_targets(backend.local_addr().unwrap().port(), 1, 6, 6).await;
        let (mut enrollment, _) = accept_request(&backend).await;
        reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
        let inventory_ok = format!(r#"{{"results":[{}]}}"#, [r#"{"status":"OK"}"#; 6].join(","));
        let (mut inventory, _) = accept_request(&backend).await;
        reply(&mut inventory, &inventory_ok).await;
        let mut nonce_04_retries = 0;
        for _ in 0..7 {
            let (mut nonce, request) =
                accept_request_within(&backend, Duration::from_secs(10)).await;
            assert!(request.contains("/nonce "));
            let (status, body) = if request.contains(":01/nonce") && !all_skipped {
                (
                    200,
                    r#"{"nonce":"example-nonce","jwtAssertion":"rotated-jwt"}"#,
                )
            } else if request.contains(":03/nonce") {
                (403, r#"{"error":"forbidden"}"#)
            } else if request.contains(":04/nonce") {
                nonce_04_retries += 1;
                if nonce_04_retries == 1 {
                    (503, r#"{"error":"unavailable"}"#)
                } else {
                    // The collector retries the transient FI response in place;
                    // a permanent response ends retries and leaves the target skipped.
                    (404, r#"{"error":"not registered"}"#)
                }
            } else if request.contains(":05/nonce") {
                (200, "not JSON")
            } else if request.contains(":06/nonce") {
                (200, r#"{"nonce":""}"#)
            } else {
                (404, r#"{"error":"not registered"}"#)
            };
            reply_status(&mut nonce, status, body).await;
        }
        if !all_skipped {
            let (mut upload, request) = accept_request(&backend).await;
            assert!(request.starts_with("POST /v1/agent/oob_nodes/attestation "));
            assert!(request.contains("02:00:00:00:00:01"));
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer rotated-jwt")
            );
            for index in 2..=6 {
                assert!(!request.contains(&format!("02:00:00:00:00:{index:02X}")));
            }
            reply(
                &mut upload,
                r#"{"results":[{"bmcMac":"02:00:00:00:00:01","status":"OK"}]}"#,
            )
            .await;
        }
        // An all-skipped collection must not send even an empty attestation batch.
        let (mut inventory, request) = accept_request(&backend).await;
        assert!(request.starts_with("PUT /v1/agent/oob_nodes "));
        reply(&mut inventory, &inventory_ok).await;
        for _ in 0..6 {
            let (mut nonce, request) = accept_request(&backend).await;
            assert!(request.contains("/nonce "));
            reply(&mut nonce, r#"{"nonce":"next-cycle-nonce"}"#).await;
        }
        let (mut upload, request) = accept_request(&backend).await;
        assert!(request.starts_with("POST /v1/agent/oob_nodes/attestation "));
        for index in 1..=6 {
            assert!(request.contains(&format!("02:00:00:00:00:{index:02X}")));
        }
        let results = (1..=6)
            .map(|index| format!(r#"{{"bmcMac":"02:00:00:00:00:{index:02X}","status":"OK"}}"#))
            .collect::<Vec<_>>()
            .join(",");
        reply(&mut upload, &format!(r#"{{"results":[{results}]}}"#)).await;
        runtime.signal("-TERM").await;
        runtime.expect_clean_exit().await;
        let mut logs = String::new();
        runtime
            .child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut logs)
            .await
            .unwrap();
        let summary = logs
            .lines()
            .find(|line| line.contains("attestation backend sync completed with skipped targets"))
            .expect(&logs);
        assert!(
            summary.contains(if all_skipped {
                "skipped_count=6"
            } else {
                "skipped_count=5"
            }),
            "{summary}"
        );
    }
}

#[tokio::test]
async fn nonce_unauthorized_reenrolls_once_for_multiple_targets() {
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (mut runtime, _devices) =
        Runtime::start_with_targets(backend.local_addr().unwrap().port(), 86400, 3, 3).await;
    let (mut enrollment, _) = accept_request(&backend).await;
    reply(&mut enrollment, r#"{"jwtAssertion":"example-jwt"}"#).await;
    let (mut inventory, _) = accept_request(&backend).await;
    reply(
        &mut inventory,
        r#"{"results":[{"status":"OK"},{"status":"OK"},{"status":"OK"}]}"#,
    )
    .await;
    // Permit either early auth-failure cancellation or collection of all targets.
    let mut reenrollment = loop {
        let (mut stream, request) = accept_request(&backend).await;
        if request.starts_with("POST /v1/agent/enroll ") {
            break stream;
        }
        assert!(request.contains("/nonce "));
        reply_status(&mut stream, 401, r#"{"error":"expired"}"#).await;
    };
    reply(&mut reenrollment, r#"{"jwtAssertion":"renewed-jwt"}"#).await;
    let mut renewed = 0;
    while renewed < 3 {
        let (mut nonce, request) = accept_request(&backend).await;
        assert!(request.contains("/nonce "));
        if request
            .to_ascii_lowercase()
            .contains("authorization: bearer renewed-jwt")
        {
            reply_status(&mut nonce, 403, r#"{"error":"forbidden"}"#).await;
            renewed += 1;
        } else {
            // An already in-flight old-session request can arrive after enrollment.
            reply_status(&mut nonce, 401, r#"{"error":"expired"}"#).await;
        }
    }
    let mut stderr = BufReader::new(runtime.child.stderr.take().unwrap());
    let mut logs = String::new();
    timeout(Duration::from_secs(3), async {
        while !logs.contains("sleeping until next cycle") {
            assert!(stderr.read_line(&mut logs).await.unwrap() > 0);
        }
    })
    .await
    .unwrap();
    runtime.signal("-TERM").await;
    runtime.expect_clean_exit().await;
    assert_eq!(
        logs.matches("backend JWT rejected during nonce collection")
            .count(),
        1,
        "{logs}"
    );
    let recovery = logs
        .lines()
        .find(|line| line.contains("backend JWT rejected during nonce collection"))
        .unwrap();
    assert!(
        recovery.contains("INFO") && recovery.contains("http_status=401"),
        "{recovery}"
    );
    assert!(!logs.contains("backend session rejected"), "{logs}");
}

#[tokio::test]
async fn shared_transport_recovers_jwt_and_accepts_inventory_without_uuid() {
    let backend = TcpListener::bind("127.0.0.1:0").await.expect("backend");
    let unavailable = unavailable_bmc().await;
    let bmc_port = unavailable.port();
    let mut runtime = Runtime::start(backend.local_addr().unwrap().port(), bmc_port);

    let (mut enrollment, _) = accept_request(&backend).await;
    reply(&mut enrollment, r#"{"jwtAssertion":"first-jwt"}"#).await;
    let (mut inventory, first_request) = accept_request(&backend).await;
    assert!(first_request.starts_with("PUT /v1/agent/oob_nodes "));
    assert!(
        first_request
            .to_ascii_lowercase()
            .contains("authorization: bearer first-jwt")
    );
    reply_status(&mut inventory, 401, r#"{"error":"expired"}"#).await;

    let (mut enrollment, request) = accept_request(&backend).await;
    assert!(request.starts_with("POST /v1/agent/enroll "));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer example-service-key")
    );
    reply(&mut enrollment, r#"{"jwtAssertion":"second-jwt"}"#).await;
    let (mut inventory, request) = accept_request(&backend).await;
    assert!(request.starts_with("PUT /v1/agent/oob_nodes "));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer second-jwt")
    );
    // Every retry must carry the timestamp belonging to its refreshed session.
    let enrolled_at = |request: &str| {
        request
            .split_once("\"enrolledAt\":\"")
            .unwrap()
            .1
            .split('"')
            .next()
            .unwrap()
            .to_string()
    };
    assert_ne!(enrolled_at(&first_request), enrolled_at(&request));
    reply(
        &mut inventory,
        r#"{"results":[{"status":"OK","computeZone":"example-zone"}]}"#,
    )
    .await;

    let (mut nonce, request) = accept_request(&backend).await;
    assert!(request.starts_with("POST /v1/agent/oob_nodes/02:00:00:00:00:01/nonce "));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer second-jwt")
    );
    reply(&mut nonce, r#"{"nonce":"example-nonce","jwtAssertion":"rotated-jwt","nonceRefreshTimestamp":"2026-01-01T00:00:00Z"}"#).await;
    let (mut upload, request) = accept_request(&backend).await;
    assert!(request.starts_with("POST /v1/agent/oob_nodes/attestation "));
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer rotated-jwt")
    );
    assert!(request.contains("02:00:00:00:00:01"));
    reply(
        &mut upload,
        r#"{"results":[{"bmcMac":"02:00:00:00:00:01","status":"OK"}]}"#,
    )
    .await;
    runtime.signal("-TERM").await;
    runtime.expect_clean_exit().await;
}

#[test]
fn runtime_help_shows_service_key_environment_name_without_its_value() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_bmc-collector"))
        .args(["run", "--help"])
        .env("FLEETINT_SERVICE_KEY", "example-private-service-key")
        .output()
        .expect("CLI help");
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("--service-key"));
    assert!(help.contains("FLEETINT_SERVICE_KEY"));
    assert!(!help.contains("example-private-service-key"));
}
