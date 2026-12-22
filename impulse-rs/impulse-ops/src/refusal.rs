//! Typed refusals on the daemon's `Error` response (ADR-0025 rule 16,
//! protocol v13).
//!
//! A known refusal -- a stale revision, a connection that is not operator
//! class, the wrong project, a missing record, a malformed request -- carries a
//! machine-readable [`RefusalCode`] (and, for a revision conflict, the current
//! revision) so a client can act on it without parsing the message text.
//!
//! The refusal rides on the existing `Error` variant as an optional `refusal`
//! field rather than as a new response variant. Clients do not tell the daemon
//! their protocol version, so the daemon cannot pick a variant per client; an
//! extra field is something every existing client already ignores. The
//! `message` is unchanged, and an error the daemon does not recognize as one of
//! these refusals carries no `refusal` field at all, so its JSON is
//! byte-for-byte what protocol v12 sent.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Why the daemon refused a request.
///
/// Serialized as the variant name (`"RevisionConflict"`, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RefusalCode {
    /// The request named a revision that is no longer current. The refusal
    /// carries `current_revision` where the daemon knows it; re-read and retry.
    RevisionConflict,
    /// The request needs an operator-class connection (ADR-0018), or the
    /// operator capability presented on this connection was rejected.
    Unauthorized,
    /// The request named a project this daemon does not serve.
    ProjectMismatch,
    /// The record the request names does not exist.
    NotFound,
    /// The request is malformed: it failed field validation, or names a page
    /// limit or cursor the daemon does not accept.
    InvalidRequest,
    /// A code this client does not know, sent by a newer daemon. Never sent by
    /// a daemon at this protocol version; it exists so an unknown code does not
    /// make the whole `Error` response unreadable.
    #[serde(other)]
    Unrecognized,
}

impl RefusalCode {
    /// The wire name of this code.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RevisionConflict => "RevisionConflict",
            Self::Unauthorized => "Unauthorized",
            Self::ProjectMismatch => "ProjectMismatch",
            Self::NotFound => "NotFound",
            Self::InvalidRequest => "InvalidRequest",
            Self::Unrecognized => "Unrecognized",
        }
    }
}

impl fmt::Display for RefusalCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The machine-readable part of a refused request: the optional `refusal`
/// object on the `Error` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub code: RefusalCode,
    /// The record's current revision, on a [`RefusalCode::RevisionConflict`]
    /// whose current revision the daemon knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_revision: Option<u64>,
}

impl Refusal {
    /// A refusal with no revision attached.
    pub fn new(code: RefusalCode) -> Self {
        Self {
            code,
            current_revision: None,
        }
    }

    /// A revision conflict naming the current revision.
    pub fn revision_conflict(current_revision: u64) -> Self {
        Self {
            code: RefusalCode::RevisionConflict,
            current_revision: Some(current_revision),
        }
    }
}

/// Read an `Error` response's optional `refusal` field without ever failing.
///
/// The refusal is a hint on top of the message, so a malformed one must not
/// make the whole `Error` unreadable (a client would then lose the message
/// too). Anything that is not an object reads as no refusal. An object whose
/// `code` is missing or not a string keeps a refusal with
/// [`RefusalCode::Unrecognized`]; a `current_revision` that is not a
/// non-negative integer reads as absent.
///
/// Use as `#[serde(default, deserialize_with = "...")]`.
pub fn deserialize_lenient_refusal<'de, D>(deserializer: D) -> Result<Option<Refusal>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(lenient_refusal(&value))
}

fn lenient_refusal(value: &serde_json::Value) -> Option<Refusal> {
    let object = value.as_object()?;
    let code = object
        .get("code")
        .and_then(serde_json::Value::as_str)
        .map(|code| {
            serde_json::from_value(serde_json::Value::String(code.to_string()))
                .unwrap_or(RefusalCode::Unrecognized)
        })
        .unwrap_or(RefusalCode::Unrecognized);
    let current_revision = object
        .get("current_revision")
        .and_then(serde_json::Value::as_u64);
    Some(Refusal {
        code,
        current_revision,
    })
}

