use aether_domain::{EventId, RequestId, RunId, RuntimeProvenance, UnixMillis};
use aether_protocol::{
    AgentSnapshot, AppManifest, CommandRequest, CoreError, CoreErrorCode, HelloRequest,
    HelloResponse, PingRequest, PingResponse, RunEvent, SnapshotResponse, TaskSnapshot,
    PROTOCOL_VERSION,
};
use schemars::schema_for;
use serde::Deserialize;
use serde_json::{json, Value};

fn request_id(value: &str) -> RequestId {
    RequestId::new(value).expect("valid request id")
}

fn run_id(value: &str) -> RunId {
    RunId::new(value).expect("valid run id")
}

fn event_id(value: &str) -> EventId {
    EventId::new(value).expect("valid event id")
}

fn millis(value: u64) -> UnixMillis {
    UnixMillis::from_millis(value).expect("safe timestamp")
}

#[test]
fn protocol_version_is_explicit() {
    assert_eq!(PROTOCOL_VERSION, 1);
}

#[test]
fn hello_request_round_trips_through_json() {
    let request = HelloRequest {
        request_id: request_id("req-1"),
        protocol_version: PROTOCOL_VERSION,
        client_name: "aether-shell".to_owned(),
        client_version: "0.1.0".to_owned(),
    };
    let value = serde_json::to_value(&request).expect("serializable");
    assert_eq!(
        value,
        json!({
            "request_id": "req-1",
            "protocol_version": 1,
            "client_name": "aether-shell",
            "client_version": "0.1.0"
        })
    );
    let decoded: HelloRequest = serde_json::from_value(value).expect("deserializable");
    assert_eq!(decoded, request);
}

#[test]
fn hello_response_round_trips_through_json() {
    let response = HelloResponse {
        request_id: request_id("req-1"),
        accepted: true,
        protocol_version: PROTOCOL_VERSION,
        core_version: "0.1.0".to_owned(),
        capabilities: vec!["simulation".to_owned()],
        server_time_ms: millis(1_700_000_000_000),
        error: None,
    };
    let value = serde_json::to_value(&response).expect("serializable");
    let decoded: HelloResponse = serde_json::from_value(value).expect("deserializable");
    assert_eq!(decoded, response);
}

#[test]
fn run_events_serialize_as_tagged_union_with_provenance() {
    let provenance = RuntimeProvenance::simulated("aether.sim").expect("valid provenance");
    let started = RunEvent::Started {
        event_id: event_id("evt-1"),
        run_id: run_id("run-1"),
        at_ms: millis(1_700_000_000_000),
        provenance: provenance.clone(),
    };
    let value = serde_json::to_value(&started).expect("serializable");
    assert_eq!(value["type"], "started");
    assert_eq!(value["run_id"], "run-1");
    assert_eq!(value["provenance"]["kind"], "simulated");
    let decoded: RunEvent = serde_json::from_value(value).expect("deserializable");
    assert_eq!(decoded, started);

    let stage = RunEvent::Stage {
        event_id: event_id("evt-2"),
        run_id: run_id("run-1"),
        at_ms: millis(1_700_000_000_100),
        stage_id: "understand".to_owned(),
        provenance,
    };
    let value = serde_json::to_value(&stage).expect("serializable");
    assert_eq!(value["type"], "stage");
    assert_eq!(value["stage_id"], "understand");
}

