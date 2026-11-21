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
        status: aether_domain::TaskStatus::Queued,
        provenance: provenance.clone(),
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
