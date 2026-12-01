// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Backend-independent discovery and Redfish session service.

use crate::{
    BasicAuthCredentials, CredentialStore, EndpointSnapshot, EndpointSource, EndpointSourceError,
};
use crate::{session, socket, wire};

use std::collections::BTreeMap;
use std::future::{Future, IntoFuture};
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use tokio::sync::{Mutex, RwLock, Semaphore};
use uuid::Uuid;

use wire::{Endpoint, SessionGrant, SessionRequest, Snapshot};

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const SNAPSHOT_TTL: u64 = 120;
const SESSION_TIMEOUT: Duration = Duration::from_secs(20);

/// Select whether and where the endpoint API listens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ServerMode {
    /// Do not load provider configuration or open a listener.
    #[default]
    None,
    /// Serve plain HTTP on this TCP address.
    Tcp(SocketAddr),
    /// Serve HTTP on a Unix socket whose directory controls access.
    Uds(PathBuf),
}

/// Endpoint-provider settings, independent of CLI parsing.
#[derive(Clone, Debug, Default)]
pub struct Config {
    pub mode: ServerMode,
    /// Additional trust anchors for BMC HTTPS certificates, read at startup.
    pub bmc_ca: Option<PathBuf>,
}

pub(crate) struct ManagedEndpoint {
    pub(crate) record: Endpoint,
    pub(crate) endpoint: crate::Endpoint,
    pub(crate) credentials: Option<BasicAuthCredentials>,
    pub(crate) active: AtomicBool,
    pub(crate) session: Arc<Mutex<session::SessionState>>,
}

struct Registry {
    generation: String,
    valid_until: u64,
    endpoints: BTreeMap<String, Arc<ManagedEndpoint>>,
}

pub(crate) struct Provider {
    registry: RwLock<Registry>,
    pub(crate) hardware: reqwest::Client,
    pub(crate) admission: Semaphore,
}

fn same_credentials(a: Option<&BasicAuthCredentials>, b: Option<&BasicAuthCredentials>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.username == b.username && a.password == b.password,
        (None, None) => true,
        _ => false,
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) type ApiResult<T> = Result<T, StatusCode>;

impl Provider {
    async fn refresh(
        &self,
        source: &dyn EndpointSource,
        path: Option<&std::path::Path>,
    ) -> Result<(), EndpointSourceError> {
        let endpoints = source.discover().await?;
        let credentials = match path {
            Some(path) if !endpoints.is_empty() => Some(CredentialStore::load_async(path).await?),
            _ => None,
        };
        self.accept(endpoints, credentials.as_ref()).await
    }

    async fn accept(
        &self,
        snapshot: EndpointSnapshot,
        credentials: Option<&CredentialStore>,
    ) -> Result<(), EndpointSourceError> {
        // Credentials are sent only to TLS BMCs. HTTP loopback is reserved for
        // local development fixtures, never remote hardware.
        let mut addresses = std::collections::HashSet::new();
        if snapshot.len() > 100_000
            || snapshot.iter().any(|endpoint| {
                endpoint.port == Some(0)
                    || endpoint.ip.is_unspecified()
                    || endpoint.ip.is_multicast()
                    || !addresses.insert((endpoint.ip, endpoint.port.unwrap_or(443)))
                    || (endpoint.port == Some(80) && !endpoint.ip.is_loopback())
            })
        {
            return Err("endpoint provider requires usable HTTPS BMC addresses".into());
        }
        let mut registry = self.registry.write().await;
        let mut endpoints = BTreeMap::new();
        let mut snapshot_bytes = 256;
        for endpoint in snapshot.iter() {
            let record = Endpoint::from(endpoint);
            let resolved = credentials
                .map(|store| store.resolve(endpoint.mac, endpoint.credentials_profile.as_deref()))
                .transpose()?;
            snapshot_bytes += serde_json::to_vec(&record)?.len() + 1;
            if snapshot_bytes > 16 * 1024 * 1024 {
                return Err("endpoint snapshot exceeds 16 MiB".into());
            }
            let binding = registry.endpoints.get(&record.id).filter(|previous| {
                previous.record.ip == record.ip
                    && previous.record.port == record.port
                    && same_credentials(previous.credentials.as_ref(), resolved.as_ref())
            });
            let previous = binding.filter(|previous| previous.record == record);
            let endpoint = previous.cloned().unwrap_or_else(|| {
                Arc::new(ManagedEndpoint {
                    record: record.clone(),
                    endpoint: endpoint.clone(),
                    credentials: resolved,
                    active: AtomicBool::new(true),
                    session: binding
                        .map(|previous| previous.session.clone())
                        .unwrap_or_default(),
                })
            });
            if endpoints.insert(record.id, endpoint).is_some() {
                return Err("duplicate BMC MAC in endpoint snapshot".into());
            }
        }
        for (id, old) in &registry.endpoints {
            if !endpoints.get(id).is_some_and(|new| Arc::ptr_eq(old, new)) {
                old.active.store(false, Ordering::Release);
            }
        }
        registry.endpoints = endpoints;
        registry.generation = Uuid::new_v4().to_string();
        registry.valid_until = now() + SNAPSHOT_TTL;
        Ok(())
    }

    fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/v1/endpoints", get(list_endpoints))
            .route("/v1/endpoints/{id}/token", post(get_session))
            .layer(DefaultBodyLimit::max(4096))
            .with_state(self)
    }
}

fn private_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers
}

async fn list_endpoints(
    State(provider): State<Arc<Provider>>,
) -> ApiResult<(HeaderMap, Json<Snapshot>)> {
    let registry = provider.registry.read().await;
    if registry.valid_until <= now() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok((
        private_headers(),
        Json(Snapshot {
            generation: registry.generation.clone(),
            valid_until: registry.valid_until,
            endpoints: registry
                .endpoints
                .values()
                .map(|e| e.record.clone())
                .collect(),
        }),
    ))
}

async fn get_session(
    State(provider): State<Arc<Provider>>,
    Path(id): Path<String>,
    Json(request): Json<SessionRequest>,
) -> ApiResult<(HeaderMap, Json<SessionGrant>)> {
    if request
        .rejected_generation
        .as_ref()
        .is_some_and(|generation| generation.len() > 128)
    {
        return Err(StatusCode::UNPROCESSABLE_ENTITY);
    }
    let (endpoint, valid_until) = {
        let registry = provider.registry.read().await;
        if registry.valid_until <= now() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let endpoint = registry
            .endpoints
            .get(&id)
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)?;
        (endpoint, registry.valid_until)
    };
    let grant = tokio::time::timeout(
        SESSION_TIMEOUT,
        provider.session(
            &endpoint,
            valid_until,
            request.rejected_generation.as_deref(),
        ),
    )
    .await
    .map_err(|_| StatusCode::GATEWAY_TIMEOUT)??;
    if !endpoint.active.load(Ordering::Acquire) || valid_until <= now() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok((private_headers(), Json(grant)))
}

/// Serve discovery and session grants until the caller requests shutdown.
///
/// The caller owns source configuration and process signals. Credentials are
/// reloaded at each refresh. Disabled mode performs no discovery or file I/O.
/// This standalone service has its own admission limit; embedding alongside
/// collection requires integration with the host's shared BMC limits.
pub async fn serve(
    source: Arc<dyn EndpointSource>,
    credentials_file: Option<PathBuf>,
    config: Config,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), EndpointSourceError> {
    if config.mode == ServerMode::None {
        return Ok(());
    }
    let mut hardware = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10));
    if let Some(path) = config.bmc_ca {
        for cert in reqwest::Certificate::from_pem_bundle(&tokio::fs::read(path).await?)? {
            hardware = hardware.add_root_certificate(cert);
        }
    }
    let provider = Arc::new(Provider {
        registry: RwLock::new(Registry {
            generation: String::new(),
            valid_until: 0,
            endpoints: BTreeMap::new(),
        }),
        hardware: hardware.build()?,
        admission: Semaphore::new(64),
    });
    tokio::pin!(shutdown);
    tokio::select! {
        biased;
        result = &mut shutdown => { result?; return Ok(()); },
        result = provider.refresh(source.as_ref(), credentials_file.as_deref()) => result?,
    }
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let mut _socket_file = None;
    let server: Pin<Box<dyn Future<Output = io::Result<()>> + Send>> = match config.mode {
        ServerMode::None => return Ok(()),
        ServerMode::Tcp(address) => {
            let listener = tokio::net::TcpListener::bind(address).await?;
            tracing::info!(address = %listener.local_addr()?, "endpoint provider listening over TCP");
            Box::pin(
                axum::serve(listener, provider.clone().router())
                    .with_graceful_shutdown(async move {
                        let _ = stopped.changed().await;
                    })
                    .into_future(),
            )
        }
        ServerMode::Uds(path) => {
            let (listener, file) = socket::bind(&path)?;
            _socket_file = Some(file);
            tracing::info!(socket = %path.display(), "endpoint provider listening on Unix socket");
            Box::pin(
                axum::serve(listener, provider.clone().router())
                    .with_graceful_shutdown(async move {
                        let _ = stopped.changed().await;
                    })
                    .into_future(),
            )
        }
    };
    tokio::pin!(server);
    let mut refresh = tokio::time::interval(REFRESH_INTERVAL);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    refresh.tick().await;
    loop {
        tokio::select! {
            result = &mut server => return result.map_err(Into::into),
            result = &mut shutdown => { result?; break; },
            _ = refresh.tick() => {
                // Finish discovery before accepting it. Failed refreshes never
                // change membership or extend the last good snapshot's lease.
                let result = provider.refresh(source.as_ref(), credentials_file.as_deref());
                tokio::select! {
                    result = &mut server => return result.map_err(Into::into),
                    result = &mut shutdown => { result?; break; },
                    result = result => {
                        if result.is_err() {
                            tracing::warn!("endpoint refresh failed; retaining snapshot until expiry");
                        }
                    }
                }
            }
        }
    }
    let _ = stop.send(true);
    tokio::time::timeout(Duration::from_secs(10), server).await??;
    Ok(())
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
