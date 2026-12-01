// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::http::{HeaderValue, StatusCode};
use serde::Deserialize;
use serde_json::json;
use url::Url;
use uuid::Uuid;

use super::http::{ApiResult, ManagedEndpoint, Provider, now};
use super::wire::SessionGrant;

const SERVICE: &str = "/redfish/v1/SessionService";
const SESSIONS: &str = "/redfish/v1/SessionService/Sessions";
const FAILURE_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct SessionState {
    cached: Option<CachedSession>,
    retry_after: Option<Instant>,
    last_replacement: Option<Instant>,
    // Cleared only when the endpoint's resolved account or address changes.
    login_rejected: bool,
}

#[cfg(test)]
impl SessionState {
    pub(super) fn clear_backoff(&mut self) {
        self.retry_after = None;
    }

    pub(super) fn login_is_rejected(&self) -> bool {
        self.login_rejected
    }

    pub(super) fn cached_is_empty(&self) -> bool {
        self.cached.is_none()
    }
}

struct CachedSession {
    token: HeaderValue,
    generation: String,
    location: Url,
}

#[derive(Debug, PartialEq)]
enum SessionError {
    LoginRejected,
    PermissionDenied,
    InvalidResponse,
    Transport,
}

type SessionResult<T> = Result<T, SessionError>;

#[derive(Deserialize)]
struct CreatedSession {
    #[serde(rename = "Id")]
    id: String,
    #[serde(rename = "@odata.id")]
    path: String,
}

#[derive(Deserialize)]
struct Service {
    #[serde(rename = "ServiceEnabled")]
    enabled: Option<bool>,
}

