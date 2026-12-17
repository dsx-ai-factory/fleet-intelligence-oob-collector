// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::error::Error;
use std::time::Duration;

use std::fmt;

use backend_client::{BackendUrl, http_client_builder, request};
use bmc_error::SanitizedErrorMessage;
use reqwest::Method;

use crate::models::NvlinkBatch;

pub struct BackendSink {
    client: reqwest::Client,
    endpoint: url::Url,
    jwt: String,
}

impl BackendSink {
    pub fn new(
        endpoint: &str,
        jwt: &str,
        timeout: Duration,
    ) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let endpoint = BackendUrl::parse(endpoint)
            .map_err(|error| -> Box<dyn Error + Send + Sync> { error.to_string().into() })?;
        let client = http_client_builder(timeout, reqwest::redirect::Policy::none())
            .map_err(|error| -> Box<dyn Error + Send + Sync> { error.to_string().into() })?
            .build()?;
        Ok(Self {
            client,
            endpoint: endpoint.as_url().clone(),
            jwt: jwt.to_string(),
        })
    }

    pub fn set_jwt(&mut self, jwt: &str) {
        self.jwt = jwt.to_string();
    }

    /// The v1alpha1 endpoint currently defines every 2xx response as acceptance.
    pub async fn write(&self, batch: &NvlinkBatch) -> Result<(), Box<dyn Error + Send + Sync>> {
        let response = request(&self.client, Method::PUT, &self.endpoint)
            .bearer_auth(&self.jwt)
            .json(batch)
            .send()
            .await?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        let body = response.text().await.unwrap_or_default();
        Err(Box::new(NvlinkBackendError {
            status: status.as_u16(),
            body: SanitizedErrorMessage::new(body),
        }))
    }
}

#[derive(Debug)]
pub struct NvlinkBackendError {
    status: u16,
    body: SanitizedErrorMessage,
}

impl NvlinkBackendError {
    pub fn status(&self) -> u16 {
        self.status
    }
}

impl fmt::Display for NvlinkBackendError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "NVLink backend request failed http_status={}",
            self.status
        )?;
        if !self.body.is_empty() {
            write!(formatter, " response_body={:?}", self.body.as_ref())?;
        }
        Ok(())
    }
}

impl Error for NvlinkBackendError {}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::models::{BATCH_SCHEMA_VERSION, CollectorIdentity};

    fn batch() -> NvlinkBatch {
        NvlinkBatch {
            schema_version: BATCH_SCHEMA_VERSION,
            collector: CollectorIdentity { version: "fixture" },
            data: Vec::new(),
            unmatched_targets: Vec::new(),
        }
    }

    #[tokio::test]
    async fn accepts_any_success_status_and_preserves_rejection_status() {
        for status in [204, 401] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/nvlink", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                loop {
                    let count = stream.read(&mut buffer).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..count]);
                    if request.windows(4).any(|window| window == b"\r\n\r\n") {
                        break;
                    }
                }
                assert!(String::from_utf8_lossy(&request).starts_with("PUT /nvlink HTTP/1.1"));
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            });
            let sink = BackendSink::new(&endpoint, "fixture-jwt", Duration::from_secs(2)).unwrap();
            let result = sink.write(&batch()).await;
            if status == 204 {
                result.unwrap();
            } else {
                assert_eq!(
                    result
                        .unwrap_err()
                        .downcast_ref::<NvlinkBackendError>()
                        .unwrap()
                        .status(),
                    status
                );
            }
            server.await.unwrap();
        }
    }
}
