//! Test-only principal. Deliberately not serializable and never constructible
//! from protocol/JSON/environment/command-line input.

use aether_domain::RuntimeProvenance;

use super::executor::A0Error;

/// TEST IDENTITY. Only compiled in test builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TestPrincipal {
    id: String,
    label: &'static str,
}

impl TestPrincipal {
    pub(super) fn new(id: impl Into<String>, label: &'static str) -> Result<Self, A0Error> {
        let id = id.into().trim().to_owned();
        if id.is_empty() {
            return Err(A0Error::MissingIdentity);
        }
        if label.trim().is_empty() {
            return Err(A0Error::InvalidCommand(
                "test principal label must not be empty".to_owned(),
            ));
        }
        Ok(Self { id, label })
    }

    pub(super) fn scope(&self) -> String {
        format!("test-principal:{}", self.id)
    }

    pub(super) fn label(&self) -> &'static str {
        self.label
    }

    pub(super) fn provenance(&self) -> Result<RuntimeProvenance, A0Error> {
        RuntimeProvenance::simulated("aether.test.simulated")
            .map_err(|error| A0Error::InvalidCommand(format!("invalid test provenance: {error}")))
    }

    pub(super) fn provenance_json(&self) -> Result<String, A0Error> {
        let provenance = self.provenance()?;
        serde_json::to_string(&provenance)
            .map_err(|error| A0Error::InvalidCommand(format!("provenance JSON: {error}")))
    }
}
