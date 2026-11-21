use std::fmt;

/// Validation failures raised while constructing domain values.
///
/// This type is not part of the wire protocol. Cross-process failures use
/// `aether-protocol`'s stable `CoreError`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainError {
    /// An identifier was created from an empty or whitespace-only string.
    InvalidId { kind: &'static str },
    /// `RuntimeProvenance.provider_id` must not be empty.
    EmptyProviderId,
    /// A `model` provenance needs a non-empty model id.
    MissingModelId,
    /// A `simulated` provenance must not carry a model id.
    ModelIdNotAllowed,
    /// A provided model id was empty.
    EmptyModelId,
    /// `model_id` was explicitly supplied as null.
    ExplicitNullModelId,
    /// A timestamp exceeded the JavaScript-safe integer range.
    TimestampOutOfRange,
}

impl fmt::Display for DomainError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidId { kind } => write!(formatter, "{kind} must not be empty"),
            Self::EmptyProviderId => formatter.write_str("provider_id must not be empty"),
            Self::MissingModelId => formatter.write_str("model provenance requires model_id"),
            Self::ModelIdNotAllowed => {
                formatter.write_str("simulated provenance must not contain model_id")
            }
            Self::EmptyModelId => formatter.write_str("model_id must not be empty"),
            Self::ExplicitNullModelId => formatter.write_str("model_id must not be null"),
            Self::TimestampOutOfRange => {
                formatter.write_str("timestamp exceeds JavaScript safe integer range")
            }
        }
    }
}

impl std::error::Error for DomainError {}
