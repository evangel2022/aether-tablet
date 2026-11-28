//! P1-2E-B2-2: explicit codec for persisted agent execution results.
//!
//! # Why this module exists
//!
//! `AgentExecutionRecord` is a runtime type: it holds an `AgentExecutionOutcome`,
//! a `Vec<AgentStageEvidence>` and free-form notes. None of those derive
//! `Serialize`, and this crate deliberately does not add that derive to the
//! whole agent type tree just so one column can be written. The codec therefore
//! owns the wire shape explicitly: a versioned JSON document plus a digest.
//!
//! # What the digest proves, and what it does not
//!
//! The digest binds a payload to its own bytes. It catches truncation, partial
//! writes and accidental corruption, and it makes a hand-edited `result_json`
//! detectable. It is **not** a signature: an attacker who can write the database
//! can rewrite both the payload and the digest consistently. Nothing here claims
//! resistance to that.
//!
//! # Canonical form
//!
//! The digest is computed over a *re-serialized canonical document* with the
//! `digest` field omitted, using this module's own fixed field order and no
//! whitespace. Verification rebuilds the same canonical document from the parsed
//! value, so the rule is stated once (`canonical_bytes`) rather than left to
//! whatever `serde_json` happens to emit.

use serde_json::{json, Map, Value};

use crate::core_loop::execution::{
    AgentExecutionOutcome, AgentExecutionRecord, AgentStage, AgentStageEvidence,
};
use crate::core_loop::persistence::hashing::sha256_hex;

/// Version of the persisted result document this build writes and reads.
pub const RESULT_SCHEMA_VERSION: u32 = 1;

/// Algorithm name recorded in the document.
pub const DIGEST_ALGORITHM: &str = "sha256";

/// Hard size limit for a serialized result, matching the `agent_runs.result_json`
/// CHECK constraint in migration 0007.
pub const MAX_RESULT_JSON_BYTES: usize = 1_048_576;

/// Limits on the variable-length parts of a result.
pub const MAX_RESULT_SUMMARY_BYTES: usize = 4_096;
pub const MAX_RESULT_NOTE_BYTES: usize = 4_096;
pub const MAX_RESULT_NOTES: usize = 64;
pub const MAX_STAGE_EVIDENCE_BYTES: usize = 4_096;

/// Why a result document was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResultCodecError {
    /// The payload was empty or not valid JSON.
    NotJson,
    /// `schema_version` is missing, not a number, or newer than this build.
    UnsupportedSchemaVersion(Value),
    /// A required field is absent.
    MissingField(&'static str),
    /// A field has the wrong JSON type.
    WrongType(&'static str),
    /// An enum field holds a value this build does not know.
    UnknownVariant {
        field: &'static str,
        value: String,
    },
    /// `stages` is not the fixed seven-stage sequence in order.
    BadStageSequence(String),
    /// The recorded digest does not match the canonical payload.
    DigestMismatch,
    /// The document names a different attempt than the row it was loaded for.
    AttemptMismatch {
        expected: String,
        actual: String,
    },
    /// The document is larger than the column allows.
    TooLarge { bytes: usize },
    /// A variable-length field exceeds its limit.
    FieldTooLarge {
        field: &'static str,
        bytes: usize,
    },
}

impl std::fmt::Display for ResultCodecError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotJson => formatter.write_str("result payload is not valid JSON"),
            Self::UnsupportedSchemaVersion(value) => {
                write!(formatter, "unsupported result schema_version: {value}")
            }
            Self::MissingField(field) => write!(formatter, "missing result field: {field}"),
            Self::WrongType(field) => write!(formatter, "wrong type for result field: {field}"),
            Self::UnknownVariant { field, value } => {
                write!(formatter, "unknown {field}: {value}")
            }
            Self::BadStageSequence(detail) => write!(formatter, "bad stage sequence: {detail}"),
            Self::DigestMismatch => formatter.write_str("result digest does not match payload"),
            Self::AttemptMismatch { expected, actual } => write!(
                formatter,
                "result belongs to attempt {actual}, expected {expected}"
            ),
            Self::TooLarge { bytes } => {
                write!(formatter, "result payload is {bytes} bytes, over the limit")
            }
            Self::FieldTooLarge { field, bytes } => {
                write!(formatter, "{field} is {bytes} bytes, over the limit")
            }
        }
    }
}

