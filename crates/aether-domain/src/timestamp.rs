use schemars::{
    gen::SchemaGenerator,
    schema::{InstanceType, NumberValidation, Schema, SchemaObject},
    JsonSchema,
};
use serde::{Deserialize, Deserializer, Serialize};

use crate::error::DomainError;

/// Largest integer exactly representable as a JavaScript `number`.
///
/// The B1/R2 wire contract uses JSON numbers for timestamps and therefore must
/// not accept values above this limit. A future protocol may introduce a
/// decimal-string representation for the full `u64` range.
pub const MAX_SAFE_MILLIS: u64 = 9_007_199_254_740_991;

/// A Unix epoch timestamp in milliseconds, restricted to the JavaScript-safe
/// integer range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct UnixMillis(u64);

impl UnixMillis {
    pub const MAX: Self = Self(MAX_SAFE_MILLIS);

    pub fn from_millis(value: u64) -> Result<Self, DomainError> {
        if value > MAX_SAFE_MILLIS {
            return Err(DomainError::TimestampOutOfRange);
        }
        Ok(Self(value))
    }

    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

impl<'de> Deserialize<'de> for UnixMillis {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = u64::deserialize(deserializer)?;
        Self::from_millis(value).map_err(serde::de::Error::custom)
    }
}

impl JsonSchema for UnixMillis {
    fn schema_name() -> String {
        "UnixMillis".to_owned()
    }

    fn json_schema(_generator: &mut SchemaGenerator) -> Schema {
        SchemaObject {
            instance_type: Some(InstanceType::Integer.into()),
            format: Some("uint64".to_owned()),
            number: Some(Box::new(NumberValidation {
                minimum: Some(0.0),
                maximum: Some(MAX_SAFE_MILLIS as f64),
                ..Default::default()
            })),
            ..Default::default()
        }
        .into()
    }
}
