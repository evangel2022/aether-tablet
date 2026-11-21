//! Runtime provenance.
//!
//! Provenance is a product invariant: every task and run event must say
//! whether it was produced by the deterministic simulator or by a real model.
//! The wire shape is intentionally flat so TypeScript clients can validate it
//! without depending on Rust's enum representation.

use schemars::{gen::SchemaGenerator, schema::Schema, JsonSchema};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::error::DomainError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProvenanceKind {
    Simulated,
    Model,
}

/// A validated provenance record.
///
/// Fields are private so invalid combinations cannot be constructed directly.
/// The only public construction paths are [`Self::simulated`], [`Self::model`]
/// and [`Self::from_parts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeProvenance {
    kind: ProvenanceKind,
    provider_id: String,
    model_id: Option<String>,
}

#[derive(Serialize)]
struct ProvenanceWireOut<'a> {
    kind: ProvenanceKind,
    provider_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    model_id: Option<&'a str>,
}

/// Distinguishes an absent `model_id` from an explicitly supplied `null`.
#[derive(Debug, Default)]
enum ModelIdWire {
    #[default]
    Missing,
    ExplicitNull,
    Value(String),
}

impl<'de> Deserialize<'de> for ModelIdWire {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match Option::<String>::deserialize(deserializer)? {
            Some(value) => Ok(Self::Value(value)),
            None => Ok(Self::ExplicitNull),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProvenanceWireIn {
    kind: ProvenanceKind,
    provider_id: String,
    #[serde(default)]
    model_id: ModelIdWire,
}

impl RuntimeProvenance {
    /// Create a simulator provenance. A model id is deliberately not accepted.
    pub fn simulated(provider_id: impl Into<String>) -> Result<Self, DomainError> {
        Self::from_parts(ProvenanceKind::Simulated, provider_id, None)
    }

    /// Create a real-model provenance. Both provider and model ids are required.
    pub fn model(
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Result<Self, DomainError> {
        Self::from_parts(ProvenanceKind::Model, provider_id, Some(model_id.into()))
    }

    /// Validated constructor shared by serde and the public constructors.
    pub fn from_parts(
        kind: ProvenanceKind,
        provider_id: impl Into<String>,
        model_id: Option<String>,
    ) -> Result<Self, DomainError> {
        let provider_id = provider_id.into().trim().to_owned();
        if provider_id.is_empty() {
            return Err(DomainError::EmptyProviderId);
        }

        let model_id = model_id.map(|value| value.trim().to_owned());
        match kind {
            ProvenanceKind::Simulated => {
                if model_id.is_some() {
                    return Err(DomainError::ModelIdNotAllowed);
                }
                Ok(Self {
                    kind,
                    provider_id,
                    model_id: None,
                })
            }
            ProvenanceKind::Model => match model_id {
                None => Err(DomainError::MissingModelId),
                Some(model_id) if model_id.is_empty() => Err(DomainError::EmptyModelId),
                Some(model_id) => Ok(Self {
                    kind,
                    provider_id,
                    model_id: Some(model_id),
                }),
            },
        }
    }

    #[must_use]
    pub fn kind(&self) -> ProvenanceKind {
        self.kind
    }

    #[must_use]
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    #[must_use]
    pub fn model_id(&self) -> Option<&str> {
        self.model_id.as_deref()
    }

    #[must_use]
    pub fn is_simulated(&self) -> bool {
        self.kind == ProvenanceKind::Simulated
    }
}

impl Serialize for RuntimeProvenance {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        ProvenanceWireOut {
            kind: self.kind,
            provider_id: &self.provider_id,
            model_id: self.model_id.as_deref(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RuntimeProvenance {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let wire = ProvenanceWireIn::deserialize(deserializer)?;
        let result = match wire.model_id {
            ModelIdWire::Missing => Self::from_parts(wire.kind, wire.provider_id, None),
            ModelIdWire::Value(model_id) => {
                Self::from_parts(wire.kind, wire.provider_id, Some(model_id))
            }
            ModelIdWire::ExplicitNull => Err(DomainError::ExplicitNullModelId),
        };
        result.map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for RuntimeProvenance {
    fn schema_name() -> String {
        "RuntimeProvenance".to_owned()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        // This is a strict, closed union. It intentionally mirrors the Serde
        // field-presence rules: simulated has exactly kind + provider_id,
        // model has those plus a non-empty model_id, and no unknown fields.
        let schema = serde_json::json!({
            "description": "A validated runtime provenance record with a strict model/simulated shape.",
            "oneOf": [
                {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "kind": { "const": "simulated" },
                        "provider_id": { "type": "string", "minLength": 1, "pattern": "\\S" }
                    },
                    "required": ["kind", "provider_id"]
                },
                {
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {
                        "kind": { "const": "model" },
                        "provider_id": { "type": "string", "minLength": 1, "pattern": "\\S" },
                        "model_id": { "type": "string", "minLength": 1, "pattern": "\\S" }
                    },
                    "required": ["kind", "provider_id", "model_id"]
                }
            ]
        });
        serde_json::from_value(schema).expect("RuntimeProvenance schema must be valid")
    }
}
