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

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bmc_dispatch::{Dispatcher, DispatchingHttpClient, RequestObserver};
use nv_redfish::ServiceRoot;
use nv_redfish::bmc_http::{BmcCredentials, CacheSettings, HttpBmc};
use serde::Serialize;
use url::Url;

use super::resources::collect_report_from_root;
use crate::config::Target;
use crate::diagnostics::{FailureReports, RequestTrace};
use crate::models::{LatencyMeasurement, NodeInventory};
use crate::source::assembly::assemble;
use crate::source::tcp_probe::{self, LatencyProbe};
use crate::source::{InventorySource, RedfishReport, now_rfc3339};

type RedfishBmc = HttpBmc<DispatchingHttpClient<nv_redfish::bmc_http::reqwest::Client>>;

const MAX_REDIRECTS: usize = 3;
/// Identifies collector traffic in BMC access logs.
const USER_AGENT: &str = "fleet-intelligence-oob-collector";
const DEFAULT_REDFISH_PORT: u16 = 443;

/// When the Redfish source reads a collection together with its members in
/// one `$expand` request.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ExpandPolicy {
    /// When the BMC advertises `$expand`, unless nv-redfish turns it off for
    /// that BMC's platform.
    #[default]
    Advertised,
    /// Never.
    Off,
}

#[derive(Clone)]
pub struct RedfishSource {
    request_timeout: Duration,
    client: nv_redfish::bmc_http::reqwest::Client,
    dispatcher: Arc<Dispatcher>,
    latency_probe: LatencyProbe,
    proxy_url: Option<Url>,
    expand: ExpandPolicy,
    observer: Option<Arc<dyn RequestObserver>>,
    failure_reports: Option<Arc<FailureReports>>,
}

impl RedfishSource {
    pub fn new(
        insecure_tls: bool,
        request_timeout: Duration,
        dispatcher: Arc<Dispatcher>,
    ) -> Result<Self, Box<dyn Error>> {
        if request_timeout.is_zero() {
            return Err("request timeout must be greater than zero".into());
        }
        let connect_timeout = request_timeout.min(Duration::from_secs(10));
        let client = nv_redfish::bmc_http::reqwest::Client::with_params(
            nv_redfish::bmc_http::reqwest::ClientParams::new()
                .timeout(request_timeout)
                .connect_timeout(connect_timeout)
                .accept_invalid_certs(insecure_tls)
                .user_agent(USER_AGENT)
                // Some BMCs canonicalize the service root (for example,
                // /redfish/v1 -> /redfish/v1/). Keep redirects bounded while
                // allowing those standards-compatible endpoints to work.
                .max_redirects(MAX_REDIRECTS),
        )?;
        Ok(Self {
            request_timeout,
            client,
            dispatcher,
            latency_probe: LatencyProbe::Disabled,
            proxy_url: None,
            expand: ExpandPolicy::Advertised,
            observer: None,
            failure_reports: None,
        })
    }

    /// Read collections with `$expand` as `expand` says. Diagnostics compare
    /// policies; collection keeps the default.
    #[must_use]
    pub fn with_expand(mut self, expand: ExpandPolicy) -> Self {
        self.expand = expand;
        self
    }

    /// Report every Redfish read attempt to `observer`.
    #[must_use]
    pub fn with_request_observer(mut self, observer: Arc<dyn RequestObserver>) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Stop saving failure reports, for a read whose caller traces it.
    #[must_use]
    pub fn without_failure_reports(mut self) -> Self {
        self.failure_reports = None;
        self
    }

    /// Trace each collection and save a report to `reports` when it fails
    /// as a whole or in part. The trace replaces any request observer.
    #[must_use]
    pub fn with_failure_reports(mut self, reports: FailureReports) -> Self {
        self.failure_reports = Some(Arc::new(reports));
        self
    }

