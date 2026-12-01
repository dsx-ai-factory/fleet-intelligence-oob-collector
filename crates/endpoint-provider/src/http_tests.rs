// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::AtomicUsize;

use axum::http::HeaderMap;
use serde_json::{Value, json};

use super::*;
use crate::{Endpoint as SourceEndpoint, EndpointKind, StaticEndpointSource};

const MAC: &str = "00:11:22:33:44:55";

#[derive(Default)]
struct Device {
    creates: Arc<AtomicUsize>,
    deletes: AtomicUsize,
    validations: AtomicUsize,
    creation_status: std::sync::atomic::AtomicU16,
    validation_status: std::sync::atomic::AtomicU16,
    public_service: AtomicBool,
    disabled_service: AtomicBool,
    location: std::sync::Mutex<Option<String>>,
    body: std::sync::Mutex<Option<Value>>,
    password: std::sync::Mutex<Option<String>>,
}

type Fixture = (
    Arc<Provider>,
    UrlFixture,
    tokio::task::JoinHandle<()>,
    tokio::task::JoinHandle<()>,
    Arc<AtomicUsize>,
);

async fn fixture() -> Fixture {
    fixture_with_device(Arc::new(Device::default())).await
}

async fn fixture_with_device(device: Arc<Device>) -> Fixture {
    use axum::response::IntoResponse;
    let creates = device.creates.clone();
    let service = device.clone();
    let collection = device.clone();
    let cleanup = device.clone();
    let hardware = Router::new()
        .route(
            "/redfish/v1/SessionService",
            get(move |headers: HeaderMap| {
                let device = service.clone();
                async move {
                    if !headers.contains_key("x-auth-token")
                        && !device.public_service.load(Ordering::SeqCst)
                    {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    if let Some(token) = headers.get("x-auth-token") {
                        assert!(token.to_str().unwrap().starts_with("fixture-token-"));
                    }
                    device.validations.fetch_add(1, Ordering::SeqCst);
                    let status = device.validation_status.load(Ordering::SeqCst);
                    if status != 0 {
                        return StatusCode::from_u16(status).unwrap().into_response();
                    }
                    // No SessionTimeout: token issuance does not invent device expiry.
                    Json(json!({"ServiceEnabled": !device.disabled_service.load(Ordering::SeqCst)}))
                        .into_response()
                }
            }),
        )
        .route(
            "/redfish/v1/SessionService/Sessions",
            post(move |Json(body): Json<Value>| {
                let device = collection.clone();
                async move {
                    assert_eq!(body["UserName"], "fixture-user");
                    let password = device
                        .password
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| "fixture-password".into());
                    assert_eq!(body["Password"], password);
                    let generation = device.creates.fetch_add(1, Ordering::SeqCst) + 1;
                    let status = device.creation_status.load(Ordering::SeqCst);
                    if status != 0 {
                        return StatusCode::from_u16(status).unwrap().into_response();
                    }
                    let location = device
                        .location
                        .lock()
                        .unwrap()
                        .clone()
                        .unwrap_or_else(|| "/redfish/v1/SessionService/Sessions/1".into());
                    let body = device.body.lock().unwrap().clone().unwrap_or_else(
                        || json!({"Id": "1", "@odata.id": "/redfish/v1/SessionService/Sessions/1"}),
                    );
                    (
                        StatusCode::CREATED,
                        [
                            ("X-Auth-Token", format!("fixture-token-{generation}")),
                            ("Location", location),
                        ],
                        Json(body),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/redfish/v1/SessionService/Sessions/1",
            axum::routing::delete(move || {
                let device = cleanup.clone();
                async move {
                    device.deletes.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }
            }),
        )
        .route(
            "/redfish/v1/Systems/1",
            axum::routing::delete(move || {
                let device = device.clone();
                async move {
                    device.deletes.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let bmc = tokio::spawn(async move { axum::serve(listener, hardware).await.unwrap() });
    let provider = Arc::new(Provider {
        registry: RwLock::new(Registry {
            generation: String::new(),
            valid_until: 0,
            endpoints: BTreeMap::new(),
        }),
        hardware: reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap(),
        admission: Semaphore::new(64),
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
                credentials_profile: None,
                labels: BTreeMap::from([("machine_name".into(), "fixture-node".into())]),
            }]
            .into(),
            Some(&credentials()),
        )
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = UrlFixture(format!("http://{}", listener.local_addr().unwrap()));
    let router = provider.clone().router();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (provider, url, bmc, server, creates)
}

struct UrlFixture(String);
impl UrlFixture {
    fn session(&self) -> String {
        format!("{}/v1/endpoints/{MAC}/token", self.0)
    }
}

#[tokio::test]
async fn discovery_sessions_replacement_and_retirement() {
    let device = Arc::new(Device::default());
    let (provider, url, bmc, server, creates) = fixture_with_device(device.clone()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .get(format!("{}/v1/endpoints", url.0))
        .send()
        .await
        .unwrap();
    assert_eq!(response.headers()["cache-control"], "no-store");
    let text = response.text().await.unwrap();
    for secret in [
        "fixture-user",
        "fixture-password",
        "fixture-token",
        "credentials_profile",
    ] {
        assert!(!text.contains(secret));
    }
    let snapshot: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(snapshot["endpoints"][0]["id"], MAC);
    assert_eq!(
        creates.load(Ordering::SeqCst),
        0,
        "discovery never queries hardware"
    );
    let mut callers = tokio::task::JoinSet::new();
    for _ in 0..12 {
        let request = client.post(url.session()).json(&json!({}));
        callers.spawn(async move { request.send().await.unwrap().json::<Value>().await.unwrap() });
    }
    let mut generation = String::new();
    while let Some(result) = callers.join_next().await {
        let grant = result.unwrap();
        assert_eq!(grant["scheme"], "redfish_session");
        assert!(grant.get("expires_at").is_none());
        generation = grant["generation"].as_str().unwrap().to_string();
    }
    assert_eq!(creates.load(Ordering::SeqCst), 1);
    let endpoint = provider.registry.read().await.endpoints[MAC].clone();
    let grant: Value = client
        .post(url.session())
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        grant["generation"], generation,
        "ordinary requests reuse the token without renewal"
    );
    assert_eq!(
        device.validations.load(Ordering::SeqCst),
        1,
        "cached reads do not perform periodic validation"
    );
    for _ in 0..12 {
        let request = client
            .post(url.session())
            .json(&json!({"rejected_generation": generation}));
        callers.spawn(async move { request.send().await.unwrap().json::<Value>().await.unwrap() });
    }
    while let Some(result) = callers.join_next().await {
        assert_ne!(result.unwrap()["generation"], generation);
    }
    assert_eq!(
        creates.load(Ordering::SeqCst),
        2,
        "one replacement for a rejected generation"
    );
    let mut renamed = endpoint.endpoint.clone();
    renamed
        .labels
        .insert("machine_name".into(), "renamed".into());
    provider
        .accept(vec![renamed].into(), Some(&credentials()))
        .await
        .unwrap();
    let current = provider.registry.read().await.endpoints[MAC].clone();
    assert!(
        Arc::ptr_eq(&current.session, &endpoint.session),
        "label updates retain the device session"
    );
    let grant: Value = client
        .post(url.session())
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let response = client
        .post(url.session())
        .json(&json!({"rejected_generation": grant["generation"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "repeated replacements are bounded"
    );
    assert_eq!(creates.load(Ordering::SeqCst), 2);
    assert_eq!(
        client
            .post(format!("{}/v1/endpoints/missing/token", url.0))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    provider.accept(vec![].into(), None).await.unwrap();
    assert!(!endpoint.active.load(Ordering::Acquire));
    let snapshot: Value = client
        .get(format!("{}/v1/endpoints", url.0))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(snapshot["endpoints"].as_array().unwrap().is_empty());
    assert_eq!(
        client
            .post(url.session())
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    bmc.abort();
    server.abort();
}

#[tokio::test]
async fn expiry_and_hardware_failure_do_not_issue_grants_or_storm_logins() {
    let (provider, url, bmc, server, _) = fixture().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    provider.registry.write().await.valid_until = now() - 1;
    for route in [
        "/v1/endpoints".to_string(),
        format!("/v1/endpoints/{MAC}/token"),
    ] {
        let request = if route.ends_with("token") {
            client.post(format!("{}{route}", url.0)).json(&json!({}))
        } else {
            client.get(format!("{}{route}", url.0))
        };
        assert_eq!(
            request.send().await.unwrap().status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    provider.registry.write().await.valid_until = now() + SNAPSHOT_TTL;
    bmc.abort();
    let response = client
        .post(url.session())
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(response.text().await.unwrap().is_empty());
    assert_eq!(
        client
            .post(url.session())
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    server.abort();
}

#[tokio::test]
async fn server_is_disabled_by_default_without_reading_config_or_binding() {
    let config = Config::default();
    assert_eq!(config.mode, ServerMode::None);
    serve(
        Arc::new(StaticEndpointSource::new(Vec::new())),
        Some("/nonexistent/credentials.json".into()),
        config,
        std::future::pending(),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn tcp_serves_both_routes_through_production_startup() {
    let (provider, _, bmc, plain, _) = fixture().await;
    let mut endpoint = provider.registry.read().await.endpoints[MAC]
        .endpoint
        .clone();
    endpoint.credentials_profile = Some("fixture".into());
    let directory = std::env::temp_dir().join(format!("ep-{}", Uuid::new_v4()));
    std::fs::create_dir(&directory).unwrap();
    std::fs::write(
        directory.join("credentials.json"),
        r#"{"profiles":{"fixture":{"username":"fixture-user","password":"fixture-password"}}}"#,
    )
    .unwrap();
    let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = reservation.local_addr().unwrap();
    drop(reservation);
    let origin = format!("http://{address}");
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(1))
        .build()
        .unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(serve(
        Arc::new(StaticEndpointSource::new(vec![endpoint])),
        Some(directory.join("credentials.json")),
        Config {
            mode: ServerMode::Tcp(address),
            bmc_ca: None,
        },
        async {
            stopped.await.unwrap();
            Ok(())
        },
    ));
    let verify = async {
        loop {
            if let Ok(response) = client.get(format!("{origin}/v1/endpoints")).send().await {
                assert_eq!(response.status(), StatusCode::OK);
                let snapshot: Value = response.json().await.unwrap();
                assert_eq!(snapshot["endpoints"][0]["id"], MAC);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let response = client
            .post(format!("{origin}/v1/endpoints/{MAC}/token"))
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let grant: Value = response.json().await.unwrap();
        assert_eq!(grant["scheme"], "redfish_session");
        assert!(grant.get("expires_at").is_none());
    };
    tokio::time::timeout(Duration::from_secs(5), verify)
        .await
        .unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    std::fs::remove_dir_all(directory).unwrap();
    bmc.abort();
    plain.abort();
}

fn credentials() -> CredentialStore {
    let path = std::env::temp_dir().join(format!("ep-creds-{}.json", Uuid::new_v4()));
    std::fs::write(&path, r#"{"overrides":{"00:11:22:33:44:55":{"username":"fixture-user","password":"fixture-password"}}}"#).unwrap();
    let store = CredentialStore::load(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    store
}

#[tokio::test]
async fn invalid_refreshes_preserve_membership_and_the_original_deadline() {
    struct FailingSource;
    #[async_trait::async_trait]
    impl EndpointSource for FailingSource {
        async fn discover(&self) -> Result<EndpointSnapshot, EndpointSourceError> {
            Err("fixture discovery failure".into())
        }
    }

    let (provider, _, bmc, server, _) = fixture().await;
    let before = provider.registry.read().await;
    let generation = before.generation.clone();
    let deadline = before.valid_until;
    let endpoint = before.endpoints[MAC].clone();
    drop(before);
    assert!(provider.refresh(&FailingSource, None).await.is_err());
    let mut duplicate = endpoint.endpoint.clone();
    duplicate.ip = "127.0.0.2".parse().unwrap();
    assert!(
        provider
            .accept(
                vec![endpoint.endpoint.clone(), duplicate].into(),
                Some(&credentials())
            )
            .await
            .is_err()
    );
    let mut invalid = endpoint.endpoint.clone();
    invalid.port = Some(0);
    assert!(
        provider
            .accept(vec![invalid].into(), Some(&credentials()))
            .await
            .is_err()
    );
    let source = StaticEndpointSource::new(vec![endpoint.endpoint.clone()]);
    assert!(
        provider
            .refresh(
                &source,
                Some(std::path::Path::new("/nonexistent/credentials.json"))
            )
            .await
            .is_err()
    );
    let after = provider.registry.read().await;
    assert_eq!(after.generation, generation);
    assert_eq!(after.valid_until, deadline);
    assert!(Arc::ptr_eq(&after.endpoints[MAC], &endpoint));
    assert!(endpoint.active.load(Ordering::Acquire));
    bmc.abort();
    server.abort();
}

#[tokio::test]
async fn changed_credentials_retire_the_previous_session_binding() {
    let (provider, url, bmc, server, creates) = fixture().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    assert!(
        client
            .post(url.session())
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    assert_eq!(creates.load(Ordering::SeqCst), 1);
    let previous = provider.registry.read().await.endpoints[MAC].clone();
    let path = std::env::temp_dir().join(format!("ep-rotation-{}.json", Uuid::new_v4()));
    std::fs::write(&path, r#"{"overrides":{"00:11:22:33:44:55":{"username":"fixture-user","password":"rotated-password"}}}"#).unwrap();
    let rotated = CredentialStore::load(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    provider
        .accept(vec![previous.endpoint.clone()].into(), Some(&rotated))
        .await
        .unwrap();
    let current = provider.registry.read().await.endpoints[MAC].clone();
    assert!(!previous.active.load(Ordering::Acquire));
    assert!(!Arc::ptr_eq(&previous.session, &current.session));
    assert!(current.session.lock().await.cached_is_empty());
    bmc.abort();
    server.abort();
}

#[tokio::test]
async fn discovery_without_bmc_credentials_can_list_but_cannot_issue_tokens() {
    let (provider, url, bmc, server, creates) = fixture().await;
    let endpoint = provider.registry.read().await.endpoints[MAC]
        .endpoint
        .clone();
    provider.accept(vec![endpoint].into(), None).await.unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    assert!(
        client
            .get(format!("{}/v1/endpoints", url.0))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    assert_eq!(
        client
            .post(url.session())
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(creates.load(Ordering::SeqCst), 0);
    bmc.abort();
    server.abort();
}

#[tokio::test]
async fn shutdown_cancels_pending_initial_discovery_in_a_spawned_server() {
    struct PendingSource(Arc<tokio::sync::Notify>);
    #[async_trait::async_trait]
    impl EndpointSource for PendingSource {
        async fn discover(&self) -> Result<EndpointSnapshot, EndpointSourceError> {
            self.0.notify_one();
            std::future::pending().await
        }
    }
    let started = Arc::new(tokio::sync::Notify::new());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let source = Arc::new(PendingSource(started.clone()));
    let task = tokio::spawn(serve(
        source,
        None,
        Config {
            mode: ServerMode::Tcp("127.0.0.1:0".parse().unwrap()),
            bmc_ca: None,
        },
        async {
            stopped.await.unwrap();
            Ok(())
        },
    ));
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .unwrap();
    stop.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn token_route_rejects_invalid_requests_before_contacting_hardware() {
    let (_, url, bmc, server, creates) = fixture().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for (body, expected) in [
        ("{".to_owned(), StatusCode::BAD_REQUEST),
        (
            r#"{"unexpected":"value"}"#.to_owned(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"rejected_generation": "x".repeat(129)}).to_string(),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({"rejected_generation": "x".repeat(4096)}).to_string(),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let response = client
            .post(url.session())
            .header("content-type", "application/json")
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
    }
    assert_eq!(
        client
            .post(url.session())
            .body("{}")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(creates.load(Ordering::SeqCst), 0);
    bmc.abort();
    server.abort();
}

#[tokio::test]
async fn invalid_creation_responses_never_authorize_cleanup() {
    for (location, body) in [
        (
            "/redfish/v1/Systems/1",
            json!({"Id":"1", "@odata.id":"/redfish/v1/Systems/1"}),
        ),
        (
            "/redfish/v1/SessionService/Sessions/1",
            json!({"Id":"2", "@odata.id":"/redfish/v1/SessionService/Sessions/1"}),
        ),
        (
            "/redfish/v1/SessionService/Sessions/1",
            json!({"Id":"1", "@odata.id":"/redfish/v1/SessionService/Sessions/2"}),
        ),
        (
            "/redfish/v1/SessionService/Sessions/1",
            json!({"Id":"1", "@odata.id":"/redfish/v1/SessionService/Sessions/1", "padding": "x".repeat(64*1024)}),
        ),
    ] {
        let device = Arc::new(Device::default());
        *device.location.lock().unwrap() = Some(location.into());
        *device.body.lock().unwrap() = Some(body);
        let (_, url, bmc, server, _) = fixture_with_device(device.clone()).await;
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(url.session())
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(response.text().await.unwrap().is_empty());
        let repeated = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(url.session())
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            repeated.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "an uncertain creation must not immediately repeat POST"
        );
        assert_eq!(device.creates.load(Ordering::SeqCst), 1);
        assert_eq!(
            device.deletes.load(Ordering::SeqCst),
            0,
            "unverified locations cannot authorize DELETE"
        );
        bmc.abort();
        server.abort();
    }
}

#[tokio::test]
async fn tokens_require_successful_protected_validation_before_publication() {
    for (public, status, disabled) in [
        (true, 0, false),
        (false, 401, false),
        (false, 403, false),
        (false, 0, true),
    ] {
        let device = Arc::new(Device::default());
        device.public_service.store(public, Ordering::SeqCst);
        device.validation_status.store(status, Ordering::SeqCst);
        device.disabled_service.store(disabled, Ordering::SeqCst);
        let (provider, url, bmc, server, _) = fixture_with_device(device.clone()).await;
        let response = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .post(url.session())
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(response.text().await.unwrap().is_empty());
        assert_eq!(device.creates.load(Ordering::SeqCst), usize::from(!public));
        assert_eq!(
            device.deletes.load(Ordering::SeqCst),
            usize::from(!public),
            "only known unpublished sessions are cleaned up"
        );
        let endpoint = provider.registry.read().await.endpoints[MAC].clone();
        let state = endpoint.session.lock().await;
        assert!(state.cached_is_empty());
        assert!(
            !state.login_is_rejected(),
            "token validation failures do not reject the stored account"
        );
        bmc.abort();
        server.abort();
    }
}

#[tokio::test]
async fn rejected_password_is_latched_across_refresh_until_credentials_change() {
    let device = Arc::new(Device::default());
    device.creation_status.store(401, Ordering::SeqCst);
    let (provider, url, bmc, server, _) = fixture_with_device(device.clone()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    assert_eq!(
        client
            .post(url.session())
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_GATEWAY
    );
    let previous = provider.registry.read().await.endpoints[MAC].clone();
    previous.session.lock().await.clear_backoff();
    let mut renamed = previous.endpoint.clone();
    renamed.name = Some("renamed".into());
    provider
        .accept(vec![renamed].into(), Some(&credentials()))
        .await
        .unwrap();
    for _ in 0..3 {
        assert_eq!(
            client
                .post(url.session())
                .json(&json!({}))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
    assert_eq!(
        device.creates.load(Ordering::SeqCst),
        1,
        "unchanged rejected credentials are never retried"
    );
    let path = std::env::temp_dir().join(format!("ep-rotation-{}.json", Uuid::new_v4()));
    std::fs::write(&path, r#"{"overrides":{"00:11:22:33:44:55":{"username":"fixture-user","password":"rotated-password"}}}"#).unwrap();
    let rotated = CredentialStore::load(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    device.creation_status.store(0, Ordering::SeqCst);
    *device.password.lock().unwrap() = Some("rotated-password".into());
    provider
        .accept(vec![previous.endpoint.clone()].into(), Some(&rotated))
        .await
        .unwrap();
    assert_eq!(
        client
            .post(url.session())
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(device.creates.load(Ordering::SeqCst), 2);
    bmc.abort();
    server.abort();
}

#[tokio::test]
async fn permission_denial_backs_off_without_latching_the_password() {
    let device = Arc::new(Device::default());
    device.creation_status.store(403, Ordering::SeqCst);
    let (provider, url, bmc, server, _) = fixture_with_device(device.clone()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    assert_eq!(
        client
            .post(url.session())
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_GATEWAY
    );
    assert_eq!(
        client
            .post(url.session())
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let endpoint = provider.registry.read().await.endpoints[MAC].clone();
    {
        let mut state = endpoint.session.lock().await;
        assert!(!state.login_is_rejected());
        state.clear_backoff();
    }
    device.creation_status.store(0, Ordering::SeqCst);
    assert_eq!(
        client
            .post(url.session())
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(device.creates.load(Ordering::SeqCst), 2);
    bmc.abort();
    server.abort();
}

#[tokio::test]
async fn listener_rejects_non_loopback_addresses_before_loading_secrets() {
    let error = serve(
        Arc::new(StaticEndpointSource::new(Vec::new())),
        Some("/nonexistent/credentials.json".into()),
        Config {
            mode: ServerMode::Tcp("0.0.0.0:8080".parse().unwrap()),
            bmc_ca: None,
        },
        std::future::pending(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("loopback"));
}

#[tokio::test]
async fn configured_bmc_ca_must_contain_certificates() {
    let path = std::env::temp_dir().join(format!("ep-empty-ca-{}.pem", Uuid::new_v4()));
    std::fs::write(&path, "").unwrap();
    let result = serve(
        Arc::new(StaticEndpointSource::new(Vec::new())),
        None,
        Config {
            mode: ServerMode::Tcp("127.0.0.1:0".parse().unwrap()),
            bmc_ca: Some(path.clone()),
        },
        std::future::pending(),
    )
    .await;
    std::fs::remove_file(path).unwrap();
    assert!(
        result.is_err(),
        "an empty CA file must not silently use only public roots"
    );
}
