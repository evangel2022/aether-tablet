//! CP2-B1 application runtime owner.
//!
//! Re-exports the opaque owner type so external crates can name the value
//! returned by [`crate::persistent_core::start_application_runtime`] without
//! reaching any internal Core Loop module.

pub use crate::core_loop::runtime_owner::CoreRuntime;
pub use crate::core_loop::runtime_owner::{RuntimeReportView, ShutdownRejected};

impl CoreRuntime {
    /// Internal bridge from the private runtime loop to the public owner.
    pub(crate) fn from_loop(loop_: crate::core_loop::RuntimeLoop) -> Self {
        <CoreRuntime>::new_owned(loop_)
    }
}
