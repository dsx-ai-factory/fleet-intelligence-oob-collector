// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};

use axum::response::IntoResponse;
use serde_json::{Value, json};

use super::*;
use crate::{CredentialStore, Target as SourceTarget, TargetDefaults, TargetKind};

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
}

struct Fixture {
    provider: Arc<Provider>,
    device: Arc<Device>,
    client: reqwest::Client,
    socket: PathBuf,
    target: SourceTarget,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}
impl Drop for Fixture {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
        let _ = std::fs::remove_file(&self.socket);
        let _ = std::fs::remove_file(self.socket.with_extension("json"));
    }
}
fn fixture_snapshot(targets: &[SourceTarget], credentials: CredentialStore) -> RuntimeTargets {
    RuntimeTargets::new(targets, &TargetDefaults::default())
        .unwrap()
        .with_credentials(Some(credentials))
}

impl Fixture {
    async fn new() -> Self {
        let device = Arc::new(Device {
            location: std::sync::Mutex::new(Some("/redfish/v1/SessionService/Sessions/1".into())),
            ..Default::default()
        });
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
                        let status = if body["Password"] == "new-password" {
                            201
                        } else {
                            device.status.load(Ordering::SeqCst)
                        };
                        let mut response =
                            StatusCode::from_u16(if status == 0 { 201 } else { status })
                                .unwrap()
                                .into_response();
                        if let Some(location) = device.location.lock().unwrap().as_deref() {
                            response
                                .headers_mut()
                                .insert("Location", location.parse().unwrap());
                        }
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
        let client = Arc::new(
            reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        );
        let provider = Provider::new(move |_| Some(client.clone()));
        let target = SourceTarget {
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
        };
        let socket = socket_path();
        provider
            .publish(&fixture_snapshot(
                std::slice::from_ref(&target),
                credentials(&socket, "fixture-password"),
            ))
            .await
            .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let service = provider.clone().serve(socket.clone(), async {
            let _ = stopped.await;
        });
        let server = tokio::spawn(async move { service.await.unwrap() });
        tokio::time::timeout(Duration::from_secs(3), async {
            while !socket.exists() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let client = reqwest::Client::builder()
            .unix_socket(socket.as_path())
            .no_proxy()
            .build()
            .unwrap();
        Self {
            target,
            stop: Some(stop),
            provider,
            device,
            client,
            socket,
            tasks: vec![bmc, server],
        }
    }
    async fn current(&self) -> Arc<ManagedTarget> {
        self.provider.targets.read().await.as_ref().unwrap()[MAC].clone()
    }
    async fn token(&self, body: Value) -> reqwest::Response {
        self.client
            .post(format!("http://localhost/v1/targets/{MAC}/bmc/token"))
            .json(&body)
            .send()
            .await
            .unwrap()
    }
    async fn cancel_request_at(&self, started: &tokio::sync::Notify) {
        let caller = tokio::spawn(get_session(
            State(self.provider.clone()),
            Path(MAC.into()),
            Json(SessionRequest::default()),
        ));
        tokio::time::timeout(Duration::from_secs(3), started.notified())
            .await
            .unwrap();
        caller.abort();
        let _ = caller.await;
    }
    async fn shutdown(mut self) {
        self.stop.take().unwrap().send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(12), self.tasks.pop().unwrap())
            .await
            .unwrap()
            .unwrap();
        assert!(!self.socket.exists());
        assert_eq!(self.device.deletes.load(Ordering::SeqCst), 1);
    }
    async fn publish(&self, targets: &[SourceTarget], password: &str) {
        self.provider
            .publish(&fixture_snapshot(
                targets,
                credentials(&self.socket, password),
            ))
            .await
            .unwrap();
    }
    async fn list(&self) -> reqwest::Response {
        self.client
            .get("http://localhost/v1/targets")
            .send()
            .await
            .unwrap()
    }
}

fn socket_path() -> PathBuf {
    std::env::temp_dir().join(format!(
        "targets-{}-{}.sock",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}
fn credentials(socket: &std::path::Path, password: &str) -> CredentialStore {
    credential_store(
        socket,
        json!({"profiles":{"fixture":{"username":"fixture-user","password":password}}}),
    )
}

fn credential_store(socket: &std::path::Path, body: Value) -> CredentialStore {
    let path = socket.with_extension("json");
    std::fs::write(&path, body.to_string()).unwrap();
    CredentialStore::load(&path).unwrap()
}

#[tokio::test]
async fn discovery_and_concurrent_token_replacement() {
    let fixture = Fixture::new().await;
    let response = fixture.list().await;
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
    assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 0);
    assert_eq!(
        fixture
            .token(json!({"rejected_token":"fixture-token-2"}))
            .await
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn refresh_compares_the_account_used_for_login_after_a_file_rotation() {
    let fixture = Fixture::new().await;
    credentials(&fixture.socket, "new-password");
    fixture.token(json!({})).await.error_for_status().unwrap();
    // The file rolls back before discovery ever saw the intermediate login.
    fixture
        .publish(std::slice::from_ref(&fixture.target), "fixture-password")
        .await;
    let grant = fixture
        .token(json!({}))
        .await
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(grant["token"], "fixture-token-2");
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn concurrent_rejections_share_one_inconclusive_check_and_cancelled_waiters_drop() {
    let fixture = Fixture::new().await;
    fixture.token(json!({})).await.error_for_status().unwrap();
    let device = &fixture.device;
    let target = fixture.current().await;
    let guard = target.session.lock().await;
    let reject = || fixture.provider.session(&target, Some("fixture-token-1"));
    device.validation_status.store(503, Ordering::SeqCst);
    // Hold one slot for a cancelled request and exhaust the rest.
    let slots = &target.login.slots;
    let remaining = slots
        .try_acquire_many(slots.available_permits() as u32 - 1)
        .unwrap();
    tokio::select! {
        biased;
        _ = reject() => panic!("session is locked"),
        () = async { assert_eq!(reject().await.err(), Some(StatusCode::SERVICE_UNAVAILABLE)); } => {}
    }
    assert_eq!(slots.available_permits(), 1);
    drop(remaining);
    // Queue both requests before releasing the session lock.
    let (first, second, ()) = tokio::join!(biased; reject(), reject(), async { drop(guard) });
    assert_eq!(first.err(), Some(StatusCode::BAD_GATEWAY));
    assert_eq!(second.err(), Some(StatusCode::BAD_GATEWAY));
    assert_eq!(device.validations.load(Ordering::SeqCst), 1);
    // A later independent report must probe the BMC again.
    device.validation_status.store(200, Ordering::SeqCst);
    assert!(reject().await.is_ok());
    assert_eq!(device.validations.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn metadata_refresh_preserves_sessions_but_credentials_and_addresses_retire_them() {
    let fixture = Fixture::new().await;
    fixture.token(json!({})).await.error_for_status().unwrap();
    let mut targets = vec![fixture.target.clone()];
    targets[0].labels.insert("rack".into(), "updated".into());
    fixture.publish(&targets, "fixture-password").await;
    fixture.token(json!({})).await.error_for_status().unwrap();
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
    let old = fixture.current().await;
    fixture.publish(&targets, "rotated-password").await;
    assert!(!fixture.provider.grantable(&old).await);
    assert_eq!(
        fixture.provider.session(&old, None).await.err(),
        Some(StatusCode::SERVICE_UNAVAILABLE)
    );
    fixture.token(json!({})).await.error_for_status().unwrap();
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
    let old = fixture.current().await;
    targets[0].bmc.port = Some(1);
    fixture.publish(&targets, "rotated-password").await;
    assert!(!fixture.provider.grantable(&old).await);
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
async fn unresolved_profile_blocks_only_its_own_session_grants() {
    let fixture = Fixture::new().await;
    let mut targets = vec![fixture.target.clone()];
    let mut missing = targets[0].clone();
    missing.bmc.mac = "00:11:22:33:44:66".parse().unwrap();
    missing.bmc.port = None;
    missing.bmc.credentials_profile = Some("missing".into());
    targets.push(missing);
    fixture.publish(&targets, "fixture-password").await;
    let snapshot: Value = fixture.list().await.json().await.unwrap();
    assert_eq!(snapshot["targets"][1]["bmc"]["port"], 443);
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

    let old = fixture.current().await;
    let empty_profiles = credential_store(&fixture.socket, json!({}));
    fixture
        .provider
        .publish(&fixture_snapshot(&targets, empty_profiles))
        .await
        .unwrap();
    assert!(!fixture.provider.grantable(&old).await);
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    fixture.publish(&targets, "fixture-password").await;
    assert_eq!(fixture.token(json!({})).await.status(), StatusCode::OK);
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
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
async fn unusable_session_location_stops_logins_past_backoff_until_endpoint_retirement() {
    for location in [
        None,
        Some("https://other.example/redfish/v1/SessionService/Sessions/1"),
        Some("/redfish/v1/Systems/1"),
    ] {
        let fixture = Fixture::new().await;
        *fixture.device.location.lock().unwrap() = location.map(str::to_owned);
        // The BMC creates a session and returns a token, but there is no safe DELETE URI.
        assert_eq!(
            fixture.token(json!({})).await.status(),
            StatusCode::BAD_GATEWAY
        );
        fixture
            .current()
            .await
            .session
            .lock()
            .await
            .expire_backoff();
        let targets = std::slice::from_ref(&fixture.target);
        for password in ["fixture-password", "new-password"] {
            fixture.publish(targets, password).await;
            assert_eq!(
                fixture.token(json!({})).await.status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
        assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
        assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 0);

        // Removing and rediscovering the repaired endpoint allows login again.
        fixture.publish(&[], "new-password").await;
        *fixture.device.location.lock().unwrap() =
            Some("/redfish/v1/SessionService/Sessions/1".into());
        fixture.publish(targets, "new-password").await;
        assert_eq!(fixture.token(json!({})).await.status(), StatusCode::OK);
        assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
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
    for status in [403, 503] {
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
        let targets = vec![fixture.target.clone()];
        fixture.publish(&targets, "fixture-password").await;
        let target = fixture.current().await;
        let remaining = target.session.lock().await.expire_backoff();
        assert!(remaining <= Duration::from_secs(60));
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
async fn shutdown_retires_a_login_in_progress_without_granting_a_token() {
    let fixture = Fixture::new().await;
    fixture.device.pause_login.store(true, Ordering::SeqCst);
    let target = fixture.current().await;
    let request = fixture.token(json!({}));
    let shutdown = async {
        fixture.device.login_started.notified().await;
        let release = async {
            while fixture.provider.grantable(&target).await {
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

    let fixture = Fixture::new().await;
    fixture.token(json!({})).await.error_for_status().unwrap();
    let mut connection = tokio::net::UnixStream::connect(&fixture.socket)
        .await
        .unwrap();
    connection.write_all(format!(
        "POST /v1/targets/{MAC}/bmc/token HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{"
    ).as_bytes()).await.unwrap();
    // Let the handler start receiving the body before initiating the drain.
    tokio::time::sleep(Duration::from_millis(50)).await;
    fixture.shutdown().await;
}

#[tokio::test]
async fn cancelled_waiter_finishes_login_across_metadata_refresh_or_retirement() {
    for retire in [false, true] {
        let fixture = Fixture::new().await;
        fixture.device.pause_login.store(true, Ordering::SeqCst);
        fixture
            .cancel_request_at(&fixture.device.login_started)
            .await;
        let mut targets = vec![fixture.target.clone()];
        targets[0].labels.insert("rack".into(), "updated".into());
        let targets = if retire { Vec::new() } else { targets };
        fixture.publish(&targets, "fixture-password").await;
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
async fn only_confirmed_invalid_sessions_spend_the_replacement_cooldown() {
    for invalid in [401, 404, 410] {
        let fixture = Fixture::new().await;
        let device = &fixture.device;
        fixture.token(json!({})).await.error_for_status().unwrap();
        let reject = |number: u8, status: u16| {
            device.validation_status.store(status, Ordering::SeqCst);
            fixture.token(json!({"rejected_token":format!("fixture-token-{number}")}))
        };
        for status in [403, 503] {
            assert_eq!(reject(1, status).await.status(), StatusCode::BAD_GATEWAY);
        }
        assert_eq!(
            reject(1, 200).await.json::<Value>().await.unwrap()["token"],
            "fixture-token-1"
        );
        assert_eq!(device.deletes.load(Ordering::SeqCst), 0);
        assert_eq!(
            reject(1, invalid).await.json::<Value>().await.unwrap()["token"],
            "fixture-token-2"
        );
        assert_eq!(device.validations.load(Ordering::SeqCst), 4);
        assert_eq!(reject(2, 200).await.status(), StatusCode::OK);
        assert_eq!(
            reject(2, invalid).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(
            fixture.token(json!({})).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(device.creates.load(Ordering::SeqCst), 2);
        assert_eq!(device.deletes.load(Ordering::SeqCst), 0);
        let target = fixture.current().await;
        assert!(target.session.lock().await.expire_backoff() <= Duration::from_secs(60));
        assert_eq!(fixture.token(json!({})).await.status(), StatusCode::OK);
        assert_eq!(device.creates.load(Ordering::SeqCst), 3);
    }
}

#[tokio::test]
async fn rejected_login_is_latched_until_credentials_rotate_without_discovery() {
    let fixture = Fixture::new().await;
    fixture.device.status.store(401, Ordering::SeqCst);
    fixture.device.missing_token.store(true, Ordering::SeqCst);
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::BAD_GATEWAY
    );
    assert_eq!(fixture.device.deletes.load(Ordering::SeqCst), 0);
    fixture
        .publish(std::slice::from_ref(&fixture.target), "fixture-password")
        .await;
    fixture.device.missing_token.store(false, Ordering::SeqCst);
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    std::fs::write(fixture.socket.with_extension("json"), "{").unwrap();
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
    credentials(&fixture.socket, "new-password");
    assert_eq!(fixture.token(json!({})).await.status(), StatusCode::OK);
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn unavailable_snapshot_is_distinct_from_successful_empty_discovery() {
    let fixture = Fixture::new().await;
    fixture
        .provider
        .publish(&RuntimeTargets::new(&[], &TargetDefaults::default()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        fixture.list().await.json::<Value>().await.unwrap(),
        json!({"targets":[]})
    );
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::NOT_FOUND
    );
    fixture.provider.retire_all().await;
    assert_eq!(
        fixture.list().await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn refused_admission_does_not_start_a_login_cooldown() {
    struct Busy;
    #[async_trait::async_trait]
    impl SessionClient for Busy {
        async fn send(
            &self,
            _: crate::SessionRequest<'_>,
        ) -> Result<reqwest::Response, crate::SessionError> {
            Err(crate::SessionError::Unavailable)
        }
    }

    let fixture = Fixture::new().await;
    {
        let mut registry = fixture.provider.targets.write().await;
        let target = registry.as_mut().unwrap().get_mut(MAC).unwrap();
        Arc::make_mut(target).hardware = Arc::new(Busy);
    }
    assert_eq!(
        fixture.token(json!({})).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    fixture
        .publish(std::slice::from_ref(&fixture.target), "fixture-password")
        .await;
    assert_eq!(fixture.token(json!({})).await.status(), StatusCode::OK);
    assert_eq!(fixture.device.creates.load(Ordering::SeqCst), 1);
}
