// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::{AtomicU16, AtomicUsize};

use axum::response::IntoResponse;
use serde_json::{Value, json};

use super::*;
use crate::{Target as SourceTarget, TargetKind};

const MAC: &str = "00:11:22:33:44:55";
static NEXT: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
struct Device {
    creates: AtomicUsize,
    deletes: AtomicUsize,
    status: AtomicU16,
    missing_token: AtomicBool,
    location: std::sync::Mutex<Option<String>>,
    pause_login: AtomicBool,
    login_started: tokio::sync::Notify,
    release_login: tokio::sync::Notify,
    validation_status: AtomicU16,
    validations: AtomicUsize,
    pause_cleanup: AtomicBool,
    cleanup_started: tokio::sync::Notify,
    release_cleanup: tokio::sync::Notify,
}

struct Fixture {
    provider: Arc<Provider>,
    device: Arc<Device>,
    client: reqwest::Client,
    socket: PathBuf,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}
impl Fixture {
    async fn new() -> Self {
        let device = Arc::new(Device::default());
        let create = device.clone();
        let delete = device.clone();
        let validate = device.clone();
        let hardware = Router::new()
            .route(
                "/redfish/v1/SessionService/Sessions",
                post(move |Json(body): Json<Value>| {
                    let device = create.clone();
                    async move {
                        assert_eq!(body["UserName"], "fixture-user");
                        let number = device.creates.fetch_add(1, Ordering::SeqCst) + 1;
                        device.login_started.notify_one();
                        if device.pause_login.load(Ordering::SeqCst) {
                            device.release_login.notified().await;
                        }
                        let status = device.status.load(Ordering::SeqCst);
                        let mut response =
                            StatusCode::from_u16(if status == 0 { 201 } else { status })
                                .unwrap()
                                .into_response();
                        response.headers_mut().insert(
                            "Location",
                            device
                                .location
                                .lock()
                                .unwrap()
                                .as_deref()
                                .unwrap_or("/redfish/v1/SessionService/Sessions/1")
                                .parse()
                                .unwrap(),
                        );
                        if !device.missing_token.load(Ordering::SeqCst) {
                            response.headers_mut().insert(
                                "X-Auth-Token",
                                format!("fixture-token-{number}").parse().unwrap(),
                            );
                        }
                        response
                    }
                }),
            )
            .route(
                "/redfish/v1/SessionService/Sessions/1",
                axum::routing::delete(move || {
                    let device = delete.clone();
                    async move {
                        device.deletes.fetch_add(1, Ordering::SeqCst);
                        device.cleanup_started.notify_one();
                        if device.pause_cleanup.load(Ordering::SeqCst) {
                            device.release_cleanup.notified().await;
                        }
                        StatusCode::NO_CONTENT
                    }
                }),
            );
        let hardware = hardware.route(
            "/redfish/v1/SessionService/Sessions/1",
            get(move |headers: HeaderMap| {
                let device = validate.clone();
                async move {
                    assert!(headers.contains_key("X-Auth-Token"));
                    assert_eq!(headers["cache-control"], "no-cache, no-store");
                    device.validations.fetch_add(1, Ordering::SeqCst);
                    let status = device.validation_status.load(Ordering::SeqCst);
                    StatusCode::from_u16(if status == 0 { 401 } else { status }).unwrap()
                }
            }),
        );
        // Some BMCs expose SessionService without authentication. This must not
        // make a rejected session appear valid.
        let hardware = hardware.route(
            "/redfish/v1/SessionService",
            get(|| async { StatusCode::OK }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let bmc = tokio::spawn(async move { axum::serve(listener, hardware).await.unwrap() });
        let provider = Arc::new(Provider {
            registry: RwLock::new(Registry {
                valid_until: now(),
                targets: BTreeMap::new(),
            }),
            hardware: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
            bmc_https: false,
        });
        provider
            .accept(
                vec![SourceTarget {
                    kind: TargetKind::Compute,
                    name: Some("fixture-node".into()),
                    compute_zone: None,
                    node_group: None,
                    bmc: crate::BmcEndpoint {
                        ip: "127.0.0.1".parse().unwrap(),
                        port: Some(port),
                        mac: MAC.parse().unwrap(),
                        credentials_profile: Some("fixture".into()),
                    },
                    labels: BTreeMap::new(),
                }]
                .into(),
                Some(&credentials("fixture-password")),
            )
            .await
            .unwrap();
        let socket = socket_path();
        let listener = bind_socket(&socket).await.unwrap();
        let router = provider.clone().router();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::builder()
            .unix_socket(socket.as_path())
            .no_proxy()
            .build()
            .unwrap();
        Self {
            provider,
            device,
            client,
            socket,
            tasks: vec![bmc, server],
        }
    }
    async fn token(&self, body: Value) -> reqwest::Response {
        self.client
            .post(format!("http://localhost/v1/targets/{MAC}/bmc/token"))
            .json(&body)
            .send()
            .await
            .unwrap()
    }
    async fn targets(&self) -> Vec<SourceTarget> {
        self.provider
            .registry
            .read()
            .await
            .targets
            .values()
            .map(|entry| entry.discovered.clone())
            .collect()
    }
}

fn socket_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "targets-{}-{}.sock",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}
fn credentials(password: &str) -> CredentialStore {
    credential_store(
        json!({"profiles":{"fixture":{"username":"fixture-user","password":password}}}),
    )
}

fn credential_store(body: Value) -> CredentialStore {
    let path = socket_path().with_extension("json");
    std::fs::write(&path, body.to_string()).unwrap();
    let result = CredentialStore::load(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    result
}

#[tokio::test]
async fn discovery_and_concurrent_token_replacement() {
    let fixture = Fixture::new().await;
    let response = fixture
        .client
        .get("http://localhost/v1/targets")
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let text = response.text().await.unwrap();
    assert!(
        !text.contains("password") && !text.contains("fixture-user") && !text.contains("token")
    );
    let snapshot: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(snapshot.as_object().unwrap().len(), 1);
    assert_eq!(snapshot["targets"][0]["id"], MAC);
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 0);
    for rejected in [None, Some("fixture-token-1")] {
        let mut callers = tokio::task::JoinSet::new();
        for _ in 0..12 {
            let request = fixture
                .client
                .post(format!("http://localhost/v1/targets/{MAC}/bmc/token"))
                .json(&rejected.map_or(json!({}), |token| json!({"rejected_token":token})));
            callers
                .spawn(async move { request.send().await.unwrap().json::<Value>().await.unwrap() });
        }
        while let Some(result) = callers.join_next().await {
            assert_eq!(
                result.unwrap(),
                json!({"type":"session", "token":if rejected.is_some() { "fixture-token-2" } else { "fixture-token-1" }})
            );
        }
    }
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 1);
    assert_eq!(
        fixture
            .token(json!({"rejected_token":"fixture-token-2"}))
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn metadata_refresh_preserves_sessions_but_credentials_and_addresses_retire_them() {
    let fixture = Fixture::new().await;
    fixture.token(json!({})).await.error_for_status().unwrap();
    let mut targets = fixture.targets().await;
    targets[0].labels.insert("rack".into(), "updated".into());
    fixture
        .provider
        .accept(
            targets.clone().into(),
            Some(&credentials("fixture-password")),
        )
        .await
        .unwrap();
    fixture.token(json!({})).await.error_for_status().unwrap();
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
    let old = fixture.provider.registry.read().await.targets[MAC].clone();
    fixture
        .provider
        .accept(
            targets.clone().into(),
            Some(&credentials("rotated-password")),
        )
        .await
        .unwrap();
    assert!(!old.active.load(Ordering::Acquire));
    assert_eq!(
        fixture.provider.session(&old, None).await.err(),
        Some(StatusCode::SERVICE_UNAVAILABLE)
    );
    fixture.token(json!({})).await.error_for_status().unwrap();
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
    let old = fixture.provider.registry.read().await.targets[MAC].clone();
    targets[0].bmc.port = Some(1);
    fixture
        .provider
        .accept(targets.into(), Some(&credentials("rotated-password")))
        .await
        .unwrap();
    assert!(!old.active.load(Ordering::Acquire));
    let stale = fixture.token(json!({"expected_bmc": old.record.bmc})).await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    tokio::time::timeout(Duration::from_secs(2), async {
        while fixture.device.deletes.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn missing_credentials_and_bad_targets_do_not_drop_healthy_targets() {
    let fixture = Fixture::new().await;
    let mut targets = fixture.targets().await;
    let mut missing = targets[0].clone();
    missing.bmc.mac = "00:11:22:33:44:66".parse().unwrap();
    missing.bmc.port = Some(444);
    missing.bmc.credentials_profile = Some("missing".into());
    targets.push(missing);
    targets.push(targets[0].clone());
    let mut duplicate_address = targets[0].clone();
    duplicate_address.bmc.mac = "00:11:22:33:44:77".parse().unwrap();
    targets.push(duplicate_address);
    fixture
        .provider
        .accept(targets.into(), Some(&credentials("fixture-password")))
        .await
        .unwrap();
    let snapshot: Value = fixture
        .client
        .get("http://localhost/v1/targets")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snapshot["targets"].as_array().unwrap().len(), 2);
    assert_eq!(
        fixture
            .client
            .post("http://localhost/v1/targets/00:11:22:33:44:66/bmc/token")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    fixture.token(json!({})).await.error_for_status().unwrap();
}

#[tokio::test]
async fn refresh_failure_preserves_snapshot_without_extending_expiry() {
    struct Failed;
    #[async_trait::async_trait]
    impl TargetSource for Failed {
        async fn discover(&self) -> Result<TargetSnapshot, TargetSourceError> {
            Err("fixture unavailable".into())
        }
    }
    let fixture = Fixture::new().await;
    let deadline = fixture.provider.registry.read().await.valid_until;
    assert!(fixture.provider.refresh(&Failed, None).await.is_err());
    assert_eq!(fixture.provider.registry.read().await.valid_until, deadline);
    fixture.provider.registry.write().await.valid_until = now();
    assert_eq!(
        fixture
            .client
            .get("http://localhost/v1/targets")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn refused_sessions_are_deleted_and_unsafe_locations_are_never_followed() {
    for location in [
        Some("/redfish/v1/SessionService/Sessions/1"),
        Some("https://other.example/redfish/v1/SessionService/Sessions/1"),
        Some("/redfish/v1/Systems/1"),
    ] {
        let fixture = Fixture::new().await;
        *fixture.device.location.lock().unwrap() = location.map(str::to_owned);
        fixture.device.missing_token.store(true, Ordering::SeqCst);
        assert_eq!(
            fixture.token(json!({})).await.status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            fixture.device.deletes.load(Ordering::SeqCst),
            usize::from(location == Some("/redfish/v1/SessionService/Sessions/1"))
        );
        assert_eq!(
            fixture.token(json!({})).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn trailing_slash_session_location_is_accepted() {
    let fixture = Fixture::new().await;
    *fixture.device.location.lock().unwrap() =
        Some("/redfish/v1/SessionService/Sessions/1/".into());
    assert_eq!(fixture.token(json!({})).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn failed_logins_recover_after_bounded_backoff_without_another_file_edit() {
    for status in [401, 403, 503] {
        let fixture = Fixture::new().await;
        fixture.device.status.store(status, Ordering::SeqCst);
        assert_eq!(
            fixture.token(json!({})).await.status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(
            fixture.token(json!({})).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        let targets = fixture.targets().await;
        fixture
            .provider
            .accept(
                targets.clone().into(),
                Some(&credentials("fixture-password")),
            )
            .await
            .unwrap();
        let target = fixture.provider.registry.read().await.targets[MAC].clone();
        let remaining = target.session.lock().await.expire_backoff();
        if status == 401 {
            assert!(remaining > Duration::from_secs(14 * 60));
            assert!(remaining <= Duration::from_secs(15 * 60));
        } else {
            assert!(remaining <= Duration::from_secs(60));
        }
        fixture.device.status.store(0, Ordering::SeqCst);
        assert_eq!(fixture.token(json!({})).await.status(), StatusCode::OK);
        assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
    }
}

#[tokio::test]
async fn unix_socket_permissions_stale_cleanup_and_existing_files() {
    let path = socket_path();
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    let listener = bind_socket(&path).await.unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o660
    );
    assert_eq!(
        bind_socket(&path).await.unwrap_err().kind(),
        io::ErrorKind::AddrInUse
    );
    drop(listener);
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, "operator file").unwrap();
    assert!(bind_socket(&path).await.is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "operator file");
    std::fs::remove_file(path).unwrap();
}

#[tokio::test]
async fn unix_shutdown_preserves_replaced_socket_and_regular_file() {
    for replacement_socket in [false, true] {
        let path = socket_path();
        let moved = path.with_extension("old");
        let listener = bind_socket(&path).await.unwrap();
        let owned = SocketFile::new(path.clone()).unwrap();
        std::fs::rename(&path, &moved).unwrap();
        let replacement = if replacement_socket {
            Some(bind_socket(&path).await.unwrap())
        } else {
            std::fs::write(&path, "operator file").unwrap();
            None
        };
        drop(owned);
        assert!(path.exists());
        if replacement_socket {
            tokio::net::UnixStream::connect(&path).await.unwrap();
        } else {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "operator file");
        }
        drop((replacement, listener));
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_file(moved).unwrap();
    }
    let path = socket_path();
    let listener = bind_socket(&path).await.unwrap();
    drop(SocketFile::new(path.clone()).unwrap());
    assert!(!path.exists());
    drop(listener);
}

#[tokio::test]
async fn unix_shutdown_deletes_cached_session_before_returning() {
    let fixture = Fixture::new().await;
    let path = socket_path();
    let file = path.with_extension("json");
    std::fs::write(
        &file,
        r#"{"profiles":{"fixture":{"username":"fixture-user","password":"fixture-password"}}}"#,
    )
    .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(serve(
        Arc::new(crate::StaticTargetSource::new(fixture.targets().await)),
        Some(file.clone()),
        Config {
            mode: ServerMode::Unix(path.clone()),
            bmc_https: false,
            ..Config::default()
        },
        async {
            stopped.await.unwrap();
            Ok(())
        },
    ));
    tokio::time::timeout(Duration::from_secs(3), async {
        while !path.exists() {
            tokio::task::yield_now().await;
        }
        let client = reqwest::Client::builder()
            .unix_socket(path.as_path())
            .no_proxy()
            .build()
            .unwrap();
        let response = client
            .post(format!("http://localhost/v1/targets/{MAC}/bmc/token"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        stop.send(()).unwrap();
        task.await.unwrap().unwrap();
    })
    .await
    .unwrap();
    std::fs::remove_file(file).unwrap();
    assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 1);
    assert!(!path.exists());
}

#[tokio::test]
async fn shutdown_retires_a_login_in_progress_without_granting_a_token() {
    let fixture = Fixture::new().await;
    fixture.device.pause_login.store(true, Ordering::SeqCst);
    let target = fixture.provider.registry.read().await.targets[MAC].clone();
    let request = fixture.token(json!({}));
    let shutdown = async {
        fixture.device.login_started.notified().await;
        let release = async {
            while target.active.load(Ordering::Acquire) {
                tokio::task::yield_now().await;
            }
            fixture.device.release_login.notify_one();
        };
        tokio::join!(fixture.provider.retire_all(), release);
    };
    let (response, ()) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(request, shutdown)
    })
    .await
    .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unix_shutdown_deadline_is_a_clean_stop_with_an_incomplete_request() {
    use tokio::io::AsyncWriteExt;

    let path = socket_path();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(serve(
        Arc::new(crate::StaticTargetSource::new(Vec::new())),
        None,
        Config {
            mode: ServerMode::Unix(path.clone()),
            ..Config::default()
        },
        async {
            stopped.await.unwrap();
            Ok(())
        },
    ));
    let mut connection = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(connection) = tokio::net::UnixStream::connect(&path).await {
                break connection;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    connection.write_all(format!(
        "POST /v1/targets/{MAC}/bmc/token HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{"
    ).as_bytes()).await.unwrap();
    // Let the handler start receiving the body before initiating the drain.
    tokio::time::sleep(Duration::from_millis(50)).await;
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(12), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn disabled_server_does_no_discovery_and_shutdown_cancels_initial_discovery() {
    struct Pending;
    #[async_trait::async_trait]
    impl TargetSource for Pending {
        async fn discover(&self) -> Result<TargetSnapshot, TargetSourceError> {
            std::future::pending().await
        }
    }
    serve(
        Arc::new(Pending),
        None,
        Config::default(),
        std::future::pending(),
    )
    .await
    .unwrap();
    let path = socket_path();
    serve(
        Arc::new(Pending),
        None,
        Config {
            mode: ServerMode::Unix(path.clone()),
            ..Config::default()
        },
        async { Ok(()) },
    )
    .await
    .unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn cancelled_waiter_finishes_login_across_metadata_refresh_or_retirement() {
    for retire in [false, true] {
        let fixture = Fixture::new().await;
        fixture.device.pause_login.store(true, Ordering::SeqCst);
        let provider = fixture.provider.clone();
        let caller = tokio::spawn(async move {
            get_session(
                State(provider),
                Path(MAC.into()),
                Json(SessionRequest::default()),
            )
            .await
        });
        fixture.device.login_started.notified().await;
        caller.abort();
        let _ = caller.await;
        let mut targets = fixture.targets().await;
        targets[0].labels.insert("rack".into(), "updated".into());
        let targets = if retire { Vec::new() } else { targets };
        fixture
            .provider
            .accept(targets.into(), Some(&credentials("fixture-password")))
            .await
            .unwrap();
        fixture.device.pause_login.store(false, Ordering::SeqCst);
        fixture.device.release_login.notify_one();
        if retire {
            tokio::time::timeout(Duration::from_secs(2), async {
                while fixture.device.deletes.load(Ordering::SeqCst) == 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        } else {
            assert_eq!(fixture.token(json!({})).await.status(), StatusCode::OK);
            assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 0);
        }
        assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn rejected_tokens_are_checked_before_replacing_and_permission_failures_do_not_spend_cooldown()
 {
    let fixture = Fixture::new().await;
    fixture.token(json!({})).await.error_for_status().unwrap();
    for status in [200, 403, 503] {
        fixture
            .device
            .validation_status
            .store(status, Ordering::SeqCst);
        let response = fixture
            .token(json!({"rejected_token":"fixture-token-1"}))
            .await;
        if status == 200 {
            assert_eq!(
                response.json::<Value>().await.unwrap()["token"],
                "fixture-token-1"
            );
        } else {
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        }
        assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 0);
    }
    fixture
        .device
        .validation_status
        .store(401, Ordering::SeqCst);
    assert_eq!(
        fixture
            .token(json!({"rejected_token":"fixture-token-1"}))
            .await
            .json::<Value>()
            .await
            .unwrap()["token"],
        "fixture-token-2"
    );
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.device.validations.load(Ordering::SeqCst), 4);
    // A still-valid token is returned even within the replacement cooldown.
    fixture
        .device
        .validation_status
        .store(200, Ordering::SeqCst);
    assert_eq!(
        fixture
            .token(json!({"rejected_token":"fixture-token-2"}))
            .await
            .status(),
        StatusCode::OK
    );
    // A token confirmed invalid within the cooldown is withdrawn, not granted.
    fixture
        .device
        .validation_status
        .store(401, Ordering::SeqCst);
    for body in [json!({"rejected_token":"fixture-token-2"}), json!({})] {
        assert_eq!(
            fixture.token(body).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 2);
    let target = fixture.provider.registry.read().await.targets[MAC].clone();
    assert!(target.session.lock().await.expire_backoff() <= Duration::from_secs(60));
    assert_eq!(
        fixture
            .token(json!({}))
            .await
            .json::<Value>()
            .await
            .unwrap()["token"],
        "fixture-token-3"
    );
}

#[tokio::test]
async fn caller_cancellation_during_refused_session_cleanup_preserves_login_rejection() {
    let fixture = Fixture::new().await;
    fixture.device.status.store(401, Ordering::SeqCst);
    fixture.device.pause_cleanup.store(true, Ordering::SeqCst);
    let provider = fixture.provider.clone();
    let caller = tokio::spawn(async move {
        get_session(
            State(provider),
            Path(MAC.into()),
            Json(SessionRequest::default()),
        )
        .await
    });
    fixture.device.cleanup_started.notified().await;
    caller.abort();
    let _ = caller.await;
    fixture.device.pause_cleanup.store(false, Ordering::SeqCst);
    fixture.device.release_cleanup.notify_one();
    let target = fixture.provider.registry.read().await.targets[MAC].clone();
    fixture.device.status.store(201, Ordering::SeqCst);
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
    let remaining = target.session.lock().await.expire_backoff();
    assert!(remaining > Duration::from_secs(14 * 60));
    assert_eq!(fixture.token(json!({})).await.status(), StatusCode::OK);
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn missing_profile_disables_grants_without_revoking_the_existing_session() {
    let fixture = Fixture::new().await;
    fixture.token(json!({})).await.error_for_status().unwrap();
    let targets = fixture.targets().await;
    let old = fixture.provider.registry.read().await.targets[MAC].clone();
    fixture
        .provider
        .accept(targets.clone().into(), Some(&credential_store(json!({}))))
        .await
        .unwrap();
    let unavailable = fixture.provider.registry.read().await.targets[MAC].clone();
    assert!(Arc::ptr_eq(&old.session, &unavailable.session));
    assert!(old.active.load(Ordering::Acquire));
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 0);
    fixture
        .provider
        .accept(targets.into(), Some(&credentials("fixture-password")))
        .await
        .unwrap();
    let response = fixture
        .token(json!({}))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(response["token"], "fixture-token-1");
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn renamed_profile_keeps_its_session_when_the_new_profile_is_missing() {
    let fixture = Fixture::new().await;
    fixture.token(json!({})).await.error_for_status().unwrap();
    let mut targets = fixture.targets().await;
    targets[0].bmc.credentials_profile = Some("renamed".into());
    let credentials = credential_store(json!({"profiles": {"renamed": {
        "username": "fixture-user", "password": "fixture-password"
    }}}));
    fixture
        .provider
        .accept(targets.clone().into(), Some(&credentials))
        .await
        .unwrap();
    fixture
        .provider
        .accept(targets.clone().into(), Some(&credential_store(json!({}))))
        .await
        .unwrap();
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    fixture
        .provider
        .accept(targets.into(), Some(&credentials))
        .await
        .unwrap();
    let response = fixture
        .token(json!({}))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(response["token"], "fixture-token-1");
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn transport_default_port_is_shared_by_discovery_deduplication_and_login() {
    for (https, expected_port) in [(false, 80), (true, 443)] {
        let fixture = Fixture::new().await;
        let provider = Arc::new(Provider {
            registry: RwLock::new(Registry {
                valid_until: now(),
                targets: BTreeMap::new(),
            }),
            hardware: fixture.provider.hardware.clone(),
            bmc_https: https,
        });
        let mut targets = fixture.targets().await;
        targets[0].bmc.port = None;
        let mut duplicate = targets[0].clone();
        duplicate.bmc.mac = "00:11:22:33:44:66".parse().unwrap();
        duplicate.bmc.port = Some(expected_port);
        targets.push(duplicate);
        let mut explicit = targets[0].clone();
        explicit.bmc.mac = "00:11:22:33:44:77".parse().unwrap();
        explicit.bmc.port = Some(8443);
        targets.push(explicit);
        provider
            .accept(targets.into(), Some(&credentials("fixture-password")))
            .await
            .unwrap();
        let registry = provider.registry.read().await;
        assert_eq!(registry.targets.len(), 2);
        assert_eq!(registry.targets[MAC].record.bmc.port, expected_port);
        assert_eq!(
            registry.targets[MAC].discovered.bmc.port,
            Some(expected_port)
        );
        assert_eq!(registry.targets["00:11:22:33:44:77"].record.bmc.port, 8443);
    }
}

#[tokio::test]
async fn expired_session_resource_is_replaced_even_when_session_service_is_public() {
    for status in [401, 404, 410] {
        let fixture = Fixture::new().await;
        fixture.token(json!({})).await.error_for_status().unwrap();
        fixture
            .device
            .validation_status
            .store(status, Ordering::SeqCst);
        let response = fixture
            .token(json!({"rejected_token":"fixture-token-1"}))
            .await;
        assert_eq!(
            response.json::<Value>().await.unwrap()["token"],
            "fixture-token-2"
        );
        assert_eq!(fixture.device.validations.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
    }
}
