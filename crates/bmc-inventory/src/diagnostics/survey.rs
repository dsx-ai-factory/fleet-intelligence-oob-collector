// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! A bounded read of the BMC's main collections, independent of how
//! collection reads them. Collection stops at the first member of a
//! collection that fails, so one bad member hides every member after it;
//! the survey reads every page and every member on its own, and keeps going.

use std::collections::BTreeSet;
use std::time::SystemTime;

use nv_redfish::core::EdmDateTimeOffset;
use serde::Serialize;
use serde_json::Value;

use super::{DocumentReader, Finding, FindingKind, RecordedRequest, member_paths, resource_path};

/// The collections the survey reads, at their standard paths.
const COLLECTIONS: &[&str] = &[
    "/redfish/v1/Systems",
    "/redfish/v1/Chassis",
    "/redfish/v1/Managers",
    "/redfish/v1/UpdateService/FirmwareInventory",
];
/// The most documents one survey reads.
const MAX_READS: usize = 1000;
/// The most pages the survey follows in one collection.
const MAX_PAGES: usize = 100;
/// Properties every Redfish resource has.
const REQUIRED_PROPERTIES: &[&str] = &["@odata.id", "@odata.type", "Id", "Name"];
/// `Status.State` values of a resource that is not ready to report, such
/// as an HGX BMC that is still booting.
const NOT_READY_STATES: &[&str] = &[
    "Starting",
    "Updating",
    "InTest",
    "Deferring",
    "UnavailableOffline",
];
/// The largest difference from the collector's clock a BMC clock can have
/// before it is a finding. Attestation evidence and certificates depend on it.
const MAX_CLOCK_OFFSET_SECONDS: i64 = 300;

/// What the survey read.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Survey {
    pub collections: Vec<SurveyedCollection>,
    /// The BMC's managers: what runs the BMC, and its clock.
    pub managers: Vec<ManagerSummary>,
    /// Why the survey stopped before reading everything, if it did.
    pub stopped: Option<String>,
    /// Every survey read, as sent and received.
    pub requests: Vec<RecordedRequest>,
    #[serde(skip)]
    pub(super) findings: Vec<Finding>,
}

/// One collection, read across all its pages.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SurveyedCollection {
    pub path: String,
    pub pages: usize,
    /// The collection's `Members@odata.count`.
    pub reported_count: Option<u64>,
    /// Distinct members listed across all pages.
    pub members: usize,
    /// Listed members whose own read failed.
    pub unreadable_members: Vec<String>,
}

/// One manager, usually the BMC itself.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagerSummary {
    pub path: String,
    pub manager_type: Option<String>,
    pub manufacturer: Option<String>,
    pub model: Option<String>,
    pub firmware_version: Option<String>,
    pub state: Option<String>,
    pub health: Option<String>,
    pub date_time: Option<String>,
    /// The manager's clock minus the collector's, in seconds.
    pub clock_offset_seconds: Option<i64>,
}

/// Reads the main collections whole, each member on its own, at most
/// [`MAX_READS`] documents. The caller fills `requests` from the reader's
/// trace.
pub async fn survey(reader: &dyn DocumentReader) -> Survey {
    let mut survey = Survey::default();
    let mut reads = 0;
    for path in COLLECTIONS {
        if !read_collection(reader, path, &mut reads, &mut survey).await {
            survey.stopped = Some(format!(
                "reached the {MAX_READS} documents a survey reads at {path}"
            ));
            survey.findings.push(Finding {
                kind: FindingKind::SurveyIncomplete,
                subject: Some((*path).to_string()),
                message: format!("the survey stopped after {MAX_READS} documents"),
            });
            break;
        }
    }
    survey
}

