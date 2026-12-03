// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bmc_dispatch::{
    Dispatcher, DispatcherConfig, DispatchingHttpClient, ObservedRequest, RequestObserver,
    RequestOutcome,
};
use bmc_inventory::config::Target;
use bmc_inventory::diagnostics::{
    DiagnosticsSettings, FailureReports, FindingKind, Probes, TargetDiagnostics, assemble,
    diagnose_inventory,
};
use bmc_inventory::models::{NodeInventory, TargetKind};
use bmc_inventory::source::{ExpandPolicy, InventorySource, LatencyProbe, RedfishSource};
use nv_redfish::bmc_http::{BmcCredentials, HttpClient};
use nv_redfish::core::{BmcError, BmcErrorClass, NoRepair, Repair};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAC: &str = "00:11:22:33:44:55";

/// Synthetic Redfish responses served through the collector's real HTTP path.
struct Fixture {
    target: Target,
    requests: Arc<Mutex<Vec<String>>>,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new(root: Value, chassis: Value, extra: BTreeMap<String, Value>) -> Self {
        Self::new_with_expanded(root, chassis, extra, BTreeMap::new()).await
    }

    /// `expanded` answers `$expand` reads of its paths.
    async fn new_with_expanded(
        root: Value,
        chassis: Value,
        extra: BTreeMap<String, Value>,
        expanded: BTreeMap<String, Value>,
    ) -> Self {
        let mut routes = extra;
        routes.insert("/redfish/v1".into(), root);
        routes.insert("/redfish/v1/Chassis/1".into(), chassis);
        // Lite-On's root repair also supplies an unadvertised UpdateService link.
        routes.insert(
            "/redfish/v1/UpdateService".into(),
            json!({
                "@odata.id": "/redfish/v1/UpdateService",
                "@odata.type": "#UpdateService.v1_11_0.UpdateService",
                "Id": "UpdateService", "Name": "Update service"
            }),
        );
        for (path, schema, members) in [
            ("Managers", "ManagerCollection", json!([])),
            ("Systems", "ComputerSystemCollection", json!([])),
            (
                "Chassis",
                "ChassisCollection",
                json!([{"@odata.id": "/redfish/v1/Chassis/1"}]),
            ),
        ] {
            routes.insert(
                format!("/redfish/v1/{path}"),
                json!({
                    "@odata.id": format!("/redfish/v1/{path}"),
                    "@odata.type": format!("#{schema}.{schema}"),
                    "Name": path, "Members": members
                }),
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&requests);
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    let read = stream.read(&mut buffer).await.unwrap();
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buffer[..read]);
                }
                let path = String::from_utf8_lossy(&request)
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .to_string();
                recorded.lock().unwrap().push(path.clone());
                // Other query strings are deliberately unmatched: affected BMCs reject $expand.
                let route = match path.split_once('?') {
                    Some((resource, query)) if query.starts_with("$expand=") => {
                        expanded.get(resource)
                    }
                    _ => routes.get(path.trim_end_matches('/')),
                };
                let (status, body) = match route {
                    Some(body) => ("200 OK", body.to_string()),
                    None => (
                        "404 Not Found",
                        json!({"error": "fixture route unavailable"}).to_string(),
                    ),
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        Self {
            target: Target {
                kind: TargetKind::Compute,
                name: None,
                compute_zone: None,
                node_group: None,
                ip: "127.0.0.1".parse().unwrap(),
                port: Some(port),
                mac: MAC.parse().unwrap(),
                address: format!("http://127.0.0.1:{port}"),
                credentials_profile: None,
                username: "fixture".into(),
                password: "fixture".into(),
                labels: Default::default(),
            },
            requests,
            server,
        }
    }

    fn dispatcher(&self) -> Arc<Dispatcher> {
        Arc::new(
            Dispatcher::start(
                DispatcherConfig {
                    global_max_in_flight: 1,
                    bmc_max_in_flight: 1,
                    bmc_requests_per_second: 100,
                    bmc_burst: 100,
                    workflow_queue_capacity: 8,
                },
                [MAC.to_string()],
            )
            .unwrap(),
        )
    }

