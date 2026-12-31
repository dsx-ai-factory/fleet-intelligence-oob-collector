// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use crate::BasicAuthCredentials;
use reqwest::{Client, Response, StatusCode, Url, header::HeaderValue};

pub enum SessionAuth<'a> {
    Token(&'a HeaderValue),
    Basic(&'a BasicAuthCredentials),
}

/// One Redfish request. Cleanup after a malformed login is a separate request.
pub enum SessionRequest<'a> {
    Create(Url, &'a BasicAuthCredentials),
    Verify(Url, &'a HeaderValue),
    Delete(Url, SessionAuth<'a>),
}

#[derive(Debug, PartialEq, Eq)]
pub enum SessionError {
    /// No request was sent.
    Unavailable,
    Http(StatusCode),
    Transport,
}

/// Bound to one BMC. Return only successful responses and never retry a login.
#[async_trait::async_trait]
pub trait SessionClient: Send + Sync {
    async fn send(&self, request: SessionRequest<'_>) -> Result<Response, SessionError>;
}

#[async_trait::async_trait]
impl SessionClient for Client {
    async fn send(&self, request: SessionRequest<'_>) -> Result<Response, SessionError> {
        let request = match request {
            SessionRequest::Create(url, account) => self.post(url).json(&serde_json::json!({
                "UserName": account.username, "Password": account.password
            })),
            SessionRequest::Verify(url, token) => self
                .get(url)
                .header("X-Auth-Token", token)
                .header("Cache-Control", "no-cache, no-store"),
            SessionRequest::Delete(url, auth) => match auth {
                SessionAuth::Token(token) => self.delete(url).header("X-Auth-Token", token),
                SessionAuth::Basic(account) => self
                    .delete(url)
                    .basic_auth(&account.username, Some(&account.password)),
            },
        };
        let response = request.send().await.map_err(|_| SessionError::Transport)?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(SessionError::Http(response.status()))
        }
    }
}
