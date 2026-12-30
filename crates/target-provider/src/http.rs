// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Backend-independent discovery and Redfish session service.

use crate::{BasicAuthCredentials, CredentialStore, TargetSourceError};
use crate::{session, wire};

use std::collections::BTreeMap;
use std::future::{Future, IntoFuture};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use tokio::sync::{Mutex, RwLock};

use wire::{SessionGrant, SessionRequest, Snapshot, Target};

const SNAPSHOT_TTL: Duration = Duration::from_secs(120);
const SESSION_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_CONCURRENT_LOGOUTS: usize = 32;

pub(crate) struct ManagedTarget {
    pub(crate) record: Target,
    profile: Option<String>,
    available: bool,
    pub(crate) credentials: Option<Arc<BasicAuthCredentials>>,
    pub(crate) session: Arc<Mutex<session::SessionState>>,
}

struct Registry {
    valid_until: Instant,
    targets: BTreeMap<String, Arc<ManagedTarget>>,
}

/// Current HTTP snapshot and the sessions associated with its BMCs.
pub struct Provider {
    registry: RwLock<Registry>,
    pub(crate) hardware: reqwest::Client,
}

pub(crate) type ApiResult<T> = Result<T, StatusCode>;

impl Provider {
    /// Supply a dedicated BMC client with redirects and ambient proxies disabled.
    pub fn new(hardware: reqwest::Client) -> Arc<Self> {
        Arc::new(Self {
            registry: RwLock::new(Registry {
                valid_until: Instant::now(),
                targets: BTreeMap::new(),
            }),
            hardware,
        })
    }

    /// Publish a validated discovery result. Only an unchanged connection and
    /// account can reuse a session, including any login already in progress.
    pub async fn publish(
        self: &Arc<Self>,
        snapshot: &[crate::Target],
        credentials: Option<&CredentialStore>,
    ) {
        let mut registry = self.registry.write().await;
        let mut previous = std::mem::take(&mut registry.targets);
        for target in snapshot {
            let record = Target::new(target);
            let profile = target.bmc.credentials_profile.clone();
            let resolved = credentials.and_then(|store| {
                store.resolve(target.id(), profile.as_deref())
                    .map_err(|error| tracing::warn!(target_id = %record.id, %error, "BMC credentials unavailable"))
                    .ok()
                    .map(Arc::new)
            });
            let available = resolved.is_some();
            let prior = previous
                .get(&record.id)
                .filter(|old| old.record.bmc == record.bmc);
            // Keep the session through a temporary profile outage, but block
            // grants until the same account resolves again.
            let credentials = resolved.or_else(|| {
                prior
                    .filter(|old| old.profile == profile)
                    .and_then(|old| old.credentials.clone())
            });
            let session = if let Some(old) = prior.filter(|old| old.credentials == credentials) {
                let session = old.session.clone();
                previous.remove(&record.id);
                session
            } else {
                Arc::default()
            };
            registry.targets.insert(
                record.id.clone(),
                Arc::new(ManagedTarget {
                    record,
                    profile,
                    available,
                    credentials,
                    session,
                }),
            );
        }
        registry.valid_until = Instant::now() + SNAPSHOT_TTL;
        drop(registry);
        for old in previous.into_values() {
            let provider = self.clone();
            tokio::spawn(async move { provider.retire_session(&old).await });
        }
    }

    async fn retire_all(self: &Arc<Self>) {
        // Invalidate every binding before waiting for logins. Login workers
        // hold the session lock while rechecking the registry before a grant.
        let targets = {
            let mut registry = self.registry.write().await;
            registry.valid_until = Instant::now();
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

    // The session Arc identifies one continuous connection/account lifetime.
    pub(crate) async fn grantable(&self, target: &ManagedTarget) -> bool {
        let registry = self.registry.read().await;
        registry.valid_until > Instant::now()
            && registry
                .targets
                .get(&target.record.id)
                .is_some_and(|current| {
                    current.available && Arc::ptr_eq(&current.session, &target.session)
                })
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
    if registry.valid_until <= Instant::now() {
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
        if registry.valid_until <= Instant::now() {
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

impl Provider {
    /// Serve the latest published targets until shutdown.
    pub async fn serve(
        self: Arc<Self>,
        path: PathBuf,
        shutdown: impl Future<Output = ()>,
    ) -> Result<(), TargetSourceError> {
        let (stop, mut stopped) = tokio::sync::watch::channel(false);
        let listener = bind_socket(&path).await?;
        let _socket = SocketFile::new(path)?;
        tracing::info!("target provider listening on Unix socket");
        let server = axum::serve(listener, self.clone().router())
            .with_graceful_shutdown(async move {
                let _ = stopped.changed().await;
            })
            .into_future();
        tokio::pin!(server);
        tokio::select! {
            result = &mut server => return result.map_err(Into::into),
            () = shutdown => {}
        }
        let _ = stop.send(true);
        // Share one deadline between HTTP drain and best-effort BMC logout.
        let drain = async {
            let ((), result) = tokio::join!(biased; self.retire_all(), server);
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
