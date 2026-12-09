// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::{AtomicU16, AtomicUsize};

use axum::response::IntoResponse;
use serde_json::{Value, json};

use super::*;
use crate::{Endpoint as SourceEndpoint, EndpointKind};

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
                endpoints: BTreeMap::new(),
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
                vec![SourceEndpoint {
                    kind: EndpointKind::Compute,
                    name: Some("fixture-node".into()),
                    compute_zone: None,
                    node_group: None,
                    ip: "127.0.0.1".parse().unwrap(),
                    port: Some(port),
                    mac: MAC.parse().unwrap(),
                    credentials_profile: Some("fixture".into()),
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
            .post(format!("http://localhost/v1/endpoints/{MAC}/token"))
            .json(&body)
            .send()
            .await
            .unwrap()
    }
    async fn endpoints(&self) -> Vec<SourceEndpoint> {
        self.provider
            .registry
            .read()
            .await
            .endpoints
            .values()
            .map(|entry| entry.endpoint.clone())
            .collect()
    }
}

fn socket_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "ep-{}-{}.sock",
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
        .get("http://localhost/v1/endpoints")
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
    assert_eq!(snapshot["endpoints"][0]["id"], MAC);
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 0);
    for rejected in [None, Some("fixture-token-1")] {
        let mut callers = tokio::task::JoinSet::new();
        for _ in 0..12 {
            let request = fixture
                .client
                .post(format!("http://localhost/v1/endpoints/{MAC}/token"))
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
    let mut endpoints = fixture.endpoints().await;
    endpoints[0].labels.insert("rack".into(), "updated".into());
    fixture
        .provider
        .accept(
            endpoints.clone().into(),
            Some(&credentials("fixture-password")),
        )
        .await
        .unwrap();
    fixture.token(json!({})).await.error_for_status().unwrap();
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
    let old = fixture.provider.registry.read().await.endpoints[MAC].clone();
    fixture
        .provider
        .accept(
            endpoints.clone().into(),
            Some(&credentials("rotated-password")),
        )
        .await
        .unwrap();
    assert!(!old.active.load(Ordering::Acquire));
    assert_eq!(
        fixture
            .provider
            .session(&old, now() + SNAPSHOT_TTL, None)
            .await
            .err(),
        Some(StatusCode::SERVICE_UNAVAILABLE)
    );
    fixture.token(json!({})).await.error_for_status().unwrap();
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
    let old = fixture.provider.registry.read().await.endpoints[MAC].clone();
    endpoints[0].port = Some(1);
    fixture
        .provider
        .accept(endpoints.into(), Some(&credentials("rotated-password")))
        .await
        .unwrap();
    assert!(!old.active.load(Ordering::Acquire));
    tokio::time::timeout(Duration::from_secs(2), async {
        while fixture.device.deletes.load(Ordering::SeqCst) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn missing_credentials_and_bad_endpoints_do_not_drop_healthy_endpoints() {
    let fixture = Fixture::new().await;
    let mut endpoints = fixture.endpoints().await;
    let mut missing = endpoints[0].clone();
    missing.mac = "00:11:22:33:44:66".parse().unwrap();
    missing.port = Some(444);
    missing.credentials_profile = Some("missing".into());
    endpoints.push(missing);
    endpoints.push(endpoints[0].clone());
    let mut duplicate_address = endpoints[0].clone();
    duplicate_address.mac = "00:11:22:33:44:77".parse().unwrap();
    endpoints.push(duplicate_address);
    fixture
        .provider
        .accept(endpoints.into(), Some(&credentials("fixture-password")))
        .await
        .unwrap();
    let snapshot: Value = fixture
        .client
        .get("http://localhost/v1/endpoints")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snapshot["endpoints"].as_array().unwrap().len(), 2);
    assert_eq!(
        fixture
            .client
            .post("http://localhost/v1/endpoints/00:11:22:33:44:66/token")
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
    impl EndpointSource for Failed {
        async fn discover(&self) -> Result<EndpointSnapshot, EndpointSourceError> {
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
            .get("http://localhost/v1/endpoints")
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
        let endpoints = fixture.endpoints().await;
        fixture
            .provider
            .accept(
                endpoints.clone().into(),
                Some(&credentials("fixture-password")),
            )
            .await
            .unwrap();
        let endpoint = fixture.provider.registry.read().await.endpoints[MAC].clone();
        let remaining = endpoint.session.lock().await.expire_backoff();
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
async fn unix_shutdown_deadline_is_a_clean_stop_with_an_incomplete_request() {
    use tokio::io::AsyncWriteExt;

    let path = socket_path();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(serve(
        Arc::new(crate::StaticEndpointSource::new(Vec::new())),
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
        "POST /v1/endpoints/{MAC}/token HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{"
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
    impl EndpointSource for Pending {
        async fn discover(&self) -> Result<EndpointSnapshot, EndpointSourceError> {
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
        let mut endpoints = fixture.endpoints().await;
        endpoints[0].labels.insert("rack".into(), "updated".into());
        let endpoints = if retire { Vec::new() } else { endpoints };
        fixture
            .provider
            .accept(endpoints.into(), Some(&credentials("fixture-password")))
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
    let endpoint = fixture.provider.registry.read().await.endpoints[MAC].clone();
    fixture.device.status.store(201, Ordering::SeqCst);
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
    let remaining = endpoint.session.lock().await.expire_backoff();
    assert!(remaining > Duration::from_secs(14 * 60));
    assert_eq!(fixture.token(json!({})).await.status(), StatusCode::OK);
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn missing_profile_disables_grants_without_revoking_the_existing_session() {
    let fixture = Fixture::new().await;
    fixture.token(json!({})).await.error_for_status().unwrap();
    let endpoints = fixture.endpoints().await;
    let old = fixture.provider.registry.read().await.endpoints[MAC].clone();
    fixture
        .provider
        .accept(endpoints.clone().into(), Some(&credential_store(json!({}))))
        .await
        .unwrap();
    let unavailable = fixture.provider.registry.read().await.endpoints[MAC].clone();
    assert!(Arc::ptr_eq(&old.session, &unavailable.session));
    assert!(old.active.load(Ordering::Acquire));
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 0);
    fixture
        .provider
        .accept(endpoints.into(), Some(&credentials("fixture-password")))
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
    let mut endpoints = fixture.endpoints().await;
    endpoints[0].credentials_profile = Some("renamed".into());
    let credentials = credential_store(json!({"profiles": {"renamed": {
        "username": "fixture-user", "password": "fixture-password"
    }}}));
    fixture
        .provider
        .accept(endpoints.clone().into(), Some(&credentials))
        .await
        .unwrap();
    fixture
        .provider
        .accept(endpoints.clone().into(), Some(&credential_store(json!({}))))
        .await
        .unwrap();
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    fixture
        .provider
        .accept(endpoints.into(), Some(&credentials))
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
                endpoints: BTreeMap::new(),
            }),
            hardware: fixture.provider.hardware.clone(),
            bmc_https: https,
        });
        let mut endpoints = fixture.endpoints().await;
        endpoints[0].port = None;
        let mut duplicate = endpoints[0].clone();
        duplicate.mac = "00:11:22:33:44:66".parse().unwrap();
        duplicate.port = Some(expected_port);
        endpoints.push(duplicate);
        let mut explicit = endpoints[0].clone();
        explicit.mac = "00:11:22:33:44:77".parse().unwrap();
        explicit.port = Some(8443);
        endpoints.push(explicit);
        provider
            .accept(endpoints.into(), Some(&credentials("fixture-password")))
            .await
            .unwrap();
        let registry = provider.registry.read().await;
        assert_eq!(registry.endpoints.len(), 2);
        assert_eq!(registry.endpoints[MAC].record.port, expected_port);
        assert_eq!(registry.endpoints[MAC].endpoint.port, Some(expected_port));
        assert_eq!(registry.endpoints["00:11:22:33:44:77"].record.port, 8443);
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

#[test]
fn tcp_policy_requires_mtls_for_every_non_loopback_bind_address() {
    for addr in ["127.0.0.1:9412", "[::1]:9412"] {
        assert!(
            ServerMode::Tcp {
                addr: addr.parse().unwrap(),
                tls: None
            }
            .validate()
            .is_ok()
        );
    }
    for addr in [
        "0.0.0.0:9412",
        "[::]:9412",
        "192.0.2.1:9412",
        "[::ffff:127.0.0.1]:9412",
    ] {
        for tls in [
            None,
            Some(crate::TlsConfig {
                cert: "cert.pem".into(),
                key: "key.pem".into(),
                client_ca: None,
            }),
        ] {
            assert!(
                ServerMode::Tcp {
                    addr: addr.parse().unwrap(),
                    tls
                }
                .validate()
                .is_err()
            );
        }
        assert!(
            ServerMode::Tcp {
                addr: addr.parse().unwrap(),
                tls: Some(crate::TlsConfig {
                    cert: "cert.pem".into(),
                    key: "key.pem".into(),
                    client_ca: Some("ca.pem".into())
                })
            }
            .validate()
            .is_ok()
        );
    }
}

#[tokio::test]
async fn tcp_plain_tls_and_mtls_serve_the_same_router_and_shutdown() {
    use rcgen::{
        BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
        KeyUsagePurpose,
    };
    let fixture = Fixture::new().await;
    let directory = socket_path().with_extension("tls");
    std::fs::create_dir(&directory).unwrap();
    struct Cleanup(PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(directory.clone());
    let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let ca_key = KeyPair::generate().unwrap();
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca, ca_key);
    let issue = |name: &str, usage| {
        let mut params = CertificateParams::new(vec![name.into()]).unwrap();
        params.extended_key_usages = vec![usage];
        let key = KeyPair::generate().unwrap();
        let cert = params.signed_by(&key, &issuer).unwrap();
        (cert.pem(), key.serialize_pem())
    };
    let (server_cert, server_key) = issue("127.0.0.1", ExtendedKeyUsagePurpose::ServerAuth);
    let (client_cert, client_key) = issue("health", ExtendedKeyUsagePurpose::ClientAuth);
    for (name, content) in [
        ("ca.pem", ca_cert.pem()),
        ("server.pem", server_cert),
        ("server.key", server_key),
        ("client.pem", client_cert.clone()),
        ("client.key", client_key.clone()),
    ] {
        std::fs::write(directory.join(name), content).unwrap();
    }
    let ca = reqwest::Certificate::from_pem(ca_cert.pem().as_bytes()).unwrap();
    let identity =
        reqwest::Identity::from_pem(format!("{client_cert}\n{client_key}").as_bytes()).unwrap();
    for mode in ["plain", "tls", "mtls"] {
        let tls = (mode != "plain").then(|| crate::TlsConfig {
            cert: directory.join("server.pem"),
            key: directory.join("server.key"),
            client_ca: (mode == "mtls").then(|| directory.join("ca.pem")),
        });
        let tls = match tls {
            Some(tls) => Some(tls.load().await.unwrap()),
            None => None,
        };
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let server = tokio::spawn(crate::transport::serve_tcp(
            listener,
            tls,
            fixture.provider.clone().router(),
            stopped,
        ));
        let scheme = if mode == "plain" { "http" } else { "https" };
        let url = format!("{scheme}://{addr}/v1/endpoints");
        let client = reqwest::Client::builder()
            .no_proxy()
            .add_root_certificate(ca.clone())
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        if mode == "mtls" {
            assert!(
                client.get(&url).send().await.is_err(),
                "mTLS rejects missing client identities"
            );
        } else {
            assert_eq!(
                client.get(&url).send().await.unwrap().status(),
                StatusCode::OK
            );
        }
        if mode != "plain" {
            let untrusted = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            assert!(
                untrusted.get(&url).send().await.is_err(),
                "untrusted server CA is rejected"
            );
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .add_root_certificate(ca.clone())
            .identity(identity.clone())
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let response = client.get(&url).send().await.unwrap();
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(
            response.json::<Value>().await.unwrap()["endpoints"][0]["id"],
            MAC
        );
        if mode == "mtls" {
            let wrong = rcgen::generate_simple_self_signed(vec!["wrong-client".into()]).unwrap();
            let wrong_identity = reqwest::Identity::from_pem(
                format!(
                    "{}\n{}",
                    wrong.cert.pem(),
                    wrong.signing_key.serialize_pem()
                )
                .as_bytes(),
            )
            .unwrap();
            let wrong_client = reqwest::Client::builder()
                .no_proxy()
                .add_root_certificate(ca.clone())
                .identity(wrong_identity)
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            assert!(
                wrong_client.get(&url).send().await.is_err(),
                "untrusted client identity is rejected"
            );
        }
        stop.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
    let config = crate::TlsConfig {
        cert: directory.join("server.pem"),
        key: directory.join("client.key"),
        client_ca: None,
    };
    assert!(
        config.load().await.is_err(),
        "mismatched certificate/key is refused"
    );
}
