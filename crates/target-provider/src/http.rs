// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Backend-independent discovery and Redfish session service.

use crate::{
    BasicAuthCredentials, CredentialStore, TargetSnapshot, TargetSource, TargetSourceError,
};
use crate::{session, wire};

use std::collections::BTreeMap;
use std::future::{Future, IntoFuture};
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

use wire::{SessionGrant, SessionRequest, Snapshot, Target};

const REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const SNAPSHOT_TTL: Duration = Duration::from_secs(120);
const SESSION_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_CONCURRENT_LOGOUTS: usize = 32;

/// Select whether and where the target API listens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ServerMode {
    /// Do not load provider configuration or open a listener.
    #[default]
    None,
    /// Serve HTTP through this Unix socket (mode 0660).
    Unix(PathBuf),
}

/// Target-provider settings, independent of CLI parsing.
#[derive(Clone, Debug)]
pub struct Config {
    pub mode: ServerMode,
    /// Skip BMC certificate verification for session requests.
    pub insecure_tls: bool,
    /// Use HTTPS for BMCs; HTTP is available for local fixtures.
    pub bmc_https: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            mode: ServerMode::None,
            insecure_tls: false,
            bmc_https: true,
        }
    }
}

pub(crate) struct ManagedTarget {
    pub(crate) record: Target,
    pub(crate) discovered: crate::Target,
    pub(crate) credentials: Option<Arc<BasicAuthCredentials>>,
    // Keep the last resolved account for binding identity, but disable grants
    // while its profile cannot be resolved from the current credential file.
    // Shared by every object of one binding so in-flight requests see changes.
    pub(crate) credentials_available: Arc<AtomicBool>,
    pub(crate) active: Arc<AtomicBool>,
    pub(crate) session: Arc<Mutex<session::SessionState>>,
}

struct Registry {
    valid_until: Instant,
    targets: BTreeMap<String, Arc<ManagedTarget>>,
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
        source: &dyn TargetSource,
        path: Option<&std::path::Path>,
    ) -> Result<(), TargetSourceError> {
        let targets = source.discover().await?;
        let credentials = match path {
            Some(path) if !targets.is_empty() => Some(CredentialStore::load_async(path).await?),
            _ => None,
        };
        self.accept(targets, credentials.as_ref()).await
    }

    async fn accept(
        self: &Arc<Self>,
        snapshot: TargetSnapshot,
        credentials: Option<&CredentialStore>,
    ) -> Result<(), TargetSourceError> {
        let mut addresses = std::collections::HashSet::new();
        let mut registry = self.registry.write().await;
        let mut targets = BTreeMap::new();
        for target in snapshot.iter() {
            let record = Target::new(target, self.bmc_https);
            if target.bmc.port == Some(0)
                || targets.contains_key(&record.id)
                || addresses.contains(&(target.bmc.ip, record.bmc.port))
            {
                tracing::warn!(target_id = %record.id, "skipping invalid or duplicate target");
                continue;
            }
            let resolved = credentials.and_then(|store| {
                store.resolve(target.bmc.mac, target.bmc.credentials_profile.as_deref())
                    .map_err(|error| tracing::warn!(target_id = %record.id, %error, "BMC credentials unavailable"))
                    .ok()
            }).map(Arc::new);
            let previous_binding = registry.targets.get(&record.id).filter(|previous| {
                previous.record.bmc.ip == record.bmc.ip
                    && previous.record.bmc.port == record.bmc.port
            });
            let credentials_available = resolved.is_some();
            // A transient lookup failure must not revoke a known BMC session.
            // Recovery compares the next resolved account to this last valid one.
            let resolved = resolved.or_else(|| {
                previous_binding
                    .filter(|previous| {
                        previous.discovered.bmc.credentials_profile
                            == target.bmc.credentials_profile
                    })
                    .and_then(|previous| previous.credentials.clone())
            });
            let binding = previous_binding.filter(|previous| {
                same_credentials(previous.credentials.as_deref(), resolved.as_deref())
            });
            let previous = binding.filter(|previous| {
                previous.record == record
                    && previous.credentials_available.load(Ordering::Acquire)
                        == credentials_available
                    && previous.discovered.bmc.credentials_profile == target.bmc.credentials_profile
            });
            let target = previous.cloned().unwrap_or_else(|| {
                let mut target = target.clone();
                target.bmc.port = Some(record.bmc.port);
                Arc::new(ManagedTarget {
                    record: record.clone(),
                    discovered: target,
                    credentials: resolved,
                    credentials_available: binding
                        .map(|previous| previous.credentials_available.clone())
                        .unwrap_or_default(),
                    active: binding
                        .map(|previous| previous.active.clone())
                        .unwrap_or_else(|| Arc::new(AtomicBool::new(true))),
                    session: binding
                        .map(|previous| previous.session.clone())
                        .unwrap_or_default(),
                })
            });
            target
                .credentials_available
                .store(credentials_available, Ordering::Release);
            addresses.insert((record.bmc.ip, record.bmc.port));
            targets.insert(record.id, target);
        }
        for (id, old) in &registry.targets {
            if !targets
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
        registry.targets = targets;
        registry.valid_until = now() + SNAPSHOT_TTL;
        Ok(())
    }

    async fn retire_all(self: &Arc<Self>) {
        // Invalidate every binding before waiting for logins. Login workers
        // hold the session lock while rechecking the registry before a grant.
        let targets = {
            let mut registry = self.registry.write().await;
            registry.valid_until = now();
            for target in registry.targets.values() {
                target.active.store(false, Ordering::Release);
            }
            std::mem::take(&mut registry.targets)
        };

        // Avoid opening a connection per BMC at once on large fleets.
        let mut targets = targets.into_values();
        let mut cleanup = tokio::task::JoinSet::new();
        loop {
            for target in targets
                .by_ref()
                .take(MAX_CONCURRENT_LOGOUTS - cleanup.len())
            {
                let provider = self.clone();
                cleanup.spawn(async move { provider.retire_session(&target).await });
            }
            let Some(result) = cleanup.join_next().await else {
                break;
            };
            if let Err(error) = result {
                tracing::warn!(%error, "BMC session cleanup task failed");
            }
        }
    }

    /// Whether a binding may issue tokens now: still live, with resolvable
    /// credentials, under the current (not a captured) snapshot deadline.
    pub(crate) async fn grantable(&self, target: &ManagedTarget) -> bool {
        let registry = self.registry.read().await;
        registry.valid_until > now()
            && target.active.load(Ordering::Acquire)
            && target.credentials_available.load(Ordering::Acquire)
    }

    fn router(self: Arc<Self>) -> Router {
        Router::new()
            .route("/v1/targets", get(list_targets))
            .route("/v1/targets/{id}/bmc/token", post(get_session))
            .layer(DefaultBodyLimit::max(4096))
            .with_state(self)
    }
}