#[test]
fn command_and_snapshot_contracts_round_trip() {
    let provenance = RuntimeProvenance::simulated("aether.sim").expect("valid provenance");
    let command = CommandRequest {
        request_id: request_id("req-cmd"),
        prompt: "Plan a calm launch".to_owned(),
        locale: "zh-CN".to_owned(),
        submitted_at_ms: millis(1_700_000_000_000),
    };
    let value = serde_json::to_value(&command).expect("serializable");
    let decoded: CommandRequest = serde_json::from_value(value).expect("deserializable");
    assert_eq!(decoded, command);

    let task = TaskSnapshot {
        task_id: aether_domain::TaskId::new("task-1").expect("valid task"),
        run_id: run_id("run-1"),
        agent_id: aether_domain::AgentId::new("research").expect("valid agent"),
        title: "Plan".to_owned(),
        description: "Plan the calm launch moment.".to_owned(),
        status: aether_domain::TaskStatus::Queued,
        provenance: provenance.clone(),
        revision: 1,
        created_at_ms: millis(1_700_000_000_000),
        updated_at_ms: millis(1_700_000_000_000),
    };
    let ping = PingRequest {
        request_id: request_id("req-ping"),
        sent_at_ms: millis(1_700_000_000_000),
    };
    let snapshot = SnapshotResponse {
        request_id: request_id("req-snapshot"),
        protocol_version: PROTOCOL_VERSION,
        core_version: "0.1.0".to_owned(),
        generated_at_ms: millis(1_700_000_000_000),
        agents: vec![AgentSnapshot {
            agent_id: aether_domain::AgentId::new("research").expect("valid agent"),
            name: "Research".to_owned(),
            role: "Research".to_owned(),
            status: aether_domain::AgentStatus::Working,
            capability_ids: vec!["task.read".to_owned()],
        }],
        apps: vec![AppManifest {
            app_id: aether_domain::AppId::new("files").expect("valid app"),
            name: "Files".to_owned(),
            icon_id: "files".to_owned(),
            window_width: 800,
            window_height: 600,
            window_min_width: 320,
            window_min_height: 240,
        }],
        tasks: vec![task],
    };
    let value = serde_json::to_value(&snapshot).expect("serializable");
    let decoded: SnapshotResponse = serde_json::from_value(value).expect("deserializable");
    assert_eq!(decoded, snapshot);

    let ping_value = serde_json::to_value(&ping).expect("serializable");
    let decoded: PingRequest = serde_json::from_value(ping_value).expect("deserializable");
    assert_eq!(decoded, ping);
}

#[test]
fn core_errors_have_stable_codes() {
    let error = CoreError {
        code: CoreErrorCode::UnsupportedProtocolVersion,
        message: "expected protocol 1".to_owned(),
        retryable: false,
    };
    let value = serde_json::to_value(&error).expect("serializable");
    assert_eq!(value["code"], "unsupported_protocol_version");
    assert_eq!(value["retryable"], false);
}

#[test]
fn schema_contains_the_hard_contract_types() {
    let schema = schema_for!(HelloRequest);
    let value = serde_json::to_value(&schema).expect("schema serializes");
    assert_eq!(value["title"], "HelloRequest");
    let required = value["required"].as_array().expect("required is an array");
    for field in [
        "request_id",
        "protocol_version",
        "client_name",
        "client_version",
    ] {
        assert!(
            required.iter().any(|item| item == field),
            "missing required field {field}"
        );
    }
}

#[test]
fn schema_encodes_id_lengths_provenance_shape_and_numeric_bounds() {
    let task_id = serde_json::to_value(schema_for!(aether_domain::TaskId)).expect("schema");
    assert_eq!(task_id["minLength"], 1);

    let provenance = serde_json::to_value(schema_for!(RuntimeProvenance)).expect("schema");
    assert!(provenance["oneOf"].is_array());
    assert_eq!(provenance["oneOf"][0]["additionalProperties"], false);
    assert_eq!(provenance["oneOf"][1]["additionalProperties"], false);

    let hello = serde_json::to_value(schema_for!(HelloRequest)).expect("schema");
    assert_eq!(
        hello["properties"]["protocol_version"]["maximum"],
        json!(4_294_967_295.0)
    );

    let millis = serde_json::to_value(schema_for!(UnixMillis)).expect("schema");
    assert_eq!(millis["maximum"], json!(9_007_199_254_740_991.0));
}

#[derive(Deserialize)]
struct FixtureNumbers {
    numbers: Vec<NumberCase>,
}

#[derive(Deserialize)]
struct NumberCase {
    id: String,
    schema: String,
    valid: bool,
    value: Value,
}