/// Reads one collection and its members. Returns `false` when the read
/// budget ran out.
async fn read_collection(
    reader: &dyn DocumentReader,
    path: &str,
    reads: &mut usize,
    survey: &mut Survey,
) -> bool {
    let mut collection = SurveyedCollection {
        path: path.to_string(),
        pages: 0,
        reported_count: None,
        members: 0,
        unreadable_members: Vec::new(),
    };
    let mut members = Vec::new();
    let mut listed = BTreeSet::new();
    let mut pages = BTreeSet::new();
    let mut next = Some(path.to_string());
    while let Some(page_path) = next.take() {
        if !pages.insert(page_path.clone()) || pages.len() > MAX_PAGES {
            survey.findings.push(Finding {
                kind: FindingKind::MemberCountMismatch,
                subject: Some(path.to_string()),
                message: format!(
                    "the next link {page_path} repeats a page or leads past {MAX_PAGES} pages"
                ),
            });
            break;
        }
        if *reads == MAX_READS {
            return false;
        }
        *reads += 1;
        let page = match reader.read(&page_path).await {
            Ok(page) => page,
            Err(error) => {
                if collection.pages == 0 && error.status == Some(404) {
                    // A BMC without this collection is not a finding.
                    survey.collections.push(collection);
                    return true;
                }
                survey.findings.push(Finding {
                    kind: FindingKind::UnreadableMember,
                    subject: Some(page_path),
                    message: format!("a page of {path} could not be read: {error}"),
                });
                break;
            }
        };
        collection.pages += 1;
        if collection.reported_count.is_none() {
            collection.reported_count = page.get("Members@odata.count").and_then(Value::as_u64);
        }
        for member in member_paths(&page) {
            if listed.insert(member.clone()) {
                members.push(member);
            } else {
                survey.findings.push(Finding {
                    kind: FindingKind::DuplicateMember,
                    subject: Some(member),
                    message: format!("{path} lists this member more than once"),
                });
            }
        }
        next = page
            .get("Members@odata.nextLink")
            .and_then(Value::as_str)
            .map(resource_path);
    }
    collection.members = members.len();
    if let Some(count) = collection.reported_count
        && usize::try_from(count).ok() != Some(members.len())
    {
        survey.findings.push(Finding {
            kind: FindingKind::MemberCountMismatch,
            subject: Some(path.to_string()),
            message: format!(
                "the BMC counts {count} members but lists {} across {} pages",
                members.len(),
                collection.pages
            ),
        });
    }
    for member in members {
        if *reads == MAX_READS {
            survey.collections.push(collection);
            return false;
        }
        *reads += 1;
        match reader.read(&member).await {
            Ok(document) => {
                check_resource(&member, &document, &mut survey.findings);
                if path == "/redfish/v1/Managers" {
                    let manager = summarize_manager(&member, &document);
                    if let Some(offset) = manager.clock_offset_seconds
                        && offset.abs() > MAX_CLOCK_OFFSET_SECONDS
                    {
                        survey.findings.push(Finding {
                            kind: FindingKind::ClockSkew,
                            subject: Some(member.clone()),
                            message: format!(
                                "the manager's clock is {offset} seconds off the collector's"
                            ),
                        });
                    }
                    survey.managers.push(manager);
                }
            }
            Err(error) => {
                survey.findings.push(Finding {
                    kind: FindingKind::UnreadableMember,
                    subject: Some(member.clone()),
                    message: format!("{path} lists this member, but reading it failed: {error}"),
                });
                collection.unreadable_members.push(member);
            }
        }
    }
    survey.collections.push(collection);
    true
}

fn check_resource(path: &str, document: &Value, findings: &mut Vec<Finding>) {
    let missing: Vec<&str> = REQUIRED_PROPERTIES
        .iter()
        .copied()
        .filter(|property| document.get(property).is_none_or(Value::is_null))
        .collect();
    if !missing.is_empty() {
        findings.push(Finding {
            kind: FindingKind::MissingRequiredProperty,
            subject: Some(path.to_string()),
            message: format!(
                "the resource lacks {}, which every resource has",
                missing.join(", ")
            ),
        });
    }
    if let Some(state) = document.pointer("/Status/State").and_then(Value::as_str)
        && NOT_READY_STATES.contains(&state)
    {
        findings.push(Finding {
            kind: FindingKind::ResourceNotReady,
            subject: Some(path.to_string()),
            message: format!(
                "the BMC reports this resource as {state}, so its data can be incomplete"
            ),
        });
    }
}

