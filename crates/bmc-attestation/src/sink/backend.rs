// Copyright (c) 2025-2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::error::Error;
use std::time::Duration;

pub use backend_client::BackendHttpError;
use backend_client::{BackendUrl, ensure_success, http_client_builder, request as backend_request};
use bmc_error::SanitizedErrorMessage;
use mac_address::MacAddress;
use serde::Deserialize;
use url::Url;

use crate::models::BatchAttestation;

#[derive(Deserialize)]
struct BatchResponse {
    results: Vec<BatchItemResult>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BatchItemResult {
    bmc_mac: Option<String>,
    status: String,
    message: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum EndpointUploadOutcome {
    Accepted,
    Rejected {
        status: SanitizedErrorMessage,
        reason: Option<SanitizedErrorMessage>,
    },
    Missing,
    Duplicate,
}

#[derive(Debug)]
pub struct BatchUploadOutcome {
    pub endpoints: BTreeMap<String, EndpointUploadOutcome>,
    pub unexpected_results: usize,
}

impl BatchResponse {
    /// Preserve each endpoint's outcome even when other response rows are invalid.
    fn outcomes(self, batch: &BatchAttestation) -> BatchUploadOutcome {
        let mut outcome = BatchUploadOutcome {
            endpoints: batch
                .results_by_bmc_mac
                .keys()
                .map(|mac| (mac.clone(), EndpointUploadOutcome::Missing))
                .collect(),
            unexpected_results: 0,
        };
        for item in self.results {
            let Some(result) = item
                .bmc_mac
                .as_deref()
                .and_then(|mac| mac.trim().parse::<MacAddress>().ok())
                .and_then(|mac| outcome.endpoints.get_mut(&mac.to_string()))
            else {
                // Do not echo arbitrary backend-provided identifiers or messages.
                outcome.unexpected_results += 1;
                continue;
            };
            *result = if *result != EndpointUploadOutcome::Missing {
                EndpointUploadOutcome::Duplicate
            } else if item.status.eq_ignore_ascii_case("OK") {
                EndpointUploadOutcome::Accepted
            } else {
                EndpointUploadOutcome::Rejected {
                    status: SanitizedErrorMessage::new(item.status),
                    reason: item.message.map(SanitizedErrorMessage::new),
                }
            };
        }
        outcome
    }
}

pub struct BackendSink<C = HttpBackendClient> {
    client: C,
}

#[derive(Clone)]
pub struct HttpBackendClient {
    base_url: BackendUrl,
    nonce_path: String,
    attestation_path: String,
    jwt: String,
    client: reqwest::Client,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NonceResponse {
    pub nonce: String,
    pub jwt_assertion: Option<String>,
    pub nonce_refresh_timestamp: Option<String>,
}

#[async_trait::async_trait(?Send)]
pub trait BackendClient {
    fn jwt(&self) -> &str;
    fn set_jwt(&mut self, jwt: String);
    async fn get_nonce(&mut self, bmc_mac: &str) -> Result<NonceResponse, Box<dyn Error>>;
    async fn submit_batch(
        &self,
        batch: &BatchAttestation,
    ) -> Result<BatchUploadOutcome, Box<dyn Error>>;
}

impl BackendSink<HttpBackendClient> {
    pub fn new(
        base_url: impl AsRef<str>,
        nonce_path: impl Into<String>,
        attestation_path: impl Into<String>,
        jwt: impl Into<String>,
        timeout: Duration,
    ) -> Result<Self, Box<dyn Error>> {
        Ok(Self::with_client(HttpBackendClient::new(
            base_url,
            nonce_path,
            attestation_path,
            jwt,
            timeout,
        )?))
    }
}

impl<C> BackendSink<C> {
    pub fn with_client(client: C) -> Self {
        Self { client }
    }

    pub fn client(&self) -> &C {
        &self.client
    }
}

impl<C> BackendSink<C>
where
    C: BackendClient,
{
    pub async fn write(
        &self,
        batch: &BatchAttestation,
    ) -> Result<BatchUploadOutcome, Box<dyn Error>> {
        self.client.submit_batch(batch).await
    }
}

impl HttpBackendClient {
    pub fn new(
        base_url: impl AsRef<str>,
        nonce_path: impl Into<String>,
        attestation_path: impl Into<String>,
        jwt: impl Into<String>,
        timeout: Duration,
    ) -> Result<Self, Box<dyn Error>> {
        if timeout.is_zero() {
            return Err("backend timeout must be greater than zero".into());
        }
        let nonce_path = nonce_path.into();
        if nonce_path.contains("{node_uuid}") {
            return Err(
                "legacy nonce path template `{node_uuid}` is no longer supported; replace it with `{bmc_mac}`"
                    .into(),
            );
        }
        let base_url = BackendUrl::parse(base_url.as_ref())?;
        let client = http_client_builder(timeout, reqwest::redirect::Policy::none())?.build()?;
        Ok(Self {
            base_url,
            nonce_path,
            attestation_path: attestation_path.into(),
            jwt: jwt.into(),
            client,
        })
    }

    fn nonce_endpoint(&self, bmc_mac: &str) -> Result<Url, Box<dyn Error>> {
        if bmc_mac.is_empty() {
            return Err("bmc_mac cannot be empty".into());
        }
        Ok(self
            .base_url
            .root_endpoint(&self.nonce_path.replace("{bmc_mac}", bmc_mac)))
    }
}

#[async_trait::async_trait(?Send)]
impl BackendClient for HttpBackendClient {
    fn jwt(&self) -> &str {
        self.jwt.as_str()
    }

    fn set_jwt(&mut self, jwt: String) {
        self.jwt = jwt;
    }

    async fn get_nonce(&mut self, bmc_mac: &str) -> Result<NonceResponse, Box<dyn Error>> {
        if self.jwt.is_empty() {
            return Err("backend jwt cannot be empty".into());
        }
        let endpoint = self.nonce_endpoint(bmc_mac)?;
        tracing::debug!(%endpoint, bmc_mac, method = "POST", "requesting attestation nonce");
        let response = backend_request(&self.client, reqwest::Method::POST, &endpoint)
            .bearer_auth(self.jwt.as_str())
            .send()
            .await?;
        let response = ensure_success(response).await?;
        let response = response.json::<NonceResponse>().await?;
        tracing::debug!(
            nonce_refresh_timestamp = response.nonce_refresh_timestamp.as_deref(),
            jwt_rotated = response.jwt_assertion.is_some(),
            "received attestation nonce response"
        );
        if response.nonce.is_empty() {
            return Err("nonce response missing nonce".into());
        }
        if let Some(jwt) = &response.jwt_assertion
            && !jwt.is_empty()
            && jwt != &self.jwt
        {
            self.jwt = jwt.clone();
        }
        Ok(response)
    }

    async fn submit_batch(
        &self,
        batch: &BatchAttestation,
    ) -> Result<BatchUploadOutcome, Box<dyn Error>> {
        if self.jwt.is_empty() {
            return Err("backend jwt cannot be empty".into());
        }
        let endpoint = self.base_url.root_endpoint(&self.attestation_path);
        let request = batch.backend_request();
        tracing::info!(%endpoint, "exporting attestation data to backend");
        let successful_count = request
            .attestations
            .values()
            .filter(|attestation| attestation.success)
            .count();
        let evidence_count: usize = request
            .attestations
            .values()
            .map(|attestation| attestation.evidences.len())
            .sum();
        tracing::debug!(
            schema_version = %request.schema_version,
            node_count = request.attestations.len(),
            successful_count,
            failed_count = request.attestations.len().saturating_sub(successful_count),
            evidence_count,
            "attestation request prepared"
        );
        let response = backend_request(&self.client, reqwest::Method::POST, &endpoint)
            .bearer_auth(self.jwt.as_str())
            .json(&request)
            .send()
            .await?;
        Ok(ensure_success(response)
            .await?
            .json::<BatchResponse>()
            .await?
            .outcomes(batch))
    }
}

#[cfg(test)]
#[path = "backend_tests.rs"]
mod upload_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_http_client_sets_user_agent() {
        let client = HttpBackendClient::new(
            "https://backend.example.com",
            "/v1/oob/nodes/{bmc_mac}/nonce",
            "/v1/oob/attestations",
            "jwt",
            Duration::from_secs(1),
        )
        .expect("client");
        let request = backend_request(
            &client.client,
            reqwest::Method::POST,
            &"https://backend.example.com/v1/oob/attestations"
                .parse()
                .expect("endpoint"),
        )
        .build()
        .expect("request");

        assert_eq!(
            request.headers()[reqwest::header::USER_AGENT],
            backend_client::BACKEND_USER_AGENT
        );
    }

    #[test]
    fn builds_backend_endpoint() {
        let client = HttpBackendClient::new(
            "https://backend.example.com/base",
            "/v1/oob/nodes/{bmc_mac}/nonce",
            "/v1/oob/attestations",
            "jwt",
            Duration::from_secs(1),
        )
        .expect("client");

        assert_eq!(
            client
                .nonce_endpoint("00:11:22:33:44:55")
                .expect("url")
                .as_str(),
            "https://backend.example.com/v1/oob/nodes/00:11:22:33:44:55/nonce"
        );
    }

    #[test]
    fn rejects_empty_bmc_mac_for_nonce_endpoint() {
        let client = HttpBackendClient::new(
            "https://backend.example.com",
            "/v1/oob/nodes/{bmc_mac}/nonce",
            "/v1/oob/attestations",
            "jwt",
            Duration::from_secs(1),
        )
        .expect("client");

        assert_eq!(
            client
                .nonce_endpoint("")
                .expect_err("empty BMC MAC should fail")
                .to_string(),
            "bmc_mac cannot be empty"
        );
    }

    #[test]
    fn rejects_legacy_node_uuid_nonce_path_template() {
        let error = HttpBackendClient::new(
            "https://backend.example.com",
            "/v1/oob/nodes/{node_uuid}/nonce",
            "/v1/oob/attestations",
            "jwt",
            Duration::from_secs(1),
        )
        .err()
        .expect("legacy node UUID template should fail");

        assert_eq!(
            error.to_string(),
            "legacy nonce path template `{node_uuid}` is no longer supported; replace it with `{bmc_mac}`"
        );
    }
}