#[test]
fn shared_numeric_fixtures_agree_with_rust_deserialization() {
    let fixtures: FixtureNumbers =
        serde_json::from_str(include_str!("../../../fixtures/protocol/cases.json"))
            .expect("shared fixtures must parse");

    for case in fixtures.numbers {
        let valid = match case.schema.as_str() {
            "HelloRequest" => serde_json::from_value::<HelloRequest>(case.value).is_ok(),
            "AppManifest" => serde_json::from_value::<AppManifest>(case.value).is_ok(),
            "PingRequest" => serde_json::from_value::<PingRequest>(case.value).is_ok(),
            other => panic!("unknown numeric fixture schema: {other}"),
        };
        assert_eq!(valid, case.valid, "numeric fixture {} disagreed", case.id);
    }
}

#[derive(Deserialize)]
struct FixtureFreeText {
    free_text: Vec<FreeTextCase>,
}

#[derive(Deserialize)]
struct FreeTextCase {
    id: String,
    dto: String,
    valid: bool,
    value: Value,
}

#[test]
fn shared_free_text_fixtures_agree_with_rust_deserialization() {
    let fixtures: FixtureFreeText =
        serde_json::from_str(include_str!("../../../fixtures/protocol/cases.json"))
            .expect("shared fixtures must parse");

    for case in fixtures.free_text {
        let valid = match case.dto.as_str() {
            "HelloRequest" => serde_json::from_value::<HelloRequest>(case.value).is_ok(),
            "CommandRequest" => serde_json::from_value::<CommandRequest>(case.value).is_ok(),
            "TaskSnapshot" => serde_json::from_value::<TaskSnapshot>(case.value).is_ok(),
            "AgentSnapshot" => serde_json::from_value::<AgentSnapshot>(case.value).is_ok(),
            "AppManifest" => serde_json::from_value::<AppManifest>(case.value).is_ok(),
            "CapabilityRequest" => {
                serde_json::from_value::<aether_protocol::CapabilityRequest>(case.value).is_ok()
            }
            "RunEvent" => serde_json::from_value::<RunEvent>(case.value).is_ok(),
            "CoreError" => serde_json::from_value::<CoreError>(case.value).is_ok(),
            "HelloResponse" => serde_json::from_value::<HelloResponse>(case.value).is_ok(),
            "PingResponse" => serde_json::from_value::<PingResponse>(case.value).is_ok(),
            "SnapshotResponse" => serde_json::from_value::<SnapshotResponse>(case.value).is_ok(),
            other => panic!("unknown free-text fixture DTO: {other}"),
        };
        assert_eq!(valid, case.valid, "free-text fixture {} disagreed", case.id);
    }
}

#[derive(Deserialize)]
struct FixtureVersions {
    versions: Vec<VersionCase>,
    response_versions: Vec<ResponseVersionCase>,
}

#[derive(Deserialize)]
struct ResponseVersionCase {
    id: String,
    dto: String,
    protocol_version: Value,
    structural_valid: bool,
}

#[derive(Deserialize)]
struct VersionCase {
    id: String,
    protocol_version: Value,
    structural_valid: bool,
}

#[test]
fn shared_version_fixtures_agree_with_rust_structural_deserialization() {
    let fixtures: FixtureVersions =
        serde_json::from_str(include_str!("../../../fixtures/protocol/cases.json"))
            .expect("shared fixtures must parse");

    for case in fixtures.versions {
        let value = json!({
            "request_id": "req-version",
            "protocol_version": case.protocol_version,
            "client_name": "aether-shell",
            "client_version": "0.1.0"
        });
        let valid = serde_json::from_value::<HelloRequest>(value).is_ok();
        assert_eq!(
            valid, case.structural_valid,
            "version fixture {} structural result disagreed",
            case.id
        );
    }

    for case in fixtures.response_versions {
        let value = match case.dto.as_str() {
            "HelloResponse" => json!({
                "request_id": "req-version",
                "accepted": true,
                "protocol_version": case.protocol_version,
                "core_version": "0.1.0",
                "capabilities": [],
                "server_time_ms": 0
            }),
            "SnapshotResponse" => json!({
                "request_id": "req-version",
                "protocol_version": case.protocol_version,
                "core_version": "0.1.0",
                "generated_at_ms": 0,
                "agents": [],
                "apps": [],
                "tasks": []
            }),
            other => panic!("unknown response version fixture DTO: {other}"),
        };
        let valid = match case.dto.as_str() {
            "HelloResponse" => serde_json::from_value::<HelloResponse>(value).is_ok(),
            "SnapshotResponse" => serde_json::from_value::<SnapshotResponse>(value).is_ok(),
            other => panic!("unknown response version fixture DTO: {other}"),
        };
        assert_eq!(
            valid, case.structural_valid,
            "response version fixture {} structural result disagreed",
            case.id
        );
    }
}

