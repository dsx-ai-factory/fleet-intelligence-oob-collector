// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Backend-independent discovery and Redfish session service.

use crate::{BasicAuthCredentials, RuntimeTargets, TargetSourceError};
use crate::{SessionClient, session, wire};

use std::collections::BTreeMap;
use std::future::{Future, IntoFuture};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::routing::{get, post};
use axum::{Json, Router};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use tokio::sync::{Mutex, RwLock};

use wire::{SessionGrant, SessionRequest, Snapshot, Target};

const SESSION_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_CONCURRENT_LOGOUTS: usize = 32;

#[derive(Clone)]
pub(crate) struct ManagedTarget {
    pub(crate) record: Target,
    pub(crate) profile: Option<String>,
    pub(crate) mac: mac_address::MacAddress,
    pub(crate) file: Option<PathBuf>,
    pub(super) login: Arc<session::LoginGate>,
    pub(super) hardware: Arc<dyn SessionClient>,
    available: bool,
    credentials: Option<Arc<BasicAuthCredentials>>,
    pub(crate) session: Arc<Mutex<session::SessionState>>,
}

type Targets = BTreeMap<String, Arc<ManagedTarget>>;

type ClientFactory = dyn Fn(&str) -> Option<Arc<dyn SessionClient>> + Send + Sync;

/// Current HTTP snapshot and the sessions associated with its BMCs.
pub struct Provider {
    // None means unavailable. Some(empty) is authoritative discovery.
    targets: RwLock<Option<Targets>>,
    logout_slots: tokio::sync::Semaphore,
    factory: Box<ClientFactory>,
}

pub(crate) type ApiResult<T> = Result<T, StatusCode>;

impl Provider {
    /// Apply the BMC forward proxy and restrict session traffic to HTTPS.
    pub fn client_builder() -> Result<reqwest::ClientBuilder, http_proxy::ProxyConfigError> {
        Ok(http_proxy::client_builder(http_proxy::ProxyScope::Bmc)?
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10)))
    }

    /// Bind a dedicated client to each target ID for the lifetime of its sessions.
    pub fn new(
        factory: impl Fn(&str) -> Option<Arc<dyn SessionClient>> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            targets: RwLock::default(),
            logout_slots: tokio::sync::Semaphore::new(MAX_CONCURRENT_LOGOUTS),
            factory: Box::new(factory),
        })
    }

    /// Publish a validated discovery result. Only an unchanged connection and
    /// account can reuse a session, including any login already in progress.
    pub async fn publish(self: &Arc<Self>, snapshot: &RuntimeTargets) -> io::Result<()> {
        // Bind before replacing the snapshot so failed admission preserves the old one.
        let clients = snapshot
            .targets()
            .iter()
            .map(|target| {
                (self.factory)(&target.id().to_string())
                    .ok_or_else(|| io::Error::other("missing BMC session client"))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let credentials = snapshot.credentials();
        let mut registry = self.targets.write().await;
        let mut previous = registry.take().unwrap_or_default();
        let mut next = Targets::new();
        let file = credentials.map(|store| store.path.clone());
        for (target, hardware) in snapshot.targets().iter().zip(clients) {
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
            let login = prior.map(|old| old.login.clone()).unwrap_or_default();
            let session = if let Some(old) = prior.filter(|old| {
                old.credentials == credentials && old.file == file && old.profile == profile
            }) {
                let session = old.session.clone();
                previous.remove(&record.id);
                session
            } else {
                Arc::default()
            };
            next.insert(
                record.id.clone(),
                Arc::new(ManagedTarget {
                    hardware,
                    record,
                    file: file.clone(),
                    mac: target.id(),
                    login,
                    profile,
                    available,
                    credentials,
                    session,
                }),
            );
        }
        *registry = Some(next);
        drop(registry);
        if !previous.is_empty() {
            let provider = self.clone();
            tokio::spawn(async move { provider.retire(previous).await });
        }
        Ok(())
    }

    async fn retire_all(self: &Arc<Self>) {
        // Release the registry lock before waiting for any login workers.
        let targets = self.targets.write().await.take();
        if let Some(targets) = targets {
            self.retire(targets).await;
        }
    }

    async fn retire(self: &Arc<Self>, targets: Targets) {
        // Avoid opening a connection per BMC at once on large fleets.
        let mut targets = targets.into_values();
        let mut cleanup = tokio::task::JoinSet::new();
        loop {
            for target in targets
                .by_ref()
                .take(MAX_CONCURRENT_LOGOUTS - cleanup.len())
            {
                let provider = self.clone();
                cleanup.spawn(async move {
                    let _slot = provider
                        .logout_slots
                        .acquire()
                        .await
                        .expect("logout semaphore stays open");
                    provider.retire_session(&target).await
                });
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
        self.targets
            .read()
            .await
            .as_ref()
            .and_then(|targets| targets.get(&target.record.id))
            .is_some_and(|current| {
                current.available && Arc::ptr_eq(&current.session, &target.session)
            })
    }

    // Record the account used for the POST under the same lock as publish.
    // A file rotation between discoveries can change it even on the first login.
    pub(super) async fn bind_login(
        &self,
        target: &Arc<ManagedTarget>,
        account: Arc<BasicAuthCredentials>,
    ) -> ApiResult<()> {
        let mut registry = self.targets.write().await;
        let current = registry
            .as_mut()
            .and_then(|targets| targets.get_mut(&target.record.id))
            .filter(|current| current.available && Arc::ptr_eq(&current.session, &target.session))
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        if current.credentials.as_ref() != Some(&account) {
            // A newer publication won the race with the credential read.
            if !Arc::ptr_eq(current, target) {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            Arc::make_mut(current).credentials = Some(account);
        }
        Ok(())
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
    let targets = provider
        .targets
        .read()
        .await
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .values()
        .map(|entry| entry.record.clone())
        .collect();
    Ok((private_headers(), Json(Snapshot { targets })))
}

async fn get_session(
    State(provider): State<Arc<Provider>>,
    Path(id): Path<String>,
    Json(request): Json<SessionRequest>,
) -> ApiResult<(HeaderMap, Json<SessionGrant>)> {
    let target = provider
        .targets
        .read()
        .await
        .as_ref()
        .ok_or(StatusCode::SERVICE_UNAVAILABLE)?
        .get(&id)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)?;
    if let Some(expected) = request.expected_bmc
        && expected != target.record.bmc
    {
        return Err(StatusCode::CONFLICT);
    }
    let grant = tokio::time::timeout(
        SESSION_TIMEOUT,
        provider.session(&target, request.rejected_token.as_deref()),
    )
    .await
    .map_err(|_| StatusCode::GATEWAY_TIMEOUT)??;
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
        let completed = tokio::select! {
            result = &mut server => Some(result),
            () = shutdown => None,
        };
        let _ = stop.send(true);
        // Share one deadline between HTTP drain and best-effort BMC logout.
        let drain = async {
            if let Some(result) = completed {
                self.retire_all().await;
                return result;
            }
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
