// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use axum::http::{HeaderValue, StatusCode};
use serde_json::json;
use url::Url;

use super::http::{ApiResult, ManagedTarget, Provider};
use super::wire::SessionGrant;
use crate::{BasicAuthCredentials, CredentialStore};

const SESSIONS: &str = "/redfish/v1/SessionService/Sessions";
const BACKOFF: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct SessionState {
    cached: Option<CachedSession>,
    retry_after: Option<Instant>,
    last_replacement: Option<Instant>,
}

struct CachedSession {
    token: HeaderValue,
    location: Url,
}

impl Provider {
    pub(super) async fn session(
        &self,
        target: &ManagedTarget,
        rejected: Option<&str>,
    ) -> ApiResult<SessionGrant> {
        let mut state = target.session.lock().await;
        if !self.grantable(target).await
            || state
                .retry_after
                .is_some_and(|deadline| deadline > Instant::now())
        {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let replacing = state.cached.as_ref().is_some_and(|session| {
            rejected.is_some_and(|token| token.as_bytes() == session.token.as_bytes())
        });
        if replacing {
            let cached = state.cached.as_ref().ok_or(StatusCode::BAD_GATEWAY)?;
            if !self.session_works(target, cached).await? {
                // A confirmed invalid session no longer needs a DELETE.
                state.cached = None;
                if let Some(last) = state
                    .last_replacement
                    .filter(|last| last.elapsed() < BACKOFF)
                {
                    state.retry_after = Some(last + BACKOFF);
                    return Err(StatusCode::SERVICE_UNAVAILABLE);
                }
                state.last_replacement = Some(Instant::now());
            }
        }
        if state.cached.is_none() {
            let mut rejected_login = target.rejected_login.lock().await;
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
            if rejected_login.as_ref() == Some(&credentials) || !self.grantable(target).await {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            // Uncertain POST results back off. A rejected account stays blocked
            // until a newly resolved username or password can be used.
            state.retry_after = Some(Instant::now() + BACKOFF);
            let session = self.create(target, &credentials).await.map_err(|status| {
                if status == StatusCode::UNAUTHORIZED {
                    *rejected_login = Some(credentials);
                    state.retry_after = None;
                }
                tracing::warn!(target_id = %target.record.id, %status, "BMC session creation failed");
                StatusCode::BAD_GATEWAY
            })?;
            *rejected_login = None;
            drop(rejected_login);
            if !self.grantable(target).await {
                self.delete_session(target, session).await;
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            state.cached = Some(session);
            state.retry_after = None;
        }
        Ok(SessionGrant {
            kind: "session",
            token: state
                .cached
                .as_ref()
                .ok_or(StatusCode::BAD_GATEWAY)?
                .token
                .to_str()
                .map_err(|_| StatusCode::BAD_GATEWAY)?
                .to_owned(),
        })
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
    ) -> ApiResult<CachedSession> {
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
            return Err(status);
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
        if status != StatusCode::CREATED || token.is_none() || location.is_none() {
            if let Some(location) = location {
                let request = self.hardware.delete(location);
                let request = match token {
                    Some(token) => request.header("X-Auth-Token", token),
                    None => request.basic_auth(&credentials.username, Some(&credentials.password)),
                };
                self.send_delete(target, request).await;
            }
            return Err(StatusCode::BAD_GATEWAY);
        }
        let mut token = token.ok_or(StatusCode::BAD_GATEWAY)?;
        token.set_sensitive(true);
        Ok(CachedSession {
            token,
            location: location.ok_or(StatusCode::BAD_GATEWAY)?,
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