/* -------------------------------------------------------------------------- */
/*  P0-2: single authoritative Task contract                                  */
/* -------------------------------------------------------------------------- */

/// A canonical valid Task on the wire.
fn task_wire() -> Value {
    json!({
        "task_id": "task-1",
        "run_id": "run-1",
        "agent_id": "agent-1",
        "title": "Synthesize the ambient computing landscape",
        "description": "Cover the ambient computing landscape in three points.",
        "status": "running",
        "provenance": { "kind": "simulated", "provider_id": "aether.sim" },
        "revision": 1,
        "created_at_ms": 1000,
        "updated_at_ms": 2000
    })
}

#[test]
fn task_contract_deserializes_a_valid_wire_task() {
    let task: TaskSnapshot = serde_json::from_value(task_wire()).expect("valid task");
    assert_eq!(task.task_id.as_str(), "task-1");
    assert_eq!(task.run_id.as_str(), "run-1");
    assert_eq!(task.agent_id.as_str(), "agent-1");
    assert_eq!(task.title, "Synthesize the ambient computing landscape");
    assert_eq!(task.status, aether_domain::TaskStatus::Running);
    assert!(task.provenance.is_simulated());
    assert_eq!(task.revision, 1);
    assert_eq!(task.created_at_ms.as_u64(), 1000);
    assert_eq!(task.updated_at_ms.as_u64(), 2000);
}

#[test]
fn task_contract_serializes_to_exactly_the_declared_fields() {
    let task: TaskSnapshot = serde_json::from_value(task_wire()).expect("valid task");
    let encoded = serde_json::to_value(&task).expect("serialize");
    let object = encoded.as_object().expect("task is an object");

    let mut actual: Vec<&str> = object.keys().map(String::as_str).collect();
    actual.sort_unstable();
    let mut expected = vec![
        "agent_id",
        "created_at_ms",
        "description",
        "provenance",
        "revision",
        "run_id",
        "status",
        "task_id",
        "title",
        "updated_at_ms",
    ];
    expected.sort_unstable();
    assert_eq!(actual, expected, "the wire task must expose exactly these fields");

    // The only status field on the wire is `status`; the persisted raw string
    // is a Core-internal diagnostic detail and must never leak.
    assert!(
        !object.contains_key("status_wire"),
        "status_wire must not appear on the wire contract"
    );
    assert_eq!(object["status"], json!("running"));
    assert_eq!(object["revision"], json!(1));
}

#[test]
fn task_contract_round_trip_is_stable() {
    let first: TaskSnapshot = serde_json::from_value(task_wire()).expect("valid task");
    let encoded = serde_json::to_value(&first).expect("serialize");
    let second: TaskSnapshot = serde_json::from_value(encoded).expect("re-parse");
    assert_eq!(first, second, "TaskSnapshot must round-trip losslessly");
}

#[test]
fn task_contract_requires_every_field() {
    for field in [
        "task_id",
        "run_id",
        "agent_id",
        "title",
        "description",
        "status",
        "provenance",
        "revision",
        "created_at_ms",
        "updated_at_ms",
    ] {
        let mut value = task_wire();
        value.as_object_mut().expect("object").remove(field);
        let outcome = serde_json::from_value::<TaskSnapshot>(value);
        assert!(
            outcome.is_err(),
            "missing required field {field} must be rejected"
        );
    }
}

#[test]
fn task_contract_rejects_null_for_non_optional_fields() {
    for field in ["status", "provenance", "revision", "created_at_ms", "updated_at_ms"] {
        let mut value = task_wire();
        value[field] = Value::Null;
        let outcome = serde_json::from_value::<TaskSnapshot>(value);
        assert!(
            outcome.is_err(),
            "null {field} must be rejected: the field is required and never null"
        );
    }
}