    fn source(&self) -> RedfishSource {
        RedfishSource::new(false, Duration::from_secs(5), self.dispatcher())
            .unwrap()
            .with_latency_probe(LatencyProbe::Disabled)
    }

    async fn collect(&self) -> NodeInventory {
        self.source().collect(self.target.clone()).await
    }
}

fn root(vendor: &str) -> Value {
    json!({
        "@odata.id": "/redfish/v1", "@odata.type": "#ServiceRoot.v1_15_0.ServiceRoot",
        "Id": "RootService", "Name": "Root Service", "RedfishVersion": "1.15.1",
        "Vendor": vendor,
        "Links": {"Sessions": {"@odata.id": "/redfish/v1/SessionService/Sessions"}},
        "Chassis": {"@odata.id": "/redfish/v1/Chassis"}
    })
}

fn chassis() -> Value {
    json!({
        "@odata.id": "/redfish/v1/Chassis/1", "@odata.type": "#Chassis.v1_25_0.Chassis",
        "Id": "1", "Name": "Fixture chassis", "ChassisType": "RackMount",
        "Model": "Fixture model", "SerialNumber": "SYNTHETIC-1"
    })
}

#[tokio::test]
async fn invalid_chassis_uuids_preserve_inventory_on_affected_platforms() {
    for (vendor, product, uuid) in [
        ("Dell", "Fixture", "$DEVICE_UUID"),
        ("WIWYNN", "Fixture", "STATIC:3:0"),
        ("Nvidia", "BlueField-3 DPU", ""),
    ] {
        let mut root = root(vendor);
        root["Product"] = json!(product);
        let mut chassis = chassis();
        chassis["UUID"] = json!(uuid);
        let fixture = Fixture::new(root, chassis, BTreeMap::new()).await;
        let inventory = fixture.collect().await;
        assert!(
            inventory.target_error.is_none(),
            "{vendor}: {:?}",
            inventory.target_error
        );
        assert!(
            inventory.domain_errors.is_empty(),
            "{vendor}: {:?}",
            inventory.domain_errors
        );
        assert_eq!(inventory.chassis.len(), 1, "{vendor}");
        assert_eq!(
            inventory.chassis[0].serial_number.as_deref(),
            Some("SYNTHETIC-1")
        );
        assert_eq!(inventory.source.mac, MAC);
    }
}

#[tokio::test]
async fn gb300_inventory_avoids_advertised_but_broken_expand() {
    for mut root in [root("AMI"), root("NVIDIA")] {
        root["Product"] = json!("GB BMC");
        root["Oem"] = json!({"Ami": {"RtpVersion": "13.09.1"}});
        root["ProtocolFeaturesSupported"] = json!({
            "ExpandQuery": {"ExpandAll": true, "NoLinks": true}
        });
        let fixture = Fixture::new(root, chassis(), BTreeMap::new()).await;
        let inventory = fixture.collect().await;
        assert!(inventory.target_error.is_none());
        assert!(
            inventory.domain_errors.is_empty(),
            "{:?}",
            inventory.domain_errors
        );
        assert_eq!(inventory.chassis.len(), 1);
        let requests = fixture.requests.lock().unwrap();
        assert!(requests.iter().any(|path| path == "/redfish/v1/Chassis/1"));
        assert!(
            requests.iter().all(|path| !path.contains('?')),
            "{requests:?}"
        );
    }
}

