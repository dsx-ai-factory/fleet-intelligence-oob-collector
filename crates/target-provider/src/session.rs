// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{HeaderValue, StatusCode};
use serde_json::json;
use tokio::sync::{Mutex, Semaphore};
use url::Url;

use super::http::{ApiResult, ManagedTarget, Provider};
use super::wire::SessionGrant;
use crate::{BasicAuthCredentials, CredentialStore};

const SESSIONS: &str = "/redfish/v1/SessionService/Sessions";
const BACKOFF: Duration = Duration::from_secs(60);

enum LoginBlock {
    Rejected(Arc<BasicAuthCredentials>),
    UnusableLocation,
}

enum CreateError {
    Request(StatusCode),
    UnusableLocation,
}

impl From<StatusCode> for CreateError {
    fn from(status: StatusCode) -> Self {
        Self::Request(status)
    }
}

// Admission and login blocks follow the endpoint across account changes.
// Cached tokens and retry deadlines belong to just one account.
pub(super) struct LoginGate {
    pub(super) slots: Semaphore,
    block: Arc<Mutex<Option<LoginBlock>>>,
}

impl Default for LoginGate {
    fn default() -> Self {
        Self {
            slots: Semaphore::new(32),
            block: Arc::default(),
        }
    }
}

#[derive(Default)]
pub(super) struct SessionState {
    cached: Option<CachedSession>,
    retry_after: Option<Instant>,
}

struct CachedSession {
    token: HeaderValue,
    location: Url,
    last_check: Option<(Instant, ApiResult<bool>)>,
}

impl CachedSession {
    fn grant(&self) -> SessionGrant {
        SessionGrant {
            kind: "session",
            token: self
                .token
                .to_str()
                .expect("validated at creation")
                .to_owned(),
        }
    }
}