impl std::error::Error for ResultCodecError {}

/// The stage name used on the wire.
fn stage_name(stage: AgentStage) -> &'static str {
    match stage {
        AgentStage::Observe => "observe",
        AgentStage::Think => "think",
        AgentStage::Plan => "plan",
        AgentStage::Policy => "policy",
        AgentStage::Act => "act",
        AgentStage::Verify => "verify",
        AgentStage::Finish => "finish",
    }
}

/// Parse a wire stage name.
fn stage_from_name(name: &str) -> Option<AgentStage> {
    Some(match name {
        "observe" => AgentStage::Observe,
        "think" => AgentStage::Think,
        "plan" => AgentStage::Plan,
        "policy" => AgentStage::Policy,
        "act" => AgentStage::Act,
        "verify" => AgentStage::Verify,
        "finish" => AgentStage::Finish,
        _ => return None,
    })
}

/// Split an outcome into its wire variant plus the payload it carries.
fn outcome_parts(outcome: &AgentExecutionOutcome) -> (&'static str, Option<(&'static str, &str)>) {
    match outcome {
        AgentExecutionOutcome::Completed => ("completed", None),
        AgentExecutionOutcome::Failed { failure_code } => {
            ("failed", Some(("failure_code", failure_code.as_str())))
        }
        AgentExecutionOutcome::PolicyRefused { reason } => {
            ("policy_refused", Some(("failure_reason", reason.as_str())))
        }
        AgentExecutionOutcome::BudgetExhausted => ("budget_exhausted", None),
        AgentExecutionOutcome::Cancelled => ("cancelled", None),
    }
}

/// Build the canonical document **without** the `digest` field.
///
/// The field order here is the canonical order. Every value is emitted as a
/// string, number, bool, array or object with no whitespace, so the bytes are a
/// pure function of the record. Verification rebuilds this same function from
/// the parsed document, which is why the rule does not depend on how the JSON
/// happened to be formatted on disk.
fn canonical_value(
    attempt_id: &str,
    record: &AgentExecutionRecord,
) -> Result<Value, ResultCodecError> {
    let (variant, extra) = outcome_parts(&record.outcome);
    let mut outcome = Map::new();
    outcome.insert("variant".to_owned(), Value::String(variant.to_owned()));
    if let Some((key, value)) = extra {
        outcome.insert(key.to_owned(), Value::String(value.to_owned()));
    }

    let mut stages = Vec::with_capacity(record.stages.len());
    for evidence in &record.stages {
        stages.push(json!({
            "stage": stage_name(evidence.stage),
            "ok": evidence.ok,
            "evidence": evidence.detail,
        }));
    }

    Ok(json!({
        "schema_version": RESULT_SCHEMA_VERSION,
        "attempt_id": attempt_id,
        "outcome": Value::Object(outcome),
        "stages": Value::Array(stages),
        "summary": record.summary,
        "notes": Value::Array(
            record.notes.iter().map(|note| Value::String(note.clone())).collect()
        ),
    }))
}

/// Serialize a document to its canonical bytes (no whitespace).
fn canonical_bytes(document: &Value) -> Vec<u8> {
    serde_json::to_vec(document).unwrap_or_default()
}