#[tokio::test]
async fn liteon_power_supply_repairs_preserve_state_and_inventory() {
    for (state, expected) in [("Standby", "StandbySpare"), ("Sleep", "StandbyOffline")] {
        let mut chassis = chassis();
        chassis["Status"] = json!({"State": state});
        chassis["PowerSubsystem"] = json!({"@odata.id": "/redfish/v1/Chassis/1/PowerSubsystem"});
        let fixture = Fixture::new(root("LITE-ON"), chassis, BTreeMap::from([
            ("/redfish/v1/Chassis/1/PowerSubsystem".into(), json!({
                "@odata.id": "/redfish/v1/Chassis/1/PowerSubsystem",
                "@odata.type": "#PowerSubsystem.v1_1_0.PowerSubsystem", "Id": "PowerSubsystem", "Name": "Power",
                "PowerSupplies": {"@odata.id": "/redfish/v1/Chassis/1/PowerSubsystem/PowerSupplies"}
            })),
            ("/redfish/v1/Chassis/1/PowerSubsystem/PowerSupplies".into(), json!({
                "@odata.id": "/redfish/v1/Chassis/1/PowerSubsystem/PowerSupplies",
                "@odata.type": "#PowerSupplyCollection.PowerSupplyCollection", "Name": "Power supplies",
                "Members": [{"@odata.id": "/redfish/v1/Chassis/1/PowerSubsystem/PowerSupplies/1"}]
            })),
            ("/redfish/v1/Chassis/1/PowerSubsystem/PowerSupplies/1".into(), json!({
                "@odata.id": "/redfish/v1/Chassis/1/PowerSubsystem/PowerSupplies/1",
                "@odata.type": "#PowerSupply.v1_5_0.PowerSupply", "Id": "1", "Name": "PSU",
                "Model": "Fixture PSU", "Status": {"State": state},
                "LocationIndicatorActive": {"State": "Off"}
            })),
        ])).await;
        let inventory = fixture.collect().await;
        assert!(inventory.target_error.is_none());
        assert!(
            inventory.domain_errors.is_empty(),
            "{:?}",
            inventory.domain_errors
        );
        let chassis = &inventory.chassis[0];
        assert_eq!(
            chassis.status.as_ref().unwrap().state.as_deref(),
            Some(expected)
        );
        assert_eq!(chassis.power_supplies.len(), 1);
        assert_eq!(
            chassis.power_supplies[0].model.as_deref(),
            Some("Fixture PSU")
        );
        assert_eq!(
            chassis.power_supplies[0]
                .status
                .as_ref()
                .unwrap()
                .state
                .as_deref(),
            Some(expected)
        );
    }
}

#[tokio::test]
async fn dispatched_errors_preserve_decode_failures_and_response_bodies() {
    let fixture = Fixture::new(root("Fixture"), chassis(), BTreeMap::new()).await;
    let dispatcher = fixture.dispatcher();
    let client = DispatchingHttpClient::new(
        nv_redfish::bmc_http::reqwest::Client::new().unwrap(),
        dispatcher.inventory_gate(MAC).unwrap(),
    );
    let credentials = BmcCredentials::new("fixture".into(), "fixture".into());
    let url = format!("{}/redfish/v1", fixture.target.address)
        .parse()
        .unwrap();
    let error = client
        .get::<u32>(url, &credentials, None, &Default::default(), &NoRepair)
        .await
        .unwrap_err();
    assert_eq!(error.error_class(), BmcErrorClass::ResponseParse);
    assert!(error.into_decode_error().is_ok());

    let url = format!("{}/unavailable", fixture.target.address)
        .parse()
        .unwrap();
    let error = client
        .get::<Value>(url, &credentials, None, &Default::default(), &NoRepair)
        .await
        .unwrap_err();
    assert_eq!(
        error.error_class(),
        BmcErrorClass::HttpResponse { status: 404 }
    );
    assert!(
        error
            .response_body()
            .unwrap()
            .contains("fixture route unavailable")
    );
    assert!(error.into_decode_error().is_err());
}

#[derive(Default)]
struct Observed(Mutex<Vec<ObservedRequest>>);

impl RequestObserver for Observed {
    fn observe(&self, request: ObservedRequest) {
        self.0.lock().unwrap().push(request);
    }
}

struct Rename;

impl Repair for Rename {
    fn repair(&self, document: &mut Value) {
        document["Name"] = json!("Repaired");
    }
}

