//! CP2-B2 Aether OS host library surface.
//!
//! Exposes the loopback HTTP adapter so integration tests (and future launcher
//! code) can drive the real listener. The production binary remains
//! `src/main.rs`; it consumes the same modules.

pub mod http_api;
pub mod http_host;