impl Provider {
    pub(super) async fn session(
        self: &Arc<Self>,
        target: &Arc<ManagedTarget>,
        rejected: Option<&str>,
    ) -> ApiResult<SessionGrant> {
        let _slot = target
            .login
            .slots
            .try_acquire()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let started = Instant::now();
        let mut state = target.session.clone().lock_owned().await;
        if !self.grantable(target).await {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let replacing = state.cached.is_some();
        if let Some(cached) = &mut state.cached {
            if rejected.map(str::as_bytes) != Some(cached.token.as_bytes()) {
                return Ok(cached.grant());
            }
            // Only callers already waiting for this check share its outcome.
            let valid = match cached.last_check {
                Some((finished, result)) if finished >= started => result,
                _ => {
                    let result = self.session_works(target, cached).await;
                    cached.last_check = Some((Instant::now(), result));
                    result
                }
            };
            if valid? {
                return Ok(cached.grant());
            }
            state.cached = None;
        }
        // The deadline limits new logins, never use of a valid cached session.
        if state
            .retry_after
            .is_some_and(|deadline| deadline > Instant::now())
        {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let mut block = target.login.block.clone().lock_owned().await;
        if matches!(*block, Some(LoginBlock::UnusableLocation)) {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let file = target
            .file
            .as_deref()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let credentials = CredentialStore::load_async(file).await
            .and_then(|store| store.resolve(target.mac, target.profile.as_deref()))
            .map_err(|_| {
                tracing::warn!(target_id = %target.record.id, "BMC credentials unavailable for login");
                StatusCode::SERVICE_UNAVAILABLE
            })?;
        if matches!(&*block, Some(LoginBlock::Rejected(account)) if **account == credentials) {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let credentials = Arc::new(credentials);
        self.bind_login(target, credentials.clone()).await?;

        // Only a POST can create a session that needs cleanup after cancellation.
        // Both locks are held before spawning, so no detached waiters accumulate.
        let provider = self.clone();
        let target = target.clone();
        tokio::spawn(async move {
            state.retry_after = Some(Instant::now() + BACKOFF);
            let session = match provider.create(&target, &credentials).await {
                Ok(session) => session,
                Err(CreateError::UnusableLocation) => {
                    *block = Some(LoginBlock::UnusableLocation);
                    tracing::warn!(target_id = %target.record.id,
                        "BMC session has no safe Location for logout; further logins blocked until the endpoint is removed or the collector restarts");
                    return Err(StatusCode::BAD_GATEWAY);
                }
                Err(CreateError::Request(status)) => {
                    if status == StatusCode::UNAUTHORIZED {
                        *block = Some(LoginBlock::Rejected(credentials));
                        state.retry_after = None;
                    }
                    tracing::warn!(target_id = %target.record.id, %status, "BMC session creation failed");
                    return Err(StatusCode::BAD_GATEWAY);
                }
            };
            *block = None;
            drop(block);
            if !provider.grantable(&target).await {
                provider.delete_session(&target, session).await;
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            if !replacing {
                state.retry_after = None;
            }
            let grant = session.grant();
            state.cached = Some(session);
            Ok(grant)
        }).await.map_err(|_| StatusCode::BAD_GATEWAY)?
    }

    pub(super) async fn retire_session(&self, target: &ManagedTarget) {
        let mut state = target.session.lock().await;
        if let Some(session) = state.cached.take() {
            self.delete_session(target, session).await;
        }
    }

    async fn session_works(
        &self,
        target: &ManagedTarget,
        session: &CachedSession,
    ) -> ApiResult<bool> {
        let response = self
            .hardware
            .get(session.location.clone())
            .header("X-Auth-Token", session.token.clone())
            .header("Cache-Control", "no-cache, no-store")
            .send()
            .await
            .map_err(|_| {
                tracing::warn!(target_id = %target.record.id, "BMC session check failed");
                StatusCode::BAD_GATEWAY
            })?;
        match response.status() {
            status if status.is_success() => Ok(true),
            StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND | StatusCode::GONE => Ok(false),
            status => {
                tracing::warn!(target_id = %target.record.id, %status, "BMC session check inconclusive");
                Err(StatusCode::BAD_GATEWAY)
            }
        }
    }

    async fn create(
        &self,
        target: &ManagedTarget,
        credentials: &BasicAuthCredentials,
    ) -> Result<CachedSession, CreateError> {
        // Only the in-crate Redfish fixtures use plain HTTP.
        let scheme = if cfg!(test) { "http" } else { "https" };
        let bmc = &target.record.bmc;
        let address = SocketAddr::new(bmc.ip, bmc.port);
        let origin =
            Url::parse(&format!("{scheme}://{address}/")).map_err(|_| StatusCode::BAD_GATEWAY)?;
        let response = self
            .hardware
            .post(origin.join(SESSIONS).map_err(|_| StatusCode::BAD_GATEWAY)?)
            .json(&json!({"UserName": credentials.username, "Password": credentials.password}))
            .send()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let status = response.status();
        if !status.is_success() {
            return Err(status.into());
        }
        // Only successful responses can have created a session. Never send
        // Basic Auth to clean up a rejected login.
        let location = response
            .headers()
            .get("Location")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| session_location(&origin, value));
        let token = response
            .headers()
            .get("X-Auth-Token")
            .filter(|value| !value.is_empty() && value.to_str().is_ok())
            .cloned();
        // A successful login without a safe logout URI may have consumed a
        // session slot. A timed retry could consume another slot every minute.
        let Some(location) = location else {
            if status == StatusCode::CREATED || token.is_some() {
                return Err(CreateError::UnusableLocation);
            }
            return Err(StatusCode::BAD_GATEWAY.into());
        };
        if status != StatusCode::CREATED || token.is_none() {
            let request = self.hardware.delete(location);
            let request = match token {
                Some(token) => request.header("X-Auth-Token", token),
                None => request.basic_auth(&credentials.username, Some(&credentials.password)),
            };
            self.send_delete(target, request).await;
            return Err(StatusCode::BAD_GATEWAY.into());
        }
        let mut token = token.ok_or(StatusCode::BAD_GATEWAY)?;
        token.set_sensitive(true);
        Ok(CachedSession {
            token,
            last_check: None,
            location,
        })
    }

    async fn delete_session(&self, target: &ManagedTarget, session: CachedSession) {
        let request = self
            .hardware
            .delete(session.location)
            .header("X-Auth-Token", session.token);
        self.send_delete(target, request).await;
    }

    async fn send_delete(&self, target: &ManagedTarget, request: reqwest::RequestBuilder) {
        match request.send().await {
            Ok(response)
                if response.status().is_success()
                    || matches!(response.status(), StatusCode::NOT_FOUND | StatusCode::GONE) => {}
            Ok(response) => {
                tracing::warn!(target_id = %target.record.id, status = %response.status(), "BMC refused session cleanup");
            }
            Err(_) => {
                tracing::warn!(target_id = %target.record.id, "BMC session cleanup failed");
            }
        }
    }
}

fn session_location(origin: &Url, value: &str) -> Option<Url> {
    let url = origin.join(value).ok()?;
    let path = url.path().trim_end_matches('/');
    let id = path.strip_prefix(&format!("{SESSIONS}/"))?;
    (url.origin() == origin.origin()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && !id.is_empty()
        && !id.contains('/')
        && !id.contains('%'))
    .then_some(url)
}

#[cfg(test)]
impl SessionState {
    pub(super) fn expire_backoff(&mut self) -> Duration {
        let remaining = self
            .retry_after
            .expect("backoff is set")
            .saturating_duration_since(Instant::now());
        self.retry_after = Some(Instant::now());
        remaining
    }
}