#[tokio::test]
async fn dispatched_reads_report_raw_documents_and_failures_to_an_observer() {
    let fixture = Fixture::new_with_expanded(
        root("Fixture"),
        chassis(),
        BTreeMap::new(),
        expanded_chassis(chassis()),
    )
    .await;
    let observed = Arc::new(Observed::default());
    let client = DispatchingHttpClient::new(
        nv_redfish::bmc_http::reqwest::Client::new().unwrap(),
        fixture.dispatcher().inventory_gate(MAC).unwrap(),
    )
    .with_request_observer(Some(observed.clone()));
    let credentials = BmcCredentials::new("fixture".into(), "fixture".into());
    let mut results = Vec::new();
    for path in [
        "/redfish/v1",
        "/redfish/v1/Chassis?$expand=.",
        "/unavailable",
    ] {
        let url = format!("{}{path}", fixture.target.address).parse().unwrap();
        results.push(
            client
                .get::<Value>(url, &credentials, None, &Default::default(), &Rename)
                .await,
        );
    }

    assert_eq!(results[0].as_ref().unwrap()["Name"], "Repaired");
    let observed = observed.0.lock().unwrap();
    let paths: Vec<_> = observed.iter().map(|read| read.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "/redfish/v1",
            "/redfish/v1/Chassis?$expand=.",
            "/unavailable"
        ]
    );
    assert!(observed.iter().all(|read| read.method == "GET"));
    assert_eq!(
        observed[0].document.as_ref().unwrap()["Name"],
        "Root Service"
    );
    assert_eq!(
        (observed[0].outcome, observed[0].error.as_ref()),
        (RequestOutcome::Ok, None)
    );
    assert_eq!(
        observed[1].document.as_ref().unwrap()["Members"][0]["SerialNumber"],
        "SYNTHETIC-1"
    );
    assert_eq!(observed[2].document, None);
    assert_eq!(
        (observed[2].outcome, observed[2].status),
        (RequestOutcome::HttpError, Some(404))
    );
    assert!(
        observed[2]
            .text
            .as_deref()
            .unwrap()
            .contains("fixture route unavailable")
    );
}

fn advertise_expand(root: &mut Value) {
    root["ProtocolFeaturesSupported"] = json!({
        "ExpandQuery": {"ExpandAll": true, "NoLinks": true, "Levels": true, "MaxLevels": 6}
    });
}

/// `$expand` reads of the chassis collection inline `member`.
fn expanded_chassis(member: Value) -> BTreeMap<String, Value> {
    BTreeMap::from([(
        "/redfish/v1/Chassis".into(),
        json!({
            "@odata.id": "/redfish/v1/Chassis",
            "@odata.type": "#ChassisCollection.ChassisCollection",
            "Name": "Chassis", "Members": [member]
        }),
    )])
}

/// Inventory diagnostics for the fixture's BMC, without attestation or probes.
async fn diagnose(fixture: &Fixture) -> TargetDiagnostics {
    let inventory = diagnose_inventory(&fixture.source(), &fixture.target)
        .await
        .unwrap();
    assemble(
        &fixture.target,
        inventory,
        Err("not collected in this test"),
        Probes::default(),
        Duration::from_secs(5),
    )
}

fn finding_kinds(report: &TargetDiagnostics) -> Vec<FindingKind> {
    report.findings.iter().map(|finding| finding.kind).collect()
}

/// A chassis collection whose `$expand` drops the member's `Name`.
fn expanded_chassis_without_name() -> BTreeMap<String, Value> {
    let mut stub = chassis();
    stub.as_object_mut().unwrap().remove("Name");
    expanded_chassis(stub)
}

