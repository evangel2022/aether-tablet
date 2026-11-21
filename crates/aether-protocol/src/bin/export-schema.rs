//! Development-only schema exporter.
//!
//! Writes `schema/protocol.schema.json` from the Rust protocol types. This is a
//! build-time tool, not part of the Core runtime; it uses only standard
//! library filesystem APIs to write the generated contract.

use std::error::Error;
use std::fs;
use std::path::Path;

use aether_protocol::{
    AgentSnapshot, AppManifest, CapabilityDecision, CapabilityRequest, CommandRequest,
    CommandResponse, CoreError, HelloRequest, HelloResponse, PingRequest, PingResponse, RunEvent,
    SnapshotRequest, SnapshotResponse, TaskSnapshot, PROTOCOL_VERSION,
};
use schemars::{schema_for, JsonSchema};
use serde_json::json;

#[derive(JsonSchema)]
#[allow(dead_code)]
struct ProtocolCatalog {
    hello_request: HelloRequest,
    hello_response: HelloResponse,
    ping_request: PingRequest,
    ping_response: PingResponse,
    snapshot_request: SnapshotRequest,
    snapshot_response: SnapshotResponse,
    command_request: CommandRequest,
    command_response: CommandResponse,
    run_event: RunEvent,
    task_snapshot: TaskSnapshot,
    agent_snapshot: AgentSnapshot,
    app_manifest: AppManifest,
    capability_request: CapabilityRequest,
    capability_decision: CapabilityDecision,
    core_error: CoreError,
}

fn main() -> Result<(), Box<dyn Error>> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let schema_dir = manifest_dir.join("schema");
    fs::create_dir_all(&schema_dir)?;

    let schema = schema_for!(ProtocolCatalog);
    let mut value = serde_json::to_value(&schema)?;
    let object = value
        .as_object_mut()
        .ok_or("schema root must serialize to a JSON object")?;
    object.insert(
        "x-aether-protocol-version".to_owned(),
        json!(PROTOCOL_VERSION),
    );

    let output = schema_dir.join("protocol.schema.json");
    let mut rendered = serde_json::to_string_pretty(&value)?;
    rendered.push('\n');
    fs::write(&output, rendered)?;
    println!("wrote {}", output.display());
    Ok(())
}