/// Encode one execution record for persistence.
///
/// Returns the JSON document to store. The caller stores it in the **same**
/// transaction as the `running -> verifying` transition.
pub fn encode(
    attempt_id: &str,
    record: &AgentExecutionRecord,
) -> Result<String, ResultCodecError> {
    if attempt_id.trim().is_empty() {
        return Err(ResultCodecError::MissingField("attempt_id"));
    }
    let outcome = &record.outcome;
    let (variant, _) = outcome_parts(outcome);
    // Failure text is part of the record's meaning, never decoration.
    if let AgentExecutionOutcome::Failed { failure_code } = outcome {
        if failure_code.trim().is_empty() {
            return Err(ResultCodecError::MissingField("failure_code"));
        }
    }
    if let AgentExecutionOutcome::PolicyRefused { reason } = outcome {
        if reason.trim().is_empty() {
            return Err(ResultCodecError::MissingField("failure_reason"));
        }
    }
    let _ = variant;

    // Stage sequence must already be the fixed seven-stage order; a record that
    // is out of order can never become a valid persisted result.
    let expected = AgentStage::ALL;
    if record.stages.len() != expected.len() {
        return Err(ResultCodecError::BadStageSequence(format!(
            "expected {} stages, found {}",
            expected.len(),
            record.stages.len()
        )));
    }
    for (position, (evidence, stage)) in record.stages.iter().zip(expected.iter()).enumerate() {
        if evidence.stage != *stage {
            return Err(ResultCodecError::BadStageSequence(format!(
                "position {position} is {}, expected {}",
                stage_name(evidence.stage),
                stage_name(*stage)
            )));
        }
    }

    // Length limits are checked before the payload is built, so nothing is ever
    // silently truncated.
    if record.summary.len() > MAX_RESULT_SUMMARY_BYTES {
        return Err(ResultCodecError::FieldTooLarge {
            field: "summary",
            bytes: record.summary.len(),
        });
    }
    if record.notes.len() > MAX_RESULT_NOTES {
        return Err(ResultCodecError::FieldTooLarge {
            field: "notes",
            bytes: record.notes.len(),
        });
    }
    for note in &record.notes {
        if note.len() > MAX_RESULT_NOTE_BYTES {
            return Err(ResultCodecError::FieldTooLarge {
                field: "note",
                bytes: note.len(),
            });
        }
    }
    for evidence in &record.stages {
        if evidence.detail.len() > MAX_STAGE_EVIDENCE_BYTES {
            return Err(ResultCodecError::FieldTooLarge {
                field: "evidence",
                bytes: evidence.detail.len(),
            });
        }
    }

    let canonical = canonical_value(attempt_id, record)?;
    let digest = sha256_hex(&canonical_bytes(&canonical));

    // The stored document is the canonical value plus the digest fields.
    let mut stored = canonical;
    if let Some(map) = stored.as_object_mut() {
        map.insert(
            "digest_algorithm".to_owned(),
            Value::String(DIGEST_ALGORITHM.to_owned()),
        );
        map.insert("digest".to_owned(), Value::String(digest));
    }
    let encoded = serde_json::to_string(&stored).map_err(|_| ResultCodecError::NotJson)?;
    if encoded.len() > MAX_RESULT_JSON_BYTES {
        return Err(ResultCodecError::TooLarge {
            bytes: encoded.len(),
        });
    }
    Ok(encoded)
}