    pub fn with_proxy(
        mut self,
        proxy: Option<&bmc_dispatch::proxy::BmcProxyConfig>,
        timeout: Duration,
    ) -> Result<Self, Box<dyn Error>> {
        if let Some(proxy) = proxy {
            self.request_timeout = timeout;
            self.client =
                nv_redfish::bmc_http::reqwest::Client::with_client(proxy.client(timeout)?);
            self.proxy_url = Some(proxy.endpoint()?);
        }
        Ok(self)
    }

    /// Reopen proxy TLS files while retaining the dispatcher and latency probe.
    pub fn with_reloaded_proxy(
        &self,
        proxy: &bmc_dispatch::proxy::BmcProxyConfig,
    ) -> Result<Self, Box<dyn Error>> {
        self.clone().with_proxy(Some(proxy), self.request_timeout)
    }

    /// Measure collector-to-BMC latency after each target's Redfish
    /// collection.
    #[must_use]
    pub fn with_latency_probe(mut self, latency_probe: LatencyProbe) -> Self {
        self.latency_probe = latency_probe;
        self
    }

    async fn measure_latency(&self, target: &Target) -> Vec<LatencyMeasurement> {
        let destination = SocketAddr::new(target.ip, target.port.unwrap_or(DEFAULT_REDFISH_PORT));
        let config = match self.latency_probe {
            LatencyProbe::Disabled => return vec![tcp_probe::disabled(destination)],
            LatencyProbe::Intercepted => return vec![tcp_probe::intercepted(destination)],
            LatencyProbe::Enabled(config) => config,
        };
        let Some(gate) = self.dispatcher.inventory_gate(&target.mac.to_string()) else {
            return vec![tcp_probe::unavailable(
                destination,
                format!("no dispatcher endpoint for target {:?}", target.mac),
            )];
        };
        // One admission covers the whole round so the probe respects per-BMC
        // rate and concurrency limits without spending a token per connect.
        let measurement = gate
            .execute(async {
                Ok::<_, std::convert::Infallible>(tcp_probe::probe(destination, config).await)
            })
            .await
            .unwrap_or_else(|error| tcp_probe::unavailable(destination, error.to_string()));
        vec![measurement]
    }

    async fn collect_report(&self, target: &Target) -> Result<RedfishReport, String> {
        let (root, bmc) = self
            .service_root(target)
            .await
            .map_err(|err| err.to_string())?;
        collect_report_from_root(&root, bmc.as_ref()).await
    }

    async fn service_root(
        &self,
        target: &Target,
    ) -> Result<(ServiceRoot<RedfishBmc>, Arc<RedfishBmc>), Box<dyn Error>> {
        let (credentials, headers) = if self.proxy_url.is_some() {
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(
                reqwest::header::FORWARDED,
                bmc_dispatch::proxy::forwarded_header(&target.mac.to_string())?,
            );
            (BmcCredentials::Anonymous, headers)
        } else {
            (
                BmcCredentials::new(target.username.clone(), target.password.clone()),
                reqwest::header::HeaderMap::new(),
            )
        };
        let gate = self
            .dispatcher
            .inventory_gate(&target.mac.to_string())
            .ok_or_else(|| format!("no dispatcher endpoint for target {:?}", target.mac))?;
        let bmc = Arc::new(HttpBmc::with_custom_headers(
            DispatchingHttpClient::new(self.client.clone(), gate)
                .with_proxy_url(self.proxy_url.clone())
                .with_request_observer(self.observer.clone()),
            bmc_url(&target.address)?,
            credentials,
            CacheSettings::with_capacity(32),
            headers,
        ));
        let root = ServiceRoot::new(bmc.clone()).await?;
        let root = match self.expand {
            ExpandPolicy::Advertised => root,
            ExpandPolicy::Off => root.restrict_expand(),
        };
        Ok((root, bmc))
    }
}

