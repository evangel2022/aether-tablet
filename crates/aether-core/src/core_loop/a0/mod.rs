//! P2.1-A0 internal test-only Core Loop foundation.
//!
//! This module is compiled only under `cfg(test)`; production builds do not
//! contain the executor, test identity or simulated dispatcher.

pub(super) mod command;
pub(super) mod dispatcher;
pub(super) mod executor;
pub(super) mod identity;
pub(super) mod test_support;
pub(super) mod tests;