#[test]
fn task_contract_rejects_unknown_status_values() {
    for status in ["in_progress", "RUNNING", "Running", "archived"] {
        let mut value = task_wire();
        value["status"] = json!(status);
        let outcome = serde_json::from_value::<TaskSnapshot>(value);
        assert!(outcome.is_err(), "unknown status {status} must be rejected");
    }
}

#[test]
fn task_contract_status_vocabulary_is_exactly_six_values() {
    for expected in [
        "queued",
        "running",
        "review",
        "completed",
        "cancelled",
        "failed",
    ] {
        let mut value = task_wire();
        value["status"] = json!(expected);
        let task: TaskSnapshot = serde_json::from_value(value)
            .unwrap_or_else(|error| panic!("status {expected} must be accepted: {error}"));
        let encoded = serde_json::to_value(&task).expect("serialize");
        assert_eq!(encoded["status"], json!(expected), "wire value must be stable");
    }
}

#[test]
fn task_contract_revision_is_a_bounded_u32_integer() {
    let mut max = task_wire();
    max["revision"] = json!(u32::MAX as u64);
    assert!(
        serde_json::from_value::<TaskSnapshot>(max).is_ok(),
        "u32::MAX must be accepted"
    );

    for bad in [json!(u32::MAX as u64 + 1), json!(-1), json!(1.5), json!("1")] {
        let mut value = task_wire();
        value["revision"] = bad.clone();
        assert!(
            serde_json::from_value::<TaskSnapshot>(value).is_err(),
            "revision {bad} must be rejected"
        );
    }
}

#[test]
fn task_contract_provenance_is_required_and_well_formed() {
    let mut missing_model = task_wire();
    missing_model["provenance"] = json!({ "kind": "model", "provider_id": "aether.sim" });
    assert!(
        serde_json::from_value::<TaskSnapshot>(missing_model).is_err(),
        "model provenance requires model_id"
    );

    let mut simulated_with_model = task_wire();
    simulated_with_model["provenance"] = json!({
        "kind": "simulated",
        "provider_id": "aether.sim",
        "model_id": "m-1"
    });
    assert!(
        serde_json::from_value::<TaskSnapshot>(simulated_with_model).is_err(),
        "simulated provenance must not carry model_id"
    );

    let mut model = task_wire();
    model["provenance"] = json!({
        "kind": "model",
        "provider_id": "aether.sim",
        "model_id": "m-1"
    });
    let task: TaskSnapshot = serde_json::from_value(model).expect("valid model provenance");
    assert!(!task.provenance.is_simulated());
}

#[test]
fn task_contract_schema_marks_revision_required_and_bounded() {
    let schema = serde_json::to_value(schema_for!(TaskSnapshot)).expect("schema");
    let required = schema["required"].as_array().expect("required array");
    for field in ["revision", "status", "provenance"] {
        assert!(
            required.iter().any(|item| item == field),
            "{field} must be required in the TaskSnapshot schema"
        );
    }
    let revision = &schema["properties"]["revision"];
    assert_eq!(revision["type"], json!("integer"));
    assert_eq!(revision["format"], json!("uint32"));
    assert_eq!(revision["minimum"], json!(0.0));
}

#[test]
fn shared_task_fixtures_agree_with_rust_deserialization() {
    #[derive(Deserialize)]
    struct FixtureTasks {
        task_snapshots: Vec<TaskFixture>,
    }
    #[derive(Deserialize)]
    struct TaskFixture {
        id: String,
        schema: String,
        valid: bool,
        value: Value,
    }

    let fixtures: FixtureTasks =
        serde_json::from_str(include_str!("../../../fixtures/protocol/cases.json"))
            .expect("shared fixtures must parse");
    assert!(
        !fixtures.task_snapshots.is_empty(),
        "the shared fixture must cover the Task contract"
    );

    for case in fixtures.task_snapshots {
        assert_eq!(case.schema, "TaskSnapshot");
        let accepted = serde_json::from_value::<TaskSnapshot>(case.value).is_ok();
        assert_eq!(
            accepted, case.valid,
            "shared task fixture {} disagreed with Rust",
            case.id
        );
    }
}