#[async_trait]
impl InventorySource for RedfishSource {
    async fn collect(&self, target: Target) -> NodeInventory {
        if let Some(reports) = &self.failure_reports {
            let trace = Arc::new(RequestTrace::failure_documents_only());
            let traced = Self {
                failure_reports: None,
                ..self.clone()
            }
            .with_request_observer(trace.clone());
            let inventory = traced.collect(target.clone()).await;
            if inventory.target_error.is_some() || !inventory.domain_errors.is_empty() {
                reports
                    .save(&target, &inventory, self.expand, trace.take())
                    .await;
            }
            return inventory;
        }
        let collected_at = now_rfc3339();
        let result = self.collect_report(&target).await;
        // Probe only targets whose Redfish collection completed.
        let latency = if result.is_ok() {
            self.measure_latency(&target).await
        } else {
            Vec::new()
        };
        assemble(target, collected_at, result, latency)
    }
}

fn bmc_url(address: &str) -> Result<Url, Box<dyn Error>> {
    let url: Url = if address.starts_with("http://") || address.starts_with("https://") {
        address.parse()?
    } else {
        format!("https://{address}").parse()?
    };
    if url.scheme() == "http" {
        tracing::warn!(
            address = %url,
            "BMC target is configured with http://; Redfish credentials and inventory will not use TLS"
        );
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmc_dispatch::DispatcherConfig;

    fn test_dispatcher() -> Dispatcher {
        Dispatcher::start(
            DispatcherConfig {
                global_max_in_flight: 1,
                bmc_max_in_flight: 1,
                bmc_requests_per_second: 100,
                bmc_burst: 100,
                workflow_queue_capacity: 8,
            },
            ["00:11:22:33:44:55".to_string()],
        )
        .expect("dispatcher")
    }

    #[tokio::test]
    async fn redfish_failure_skips_latency_probe() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let source = RedfishSource::new(true, Duration::from_secs(5), Arc::new(test_dispatcher()))
            .expect("source")
            .with_latency_probe(LatencyProbe::Enabled(tcp_probe::TcpProbeConfig::default()));
        let target = Target {
            kind: crate::models::TargetKind::Compute,
            name: None,
            compute_zone: None,
            node_group: None,
            ip: "127.0.0.1".parse().expect("ip"),
            port: Some(port),
            mac: "00:11:22:33:44:55".parse().expect("mac"),
            address: format!("127.0.0.1:{port}"),
            credentials_profile: None,
            username: "user".to_string(),
            password: "password".to_string(),
            labels: Default::default(),
        };

        let inventory = source.collect(target).await;

        assert!(inventory.target_error.is_some());
        assert!(inventory.latency.is_empty());
    }

    const PUBLIC_SERVICE_ROOT: &str = r##"{
        "@odata.id": "/redfish/v1",
        "@odata.type": "#ServiceRoot.v1_15_0.ServiceRoot",
        "Id": "RootService",
        "Name": "Root Service",
        "RedfishVersion": "1.15.1",
        "Links": {
            "Sessions": {"@odata.id": "/redfish/v1/SessionService/Sessions"}
        },
        "Managers": {"@odata.id": "/redfish/v1/Managers"},
        "Systems": {"@odata.id": "/redfish/v1/Systems"},
        "Chassis": {"@odata.id": "/redfish/v1/Chassis"},
        "UpdateService": {"@odata.id": "/redfish/v1/UpdateService"},
        "Fabrics": {"@odata.id": "/redfish/v1/Fabrics"}
    }"##;

    #[tokio::test]
    async fn proxy_routes_redfish_while_tcp_probes_still_reach_the_bmc() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let bmc = Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
        let bmc_port = bmc.local_addr().unwrap().port();
        // Exactly one direct connection is admitted for the latency probe. It
        // carries no HTTP or TLS payload, even with successful proxy collection.
        let probe_listener = Arc::clone(&bmc);
        let probe = tokio::spawn(async move {
            let (mut stream, _) = probe_listener.accept().await.unwrap();
            let mut byte = [0];
            assert_eq!(stream.read(&mut byte).await.unwrap(), 0);
        });
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_url: Url = format!("http://{}", proxy.local_addr().unwrap())
            .parse()
            .unwrap();
        let logical_origin = format!("http://127.0.0.1:{bmc_port}");
        let root = PUBLIC_SERVICE_ROOT;
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = proxy.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0; 2048];
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let request = String::from_utf8(request).unwrap();
                assert!(
                    request
                        .to_lowercase()
                        .contains("forwarded: mac=\"00:11:22:33:44:55\"")
                );
                assert!(!request.contains("authorization:"));
                assert!(!request.contains("x-auth-token:"));
                let path = request.split_whitespace().nth(1).unwrap().to_string();
                recorded.lock().unwrap().push(path.clone());
                let (status, body) = if path.trim_end_matches('/') == "/redfish/v1" {
                    (200, root)
                } else {
                    (401, "{}")
                };
                stream.write_all(format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
            }
        });
        let dispatcher = Arc::new(test_dispatcher());
        let mut source = RedfishSource::new(false, Duration::from_secs(5), Arc::clone(&dispatcher))
            .unwrap()
            .with_latency_probe(LatencyProbe::Enabled(tcp_probe::TcpProbeConfig {
                attempts: 1,
                min_successes: 1,
                ..Default::default()
            }));
        // Plain HTTP is only injected here; production config requires HTTPS.
        source.proxy_url = Some(proxy_url);
        let target = Target {
            kind: crate::models::TargetKind::Compute,
            name: None,
            compute_zone: None,
            node_group: None,
            ip: "127.0.0.1".parse().unwrap(),
            port: Some(bmc_port),
            mac: "00:11:22:33:44:55".parse().unwrap(),
            address: logical_origin,
            credentials_profile: None,
            username: "must-not-send".into(),
            password: "must-not-send".into(),
            labels: Default::default(),
        };
        let inventory = source.collect(target.clone()).await;
        assert!(
            inventory.target_error.is_none(),
            "{:?}",
            inventory.target_error
        );
        assert!(!inventory.domain_errors.is_empty());
        assert_eq!(
            inventory.latency[0].status,
            crate::models::LatencyStatus::Ok
        );
        assert_eq!(inventory.source.mac, target.mac.to_string());
        assert!(!dispatcher.credentials_rejected(&target.mac.to_string()));
        assert!(
            requests
                .lock()
                .unwrap()
                .iter()
                .any(|path| path == "/redfish/v1/Systems"),
            "requests={:?}, errors={:?}",
            requests.lock().unwrap(),
            inventory.domain_errors
        );
        tokio::time::timeout(Duration::from_secs(2), probe)
            .await
            .unwrap()
            .unwrap();
        server.abort();
        // A dead proxy cannot cause a direct Redfish connection to the BMC.
        assert!(source.collect_report(&target).await.is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(50), bmc.accept())
                .await
                .is_err()
        );
    }

    /// A BMC whose service root is public and which rejects every
    /// authenticated request. Returns its port and the rejected request count.
    async fn spawn_rejecting_bmc() -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let rejected = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&rejected);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let path = String::from_utf8_lossy(&request)
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                let (status, body) = if path.trim_end_matches('/') == "/redfish/v1" {
                    ("200 OK", PUBLIC_SERVICE_ROOT)
                } else {
                    counter.fetch_add(1, Ordering::SeqCst);
                    ("401 Unauthorized", r#"{"error":"unauthorized"}"#)
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
            }
        });
        (port, rejected)
    }

    #[tokio::test]
    async fn rejected_credentials_cost_one_login_per_cycle() {
        use std::sync::atomic::Ordering;

        let (port, rejected) = spawn_rejecting_bmc().await;
        let dispatcher = Arc::new(
            Dispatcher::start(
                DispatcherConfig {
                    global_max_in_flight: 4,
                    bmc_max_in_flight: 4,
                    bmc_requests_per_second: 100,
                    bmc_burst: 100,
                    workflow_queue_capacity: 8,
                },
                ["00:11:22:33:44:55".to_string()],
            )
            .expect("dispatcher"),
        );
        let source = RedfishSource::new(false, Duration::from_secs(5), Arc::clone(&dispatcher))
            .expect("source");
        let target = Target {
            kind: crate::models::TargetKind::Compute,
            name: None,
            compute_zone: None,
            node_group: None,
            ip: "127.0.0.1".parse().expect("ip"),
            port: Some(port),
            mac: "00:11:22:33:44:55".parse().expect("mac"),
            address: format!("http://127.0.0.1:{port}"),
            credentials_profile: None,
            username: "user".to_string(),
            password: "password".to_string(),
            labels: Default::default(),
        };

        let inventory = source.collect(target.clone()).await;
        assert_eq!(
            rejected.load(Ordering::SeqCst),
            1,
            "every domain after the first 401 is skipped locally"
        );
        assert_eq!(
            inventory.source.redfish_version.as_deref(),
            Some("1.15.1"),
            "public service-root data is still reported"
        );
        assert!(
            inventory
                .domain_errors
                .iter()
                .skip(1)
                .all(|error| error.message.contains("request was not sent")),
            "{:?}",
            inventory.domain_errors
        );

        source.collect(target.clone()).await;
        assert_eq!(
            rejected.load(Ordering::SeqCst),
            1,
            "same cycle stays latched"
        );

        dispatcher.clear_credential_rejections();
        source.collect(target).await;
        assert_eq!(
            rejected.load(Ordering::SeqCst),
            2,
            "the next cycle tries once more"
        );
    }

    #[tokio::test]
    async fn disabled_probe_reports_disabled_status() {
        let source = RedfishSource::new(true, Duration::from_secs(5), Arc::new(test_dispatcher()))
            .expect("source")
            .with_latency_probe(LatencyProbe::Disabled);
        let target = Target {
            kind: crate::models::TargetKind::Compute,
            name: None,
            compute_zone: None,
            node_group: None,
            ip: "10.0.0.1".parse().expect("ip"),
            port: None,
            mac: "00:11:22:33:44:55".parse().expect("mac"),
            address: "10.0.0.1".to_string(),
            credentials_profile: None,
            username: "user".to_string(),
            password: "password".to_string(),
            labels: Default::default(),
        };

        let latency = source.measure_latency(&target).await;

        assert_eq!(latency.len(), 1);
        assert_eq!(latency[0].status, crate::models::LatencyStatus::Disabled);
        assert_eq!(latency[0].destination, "10.0.0.1:443");
        assert_eq!(latency[0].attempts, 0);
        assert!(latency[0].min_us.is_none());
        assert_eq!(
            serde_json::to_value(&latency[0]).expect("serialize")["status"],
            "disabled"
        );
    }

    #[tokio::test]
    async fn redfish_source_builds_client() {
        RedfishSource::new(true, Duration::from_secs(30), Arc::new(test_dispatcher()))
            .expect("source");
    }

    #[tokio::test]
    async fn redfish_source_rejects_zero_timeout() {
        let Err(error) = RedfishSource::new(true, Duration::ZERO, Arc::new(test_dispatcher()))
        else {
            panic!("zero timeout should fail");
        };

        assert!(!error.to_string().is_empty());
    }

    #[test]
    fn bmc_url_adds_https_to_bare_address() {
        let url = bmc_url("10.0.0.1").expect("url");

        assert_eq!(url.as_str(), "https://10.0.0.1/");
        assert_eq!(url.port_or_known_default(), Some(443));
    }

    #[test]
    fn bmc_url_keeps_explicit_port() {
        let url = bmc_url("https://bmc.example.com:8443").expect("url");

        assert_eq!(url.as_str(), "https://bmc.example.com:8443/");
    }

    #[test]
    fn bmc_url_uses_scheme_default_port_for_scheme_only_url() {
        let url = bmc_url("http://bmc.example.com").expect("url");

        assert_eq!(url.as_str(), "http://bmc.example.com/");
        assert_eq!(url.port_or_known_default(), Some(80));
    }

    #[test]
    fn bmc_url_rejects_invalid_explicit_url() {
        let error = bmc_url("https://").expect_err("invalid url");

        assert!(!error.to_string().is_empty());
    }
}