#[tokio::test]
async fn diagnostics_show_expand_failing_a_collection_that_member_reads_recover() {
    let mut root = root("Fixture");
    advertise_expand(&mut root);
    root["Fabrics"] = json!({"@odata.id": "/redfish/v1/Fabrics"});
    let mut complete = chassis();
    complete["Oem"] = json!({"Fixture": {
        "Self": "https://192.0.2.99/redfish/v1/Chassis/1",
        "Help": "See https://192.0.2.99/help"
    }});
    let mut fixture = Fixture::new_with_expanded(
        root,
        complete,
        BTreeMap::new(),
        expanded_chassis_without_name(),
    )
    .await;
    fixture.target.password = "diagnostics-secret".into();

    let report = diagnose(&fixture).await;

    let service_root = report.service_root.as_ref().unwrap();
    assert_eq!(service_root.vendor.as_deref(), Some("Fixture"));
    assert!(service_root.protocol_features_supported.is_some());
    let collection = &report.inventory;
    assert_eq!(collection.expand, ExpandPolicy::Advertised);
    assert!(collection.used_expand);
    assert_eq!(collection.inventory["chassis"], json!([]));
    let expanded = collection
        .requests
        .iter()
        .find(|read| read.path.starts_with("/redfish/v1/Chassis?$expand="))
        .unwrap();
    assert_eq!(expanded.outcome, RequestOutcome::DecodeError);
    assert!(
        expanded.error.as_deref().unwrap().contains("Name"),
        "{:?}",
        expanded.error
    );
    assert!(
        expanded.document.as_ref().unwrap()["Members"][0]
            .get("Name")
            .is_none()
    );
    let fabrics = collection
        .requests
        .iter()
        .find(|read| read.path.starts_with("/redfish/v1/Fabrics"))
        .unwrap();
    assert_eq!(
        (fabrics.outcome, fabrics.status),
        (RequestOutcome::HttpError, Some(404))
    );

    let comparison = report.expand_comparison.as_ref().unwrap();
    assert!(report.expand_comparison_skipped.is_none());
    assert_eq!(comparison.run.expand, ExpandPolicy::Off);
    assert!(!comparison.run.used_expand);
    assert_eq!(
        comparison.run.inventory["chassis"][0]["serialNumber"],
        "SYNTHETIC-1"
    );
    let differences: Vec<_> = comparison
        .differences
        .iter()
        .map(|difference| difference.path.as_str())
        .collect();
    assert!(
        differences.contains(&"/chassis") && differences.contains(&"/domainErrors"),
        "{differences:?}"
    );
    let incomplete = &report.incomplete_expanded_members;
    assert_eq!(incomplete.len(), 1, "{incomplete:?}");
    assert_eq!(incomplete[0].member, "/redfish/v1/Chassis/1");
    assert!(
        incomplete[0]
            .expanded_read
            .starts_with("/redfish/v1/Chassis?$expand=")
    );
    // The member's own read also has the `Oem` block the stub lacks.
    assert_eq!(incomplete[0].missing_properties, ["Name", "Oem"]);
    let kinds = finding_kinds(&report);
    for kind in [
        FindingKind::DomainError,
        FindingKind::RequestFailed,
        FindingKind::IncompleteExpandedMember,
        FindingKind::ExpandChangesInventory,
    ] {
        assert!(kinds.contains(&kind), "{:#?}", report.findings);
    }
    let failed: Vec<_> = report
        .findings
        .iter()
        .filter(|finding| finding.kind == FindingKind::RequestFailed)
        .filter_map(|finding| finding.subject.as_deref())
        .collect();
    assert!(
        failed
            .iter()
            .any(|subject| subject.starts_with("GET /redfish/v1/Chassis?$expand="))
            && failed
                .iter()
                .any(|subject| subject.starts_with("GET /redfish/v1/Fabrics")),
        "{failed:?}"
    );

    // Recorded reads keep resource paths but no BMC address, and the report
    // never carries credentials.
    let member = comparison
        .run
        .requests
        .iter()
        .find(|read| read.path == "/redfish/v1/Chassis/1")
        .unwrap();
    assert_eq!(
        member.document.as_ref().unwrap()["Oem"]["Fixture"],
        json!({"Self": "/redfish/v1/Chassis/1", "Help": "See [URL_REDACTED]"})
    );
    let reads = serde_json::to_string(&[&collection.requests, &comparison.run.requests]).unwrap();
    assert!(
        !reads.contains("192.0.2.99") && !reads.contains("127.0.0.1"),
        "{reads}"
    );
    assert!(
        !serde_json::to_string(&report)
            .unwrap()
            .contains("diagnostics-secret")
    );
}

