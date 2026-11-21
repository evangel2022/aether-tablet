//! TEST IDENTITY support. This module is compiled only under cfg(test).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use aether_domain::RequestId;

use super::command::CoreCommand;
use super::executor::{CoreLoop, CoreLoopConfig};
use super::identity::TestPrincipal;
use crate::core_loop::persistence::Store;

static NEXT_PATH: AtomicU64 = AtomicU64::new(0);

pub(super) fn temp_database(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    let suffix = NEXT_PATH.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("aether-p2.1-a0-{label}-{nanos}-{suffix}.sqlite"))
}

pub(super) fn test_store(label: &str) -> (Store, PathBuf) {
    let path = temp_database(label);
    let mut store = Store::open(&path).expect("open test database");
    store
        .initialize_system("a0-test-system", "0.1.0", 1, 1_000)
        .expect("initialize test system");
    store
        .mark_test_database()
        .expect("mark database as test-only after initialization");
    (store, path)
}

pub(super) fn test_core_loop(label: &str, capacity: usize) -> (CoreLoop, PathBuf) {
    let (store, path) = test_store(label);
    (
        CoreLoop::new(
            store,
            CoreLoopConfig {
                capacity,
                ..CoreLoopConfig::default()
            },
        ),
        path,
    )
}

pub(super) fn principal(label: &'static str) -> TestPrincipal {
    TestPrincipal::new(label, label).expect("test principal")
}

pub(super) fn request_id(value: &str) -> RequestId {
    RequestId::new(value).expect("request id")
}

pub(super) fn command(
    principal: &TestPrincipal,
    command_id: &str,
    session_id: &str,
    expected_revision: Option<u64>,
    payload: serde_json::Value,
) -> CoreCommand {
    CoreCommand::new(
        command_id,
        request_id(&format!("req-{command_id}")),
        session_id,
        expected_revision,
        payload,
        principal,
    )
    .expect("valid command")
}
