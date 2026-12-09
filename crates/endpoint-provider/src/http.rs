// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Backend-independent discovery and Redfish session service.

use crate::{
    BasicAuthCredentials, CredentialStore, EndpointSnapshot, EndpointSource, EndpointSourceError,
};
use crate::{session, wire};

use std::collections::BTreeMap;
use std::future::{Future, IntoFuture};
use std::net::SocketAddr;

use crate::TlsConfig;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use tokio::sync::{Mutex, RwLock};

use wire::{Endpoint, SessionGrant, SessionRequest, Snapshot};

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const SNAPSHOT_TTL: Duration = Duration::from_secs(120);
const SESSION_TIMEOUT: Duration = Duration::from_secs(20);

/// Select whether and where the endpoint API listens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ServerMode {
    /// Do not load provider configuration or open a listener.
    #[default]
    None,
    /// Serve HTTP through this Unix socket (mode 0660).
    Unix(PathBuf),
    /// Serve TCP. Non-loopback addresses require server TLS and a client CA.
    Tcp {
        /// Literal bind address, including its port.
        addr: SocketAddr,
        /// Server TLS and optional client authentication, loaded at startup.
        tls: Option<TlsConfig>,
    },
}

impl ServerMode {
    /// Validate transport policy before opening a listener or contacting a source.
    pub fn validate(&self) -> Result<(), String> {
        if let Self::Tcp { addr, tls } = self {
            if !addr.ip().is_loopback()
                && tls
                    .as_ref()
                    .and_then(|tls| tls.client_ca.as_ref())
                    .is_none()
            {
                return Err(
                    "non-loopback endpoint TCP listeners require TLS and a client CA (mTLS)".into(),
                );
            }
            if let Some(tls) = tls
                && (tls.cert.as_os_str().is_empty()
                    || tls.key.as_os_str().is_empty()
                    || tls
                        .client_ca
                        .as_ref()
                        .is_some_and(|path| path.as_os_str().is_empty()))
            {
                return Err("endpoint TLS certificate paths must not be empty".into());
            }
        }
        Ok(())
    }
}

/// Endpoint-provider settings, independent of CLI parsing.
#[derive(Clone, Debug)]
pub struct Config {
    pub mode: ServerMode,
    /// Skip BMC certificate verification by default; independent of provider TLS.
    pub insecure_tls: bool,
    /// Use HTTPS for BMCs; HTTP is available for local fixtures.
    pub bmc_https: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: ServerMode::None,
            insecure_tls: true,
            bmc_https: true,
        }
    }
}

pub(crate) struct ManagedEndpoint {
    pub(crate) record: Endpoint,
    pub(crate) endpoint: crate::Endpoint,
    pub(crate) credentials: Option<Arc<BasicAuthCredentials>>,
    // Keep the last resolved account for binding identity, but disable grants
    // while its profile cannot be resolved from the current credential file.
    pub(crate) credentials_available: bool,
    pub(crate) active: Arc<AtomicBool>,
    pub(crate) session: Arc<Mutex<session::SessionState>>,
}

struct Registry {
    valid_until: Instant,
    endpoints: BTreeMap<String, Arc<ManagedEndpoint>>,
}

pub(crate) struct Provider {
    registry: RwLock<Registry>,
    pub(crate) hardware: reqwest::Client,
    pub(crate) bmc_https: bool,
}

fn same_credentials(a: Option<&BasicAuthCredentials>, b: Option<&BasicAuthCredentials>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.username == b.username && a.password == b.password,
        (None, None) => true,
        _ => false,
    }
}

pub(crate) fn now() -> Instant {
    Instant::now()
}

pub(crate) type ApiResult<T> = Result<T, StatusCode>;