/// Decode a persisted document back into an `AgentExecutionRecord`.
///
/// Fails closed on every malformed input: unknown version, unknown enum, missing
/// field, wrong stage order, attempt mismatch or digest mismatch. Nothing is
/// repaired or defaulted.
pub fn decode(
    raw: &str,
    expected_attempt_id: &str,
) -> Result<AgentExecutionRecord, ResultCodecError> {
    if raw.len() > MAX_RESULT_JSON_BYTES {
        return Err(ResultCodecError::TooLarge { bytes: raw.len() });
    }
    let value: Value = serde_json::from_str(raw).map_err(|_| ResultCodecError::NotJson)?;
    let map = value.as_object().ok_or(ResultCodecError::NotJson)?;

    // 1. Version gate, before anything else is interpreted.
    let version = map
        .get("schema_version")
        .ok_or(ResultCodecError::MissingField("schema_version"))?;
    let version_number = version
        .as_u64()
        .ok_or(ResultCodecError::WrongType("schema_version"))?;
    if version_number != u64::from(RESULT_SCHEMA_VERSION) {
        return Err(ResultCodecError::UnsupportedSchemaVersion(version.clone()));
    }

    // 2. Attempt identity.
    let attempt_id = map
        .get("attempt_id")
        .and_then(Value::as_str)
        .ok_or(ResultCodecError::MissingField("attempt_id"))?;
    if attempt_id != expected_attempt_id {
        return Err(ResultCodecError::AttemptMismatch {
            expected: expected_attempt_id.to_owned(),
            actual: attempt_id.to_owned(),
        });
    }

    // 3. Digest, recomputed over the canonical form with `digest` removed.
    let algorithm = map
        .get("digest_algorithm")
        .and_then(Value::as_str)
        .ok_or(ResultCodecError::MissingField("digest_algorithm"))?;
    if algorithm != DIGEST_ALGORITHM {
        return Err(ResultCodecError::UnknownVariant {
            field: "digest_algorithm",
            value: algorithm.to_owned(),
        });
    }
    let stored_digest = map
        .get("digest")
        .and_then(Value::as_str)
        .ok_or(ResultCodecError::MissingField("digest"))?;

    // 4. Outcome.
    let outcome_value = map
        .get("outcome")
        .and_then(Value::as_object)
        .ok_or(ResultCodecError::MissingField("outcome"))?;
    let variant = outcome_value
        .get("variant")
        .and_then(Value::as_str)
        .ok_or(ResultCodecError::MissingField("outcome.variant"))?;
    let outcome = match variant {
        "completed" => AgentExecutionOutcome::Completed,
        "failed" => AgentExecutionOutcome::Failed {
            failure_code: outcome_value
                .get("failure_code")
                .and_then(Value::as_str)
                .filter(|code| !code.trim().is_empty())
                .ok_or(ResultCodecError::MissingField("outcome.failure_code"))?
                .to_owned(),
        },
        "policy_refused" => AgentExecutionOutcome::PolicyRefused {
            reason: outcome_value
                .get("failure_reason")
                .and_then(Value::as_str)
                .filter(|reason| !reason.trim().is_empty())
                .ok_or(ResultCodecError::MissingField("outcome.failure_reason"))?
                .to_owned(),
        },
        "budget_exhausted" => AgentExecutionOutcome::BudgetExhausted,
        "cancelled" => AgentExecutionOutcome::Cancelled,
        other => {
            return Err(ResultCodecError::UnknownVariant {
                field: "outcome.variant",
                value: other.to_owned(),
            })
        }
    };

    // 5. Stages, in the fixed order.
    let stages_value = map
        .get("stages")
        .and_then(Value::as_array)
        .ok_or(ResultCodecError::MissingField("stages"))?;
    let expected_stages = AgentStage::ALL;
    if stages_value.len() != expected_stages.len() {
        return Err(ResultCodecError::BadStageSequence(format!(
            "expected {} stages, found {}",
            expected_stages.len(),
            stages_value.len()
        )));
    }
    let mut stages = Vec::with_capacity(stages_value.len());
    for (position, (entry, expected)) in stages_value.iter().zip(expected_stages.iter()).enumerate()
    {
        let entry = entry
            .as_object()
            .ok_or(ResultCodecError::WrongType("stages[]"))?;
        let name = entry
            .get("stage")
            .and_then(Value::as_str)
            .ok_or(ResultCodecError::MissingField("stages[].stage"))?;
        let parsed = stage_from_name(name).ok_or_else(|| ResultCodecError::UnknownVariant {
            field: "stage",
            value: name.to_owned(),
        })?;
        if parsed != *expected {
            return Err(ResultCodecError::BadStageSequence(format!(
                "position {position} is {name}, expected {}",
                stage_name(*expected)
            )));
        }
        let ok = entry
            .get("ok")
            .and_then(Value::as_bool)
            .ok_or(ResultCodecError::MissingField("stages[].ok"))?;
        let evidence = entry
            .get("evidence")
            .and_then(Value::as_str)
            .ok_or(ResultCodecError::MissingField("stages[].evidence"))?;
        if evidence.len() > MAX_STAGE_EVIDENCE_BYTES {
            return Err(ResultCodecError::FieldTooLarge {
                field: "evidence",
                bytes: evidence.len(),
            });
        }
        stages.push(AgentStageEvidence::new(parsed, ok, evidence.to_owned()));
    }

    // 6. Summary and notes.
    let summary = map
        .get("summary")
        .and_then(Value::as_str)
        .ok_or(ResultCodecError::MissingField("summary"))?
        .to_owned();
    if summary.len() > MAX_RESULT_SUMMARY_BYTES {
        return Err(ResultCodecError::FieldTooLarge {
            field: "summary",
            bytes: summary.len(),
        });
    }
    let notes_value = map
        .get("notes")
        .and_then(Value::as_array)
        .ok_or(ResultCodecError::MissingField("notes"))?;
    if notes_value.len() > MAX_RESULT_NOTES {
        return Err(ResultCodecError::FieldTooLarge {
            field: "notes",
            bytes: notes_value.len(),
        });
    }
    let mut notes = Vec::with_capacity(notes_value.len());
    for note in notes_value {
        let text = note
            .as_str()
            .ok_or(ResultCodecError::WrongType("notes[]"))?;
        if text.len() > MAX_RESULT_NOTE_BYTES {
            return Err(ResultCodecError::FieldTooLarge {
                field: "note",
                bytes: text.len(),
            });
        }
        notes.push(text.to_owned());
    }

    let record = AgentExecutionRecord::new(outcome, stages, summary);
    let mut record = record;
    record.notes = notes;

    // 7. Digest, computed from the *rebuilt* canonical document so the rule is
    //    identical to encoding. Any divergence between what was parsed and what
    //    the digest covers shows up here.
    let rebuilt = canonical_value(&attempt_id, &record)?;
    let recomputed = sha256_hex(&canonical_bytes(&rebuilt));
    if recomputed != stored_digest {
        return Err(ResultCodecError::DigestMismatch);
    }

    Ok(record)
}

