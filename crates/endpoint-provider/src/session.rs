// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use axum::http::{HeaderValue, StatusCode};
use serde_json::{Value, json};
use url::Url;
use uuid::Uuid;

use super::http::{ApiResult, ManagedEndpoint, Provider, now};
use super::wire::SessionGrant;

#[derive(Default)]
pub(super) struct SessionState {
    cached: Option<CachedSession>,
    retry_after: Option<Instant>,
    last_replacement: Option<Instant>,
}

#[cfg(test)]
impl SessionState {
    pub(super) fn cached_is_empty(&self) -> bool {
        self.cached.is_none()
    }

    pub(super) fn expire_validation(&mut self) {
        self.cached.as_mut().unwrap().validated_until = now() - 1;
    }
}

struct CachedSession {
    token: String,
    generation: String,
    location: Url,
    lease_seconds: u64,
    validated_until: u64,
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
        if state
            .retry_after
            .is_some_and(|deadline| deadline > Instant::now())
        {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        let _permit = self
            .admission
            .acquire()
            .await
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        // Set before any I/O: cancellation or uncertain session creation must
        // also back off instead of repeatedly consuming BMC session slots.
        state.retry_after = Some(Instant::now() + Duration::from_secs(60));
        if endpoint.credentials.is_none() {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        if state
            .cached
            .as_ref()
            .is_some_and(|session| rejected == Some(&session.generation))
        {
            if state
                .last_replacement
                .is_some_and(|last| last.elapsed() < Duration::from_secs(60))
            {
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
            state.last_replacement = Some(Instant::now());
            // Retire the known session before replacing it. Never delete a URI
            // supplied by the consumer, and never replay a failed create.
            let session = state.cached.take().ok_or(StatusCode::BAD_GATEWAY)?;
            let response = self
                .send(
                    self.hardware
                        .delete(session.location)
                        .header("X-Auth-Token", secret_header(&session.token)?),
                )
                .await?;
            if !response.status().is_success()
                && !matches!(response.status().as_u16(), 401 | 403 | 404)
            {
                return Err(StatusCode::BAD_GATEWAY);
            }
        }
        if let Some(session) = &mut state.cached
            && session.validated_until <= now()
        {
            let response = self
                .send(
                    self.hardware
                        .get(session.location.clone())
                        .header("X-Auth-Token", secret_header(&session.token)?),
                )
                .await?;
            match response.status().as_u16() {
                200 => session.validated_until = now() + session.lease_seconds,
                401 | 403 | 404 => state.cached = None,
                _ => return Err(StatusCode::BAD_GATEWAY),
            }
        }
        if state.cached.is_none() {
            state.cached = Some(self.create(endpoint).await?);
        }
        let session = state.cached.as_ref().ok_or(StatusCode::BAD_GATEWAY)?;
        let grant = SessionGrant {
            endpoint_id: endpoint.record.id.clone(),
            scheme: "redfish_session",
            token: session.token.clone(),
            generation: session.generation.clone(),
            expires_at: session.validated_until.min(valid_until),
        };
        state.retry_after = None;
        Ok(grant)
    }

    async fn send(&self, request: reqwest::RequestBuilder) -> ApiResult<reqwest::Response> {
        request.send().await.map_err(|_| StatusCode::BAD_GATEWAY)
    }

    async fn create(&self, endpoint: &ManagedEndpoint) -> ApiResult<CachedSession> {
        let metadata = &endpoint.endpoint;
        let credentials = endpoint
            .credentials
            .as_ref()
            .ok_or(StatusCode::SERVICE_UNAVAILABLE)?;
        let scheme = if metadata.port == Some(80) || (cfg!(test) && metadata.ip.is_loopback()) {
            "http"
        } else {
            "https"
        };
        let origin = Url::parse(&format!("{scheme}://{}/", metadata.address()))
            .map_err(|_| StatusCode::BAD_GATEWAY)?;
        let root = self
            .send(
                self.hardware.get(
                    origin
                        .join("redfish/v1/")
                        .map_err(|_| StatusCode::BAD_GATEWAY)?,
                ),
            )
            .await?;
        let root = object(root).await?;
        let service = link(&origin, root.pointer("/SessionService/@odata.id"))?;
        let response = self
            .send(
                self.hardware
                    .get(service)
                    .basic_auth(&credentials.username, Some(&credentials.password)),
            )
            .await?;
        let service = object(response).await?;
        let timeout = service
            .get("SessionTimeout")
            .and_then(Value::as_u64)
            .filter(|timeout| *timeout >= 6)
            .ok_or(StatusCode::BAD_GATEWAY)?;
        let collection = link(&origin, service.pointer("/Sessions/@odata.id"))?;
        let response = self
            .send(self.hardware.post(collection).json(&json!({
                "UserName": credentials.username, "Password": credentials.password,
            })))
            .await?;
        if response.status() != StatusCode::CREATED {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let token = response
            .headers()
            .get("X-Auth-Token")
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty() && value.len() <= 16 * 1024)
            .ok_or(StatusCode::BAD_GATEWAY)?
            .to_string();
        let location = response
            .headers()
            .get("Location")
            .and_then(|value| value.to_str().ok())
            .ok_or(StatusCode::BAD_GATEWAY)?;
        let location = checked_url(&origin, location)?;
        let lease_seconds = (timeout / 3).min(60);
        Ok(CachedSession {
            token,
            generation: Uuid::new_v4().to_string(),
            location,
            lease_seconds,
            validated_until: now() + lease_seconds,
        })
    }
}

fn secret_header(token: &str) -> ApiResult<HeaderValue> {
    let mut header = HeaderValue::from_str(token).map_err(|_| StatusCode::BAD_GATEWAY)?;
    header.set_sensitive(true);
    Ok(header)
}

async fn object(response: reqwest::Response) -> ApiResult<Value> {
    if response.status() != StatusCode::OK {
        return Err(StatusCode::BAD_GATEWAY);
    }
    // Bound responses even when the device omits Content-Length.
    let mut response = response;
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| StatusCode::BAD_GATEWAY)?
    {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return Err(StatusCode::BAD_GATEWAY);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_GATEWAY)
}

fn link(origin: &Url, value: Option<&Value>) -> ApiResult<Url> {
    checked_url(
        origin,
        value
            .and_then(Value::as_str)
            .ok_or(StatusCode::BAD_GATEWAY)?,
    )
}

fn checked_url(origin: &Url, value: &str) -> ApiResult<Url> {
    let url = origin.join(value).map_err(|_| StatusCode::BAD_GATEWAY)?;
    if url.origin() != origin.origin()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.path().starts_with("/redfish/v1/")
    {
        return Err(StatusCode::BAD_GATEWAY);
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_links_are_confined_to_redfish_origin() {
        let origin = Url::parse("https://192.0.2.1/").unwrap();
        for link in [
            "https://other.example/redfish/v1/Sessions/1",
            "//other.example/redfish/v1/",
            "/secret",
            "/redfish/v1/?token=secret",
        ] {
            assert!(checked_url(&origin, link).is_err());
        }
    }
}
