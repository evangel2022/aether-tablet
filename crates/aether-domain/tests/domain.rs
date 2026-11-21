use aether_domain::{
    AgentId, AppId, DomainError, EventId, ProvenanceKind, RequestId, RunId, RuntimeProvenance,
    TaskId, UnixMillis,
};
use serde::Deserialize;
use serde_json::Value;

#[test]
fn simulated_provenance_serializes_without_model_id() {
    let provenance =
        RuntimeProvenance::simulated("aether.sim").expect("valid simulated provenance");
    let json = serde_json::to_string(&provenance).expect("serializable");
    assert_eq!(json, r#"{"kind":"simulated","provider_id":"aether.sim"}"#);
    assert!(provenance.is_simulated());
    assert_eq!(provenance.kind(), ProvenanceKind::Simulated);
    assert_eq!(provenance.model_id(), None);
}

#[test]
fn model_provenance_serializes_with_model_id() {
    let provenance =
        RuntimeProvenance::model("deepseek", "deepseek-chat").expect("valid model provenance");
    let json = serde_json::to_string(&provenance).expect("serializable");
    assert_eq!(
        json,
        r#"{"kind":"model","provider_id":"deepseek","model_id":"deepseek-chat"}"#
    );
    assert_eq!(provenance.model_id(), Some("deepseek-chat"));
}

#[test]
fn simulated_provenance_rejects_model_id() {
    let result = RuntimeProvenance::from_parts(
        ProvenanceKind::Simulated,
        "aether.sim",
        Some("not-allowed".to_owned()),
    );
    assert_eq!(result, Err(DomainError::ModelIdNotAllowed));
}

#[test]
fn model_provenance_requires_model_id() {
    let result = RuntimeProvenance::from_parts(ProvenanceKind::Model, "deepseek", None);
    assert_eq!(result, Err(DomainError::MissingModelId));
}

#[test]
fn provenance_rejects_empty_provider_and_empty_model() {
    assert_eq!(
        RuntimeProvenance::simulated("   "),
        Err(DomainError::EmptyProviderId)
    );
    assert_eq!(
        RuntimeProvenance::model("deepseek", "   "),
        Err(DomainError::EmptyModelId)
    );
}

#[test]
fn provenance_deserialization_enforces_the_same_constraints() {
    let malformed_model = r#"{"kind":"model","provider_id":"deepseek"}"#;
    assert!(serde_json::from_str::<RuntimeProvenance>(malformed_model).is_err());

    let malformed_simulated = r#"{"kind":"simulated","provider_id":"aether.sim","model_id":"x"}"#;
    assert!(serde_json::from_str::<RuntimeProvenance>(malformed_simulated).is_err());

    let explicit_null = r#"{"kind":"simulated","provider_id":"aether.sim","model_id":null}"#;
    assert!(serde_json::from_str::<RuntimeProvenance>(explicit_null).is_err());

    let model_null = r#"{"kind":"model","provider_id":"deepseek","model_id":null}"#;
    assert!(serde_json::from_str::<RuntimeProvenance>(model_null).is_err());

    let unknown_kind = r#"{"kind":"cached","provider_id":"aether.sim"}"#;
    assert!(serde_json::from_str::<RuntimeProvenance>(unknown_kind).is_err());

    let unknown_field = r#"{"kind":"simulated","provider_id":"aether.sim","extra":true}"#;
    assert!(serde_json::from_str::<RuntimeProvenance>(unknown_field).is_err());
}

#[test]
fn provenance_deserialization_normalizes_whitespace() {
    let value: RuntimeProvenance =
        serde_json::from_str(r#"{"kind":"simulated","provider_id":"  aether.sim  "}"#)
            .expect("valid trimmed simulated provenance");
    assert_eq!(value.provider_id(), "aether.sim");

    let model: RuntimeProvenance = serde_json::from_str(
        r#"{"kind":"model","provider_id":" deepseek ","model_id":" deepseek-chat "}"#,
    )
    .expect("valid trimmed model provenance");
    assert_eq!(model.provider_id(), "deepseek");
    assert_eq!(model.model_id(), Some("deepseek-chat"));
}

#[test]
fn valid_provenance_round_trips_through_json() {
    let simulated = RuntimeProvenance::simulated("aether.sim").expect("valid");
    let encoded = serde_json::to_string(&simulated).expect("serializable");
    let decoded: RuntimeProvenance = serde_json::from_str(&encoded).expect("deserializable");
    assert_eq!(decoded, simulated);

    let model = RuntimeProvenance::model("deepseek", "deepseek-chat").expect("valid");
    let encoded = serde_json::to_string(&model).expect("serializable");
    let decoded: RuntimeProvenance = serde_json::from_str(&encoded).expect("deserializable");
    assert_eq!(decoded, model);
}

#[test]
fn domain_ids_are_validated_newtypes() {
    let task = TaskId::new("task-1").expect("valid task id");
    assert_eq!(task.as_str(), "task-1");
    assert_eq!(task.to_string(), "task-1");

    let run = RunId::new("run-1").expect("valid run id");
    let agent = AgentId::new("research").expect("valid agent id");
    let app = AppId::new("files").expect("valid app id");
    assert_eq!(run.as_str(), "run-1");
    assert_eq!(agent.as_str(), "research");
    assert_eq!(app.as_str(), "files");

    assert!(TaskId::new("  ").is_err());
    assert!(RunId::new("").is_err());
}

#[test]
fn ids_reject_empty_and_whitespace_on_deserialization() {
    assert!(serde_json::from_str::<TaskId>("\"\"").is_err());
    assert!(serde_json::from_str::<TaskId>("\"   \"").is_err());
    assert!(serde_json::from_str::<AgentId>("\"\"").is_err());
    assert!(serde_json::from_str::<AppId>("\"\"").is_err());
    assert!(serde_json::from_str::<RunId>("\"\"").is_err());
    assert!(serde_json::from_str::<RequestId>("\"\"").is_err());
    assert!(serde_json::from_str::<EventId>("\"\"").is_err());

    let task: TaskId = serde_json::from_str("\"  task-1  \"").expect("valid task id");
    assert_eq!(task.as_str(), "task-1");
    let request: RequestId = serde_json::from_str("\"  req-1  \"").expect("valid request id");
    assert_eq!(request.as_str(), "req-1");
    let event: EventId = serde_json::from_str("\"  evt-1  \"").expect("valid event id");
    assert_eq!(event.as_str(), "evt-1");
}

#[test]
fn unix_millis_enforce_the_javascript_safe_integer_contract() {
    let max = UnixMillis::from_millis(9_007_199_254_740_991).expect("safe integer");
    assert_eq!(max.as_u64(), 9_007_199_254_740_991);
    assert!(UnixMillis::from_millis(9_007_199_254_740_992).is_err());

    let encoded = serde_json::to_string(&max).expect("serializable");
    assert_eq!(encoded, "9007199254740991");
    let decoded: UnixMillis = serde_json::from_str(&encoded).expect("deserializable");
    assert_eq!(decoded, max);
    assert!(serde_json::from_str::<UnixMillis>("9007199254740992").is_err());
}

#[derive(Deserialize)]
struct FixtureSet {
    provenance: Vec<ProvenanceCase>,
    ids: Vec<IdCase>,
}

#[derive(Deserialize)]
struct ProvenanceCase {
    id: String,
    valid: bool,
    value: Value,
    expected: Option<Value>,
}

#[derive(Deserialize)]
struct IdCase {
    kind: String,
    id: String,
    valid: bool,
    value: Value,
    expected: Option<String>,
}

fn parse_fixture_id(kind: &str, value: Value) -> Result<String, serde_json::Error> {
    match kind {
        "TaskId" => serde_json::from_value::<TaskId>(value).map(|id| id.as_str().to_owned()),
        "AgentId" => serde_json::from_value::<AgentId>(value).map(|id| id.as_str().to_owned()),
        "AppId" => serde_json::from_value::<AppId>(value).map(|id| id.as_str().to_owned()),
        "RunId" => serde_json::from_value::<RunId>(value).map(|id| id.as_str().to_owned()),
        "RequestId" => serde_json::from_value::<RequestId>(value).map(|id| id.as_str().to_owned()),
        "EventId" => serde_json::from_value::<EventId>(value).map(|id| id.as_str().to_owned()),
        other => panic!("unknown fixture ID kind: {other}"),
    }
}

#[test]
fn shared_fixtures_agree_for_provenance_and_ids() {
    let fixtures: FixtureSet =
        serde_json::from_str(include_str!("../../../fixtures/protocol/cases.json"))
            .expect("shared fixtures must parse");

    for case in fixtures.provenance {
        let parsed = serde_json::from_value::<RuntimeProvenance>(case.value);
        assert_eq!(
            parsed.is_ok(),
            case.valid,
            "provenance fixture {} disagreed",
            case.id
        );
        if let (Ok(parsed), Some(expected)) = (parsed, case.expected) {
            assert_eq!(
                serde_json::to_value(parsed).expect("serializable"),
                expected,
                "provenance fixture {} normalization disagreed",
                case.id
            );
        }
    }

    for case in fixtures.ids {
        let parsed = parse_fixture_id(&case.kind, case.value);
        assert_eq!(
            parsed.is_ok(),
            case.valid,
            "ID fixture {} disagreed",
            case.id
        );
        if let (Ok(parsed), Some(expected)) = (parsed, case.expected) {
            assert_eq!(
                parsed, expected,
                "ID fixture {} normalization disagreed",
                case.id
            );
        }
    }
}