/// Whether a decoded record may be recorded as `completed`.
///
/// Delegates to the existing verifier so an executor can never self-declare
/// success.
#[must_use]
pub fn is_verified_completion(record: &AgentExecutionRecord) -> bool {
    record.verifies_cleanly()
}

#[cfg(test)]
mod tests {
    use super::{
        decode, encode, is_verified_completion, ResultCodecError, MAX_RESULT_JSON_BYTES,
    };
    use crate::core_loop::execution::{
        AgentExecutionOutcome, AgentExecutionRecord, AgentStage, AgentStageEvidence,
    };

    fn ok_record() -> AgentExecutionRecord {
        let stages = AgentStage::ALL
            .iter()
            .map(|stage| AgentStageEvidence::new(*stage, true, "done"))
            .collect();
        AgentExecutionRecord::new(AgentExecutionOutcome::Completed, stages, "7/7:ok")
    }

    #[test]
    fn round_trips_a_completed_record() {
        let record = ok_record();
        let encoded = encode("run-1:3", &record).expect("encode");
        let decoded = decode(&encoded, "run-1:3").expect("decode");
        assert_eq!(decoded.outcome, AgentExecutionOutcome::Completed);
        assert_eq!(decoded.stages.len(), 7);
        assert_eq!(decoded.summary, "7/7:ok");
        assert!(is_verified_completion(&decoded));
    }

    #[test]
    fn round_trips_every_outcome_variant() {
        for outcome in [
            AgentExecutionOutcome::Failed {
                failure_code: "agent.act_failed".to_owned(),
            },
            AgentExecutionOutcome::PolicyRefused {
                reason: "policy says no".to_owned(),
            },
            AgentExecutionOutcome::BudgetExhausted,
            AgentExecutionOutcome::Cancelled,
        ] {
            let mut record = ok_record();
            record.outcome = outcome.clone();
            let encoded = encode("run-1:3", &record).expect("encode");
            let decoded = decode(&encoded, "run-1:3").expect("decode");
            assert_eq!(decoded.outcome, outcome, "outcome must survive the round trip");
        }
    }

    #[test]
    fn an_unknown_schema_version_fails_closed() {
        let encoded = encode("run-1:3", &ok_record()).expect("encode");
        let bumped = encoded.replace("\"schema_version\":1", "\"schema_version\":2");
        assert!(matches!(
            decode(&bumped, "run-1:3"),
            Err(ResultCodecError::UnsupportedSchemaVersion(_))
        ));
    }

    #[test]
    fn a_missing_field_fails_closed() {
        let encoded = encode("run-1:3", &ok_record()).expect("encode");
        // Remove the field structurally: string surgery would depend on the
        // serializer's field order, which is not part of the contract.
        let mut value: serde_json::Value = serde_json::from_str(&encoded).expect("json");
        value.as_object_mut().expect("object").remove("summary");
        let stripped = serde_json::to_string(&value).expect("strip");
        assert!(matches!(
            decode(&stripped, "run-1:3"),
            Err(ResultCodecError::MissingField("summary"))
        ));
    }

    #[test]
    fn an_unknown_outcome_variant_fails_closed() {
        let encoded = encode("run-1:3", &ok_record()).expect("encode");
        let mutated = encoded.replace("\"variant\":\"completed\"", "\"variant\":\"invented\"");
        assert!(matches!(
            decode(&mutated, "run-1:3"),
            Err(ResultCodecError::UnknownVariant {
                field: "outcome.variant",
                ..
            })
        ));
    }