/// An error that is a known refusal: its `Display` is exactly the message, and
/// [`RefusalError::refusal`] is the code a caller can match on.
///
/// The daemon raises it where no more specific typed error already says what
/// went wrong, and recognizes it at the response boundary. `DaemonClient`
/// returns it for an `Error` response that carried a refusal, with the message
/// it would have shown anyway, so callers can `downcast_ref` it out of an
/// `anyhow::Error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusalError {
    refusal: Refusal,
    message: String,
}

impl RefusalError {
    pub fn new(refusal: Refusal, message: impl Into<String>) -> Self {
        Self {
            refusal,
            message: message.into(),
        }
    }

    /// Shorthand for a refusal with no revision attached.
    pub fn with_code(code: RefusalCode, message: impl Into<String>) -> Self {
        Self::new(Refusal::new(code), message)
    }

    pub fn refusal(&self) -> Refusal {
        self.refusal
    }

    pub fn code(&self) -> RefusalCode {
        self.refusal.code
    }

    pub fn current_revision(&self) -> Option<u64> {
        self.refusal.current_revision
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for RefusalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for RefusalError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_serialize_as_their_variant_names() {
        for code in [
            RefusalCode::RevisionConflict,
            RefusalCode::Unauthorized,
            RefusalCode::ProjectMismatch,
            RefusalCode::NotFound,
            RefusalCode::InvalidRequest,
        ] {
            assert_eq!(
                serde_json::to_value(code).unwrap(),
                serde_json::json!(code.as_str())
            );
            let parsed: RefusalCode = serde_json::from_value(serde_json::json!(code.as_str()))
                .expect("a known code parses");
            assert_eq!(parsed, code);
        }
    }

    #[test]
    fn an_unknown_code_parses_as_unrecognized() {
        let refusal: Refusal = serde_json::from_value(serde_json::json!({
            "code": "RateLimited",
            "retry_after_ms": 10
        }))
        .expect("a newer daemon's refusal still parses");
        assert_eq!(refusal.code, RefusalCode::Unrecognized);
        assert_eq!(refusal.current_revision, None);
    }

    #[test]
    fn a_malformed_refusal_reads_leniently() {
        #[derive(Deserialize)]
        struct Holder {
            #[serde(default, deserialize_with = "deserialize_lenient_refusal")]
            refusal: Option<Refusal>,
        }
        let read = |refusal: serde_json::Value| {
            serde_json::from_value::<Holder>(serde_json::json!({ "refusal": refusal }))
                .expect("a malformed refusal never fails the read")
                .refusal
        };
        assert_eq!(read(serde_json::json!("RevisionConflict")), None);
        assert_eq!(read(serde_json::json!(null)), None);
        assert_eq!(read(serde_json::json!([1, 2])), None);
        assert_eq!(
            read(serde_json::json!({"code": {"nested": true}})),
            Some(Refusal::new(RefusalCode::Unrecognized))
        );
        assert_eq!(
            read(serde_json::json!({"current_revision": 3})),
            Some(Refusal {
                code: RefusalCode::Unrecognized,
                current_revision: Some(3),
            })
        );
        for revision in [
            serde_json::json!("7"),
            serde_json::json!(-1),
            serde_json::json!(1.5),
        ] {
            assert_eq!(
                read(serde_json::json!({"code": "RevisionConflict", "current_revision": revision})),
                Some(Refusal::new(RefusalCode::RevisionConflict))
            );
        }
        assert_eq!(
            read(serde_json::json!({"code": "RevisionConflict", "current_revision": 7})),
            Some(Refusal::revision_conflict(7))
        );
        assert_eq!(
            serde_json::from_value::<Holder>(serde_json::json!({}))
                .unwrap()
                .refusal,
            None
        );
    }

    #[test]
    fn current_revision_is_omitted_when_absent() {
        assert_eq!(
            serde_json::to_value(Refusal::new(RefusalCode::NotFound)).unwrap(),
            serde_json::json!({"code": "NotFound"})
        );
        assert_eq!(
            serde_json::to_value(Refusal::revision_conflict(7)).unwrap(),
            serde_json::json!({"code": "RevisionConflict", "current_revision": 7})
        );
    }

    #[test]
    fn a_refusal_error_displays_only_its_message() {
        let error = RefusalError::new(Refusal::revision_conflict(3), "stale");
        assert_eq!(error.to_string(), "stale");
        assert_eq!(error.code(), RefusalCode::RevisionConflict);
        assert_eq!(error.current_revision(), Some(3));
        assert_eq!(error.message(), "stale");
    }
}
