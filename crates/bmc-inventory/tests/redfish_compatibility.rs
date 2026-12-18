// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bmc_dispatch::{
    Dispatcher, DispatcherConfig, DispatchingHttpClient, ObservedBody, ObservedRequest,
    RequestObserver, RequestOutcome,
};
use bmc_inventory::config::Target;
use bmc_inventory::diagnostics::Recorder;
use bmc_inventory::models::{NodeInventory, TargetKind};
use bmc_inventory::source::{InventorySource, LatencyProbe, RedfishSource};
use nv_redfish::bmc_http::{BmcCredentials, HttpClient};
use nv_redfish::core::{BmcError, BmcErrorClass, NoRepair};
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
            // A test can replace a collection through `extra`.
            routes
                .entry(format!("/redfish/v1/{path}"))
                .or_insert_with(|| {
                    json!({
                        "@odata.id": format!("/redfish/v1/{path}"),
                        "@odata.type": format!("#{schema}.{schema}"),
                        "Name": path, "Members": members
                    })
                });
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
                // Query strings are deliberately unmatched: affected BMCs reject $expand.
                let (status, body) = match routes.get(path.trim_end_matches('/')) {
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
                nvos: None,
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

    async fn collect(&self) -> NodeInventory {
        RedfishSource::new(false, Duration::from_secs(5), self.dispatcher())
            .unwrap()
            .with_latency_probe(LatencyProbe::Disabled)
            .collect(self.target.clone())
            .await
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
async fn invalid_chassis_uuids_preserve_inventory() {
    for (vendor, product, uuid) in [
        ("Contoso", "Fixture", "NA"),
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
async fn dell_and_gb300_inventory_avoid_advertised_but_broken_expand() {
    let [ami, nvidia] = ["AMI", "NVIDIA"].map(|vendor| {
        let mut root = root(vendor);
        root["Product"] = json!("GB BMC");
        root["Oem"] = json!({"Ami": {"RtpVersion": "13.09.1"}});
        root
    });
    for mut root in [root("Dell"), ami, nvidia] {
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

fn chassis_collection(ids: &[&str]) -> (String, Value) {
    let members: Vec<Value> = ids
        .iter()
        .map(|id| json!({"@odata.id": format!("/redfish/v1/Chassis/{id}")}))
        .collect();
    (
        "/redfish/v1/Chassis".into(),
        json!({
            "@odata.id": "/redfish/v1/Chassis",
            "@odata.type": "#ChassisCollection.ChassisCollection",
            "Name": "Chassis", "Members@odata.count": members.len(), "Members": members
        }),
    )
}

fn chassis_with_id(id: &str) -> (String, Value) {
    let mut chassis = chassis();
    chassis["@odata.id"] = json!(format!("/redfish/v1/Chassis/{id}"));
    chassis["Id"] = json!(id);
    (format!("/redfish/v1/Chassis/{id}"), chassis)
}

fn chassis_ids(inventory: &NodeInventory) -> Vec<&str> {
    inventory.chassis.iter().map(|c| c.id.as_str()).collect()
}

/// A chassis listed in the collection that returns 404 is reported on its
/// own, and the other chassis are still collected. Seen on a Gigabyte HGX
/// B300 host BMC whose collection lists `HGX_GPU_0` while
/// `GET /redfish/v1/Chassis/HGX_GPU_0` returns 404.
#[tokio::test]
async fn unreadable_chassis_is_reported_and_others_are_kept() {
    let fixture = Fixture::new(
        root("Contoso"),
        chassis(),
        BTreeMap::from([
            chassis_collection(&["1", "HGX_GPU_0", "2"]),
            chassis_with_id("2"),
        ]),
    )
    .await;
    let inventory = fixture.collect().await;

    assert!(inventory.target_error.is_none());
    assert_eq!(chassis_ids(&inventory), ["1", "2"]);
    assert_eq!(
        inventory.domain_errors.len(),
        1,
        "{:?}",
        inventory.domain_errors
    );
    let error = &inventory.domain_errors[0];
    assert_eq!(error.domain, "chassis");
    assert_eq!(error.resource.as_deref(), Some("HGX_GPU_0"));
    assert!(error.message.contains("404"), "{}", error.message);
}

/// A collection whose `$expand` response drops required member fields is
/// read again without `$expand`, on firmware no platform quirk covers.
#[tokio::test]
async fn incomplete_expanded_chassis_are_read_one_at_a_time() {
    // AMI's quirk disables expansion; use an unaffected vendor to test fallback.
    let mut root = root("Contoso");
    root["ProtocolFeaturesSupported"] = json!({
        "ExpandQuery": {"ExpandAll": true, "Levels": true, "NoLinks": true, "MaxLevels": 5}
    });
    // The expanded member keeps only a few keys, as the captured response did.
    let stub = json!({
        "@odata.id": "/redfish/v1/Chassis/1", "@odata.type": "#Chassis.v1_25_0.Chassis",
        "Id": "1", "ChassisType": "RackMount"
    });
    let expanded = json!({
        "@odata.id": "/redfish/v1/Chassis",
        "@odata.type": "#ChassisCollection.ChassisCollection",
        "Name": "Chassis", "Members@odata.count": 1, "Members": [stub]
    });
    let fixture = Fixture::new(
        root,
        chassis(),
        BTreeMap::from([
            ("/redfish/v1/Chassis?$expand=.".into(), expanded.clone()),
            ("/redfish/v1/Chassis?%24expand=.".into(), expanded),
        ]),
    )
    .await;
    let inventory = fixture.collect().await;

    assert!(inventory.target_error.is_none());
    assert!(
        inventory.domain_errors.is_empty(),
        "{:?}",
        inventory.domain_errors
    );
    assert_eq!(chassis_ids(&inventory), ["1"]);
    assert_eq!(inventory.chassis[0].name, "Fixture chassis");
    let requests = fixture.requests.lock().unwrap();
    assert!(
        requests.iter().any(|path| path.contains("expand")),
        "{requests:?}"
    );
    assert!(requests.iter().any(|path| path == "/redfish/v1/Chassis/1"));
}

/// When no listed chassis can be read, the section fails once rather than
/// once per member, so the backend keeps the stored chassis.
#[tokio::test]
async fn no_readable_chassis_is_one_section_error() {
    let fixture = Fixture::new(
        root("Contoso"),
        chassis(),
        BTreeMap::from([chassis_collection(&["Missing_0", "Missing_1"])]),
    )
    .await;
    let inventory = fixture.collect().await;

    assert!(inventory.chassis.is_empty());
    assert_eq!(
        inventory.domain_errors.len(),
        1,
        "{:?}",
        inventory.domain_errors
    );
    assert_eq!(inventory.domain_errors[0].domain, "chassis");
    assert!(inventory.domain_errors[0].resource.is_none());
}

/// An empty fallback cannot turn a failed expanded collection into a healthy
/// empty section, because that would allow stored chassis to be removed.
#[tokio::test]
async fn empty_chassis_fallback_preserves_collection_error() {
    // Keep expansion enabled so the malformed collection triggers fallback.
    let mut root = root("Contoso");
    root["ProtocolFeaturesSupported"] = json!({
        "ExpandQuery": {"ExpandAll": true, "Levels": true, "NoLinks": true, "MaxLevels": 5}
    });
    let expanded = json!({
        "@odata.id": "/redfish/v1/Chassis",
        "@odata.type": "#ChassisCollection.ChassisCollection",
        "Members": []
    });
    let fixture = Fixture::new(
        root,
        chassis(),
        BTreeMap::from([
            chassis_collection(&[]),
            ("/redfish/v1/Chassis?$expand=.".into(), expanded.clone()),
            ("/redfish/v1/Chassis?%24expand=.".into(), expanded),
        ]),
    )
    .await;
    let inventory = fixture.collect().await;

    assert!(inventory.target_error.is_none());
    assert!(inventory.chassis.is_empty());
    assert_eq!(
        inventory.domain_errors.len(),
        1,
        "{:?}",
        inventory.domain_errors
    );
    let error = &inventory.domain_errors[0];
    assert_eq!(error.domain, "chassis");
    assert!(error.resource.is_none());
    assert!(
        error.message.contains("chassis collection"),
        "{}",
        error.message
    );
    assert!(error.message.contains("Name"), "{}", error.message);
    let requests = fixture.requests.lock().unwrap();
    assert!(
        requests.iter().any(|path| path.contains("expand")),
        "{requests:?}"
    );
    assert!(
        requests.iter().any(|path| path == "/redfish/v1/Chassis"),
        "{requests:?}"
    );
}

/// A successful empty initial collection remains a healthy empty section.
#[tokio::test]
async fn empty_initial_chassis_collection_succeeds() {
    let fixture = Fixture::new(
        root("Contoso"),
        chassis(),
        BTreeMap::from([chassis_collection(&[])]),
    )
    .await;
    let inventory = fixture.collect().await;

    assert!(inventory.target_error.is_none());
    assert!(inventory.chassis.is_empty());
    assert!(
        inventory.domain_errors.is_empty(),
        "{:?}",
        inventory.domain_errors
    );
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

fn system_collection(ids: &[&str]) -> (String, Value) {
    (
        "/redfish/v1/Systems".into(),
        json!({
            "@odata.id": "/redfish/v1/Systems",
            "@odata.type": "#ComputerSystemCollection.ComputerSystemCollection",
            "Name": "Systems", "Members": ids.iter().map(|id| json!({
                "@odata.id": format!("/redfish/v1/Systems/{id}")
            })).collect::<Vec<_>>()
        }),
    )
}

fn system_with_id(id: &str) -> (String, Value) {
    let path = format!("/redfish/v1/Systems/{id}");
    (
        path.clone(),
        json!({
            "@odata.id": path, "@odata.type": "#ComputerSystem.v1_25_0.ComputerSystem",
            "Id": id, "Name": "Fixture system", "SystemType": "Physical",
            "UUID": "09013c33-7545-418a-a6c4-6d9143ea9118"
        }),
    )
}

fn root_with_systems(expand: bool) -> Value {
    let mut root = root("Contoso");
    root["Systems"] = json!({"@odata.id": "/redfish/v1/Systems"});
    if expand {
        root["ProtocolFeaturesSupported"] = json!({
            "ExpandQuery": {"ExpandAll": true, "NoLinks": true}
        });
    }
    root
}

#[tokio::test]
async fn unreadable_system_is_reported_and_others_keep_nested_inventory() {
    let mut system = system_with_id("1");
    system.1["SecureBoot"] = json!({"@odata.id": "/redfish/v1/Systems/1/SecureBoot"});
    let fixture = Fixture::new(
        root_with_systems(false),
        chassis(),
        BTreeMap::from([
            system_collection(&["1", "Missing", "2"]),
            system,
            system_with_id("2"),
            (
                "/redfish/v1/Systems/1/SecureBoot".into(),
                json!({
                    "@odata.id": "/redfish/v1/Systems/1/SecureBoot",
                    "@odata.type": "#SecureBoot.v1_1_0.SecureBoot",
                    "Id": "SecureBoot", "Name": "Secure boot", "SecureBootEnable": true
                }),
            ),
        ]),
    )
    .await;
    let inventory = fixture.collect().await;
    assert!(inventory.target_error.is_none());
    assert_eq!(
        inventory
            .systems
            .iter()
            .map(|s| s.id.as_str())
            .collect::<Vec<_>>(),
        ["1", "2"]
    );
    assert_eq!(inventory.systems[0].secure_boot_enabled, Some(true));
    assert_eq!(
        inventory.domain_errors.len(),
        1,
        "{:?}",
        inventory.domain_errors
    );
    assert_eq!(inventory.domain_errors[0].domain, "systems");
    assert_eq!(
        inventory.domain_errors[0].resource.as_deref(),
        Some("Missing")
    );
    assert!(inventory.domain_errors[0].message.contains("404"));
}

#[tokio::test]
async fn malformed_uuids_preserve_the_service_root_and_systems() {
    let mut root = root_with_systems(false);
    root["UUID"] = json!("$DEVICE_UUID");
    let mut invalid = system_with_id("invalid");
    invalid.1["UUID"] = json!("NA");
    let fixture = Fixture::new(
        root,
        chassis(),
        BTreeMap::from([
            system_collection(&["invalid", "1"]),
            invalid,
            system_with_id("1"),
        ]),
    )
    .await;
    let inventory = fixture.collect().await;
    assert!(inventory.target_error.is_none());
    assert!(inventory.domain_errors.is_empty());
    assert_eq!(inventory.source.mac, MAC);
    assert!(inventory.source.service_uuid.is_none());
    assert_eq!(inventory.systems.len(), 2);
    let systems = serde_json::to_value(&inventory.systems).unwrap();
    assert_eq!(systems[0]["id"], "invalid");
    assert_eq!(systems[0].get("uuid"), Some(&Value::Null));
    assert_eq!(systems[1]["id"], "1");
    assert_eq!(systems[1]["uuid"], "09013c33-7545-418a-a6c4-6d9143ea9118");
}

#[tokio::test]
async fn incomplete_expanded_systems_fall_back_to_individual_reads() {
    let expanded = json!({
        "@odata.id": "/redfish/v1/Systems",
        "@odata.type": "#ComputerSystemCollection.ComputerSystemCollection",
        "Name": "Systems", "Members": [{"@odata.id": "/redfish/v1/Systems/1", "Id": "1"}]
    });
    let fixture = Fixture::new(
        root_with_systems(true),
        chassis(),
        BTreeMap::from([
            system_collection(&["1"]),
            system_with_id("1"),
            ("/redfish/v1/Systems?$expand=.".into(), expanded.clone()),
            ("/redfish/v1/Systems?%24expand=.".into(), expanded),
        ]),
    )
    .await;
    let inventory = fixture.collect().await;
    assert_eq!(inventory.systems.len(), 1);
    assert!(
        inventory.domain_errors.is_empty(),
        "{:?}",
        inventory.domain_errors
    );
    let requests = fixture.requests.lock().unwrap();
    assert!(
        requests
            .iter()
            .any(|p| p.starts_with("/redfish/v1/Systems?") && p.contains("expand")),
        "{requests:?}"
    );
    assert!(requests.iter().any(|p| p == "/redfish/v1/Systems/1"));
}

#[tokio::test]
async fn no_readable_systems_preserves_one_section_error() {
    for ids in [vec!["Missing"], vec!["Missing", "AlsoMissing"]] {
        let fixture = Fixture::new(
            root_with_systems(false),
            chassis(),
            BTreeMap::from([system_collection(&ids)]),
        )
        .await;
        let inventory = fixture.collect().await;
        assert!(inventory.systems.is_empty());
        assert_eq!(inventory.domain_errors.len(), 1);
        assert_eq!(inventory.domain_errors[0].domain, "systems");
        assert!(inventory.domain_errors[0].resource.is_none());
    }
}

#[tokio::test]
async fn empty_system_fallback_preserves_original_collection_error() {
    let expanded = json!({
        "@odata.id": "/redfish/v1/Systems",
        "@odata.type": "#ComputerSystemCollection.ComputerSystemCollection",
        "Members": []
    });
    let fixture = Fixture::new(
        root_with_systems(true),
        chassis(),
        BTreeMap::from([
            system_collection(&[]),
            ("/redfish/v1/Systems?$expand=.".into(), expanded.clone()),
            ("/redfish/v1/Systems?%24expand=.".into(), expanded),
        ]),
    )
    .await;
    let inventory = fixture.collect().await;
    assert!(inventory.systems.is_empty());
    assert_eq!(inventory.domain_errors.len(), 1);
    let error = &inventory.domain_errors[0];
    assert_eq!(error.domain, "systems");
    assert!(error.resource.is_none());
    assert!(error.message.contains("systems collection"));
    assert!(error.message.contains("Name"));
}

#[tokio::test]
async fn empty_initial_system_collection_succeeds() {
    let fixture = Fixture::new(
        root_with_systems(false),
        chassis(),
        BTreeMap::from([system_collection(&[])]),
    )
    .await;
    let inventory = fixture.collect().await;
    assert!(inventory.systems.is_empty());
    assert!(
        inventory.domain_errors.is_empty(),
        "{:?}",
        inventory.domain_errors
    );
}

#[derive(Default)]
struct Observed(Mutex<Vec<ObservedRequest>>);

impl RequestObserver for Observed {
    fn observe(&self, request: ObservedRequest) {
        self.0.lock().unwrap().push(request);
    }
}

#[tokio::test]
async fn observer_sees_failed_reads_with_their_bodies() {
    let fixture = Fixture::new(root("Fixture"), chassis(), BTreeMap::new()).await;
    let observed = Arc::new(Observed::default());
    let client = DispatchingHttpClient::new(
        nv_redfish::bmc_http::reqwest::Client::new().unwrap(),
        fixture.dispatcher().inventory_gate(MAC).unwrap(),
    )
    .with_observer(Some(observed.clone()));
    let credentials = BmcCredentials::new("fixture".into(), "fixture".into());
    let url = |path| format!("{}{path}", fixture.target.address).parse().unwrap();
    let headers = Default::default();
    let root_as_number =
        client.get::<u32>(url("/redfish/v1"), &credentials, None, &headers, &NoRepair);
    assert!(root_as_number.await.is_err());
    let missing = client.get::<Value>(url("/unavailable"), &credentials, None, &headers, &NoRepair);
    assert!(missing.await.is_err());

    let observed = observed.0.lock().unwrap();
    assert_eq!(observed.len(), 2);
    let decode = &observed[0];
    assert_eq!(decode.path, "/redfish/v1");
    assert_eq!(decode.outcome, RequestOutcome::DecodeError);
    assert!(decode.error.is_some());
    assert!(
        matches!(&decode.body, Some(ObservedBody::Json(document)) if document["RedfishVersion"] == "1.15.1"),
        "{decode:?}"
    );
    let http = &observed[1];
    assert_eq!(http.path, "/unavailable");
    assert_eq!(http.outcome, RequestOutcome::HttpError);
    assert_eq!(http.status, Some(404));
    assert!(
        matches!(&http.body, Some(ObservedBody::Text(text)) if text.contains("fixture route unavailable")),
        "{http:?}"
    );
}

#[tokio::test]
async fn diagnostics_report_every_request_with_its_body_and_the_inventory() {
    let fixture = Fixture::new(root("Fixture"), chassis(), BTreeMap::new()).await;
    let recorder = Arc::new(Recorder::default());
    let inventory = RedfishSource::new(false, Duration::from_secs(5), fixture.dispatcher())
        .unwrap()
        .with_latency_probe(LatencyProbe::Disabled)
        .with_request_observer(recorder.clone())
        .collect(fixture.target.clone())
        .await;

    let report = serde_json::to_value(recorder.report(&inventory).unwrap()).unwrap();
    let requests = report["requests"].as_array().unwrap();
    let paths: Vec<&str> = requests
        .iter()
        .map(|request| request["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, *fixture.requests.lock().unwrap());
    let chassis = requests
        .iter()
        .find(|request| request["path"] == "/redfish/v1/Chassis/1")
        .unwrap();
    assert_eq!(chassis["outcome"], "ok");
    assert_eq!(chassis["body"]["SerialNumber"], "SYNTHETIC-1");
    assert_eq!(report["bmcMac"], MAC);
    assert_eq!(
        report["inventory"]["chassis"][0]["serialNumber"],
        "SYNTHETIC-1"
    );
    assert!(!report.to_string().contains("127.0.0.1"), "{report}");
}