#[tokio::test]
async fn diagnostics_find_collections_the_bmc_returns_in_pages() {
    let mut root = root("Fixture");
    advertise_expand(&mut root);
    let mut expanded = expanded_chassis(chassis());
    let page = expanded.get_mut("/redfish/v1/Chassis").unwrap();
    page["Members@odata.count"] = json!(2);
    page["Members@odata.nextLink"] = json!("/redfish/v1/Chassis?$skip=1");
    let fixture = Fixture::new_with_expanded(root, chassis(), BTreeMap::new(), expanded).await;

    let report = diagnose(&fixture).await;

    // The inventory holds the first page's chassis and no error: only the
    // finding shows that the second page is missing.
    assert_eq!(
        report.inventory.inventory["chassis"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let partial: Vec<_> = report
        .findings
        .iter()
        .filter(|finding| finding.kind == FindingKind::PartialCollection)
        .filter_map(|finding| finding.subject.as_deref())
        .collect();
    assert_eq!(partial.len(), 1, "{:#?}", report.findings);
    assert!(
        partial[0].starts_with("GET /redfish/v1/Chassis?$expand="),
        "{partial:?}"
    );
}

/// A new directory under the system temporary directory, removed on drop.
struct TemporaryDirectory(std::path::PathBuf);

impl TemporaryDirectory {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        Self(std::env::temp_dir().join(format!(
            "fleetint-failure-reports-{}-{nanos}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )))
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn failure_reports(directory: &std::path::Path) -> FailureReports {
    FailureReports::new(
        directory.to_path_buf(),
        DiagnosticsSettings {
            bmc_proxy: false,
            insecure_tls: false,
            timeout_seconds: 5,
            bmc_max_in_flight: 1,
            bmc_requests_per_second: 1_000,
            bmc_burst: 1_000,
            attestation: false,
        },
    )
}

#[tokio::test]
async fn failed_collections_save_a_report_of_the_requests_they_sent() {
    let directory = TemporaryDirectory::new();
    // Modeled on an AMI BMC that pages its expanded chassis collection and
    // inlines members without `Name`.
    let mut root = root("AMI");
    advertise_expand(&mut root);
    let mut expanded = expanded_chassis_without_name();
    let page = expanded.get_mut("/redfish/v1/Chassis").unwrap();
    page["Members@odata.count"] = json!(2);
    page["Members@odata.nextLink"] = json!("/redfish/v1/Chassis?$skip=1");
    let mut fixture = Fixture::new_with_expanded(root, chassis(), BTreeMap::new(), expanded).await;
    fixture.target.password = "failure-report-secret".into();

    let inventory = fixture
        .source()
        .with_failure_reports(failure_reports(&directory.0))
        .collect(fixture.target.clone())
        .await;

    assert!(!inventory.domain_errors.is_empty());
    let reports = FailureReports::load(&directory.0, MAC).await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    let report = &reports[0]["targets"][0];
    assert_eq!(report["bmcMac"], MAC);
    assert_eq!(report["serviceRoot"]["vendor"], "AMI");
    assert!(report["serviceRoot"]["protocolFeaturesSupported"].is_object());
    let kinds: Vec<_> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|finding| finding["kind"].as_str().unwrap())
        .collect();
    for kind in ["domainError", "requestFailed", "partialCollection"] {
        assert!(kinds.contains(&kind), "{kind} missing from {kinds:?}");
    }
    // The report keeps the service root and the document of the failed read.
    let requests = report["inventory"]["requests"].as_array().unwrap();
    let expanded = requests
        .iter()
        .find(|read| {
            read["path"]
                .as_str()
                .unwrap()
                .starts_with("/redfish/v1/Chassis?$expand=")
        })
        .unwrap();
    assert_eq!(expanded["outcome"], "decodeError");
    assert!(expanded["document"]["Members"][0].get("Name").is_none());
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert_eq!(requests[0]["path"], "/redfish/v1");
    assert_eq!(requests[0]["document"]["Vendor"], "AMI");
    assert!(!reports[0].to_string().contains("failure-report-secret"));
}

#[tokio::test]
async fn successful_collections_save_no_report() {
    let directory = TemporaryDirectory::new();
    let fixture = Fixture::new(root("Fixture"), chassis(), BTreeMap::new()).await;

    let inventory = fixture
        .source()
        .with_failure_reports(failure_reports(&directory.0))
        .collect(fixture.target.clone())
        .await;

    assert!(inventory.target_error.is_none() && inventory.domain_errors.is_empty());
    assert!(FailureReports::load(&directory.0, MAC).await.is_empty());
}

#[tokio::test]
async fn diagnostics_hold_no_secrets_or_network_details() {
    let mut root = root("Fixture");
    root["Oem"] = json!({"Fixture": {"Contact": "admin@example.com via 192.0.2.77"}});
    let mut chassis = chassis();
    chassis["Oem"] = json!({"Fixture": {
        "HostName": "bmc-01.example.com",
        "Password": "hunter2",
        "SNMP": {"CommunityString": "s3cret"},
        "IPv4Addresses": [{"Address": "192.0.2.10", "Gateway": "192.0.2.1"}],
        "Note": "uplink fe80::1 with Bearer opaque-token-value"
    }});
    let mut fixture = Fixture::new(root, chassis, BTreeMap::new()).await;
    fixture.target.password = "diagnostics-secret".into();

    let report = serde_json::to_string(&diagnose(&fixture).await).unwrap();

    for secret in [
        "diagnostics-secret",
        "hunter2",
        "s3cret",
        "opaque-token-value",
        "bmc-01.example.com",
        "192.0.2",
        "fe80::1",
        "127.0.0.1",
        "admin@example.com",
    ] {
        assert!(!report.contains(secret), "{secret} left in {report}");
    }
    // Hardware identifiers stay: inventory uploads them, and diagnosis
    // needs them.
    assert!(report.contains("SYNTHETIC-1"), "{report}");
    assert!(report.contains("[REDACTED]"), "{report}");
}

#[tokio::test]
async fn diagnostics_keep_their_trace_on_a_source_that_saves_failure_reports() {
    let directory = TemporaryDirectory::new();
    let mut root = root("Fixture");
    advertise_expand(&mut root);
    let fixture = Fixture::new_with_expanded(
        root,
        chassis(),
        BTreeMap::new(),
        expanded_chassis_without_name(),
    )
    .await;
    let source = fixture
        .source()
        .with_failure_reports(failure_reports(&directory.0));

    let inventory = diagnose_inventory(&source, &fixture.target).await.unwrap();

    assert!(!inventory.collection.requests.is_empty());
    assert!(inventory.service_root.is_some());
    assert!(inventory.comparison.is_some());
    assert!(FailureReports::load(&directory.0, MAC).await.is_empty());
}

#[tokio::test]
async fn diagnostics_skip_the_comparison_when_expand_cannot_change_reads() {
    let fixture = Fixture::new(root("Fixture"), chassis(), BTreeMap::new()).await;

    let report = diagnose(&fixture).await;

    assert!(!report.inventory.used_expand);
    assert_eq!(
        report.inventory.inventory["chassis"][0]["serialNumber"],
        "SYNTHETIC-1"
    );
    assert!(report.expand_comparison.is_none());
    assert_eq!(
        report.expand_comparison_skipped,
        Some("the BMC does not advertise $expand")
    );
    assert_eq!(
        fixture.requests.lock().unwrap().len(),
        report.inventory.requests.len()
    );
    assert!(report.findings.is_empty(), "{:#?}", report.findings);
}

#[tokio::test]
async fn diagnostics_find_placeholder_identities() {
    let mut chassis = chassis();
    chassis["SerialNumber"] = json!("N/A");
    let fixture = Fixture::new(root("Fixture"), chassis, BTreeMap::new()).await;

    let report = diagnose(&fixture).await;

    assert_eq!(finding_kinds(&report), [FindingKind::PlaceholderValue]);
    assert_eq!(
        report.findings[0].subject.as_deref(),
        Some("/redfish/v1/Chassis/1 serialNumber")
    );
}