impl Provider {
    pub(super) async fn session(
        &self,
        endpoint: &ManagedEndpoint,
        valid_until: u64,
        rejected: Option<&str>,
    ) -> ApiResult<SessionGrant> {
        let mut state = endpoint.session.lock().await;
        if !endpoint.active.load(Ordering::Acquire) || valid_until <= now() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let replacing = state
            .cached
            .as_ref()
            .is_some_and(|session| rejected == Some(session.generation.as_str()));
        if replacing
            && state
                .last_replacement
                .is_some_and(|last| last.elapsed() < FAILURE_BACKOFF)
        {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        if state.login_rejected
            || endpoint.credentials.is_none()
            || state
                .retry_after
                .is_some_and(|deadline| deadline > Instant::now())
        {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        if replacing {
            state.last_replacement = Some(Instant::now());
        }
        if state.cached.is_none() || replacing {
            let _permit = self
                .admission
                .acquire()
                .await
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            // A queued operation must not use a retired endpoint binding.
            if !endpoint.active.load(Ordering::Acquire) || valid_until <= now() {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            // Cancellation or an uncertain POST must back off instead of
            // immediately consuming another BMC session slot.
            state.retry_after = Some(Instant::now() + FAILURE_BACKOFF);
            if let Some(previous) = state.cached.take() {
                // Only validated, provider-owned session locations reach DELETE.
                // The rejected token may already have expired on the device.
                let _ = self
                    .send(
                        self.hardware
                            .delete(previous.location)
                            .header("X-Auth-Token", previous.token),
                    )
                    .await;
            }
            match self.create(endpoint).await {
                Ok(session) => state.cached = Some(session),
                Err(error) => {
                    state.login_rejected = error == SessionError::LoginRejected;
                    tracing::warn!(endpoint_id = %endpoint.record.id, reason = ?error,
                        "BMC session creation failed");
                    return Err(StatusCode::BAD_GATEWAY);
                }
            }
            state.retry_after = None;
        }
        let session = state.cached.as_ref().ok_or(StatusCode::BAD_GATEWAY)?;
        Ok(SessionGrant {
            endpoint_id: endpoint.record.id.clone(),
            scheme: "redfish_session",
            token: session
                .token
                .to_str()
                .map_err(|_| StatusCode::BAD_GATEWAY)?
                .to_owned(),
            generation: session.generation.clone(),
        })
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> SessionResult<reqwest::Response> {
        request.send().await.map_err(|_| SessionError::Transport)
    }

    async fn create(&self, endpoint: &ManagedEndpoint) -> SessionResult<CachedSession> {
        let metadata = &endpoint.endpoint;
        let credentials = endpoint
            .credentials
            .as_ref()
            .ok_or(SessionError::InvalidResponse)?;
        let scheme = if metadata.port == Some(80) || (cfg!(test) && metadata.ip.is_loopback()) {
            "http"
        } else {
            "https"
        };
        let origin = Url::parse(&format!("{scheme}://{}/", metadata.address()))
            .map_err(|_| SessionError::InvalidResponse)?;
        let service = origin
            .join(SERVICE)
            .map_err(|_| SessionError::InvalidResponse)?;
        // A public resource cannot prove that a token authenticates successfully.
        let probe = self
            .send(
                self.hardware
                    .get(service.clone())
                    .header("Cache-Control", "no-cache, no-store"),
            )
            .await?;
        if !matches!(probe.status().as_u16(), 401 | 403) {
            return Err(SessionError::InvalidResponse);
        }
        drop(probe);
        let collection = origin
            .join(SESSIONS)
            .map_err(|_| SessionError::InvalidResponse)?;
        let response = self
            .send(self.hardware.post(collection).json(&json!({
                "UserName": credentials.username, "Password": credentials.password,
            })))
            .await?;
        match response.status() {
            StatusCode::CREATED => {}
            StatusCode::UNAUTHORIZED => return Err(SessionError::LoginRejected),
            StatusCode::FORBIDDEN => return Err(SessionError::PermissionDenied),
            _ => return Err(SessionError::InvalidResponse),
        }
        let mut token = response
            .headers()
            .get("X-Auth-Token")
            .filter(|value| !value.is_empty() && value.len() <= 4096 && value.to_str().is_ok())
            .cloned()
            .ok_or(SessionError::InvalidResponse)?;
        token.set_sensitive(true);
        let location = response
            .headers()
            .get("Location")
            .and_then(|value| value.to_str().ok())
            .ok_or(SessionError::InvalidResponse)?;
        let location = session_location(&origin, location)?;
        let body: CreatedSession = object(response).await?;
        let id = location
            .path()
            .rsplit('/')
            .next()
            .ok_or(SessionError::InvalidResponse)?;
        if body.id != id || session_location(&origin, &body.path)? != location {
            return Err(SessionError::InvalidResponse);
        }
        let session = CachedSession {
            token,
            location,
            generation: Uuid::new_v4().to_string(),
        };
        let validation = async {
            let response = self
                .send(
                    self.hardware
                        .get(service)
                        .header("X-Auth-Token", session.token.clone())
                        .header("Cache-Control", "no-cache, no-store"),
                )
                .await?;
            if response.status() == StatusCode::FORBIDDEN {
                return Err(SessionError::PermissionDenied);
            }
            if response.status() != StatusCode::OK {
                return Err(SessionError::InvalidResponse);
            }
            let service: Service = object(response).await?;
            if service.enabled == Some(false) {
                return Err(SessionError::InvalidResponse);
            }
            Ok(())
        }
        .await;
        if let Err(error) = validation {
            // Creation is known, but this token was never published to a client.
            let _ = self
                .send(
                    self.hardware
                        .delete(session.location)
                        .header("X-Auth-Token", session.token),
                )
                .await;
            return Err(error);
        }
        Ok(session)
    }
}

async fn object<T: serde::de::DeserializeOwned>(
    mut response: reqwest::Response,
) -> SessionResult<T> {
    // Bound both session resources and validation bodies, including chunked responses.
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| SessionError::Transport)?
    {
        if bytes.len() + chunk.len() > 64 * 1024 {
            return Err(SessionError::InvalidResponse);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| SessionError::InvalidResponse)
}

fn session_location(origin: &Url, value: &str) -> SessionResult<Url> {
    let url = origin
        .join(value)
        .map_err(|_| SessionError::InvalidResponse)?;
    let id = url
        .path()
        .strip_prefix(&format!("{SESSIONS}/"))
        .filter(|id| {
            !id.is_empty() && !id.contains('/') && !id.contains('%') && *id != "." && *id != ".."
        })
        .ok_or(SessionError::InvalidResponse)?;
    if id.len() > 1024
        || url.origin() != origin.origin()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(SessionError::InvalidResponse);
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations_identify_one_session_on_the_bmc_origin() {
        let origin = Url::parse("https://192.0.2.1/").unwrap();
        for path in [
            "https://other.example/redfish/v1/SessionService/Sessions/1",
            "/redfish/v1/Systems/1",
            "/redfish/v1/SessionService/Sessions",
            "/redfish/v1/SessionService/Sessions/1/child",
            "/redfish/v1/SessionService/Sessions/%31",
            "/redfish/v1/SessionService/Sessions/1?secret=value",
            "/redfish/v1/SessionService/Sessions/1#fragment",
        ] {
            assert!(session_location(&origin, path).is_err(), "{path}");
        }
        assert_eq!(
            session_location(&origin, "/redfish/v1/SessionService/Sessions/1")
                .unwrap()
                .path(),
            "/redfish/v1/SessionService/Sessions/1"
        );
    }
}
