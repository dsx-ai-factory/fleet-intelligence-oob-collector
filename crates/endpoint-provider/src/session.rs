// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::time::{Duration, Instant};

use axum::http::{HeaderValue, StatusCode};
use serde_json::json;
use url::Url;

use super::http::{ApiResult, ManagedEndpoint, Provider};
use super::wire::SessionGrant;

const SESSIONS: &str = "/redfish/v1/SessionService/Sessions";
const BACKOFF: Duration = Duration::from_secs(60);
const LOGIN_REJECTED_BACKOFF: Duration = Duration::from_secs(15 * 60);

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
        endpoint: &ManagedEndpoint,
        rejected: Option<&str>,
    ) -> ApiResult<SessionGrant> {
        let mut state = endpoint.session.lock().await;
        if !self.grantable(endpoint).await
            || endpoint.credentials.is_none()
            || state
                .retry_after
                .is_some_and(|deadline| deadline > Instant::now())
        {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let replacing = state.cached.as_ref().is_some_and(|session| {
            rejected.is_some_and(|token| token.as_bytes() == session.token.as_bytes())
        });
        // A resource permission failure does not prove the shared session is
        // invalid. Check the session resource rather than the often-public service.
        let replacing = if replacing {
            let cached = state.cached.as_ref().ok_or(StatusCode::BAD_GATEWAY)?;
            !self.session_works(cached).await?
        } else {
            false
        };
        if replacing
            && let Some(last) = state
                .last_replacement
                .filter(|last| last.elapsed() < BACKOFF)
        {
            // The session is confirmed invalid: stop granting it, and wait for
            // the replacement cooldown before creating another one.
            state.retry_after = Some(last + BACKOFF);
            if let Some(invalid) = state.cached.take() {
                self.delete_session(endpoint, invalid.location, Some(invalid.token))
                    .await;
            }
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        // Validation and cleanup can take seconds; recheck before logging in.
        if (state.cached.is_none() || replacing) && !self.grantable(endpoint).await {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        if state.cached.is_none() || replacing {
            // Set before I/O: cancellation and uncertain POST results must back off too.
            state.retry_after = Some(Instant::now() + BACKOFF);
            if replacing {
                state.last_replacement = Some(Instant::now());
            }
            if let Some(previous) = state.cached.take() {
                self.delete_session(endpoint, previous.location, Some(previous.token))
                    .await;
            }
            let session = self.create(endpoint, &mut state).await.map_err(|status| {
                tracing::warn!(endpoint_id = %endpoint.record.id, %status, "BMC session creation failed");
                StatusCode::BAD_GATEWAY
            })?;
            if !self.grantable(endpoint).await {
                self.delete_session(endpoint, session.location, Some(session.token))
                    .await;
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

    pub(super) async fn retire_session(&self, endpoint: &ManagedEndpoint) {
        let mut state = endpoint.session.lock().await;
        if let Some(session) = state.cached.take() {
            self.delete_session(endpoint, session.location, Some(session.token))
                .await;
        }
    }

    async fn session_works(&self, session: &CachedSession) -> ApiResult<bool> {
        let response = self
            .hardware
            .get(session.location.clone())
            .header("X-Auth-Token", session.token.clone())
            .header("Cache-Control", "no-cache, no-store")
            .send()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        match response.status() {
            status if status.is_success() => Ok(true),
            StatusCode::UNAUTHORIZED | StatusCode::NOT_FOUND | StatusCode::GONE => Ok(false),
            _ => Err(StatusCode::BAD_GATEWAY),
        }
    }

    async fn create(
        &self,
        endpoint: &ManagedEndpoint,
        state: &mut SessionState,
    ) -> ApiResult<CachedSession> {
        let credentials = endpoint
            .credentials
            .as_ref()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let scheme = if self.bmc_https { "https" } else { "http" };
        let origin = Url::parse(&format!("{scheme}://{}/", endpoint.endpoint.address()))
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let response = self
            .hardware
            .post(origin.join(SESSIONS).map_err(|_| StatusCode::BAD_GATEWAY)?)
            .json(&json!({"UserName": credentials.username, "Password": credentials.password}))
            .send()
            .await
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        // Only a same-origin session resource authorizes cleanup, including when
        // the status or token is refused. Session response bodies are not needed.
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
        let status = response.status();
        // Record the rejection before cleanup I/O, but allow delayed password
        // rotation at the BMC to recover without another file edit or restart.
        if status == StatusCode::UNAUTHORIZED {
            state.retry_after = Some(Instant::now() + LOGIN_REJECTED_BACKOFF);
        }
        if status != StatusCode::CREATED || token.is_none() || location.is_none() {
            if let Some(location) = location {
                self.delete_session(endpoint, location, token).await;
            }
            return Err(match status {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => status,
                _ => StatusCode::BAD_GATEWAY,
            });
        }
        let mut token = token.ok_or(StatusCode::BAD_GATEWAY)?;
        token.set_sensitive(true);
        Ok(CachedSession {
            token,
            location: location.ok_or(StatusCode::BAD_GATEWAY)?,
        })
    }

    async fn delete_session(
        &self,
        endpoint: &ManagedEndpoint,
        location: Url,
        token: Option<HeaderValue>,
    ) {
        let request = self.hardware.delete(location);
        let request = if let Some(token) = token {
            request.header("X-Auth-Token", token)
        } else if let Some(credentials) = &endpoint.credentials {
            request.basic_auth(&credentials.username, Some(&credentials.password))
        } else {
            return;
        };
        match request.send().await {
            Ok(response)
                if response.status().is_success()
                    || matches!(response.status(), StatusCode::NOT_FOUND | StatusCode::GONE) => {}
            Ok(response) => {
                tracing::warn!(endpoint_id = %endpoint.record.id, status = %response.status(), "BMC refused session cleanup");
            }
            Err(_) => {
                tracing::warn!(endpoint_id = %endpoint.record.id, "BMC session cleanup failed");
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