fn private_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers
}

async fn list_targets(
    State(provider): State<Arc<Provider>>,
) -> ApiResult<(HeaderMap, Json<Snapshot>)> {
    let registry = provider.registry.read().await;
    if registry.valid_until <= now() {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok((
        private_headers(),
        Json(Snapshot {
            targets: registry
                .targets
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
    let target = {
        let registry = provider.registry.read().await;
        if registry.valid_until <= now() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        registry
            .targets
            .get(&id)
            .cloned()
            .ok_or(StatusCode::NOT_FOUND)?
    };
    if let Some(expected) = request.expected_bmc
        && expected != target.record.bmc
    {
        return Err(StatusCode::CONFLICT);
    }
    // The worker must finish a BMC login even if its HTTP caller disconnects
    // or the wait times out, so a created session is cached or cleaned up.
    let worker_provider = provider.clone();
    let worker_target = target.clone();
    let worker = tokio::spawn(async move {
        worker_provider
            .session(&worker_target, request.rejected_token.as_deref())
            .await
    });
    let grant = tokio::time::timeout(SESSION_TIMEOUT, worker)
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?
        .map_err(|_| StatusCode::BAD_GATEWAY)??;
    if !provider.grantable(&target).await {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    Ok((private_headers(), Json(grant)))
}

/// Serve discovery and session grants until the caller requests shutdown.
///
/// The caller owns source configuration and process signals. Credentials are
/// reloaded at each refresh. Disabled mode performs no discovery or file I/O.
pub async fn serve(
    source: Arc<dyn TargetSource>,
    credentials_file: Option<PathBuf>,
    config: Config,
    shutdown: impl Future<Output = io::Result<()>>,
) -> Result<(), TargetSourceError> {
    let ServerMode::Unix(path) = config.mode else {
        return Ok(());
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
            targets: BTreeMap::new(),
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
    let listener = bind_socket(&path).await?;
    let _socket = SocketFile::new(path)?;
    tracing::info!("target provider listening on Unix socket");
    let server = axum::serve(listener, provider.clone().router())
        .with_graceful_shutdown(async move {
            let _ = stopped.changed().await;
        })
        .into_future();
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
                            tracing::warn!(%error, "target refresh failed; retaining snapshot until expiry");
                        }
                    }
                }
            }
        }
    }
    let _ = stop.send(true);
    // Share one deadline between HTTP drain and best-effort BMC logout.
    let drain = async {
        let ((), result) = tokio::join!(biased; provider.retire_all(), server);
        result
    };
    match tokio::time::timeout(Duration::from_secs(10), drain).await {
        Ok(result) => result?,
        Err(_) => {
            tracing::warn!(
                "target server shutdown timed out while draining requests or retiring BMC sessions"
            )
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
                        "target socket is already listening",
                    ));
                }
            }
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "target socket path is not a socket",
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
