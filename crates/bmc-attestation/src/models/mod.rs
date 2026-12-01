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

use bmc_error::SanitizedErrorMessage;
use serde::Serialize;

pub const ATTESTATION_SCHEMA_VERSION: &str = "attestation.v1alpha1";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchAttestation {
    pub schema_version: String,
    pub collected_at: String,
    pub results_by_bmc_mac: BTreeMap<String, NodeAttestation>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeAttestation {
    pub bmc_mac: String,
    #[serde(rename = "targetName")]
    pub endpoint_name: String,
    pub bmc_address: String,
    pub success: bool,
    pub error_message: Option<SanitizedErrorMessage>,
    pub nonce_refresh_timestamp: Option<String>,
    pub evidences: Vec<AttestationEvidence>,
    pub component_errors: Vec<ComponentError>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AttestationEvidence {
    pub component_id: String,
    pub arch: Option<String>,
    pub vbios_version: Option<String>,
    pub nonce: String,
    pub evidence: String,
    pub certificate: String,
    pub version: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentError {
    pub component_id: Option<String>,
    pub message: SanitizedErrorMessage,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendBatchRequest {
    pub schema_version: String,
    pub collected_at: String,
    pub attestations: BTreeMap<String, BackendNodeAttestation>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendNodeAttestation {
    pub nonce_refresh_timestamp: Option<String>,
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_message: Option<SanitizedErrorMessage>,
    pub evidences: Vec<BackendEvidenceItem>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendEvidenceItem {
    pub arch: Option<String>,
    pub certificate: String,
    pub driver_version: Option<String>,
    pub evidence: String,
    pub nonce: String,
    pub vbios_version: Option<String>,
    pub version: Option<String>,
}

impl BatchAttestation {
    pub fn new(collected_at: String, results: Vec<NodeAttestation>) -> Self {
        let results_by_bmc_mac = results
            .into_iter()
            .map(|result| (result.bmc_mac.clone(), result))
            .collect();
        Self {
            schema_version: ATTESTATION_SCHEMA_VERSION.to_string(),
            collected_at,
            results_by_bmc_mac,
        }
    }

    pub fn backend_request(&self) -> BackendBatchRequest {
        BackendBatchRequest {
            schema_version: self.schema_version.clone(),
            collected_at: self.collected_at.clone(),
            attestations: self
                .results_by_bmc_mac
                .iter()
                .map(|(bmc_mac, result)| (bmc_mac.clone(), result.backend_payload()))
                .collect(),
        }
    }
}

impl NodeAttestation {
    pub fn failed(
        bmc_mac: String,
        endpoint_name: String,
        bmc_address: String,
        message: impl Into<String>,
    ) -> Self {
        let message = message.into();
        Self {
            bmc_mac,
            endpoint_name,
            bmc_address,
            success: false,
            error_message: Some(SanitizedErrorMessage::new(message)),
            nonce_refresh_timestamp: None,
            evidences: Vec::new(),
            component_errors: Vec::new(),
        }
    }

    fn backend_payload(&self) -> BackendNodeAttestation {
        BackendNodeAttestation {
            nonce_refresh_timestamp: self.nonce_refresh_timestamp.clone(),
            success: self.success,
            error_message: self.error_message.clone(),
            evidences: self
                .evidences
                .iter()
                .map(|evidence| BackendEvidenceItem {
                    arch: evidence.arch.clone(),
                    certificate: evidence.certificate.clone(),
                    driver_version: None,
                    evidence: evidence.evidence.clone(),
                    nonce: evidence.nonce.clone(),
                    vbios_version: evidence.vbios_version.clone(),
                    version: evidence.version.clone(),
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn serializes_batch_keyed_by_bmc_mac() {
        let batch = BatchAttestation::new(
            "2026-01-01T00:00:00Z".to_string(),
            vec![NodeAttestation {
                bmc_mac: "00:11:22:33:44:55".to_string(),
                endpoint_name: "node-a".to_string(),
                bmc_address: "10.0.0.1".to_string(),
                success: true,
                error_message: None,
                nonce_refresh_timestamp: Some("2026-01-01T00:00:00Z".to_string()),
                evidences: vec![AttestationEvidence {
                    component_id: "GPU_0".to_string(),
                    arch: Some("BLACKWELL".to_string()),
                    vbios_version: Some("97.00.DD.00.01".to_string()),
                    nonce: "nonce".to_string(),
                    evidence: "signed-measurements".to_string(),
                    certificate: "cert-b64".to_string(),
                    version: Some("1.1.0".to_string()),
                }],
                component_errors: Vec::new(),
            }],
        );

        let value = serde_json::to_value(batch).expect("json");

        assert_eq!(value["schemaVersion"], "attestation.v1alpha1");
        let node = &value["resultsByBmcMac"]["00:11:22:33:44:55"];
        assert_eq!(node["targetName"], "node-a");
        assert!(node.get("endpointName").is_none());
        assert_eq!(
            value["resultsByBmcMac"]["00:11:22:33:44:55"]["evidences"][0]["arch"],
            "BLACKWELL"
        );
    }

    #[test]
    fn backend_payload_uses_bmc_mac_keys() {
        let batch = BatchAttestation::new(
            "2026-01-01T00:00:00Z".to_string(),
            vec![NodeAttestation::failed(
                "00:11:22:33:44:55".to_string(),
                "node-a".to_string(),
                "10.0.0.1".to_string(),
                "timeout",
            )],
        );

        let value = serde_json::to_value(batch.backend_request()).expect("json");

        assert_eq!(
            value,
            json!({
                "schemaVersion": "attestation.v1alpha1",
                "collectedAt": "2026-01-01T00:00:00Z",
                "attestations": {
                    "00:11:22:33:44:55": {
                        "nonceRefreshTimestamp": null,
                        "success": false,
                        "errorMessage": "timeout",
                        "evidences": []
                    }
                }
            })
        );
    }

    #[test]
    fn failed_attestation_sanitizes_reqwest_url_for_all_outputs() {
        let batch = BatchAttestation::new(
            "2026-01-01T00:00:00Z".to_string(),
            vec![NodeAttestation::failed(
                "00:11:22:33:44:55".to_string(),
                "node-a".to_string(),
                "10.91.54.137".to_string(),
                "HTTP status client error (404 Not Found) for url (https://10.91.54.137/redfish/v1/ComponentIntegrity)",
            )],
        );

        let value = serde_json::to_value(batch.backend_request()).expect("json");
        assert_eq!(
            value["attestations"]["00:11:22:33:44:55"]["errorMessage"],
            "HTTP status client error (404 Not Found) for url ([URL_REDACTED])"
        );
        assert_eq!(
            batch.results_by_bmc_mac["00:11:22:33:44:55"]
                .error_message
                .as_deref(),
            Some("HTTP status client error (404 Not Found) for url ([URL_REDACTED])")
        );
    }

    #[test]
    fn failed_attestation_sanitizes_scheme_relative_url_for_all_outputs() {
        let record = NodeAttestation::failed(
            "00:11:22:33:44:55".into(),
            "node-a".into(),
            "10.0.0.1".into(),
            "failed //user:secret@host/redfish/v1/ComponentIntegrity?token=x#item",
        );
        let value = serde_json::to_value(record.backend_payload()).expect("serialize");
        assert_eq!(value["errorMessage"], "failed [URL_REDACTED]");
        assert_eq!(
            record.error_message.as_deref(),
            Some("failed [URL_REDACTED]")
        );
    }
}
