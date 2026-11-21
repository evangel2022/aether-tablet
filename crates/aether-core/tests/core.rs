use aether_core::Core;
use aether_domain::{RequestId, UnixMillis};
use aether_protocol::{
    CoreErrorCode, HelloRequest, PingRequest, SnapshotRequest, CORE_VERSION, PROTOCOL_VERSION,
};
use serde::Deserialize;
use serde_json::Value;

fn request_id(value: &str) -> RequestId {
    RequestId::new(value).expect("valid request id")
}

fn millis(value: u64) -> UnixMillis {
    UnixMillis::from_millis(value).expect("safe timestamp")
}

fn hello_request(protocol_version: u32) -> HelloRequest {
    HelloRequest {
        request_id: request_id("req-hello"),
        protocol_version,
        client_name: "aether-core-tests".to_owned(),
        client_version: "0.1.0".to_owned(),
    }
}

#[test]
fn core_initializes_with_empty_state() {
    let core = Core::new();
    let snapshot = core.get_snapshot(&SnapshotRequest {
        request_id: request_id("req-snapshot"),
    });

    assert!(snapshot.generated_at_ms.as_u64() > 0);
    assert_eq!(snapshot.protocol_version, PROTOCOL_VERSION);
    assert_eq!(snapshot.core_version, CORE_VERSION);
    assert!(snapshot.agents.is_empty());
    assert!(snapshot.apps.is_empty());
    assert!(snapshot.tasks.is_empty());
}

#[test]
fn hello_accepts_the_current_protocol_version() {
    let core = Core::new();
    let response = core.hello(&hello_request(PROTOCOL_VERSION));

    assert!(response.accepted);
    assert_eq!(response.request_id.as_str(), "req-hello");
    assert_eq!(response.protocol_version, PROTOCOL_VERSION);
    assert_eq!(response.core_version, CORE_VERSION);
    assert!(response.server_time_ms.as_u64() > 0);
    assert!(response.error.is_none());
    assert!(response.capabilities.contains(&"simulation".to_owned()));
}

#[test]
fn hello_rejects_an_unsupported_protocol_version() {
    let core = Core::new();
    let response = core.hello(&hello_request(PROTOCOL_VERSION + 1));

    assert!(!response.accepted);
    let error = response
        .error
        .expect("version mismatch should carry an error");
    assert_eq!(error.code, CoreErrorCode::UnsupportedProtocolVersion);
    assert!(!error.retryable);
}

#[test]
fn hello_rejects_an_empty_request_id() {
    // A RequestId cannot be constructed empty; the protocol-level newtype is
    // the validation boundary. This test documents the invariant and ensures
    // the typed API cannot accidentally accept an empty request id.
    assert!(RequestId::new("   ").is_err());
}

#[test]
fn ping_returns_a_response_with_the_same_request_id() {
    let core = Core::new();
    let response = core.ping(&PingRequest {
        request_id: request_id("req-ping"),
        sent_at_ms: millis(0),
    });

    assert_eq!(response.request_id.as_str(), "req-ping");
    assert_eq!(response.core_version, CORE_VERSION);
    assert!(response.received_at_ms.as_u64() > 0);
}

#[derive(Deserialize)]
struct FixtureVersions {
    versions: Vec<VersionCase>,
}

#[derive(Deserialize)]
struct VersionCase {
    id: String,
    protocol_version: Value,
    structural_valid: bool,
    handshake_valid: bool,
}

#[test]
fn shared_version_fixtures_agree_with_core_handshake() {
    let fixtures: FixtureVersions =
        serde_json::from_str(include_str!("../../../fixtures/protocol/cases.json"))
            .expect("shared fixtures must parse");

    for case in fixtures.versions {
        let value = serde_json::json!({
            "request_id": "req-version",
            "protocol_version": case.protocol_version,
            "client_name": "aether-shell",
            "client_version": "0.1.0"
        });
        let request = serde_json::from_value::<HelloRequest>(value);
        assert_eq!(
            request.is_ok(),
            case.structural_valid,
            "version fixture {} structural result disagreed",
            case.id
        );

        if let Ok(request) = request {
            let response = Core::new().hello(&request);
            assert_eq!(
                response.accepted, case.handshake_valid,
                "version fixture {} handshake result disagreed",
                case.id
            );
            if !case.handshake_valid {
                assert_eq!(
                    response.error.as_ref().map(|error| error.code),
                    Some(CoreErrorCode::UnsupportedProtocolVersion)
                );
            }
        } else {
            assert!(!case.handshake_valid);
        }
    }
}
