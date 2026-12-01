// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::AtomicUsize;

use axum::http::HeaderMap;
use serde_json::{Value, json};

use super::*;
use crate::{Endpoint as SourceEndpoint, EndpointKind, StaticEndpointSource};

const MAC: &str = "00:11:22:33:44:55";

async fn fixture() -> (
    Arc<Provider>,
    UrlFixture,
    tokio::task::JoinHandle<()>,
    tokio::task::JoinHandle<()>,
    Arc<AtomicUsize>,
) {
    let creates = Arc::new(AtomicUsize::new(0));
    let count = creates.clone();
    let hardware = Router::new()
        .route("/redfish/v1/", get(|| async { Json(json!({"SessionService": {"@odata.id": "/redfish/v1/SessionService"}})) }))
        .route("/redfish/v1/SessionService", get(|| async { Json(json!({
            "SessionTimeout": 180, "Sessions": {"@odata.id": "/redfish/v1/SessionService/Sessions"},
        })) }))
        .route("/redfish/v1/SessionService/Sessions", post(move |Json(body): Json<Value>| {
            let count = count.clone();
            async move {
                assert_eq!(body["UserName"], "fixture-user");
                assert_eq!(body["Password"], "fixture-password");
                let generation = count.fetch_add(1, Ordering::SeqCst) + 1;
                (StatusCode::CREATED, [
                    ("X-Auth-Token", format!("fixture-token-{generation}")),
                    ("Location", "/redfish/v1/SessionService/Sessions/1".to_string()),
                ])
            }
        }))
        .route("/redfish/v1/SessionService/Sessions/1", get(|headers: HeaderMap| async move {
            assert!(headers.contains_key("X-Auth-Token"));
            Json(json!({"Id": "1"}))
        }).delete(|| async { StatusCode::NO_CONTENT }));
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
    let (provider, url, bmc, server, creates) = fixture().await;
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
        generation = grant["generation"].as_str().unwrap().to_string();
    }
    assert_eq!(creates.load(Ordering::SeqCst), 1);
    let endpoint = provider.registry.read().await.endpoints[MAC].clone();
    endpoint.session.lock().await.expire_validation();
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
        "lease renewal reuses the validated device token"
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
async fn unix_socket_serves_without_provider_auth_and_cleans_up_its_own_path() {
    use std::os::unix::fs::PermissionsExt;

    let directory = std::env::temp_dir().join(format!("ep-{}", &Uuid::new_v4().to_string()[..8]));
    let path = directory.join("endpoints.sock");
    let (provider, _, bmc, plain, _) = fixture().await;
    let (listener, file) = socket::bind(&path).unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o660
    );
    assert!(
        socket::bind(&path).is_err(),
        "an existing listener must not be replaced"
    );
    let server =
        tokio::spawn(async move { axum::serve(listener, provider.router()).await.unwrap() });
    let client = reqwest::Client::builder()
        .unix_socket(path.as_path())
        .no_proxy()
        .build()
        .unwrap();
    let snapshot: Value = client
        .get("http://localhost/v1/endpoints")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snapshot["endpoints"][0]["id"], MAC);
    let grant: Value = client
        .post(format!("http://localhost/v1/endpoints/{MAC}/token"))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(grant["scheme"], "redfish_session");
    server.abort();
    drop(file);
    assert!(!path.exists());
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(
        socket::bind(&path).is_err(),
        "the parent directory is the access boundary"
    );
    std::fs::remove_dir(directory).unwrap();
    bmc.abort();
    plain.abort();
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
async fn tcp_and_uds_modes_serve_the_same_api_through_production_startup() {
    let (provider, _, bmc, plain, _) = fixture().await;
    let mut endpoint = provider.registry.read().await.endpoints[MAC]
        .endpoint
        .clone();
    endpoint.credentials_profile = Some("fixture".into());
    for use_tcp in [true, false] {
        let directory =
            std::env::temp_dir().join(format!("ep-{}", &Uuid::new_v4().to_string()[..8]));
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(
            directory.join("credentials.json"),
            r#"{"profiles":{"fixture":{"username":"fixture-user","password":"fixture-password"}}}"#,
        )
        .unwrap();
        let reservation = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = reservation.local_addr().unwrap();
        drop(reservation);
        let socket = directory.join("provider").join("endpoints.sock");
        let mut client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(1));
        let origin = if use_tcp {
            format!("http://{address}")
        } else {
            client = client.unix_socket(socket.as_path());
            "http://localhost".into()
        };
        let client = client.build().unwrap();
        let mut server = Box::pin(serve(
            Arc::new(StaticEndpointSource::new(vec![endpoint.clone()])),
            Some(directory.join("credentials.json")),
            Config {
                mode: if use_tcp {
                    ServerMode::Tcp(address)
                } else {
                    ServerMode::Uds(socket.clone())
                },
                bmc_ca: None,
            },
            std::future::pending(),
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
        };
        tokio::select! {
            result = &mut server => panic!("server stopped before verification: {result:?}"),
            result = tokio::time::timeout(Duration::from_secs(5), verify) => result.unwrap(),
        }
        drop(server);
        assert!(!socket.exists());
        std::fs::remove_dir_all(directory).unwrap();
    }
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