fn summarize_manager(path: &str, document: &Value) -> ManagerSummary {
    let text = |pointer: &str| {
        document
            .pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let date_time = text("/DateTime");
    ManagerSummary {
        path: path.to_string(),
        manager_type: text("/ManagerType"),
        manufacturer: text("/Manufacturer"),
        model: text("/Model"),
        firmware_version: text("/FirmwareVersion"),
        state: text("/Status/State"),
        health: text("/Status/Health"),
        clock_offset_seconds: date_time.as_deref().and_then(clock_offset_seconds),
        date_time,
    }
}

fn clock_offset_seconds(date_time: &str) -> Option<i64> {
    let manager = SystemTime::try_from(date_time.parse::<EdmDateTimeOffset>().ok()?).ok()?;
    let now = SystemTime::now();
    let seconds = |difference: std::time::Duration| i64::try_from(difference.as_secs()).ok();
    match manager.duration_since(now) {
        Ok(ahead) => seconds(ahead),
        Err(behind) => seconds(behind.duration()).map(|seconds| -seconds),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use serde_json::json;

    use super::super::{DocumentFuture, ReadError};
    use super::*;

    /// Serves `documents` by path; any other path fails like a 404.
    struct Bmc {
        documents: HashMap<String, Value>,
        reads: Mutex<Vec<String>>,
    }

    impl DocumentReader for Bmc {
        fn read<'a>(&'a self, path: &'a str) -> DocumentFuture<'a> {
            self.reads.lock().unwrap().push(path.to_string());
            let document = self.documents.get(path).cloned().ok_or_else(|| ReadError {
                status: Some(404),
                message: "status 404".into(),
            });
            Box::pin(async move { document })
        }
    }

    fn resource(path: &str, fields: Value) -> (String, Value) {
        let id = path.rsplit('/').next().unwrap();
        let mut document = json!({
            "@odata.id": path, "@odata.type": "#Resource.v1_0_0.Resource",
            "Id": id, "Name": id
        });
        document
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        (path.to_string(), document)
    }

    fn links(paths: &[&str]) -> Value {
        Value::Array(
            paths
                .iter()
                .map(|path| json!({"@odata.id": path}))
                .collect(),
        )
    }

    #[tokio::test]
    async fn every_page_and_member_is_read_and_problems_do_not_stop_the_survey() {
        let now = time::OffsetDateTime::now_utc()
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let documents = HashMap::from([
            (
                "/redfish/v1/Chassis".to_string(),
                json!({
                    "Members": links(&["/redfish/v1/Chassis/GPU_0", "/redfish/v1/Chassis/Stub"]),
                    "Members@odata.count": 4,
                    "Members@odata.nextLink": "https://192.0.2.10/redfish/v1/Chassis?$skip=2"
                }),
            ),
            (
                "/redfish/v1/Chassis?$skip=2".to_string(),
                json!({
                    "Members": links(&["/redfish/v1/Chassis/Stub", "/redfish/v1/Chassis/Self"]),
                    "Members@odata.count": 4
                }),
            ),
            (
                "/redfish/v1/Chassis/Stub".to_string(),
                json!({"@odata.id": "/redfish/v1/Chassis/Stub", "Id": "Stub"}),
            ),
            resource(
                "/redfish/v1/Chassis/Self",
                json!({"Status": {"State": "Starting"}}),
            ),
            (
                "/redfish/v1/Managers".to_string(),
                json!({"Members": links(&["/redfish/v1/Managers/BMC", "/redfish/v1/Managers/Skewed"])}),
            ),
            resource(
                "/redfish/v1/Managers/BMC",
                json!({
                    "ManagerType": "BMC", "Model": "AST2600", "FirmwareVersion": "1.10.00",
                    "DateTime": now, "Status": {"State": "Enabled", "Health": "OK"}
                }),
            ),
            resource(
                "/redfish/v1/Managers/Skewed",
                json!({"DateTime": "2001-01-01T00:00:00+00:00"}),
            ),
        ]);
        let bmc = Bmc {
            documents,
            reads: Mutex::default(),
        };

        let survey = survey(&bmc).await;

        let chassis = &survey.collections[1];
        assert_eq!(
            (
                chassis.path.as_str(),
                chassis.pages,
                chassis.reported_count,
                chassis.members
            ),
            ("/redfish/v1/Chassis", 2, Some(4), 3)
        );
        assert_eq!(chassis.unreadable_members, ["/redfish/v1/Chassis/GPU_0"]);
        let found: Vec<_> = survey
            .findings
            .iter()
            .map(|finding| (finding.kind, finding.subject.as_deref().unwrap_or_default()))
            .collect();
        for expected in [
            (FindingKind::DuplicateMember, "/redfish/v1/Chassis/Stub"),
            (FindingKind::MemberCountMismatch, "/redfish/v1/Chassis"),
            (FindingKind::UnreadableMember, "/redfish/v1/Chassis/GPU_0"),
            (
                FindingKind::MissingRequiredProperty,
                "/redfish/v1/Chassis/Stub",
            ),
            (FindingKind::ResourceNotReady, "/redfish/v1/Chassis/Self"),
            (FindingKind::ClockSkew, "/redfish/v1/Managers/Skewed"),
        ] {
            assert!(
                found.contains(&expected),
                "{expected:?} missing from {found:?}"
            );
        }
        // Collections the BMC does not have are not findings.
        assert!(!found.iter().any(|(_, subject)| subject.contains("Systems")));
        let manager = &survey.managers[0];
        assert_eq!(
            (
                manager.model.as_deref(),
                manager.firmware_version.as_deref()
            ),
            (Some("AST2600"), Some("1.10.00"))
        );
        assert!(manager.clock_offset_seconds.unwrap().abs() <= 5);
        // Every member after the unreadable one was still read.
        let reads = bmc.reads.lock().unwrap();
        assert!(reads.contains(&"/redfish/v1/Chassis/Self".to_string()));
        assert_eq!(survey.stopped, None);
    }

    #[tokio::test]
    async fn the_survey_stops_at_its_read_budget() {
        let members: Vec<String> = (0..MAX_READS)
            .map(|index| format!("/redfish/v1/Systems/{index}"))
            .collect();
        let member_refs: Vec<&str> = members.iter().map(String::as_str).collect();
        let bmc = Bmc {
            documents: HashMap::from([(
                "/redfish/v1/Systems".to_string(),
                json!({"Members": links(&member_refs)}),
            )]),
            reads: Mutex::default(),
        };

        let survey = survey(&bmc).await;

        assert_eq!(bmc.reads.lock().unwrap().len(), MAX_READS);
        assert!(survey.stopped.is_some());
        assert!(
            survey
                .findings
                .iter()
                .any(|finding| finding.kind == FindingKind::SurveyIncomplete)
        );
    }

    /// Fails every read without an HTTP status, as an unreachable BMC does.
    struct Unreachable;

    impl DocumentReader for Unreachable {
        fn read<'a>(&'a self, _path: &'a str) -> DocumentFuture<'a> {
            Box::pin(async {
                Err(ReadError {
                    status: None,
                    message: "connection refused".into(),
                })
            })
        }
    }

    #[tokio::test]
    async fn a_collection_that_fails_without_a_404_is_a_finding() {
        let survey = survey(&Unreachable).await;

        let subjects: Vec<_> = survey
            .findings
            .iter()
            .filter(|finding| finding.kind == FindingKind::UnreadableMember)
            .filter_map(|finding| finding.subject.as_deref())
            .collect();
        assert_eq!(subjects, COLLECTIONS);
    }
}