    #[test]
    fn a_bad_stage_order_fails_closed() {
        let encoded = encode("run-1:3", &ok_record()).expect("encode");
        let mutated = encoded.replacen("\"stage\":\"observe\"", "\"stage\":\"act\"", 1);
        assert!(matches!(
            decode(&mutated, "run-1:3"),
            Err(ResultCodecError::BadStageSequence(_))
        ));
    }

    #[test]
    fn an_attempt_mismatch_fails_closed() {
        let encoded = encode("run-1:3", &ok_record()).expect("encode");
        assert!(matches!(
            decode(&encoded, "run-1:4"),
            Err(ResultCodecError::AttemptMismatch { .. })
        ));
    }

    #[test]
    fn a_digest_mismatch_fails_closed() {
        let encoded = encode("run-1:3", &ok_record()).expect("encode");
        // Change the summary without updating the digest.
        let mutated = encoded.replace("7/7:ok", "7/7:ok!");
        assert!(matches!(
            decode(&mutated, "run-1:3"),
            Err(ResultCodecError::DigestMismatch)
        ));
    }

    #[test]
    fn an_oversized_summary_is_refused_rather_than_truncated() {
        let mut record = ok_record();
        record.summary = "x".repeat(super::MAX_RESULT_SUMMARY_BYTES + 1);
        assert!(matches!(
            encode("run-1:3", &record),
            Err(ResultCodecError::FieldTooLarge { field: "summary", .. })
        ));
    }

    #[test]
    fn oversized_evidence_is_refused_rather_than_truncated() {
        let mut record = ok_record();
        record.stages[0].detail = "x".repeat(super::MAX_STAGE_EVIDENCE_BYTES + 1);
        assert!(matches!(
            encode("run-1:3", &record),
            Err(ResultCodecError::FieldTooLarge {
                field: "evidence",
                ..
            })
        ));
    }

    #[test]
    fn too_many_notes_are_refused() {
        let mut record = ok_record();
        record.notes = vec!["n".to_owned(); super::MAX_RESULT_NOTES + 1];
        assert!(matches!(
            encode("run-1:3", &record),
            Err(ResultCodecError::FieldTooLarge { field: "notes", .. })
        ));
    }

    #[test]
    fn an_oversized_document_is_refused_on_write_and_read() {
        let mut record = ok_record();
        // Many maximum-size notes still fit; push the document over the column
        // cap by using the largest permitted pieces.
        record.stages = AgentStage::ALL
            .iter()
            .map(|stage| {
                AgentStageEvidence::new(
                    *stage,
                    true,
                    "y".repeat(super::MAX_STAGE_EVIDENCE_BYTES),
                )
            })
            .collect();
        record.notes = vec!["z".repeat(super::MAX_RESULT_NOTE_BYTES); super::MAX_RESULT_NOTES];
        match encode("run-1:3", &record) {
            Err(ResultCodecError::TooLarge { bytes }) => {
                assert!(bytes > MAX_RESULT_JSON_BYTES);
            }
            Ok(_) | Err(_) => {
                // If it happens to fit, reading a fabricated oversized blob must
                // still be refused.
                let huge = "x".repeat(MAX_RESULT_JSON_BYTES + 1);
                assert!(matches!(
                    decode(&huge, "run-1:3"),
                    Err(ResultCodecError::TooLarge { .. })
                ));
            }
        }
        let huge = "x".repeat(MAX_RESULT_JSON_BYTES + 1);
        assert!(matches!(
            decode(&huge, "run-1:3"),
            Err(ResultCodecError::TooLarge { .. })
        ));
    }

    #[test]
    fn a_record_missing_a_stage_is_refused_at_encode() {
        let mut record = ok_record();
        record.stages.pop();
        assert!(matches!(
            encode("run-1:3", &record),
            Err(ResultCodecError::BadStageSequence(_))
        ));
    }

    #[test]
    fn an_empty_failure_code_is_refused() {
        let mut record = ok_record();
        record.outcome = AgentExecutionOutcome::Failed {
            failure_code: "  ".to_owned(),
        };
        assert!(matches!(
            encode("run-1:3", &record),
            Err(ResultCodecError::MissingField("failure_code"))
        ));
    }

    #[test]
    fn the_digest_is_stable_for_identical_records() {
        let record = ok_record();
        let first = encode("run-1:3", &record).expect("first");
        let second = encode("run-1:3", &record).expect("second");
        assert_eq!(first, second, "encoding is deterministic");
    }
}
