/// Wire protocol version. Bump only for wire-breaking changes.
pub const PROTOCOL_VERSION: u32 = 1;

/// Set from the workspace package version at compile time.
pub const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const METHOD_HELLO: &str = "hello";
pub const METHOD_PING: &str = "ping";
pub const METHOD_GET_SNAPSHOT: &str = "getSnapshot";