impl Provider {
    async fn refresh(
        self: &Arc<Self>,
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
        self: &Arc<Self>,
        snapshot: EndpointSnapshot,
        credentials: Option<&CredentialStore>,
    ) -> Result<(), EndpointSourceError> {
        let mut addresses = std::collections::HashSet::new();
        let mut registry = self.registry.write().await;
        let mut endpoints = BTreeMap::new();
        for endpoint in snapshot.iter() {
            let record = Endpoint::new(endpoint, self.bmc_https);
            if endpoint.port == Some(0)
                || endpoints.contains_key(&record.id)
                || addresses.contains(&(endpoint.ip, record.port))
            {
                tracing::warn!(endpoint_id = %record.id, "skipping invalid or duplicate endpoint");
                continue;
            }
            let resolved = credentials.and_then(|store| {
                store.resolve(endpoint.mac, endpoint.credentials_profile.as_deref())
                    .map_err(|error| tracing::warn!(endpoint_id = %record.id, %error, "BMC credentials unavailable"))
                    .ok()
            }).map(Arc::new);
            let previous_binding = registry.endpoints.get(&record.id).filter(|previous| {
                previous.record.ip == record.ip && previous.record.port == record.port
            });
            let credentials_available = resolved.is_some();
            // A transient lookup failure must not revoke a known BMC session.
            // Recovery compares the next resolved account to this last valid one.
            let resolved = resolved.or_else(|| {
                previous_binding
                    .filter(|previous| {
                        previous.endpoint.credentials_profile == endpoint.credentials_profile
                    })
                    .and_then(|previous| previous.credentials.clone())
            });
            let binding = previous_binding.filter(|previous| {
                same_credentials(previous.credentials.as_deref(), resolved.as_deref())
            });
            let previous = binding.filter(|previous| {
                previous.record == record
                    && previous.credentials_available == credentials_available
                    && previous.endpoint.credentials_profile == endpoint.credentials_profile
            });
            let endpoint = previous.cloned().unwrap_or_else(|| {
                let mut endpoint = endpoint.clone();
                endpoint.port = Some(record.port);
                Arc::new(ManagedEndpoint {
                    record: record.clone(),
                    endpoint,
                    credentials: resolved,
                    credentials_available,
                    active: binding
                        .map(|previous| previous.active.clone())
                        .unwrap_or_else(|| Arc::new(AtomicBool::new(true))),
                    session: binding
                        .map(|previous| previous.session.clone())
                        .unwrap_or_default(),
                })
            });
            addresses.insert((record.ip, record.port));
            endpoints.insert(record.id, endpoint);
        }
        for (id, old) in &registry.endpoints {
            if !endpoints
                .get(id)
                .is_some_and(|new| Arc::ptr_eq(&old.session, &new.session))
            {
                old.active.store(false, Ordering::Release);
                let provider = self.clone();
                let old = old.clone();
                tokio::spawn(async move {
                    provider.retire_session(&old).await;
                });
            }
        }
        registry.endpoints = endpoints;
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
    // The worker must finish a BMC login even if its HTTP caller disconnects
    // or the wait times out, so a created session is cached or cleaned up.
    let worker_provider = provider.clone();
    let worker_endpoint = endpoint.clone();
    let worker = tokio::spawn(async move {
        worker_provider
            .session(
                &worker_endpoint,
                valid_until,
                request.rejected_token.as_deref(),
            )
            .await
    });
    let grant = tokio::time::timeout(SESSION_TIMEOUT, worker)
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        .map_err(|_| StatusCode::BAD_GATEWAY)??;
    if !endpoint.active.load(Ordering::Acquire) || valid_until <= now() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok((private_headers(), Json(grant)))
}

/// Serve discovery and session grants until the caller requests shutdown.
///
/// The caller owns source configuration and process signals. Credentials are
/// reloaded at each refresh. Disabled mode performs no discovery or file I/O.
pub async fn serve(
    source: Arc<dyn EndpointSource>,
    credentials_file: Option<PathBuf>,
    config: Config,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), EndpointSourceError> {
    config.mode.validate()?;
    if config.mode == ServerMode::None {
        return Ok(());
    }
    // Load TLS before discovery so invalid material fails startup immediately.
    let tls = match &config.mode {
        ServerMode::Tcp { tls: Some(tls), .. } => Some(tls.load().await?),
        _ => None,
    };
    let hardware = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .danger_accept_invalid_certs(config.insecure_tls)
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(10))
        .build()?;
    let provider = Arc::new(Provider {
        registry: RwLock::new(Registry {
            valid_until: now(),
            endpoints: BTreeMap::new(),
        }),
        hardware,
        bmc_https: config.bmc_https,
    });
    tokio::pin!(shutdown);
    tokio::select! {
        biased;
        result = &mut shutdown => { result?; return Ok(()); },
        result = provider.refresh(source.as_ref(), credentials_file.as_deref()) => result?,
    }
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let (server, _socket): (crate::transport::ServerFuture, Option<SocketFile>) = match config.mode
    {
        ServerMode::Unix(path) => {
            let listener = bind_socket(&path).await?;
            let socket = SocketFile::new(path)?;
            tracing::info!("endpoint provider listening on Unix socket");
            let server = axum::serve(listener, provider.clone().router())
                .with_graceful_shutdown(async move {
                    let _ = stopped.changed().await;
                })
                .into_future();
            (Box::pin(server), Some(socket))
        }
        ServerMode::Tcp { addr, .. } => {
            let listener = std::net::TcpListener::bind(addr)?;
            listener.set_nonblocking(true)?;
            tracing::info!(address = %listener.local_addr()?, "endpoint provider listening on TCP");
            (
                Box::pin(crate::transport::serve_tcp(
                    listener,
                    tls,
                    provider.clone().router(),
                    stopped,
                )),
                None,
            )
        }
        ServerMode::None => unreachable!("disabled serving returned before discovery"),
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
                // change membership or extend the last good snapshot's deadline.
                let result = provider.refresh(source.as_ref(), credentials_file.as_deref());
                tokio::select! {
                    result = &mut server => return result.map_err(Into::into),
                    result = &mut shutdown => { result?; break; },
                    result = result => {
                        if let Err(error) = result {
                            tracing::warn!(%error, "endpoint refresh failed; retaining snapshot until expiry");
                        }
                    }
                }
            }
        }
    }
    let _ = stop.send(true);
    match tokio::time::timeout(Duration::from_secs(10), server).await {
        Ok(result) => result?,
        Err(_) => {
            tracing::warn!("endpoint server shutdown timed out; closing remaining connections")
        }
    }
    Ok(())
}

// Do not unlink a live listener, regular file, or symlink at the configured path.
async fn bind_socket(path: &std::path::Path) -> io::Result<tokio::net::UnixListener> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_socket() => {
            match tokio::net::UnixStream::connect(path).await {
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                    tokio::fs::remove_file(path).await?
                }
                Err(error) => return Err(error),
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        "endpoint socket is already listening",
                    ));
                }
            }
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "endpoint socket path is not a socket",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = tokio::net::UnixListener::bind(path)?;
    if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660)) {
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    Ok(listener)
}

struct SocketFile {
    path: PathBuf,
    device: u64,
    inode: u64,
}

impl SocketFile {
    fn new(path: PathBuf) -> io::Result<Self> {
        let metadata = std::fs::symlink_metadata(&path)?;
        Ok(Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        if let Ok(metadata) = std::fs::symlink_metadata(&self.path)
            && metadata.file_type().is_socket()
            && metadata.dev() == self.device
            && metadata.ino() == self.inode
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
