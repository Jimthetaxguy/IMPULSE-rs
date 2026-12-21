//! Stable project identity (ADR-0025 rule 1).
//!
//! A project's identity is a minted UUIDv7, the [`ProjectId`], stored in
//! `.impulse/project.json` as a [`ProjectIdentityRecord`]. Next to it the
//! record keeps the SHA-256 of the project's canonical root path at the time
//! the id was minted (`origin_root_sha256`). That hash is metadata, never
//! identity: comparing it with the current root's hash tells Impulse that the
//! folder was moved, renamed or copied (a copy shares the original's id).
//!
//! This crate has no UUID dependency, so the id's text form is checked by
//! hand: lowercase, hyphenated, version 7, RFC 4122 variant.

use chrono::DateTime;
use serde::{Deserialize, Serialize};

/// The only schema version this build writes and reads.
pub const PROJECT_IDENTITY_SCHEMA_VERSION: u32 = 1;

/// The file under `.impulse/` that holds the [`ProjectIdentityRecord`].
pub const PROJECT_IDENTITY_FILE: &str = "project.json";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ProjectIdentityError {
    #[error(
        "project id `{0}` is not a lowercase hyphenated UUIDv7 (expected 8-4-4-4-12 lowercase hex, version 7, RFC 4122 variant)"
    )]
    InvalidProjectId(String),
    #[error(
        "project identity schema version {found} is not supported; this build reads version {PROJECT_IDENTITY_SCHEMA_VERSION}"
    )]
    UnsupportedSchemaVersion { found: u32 },
    #[error("project identity field `{field}` {message}")]
    InvalidField {
        field: &'static str,
        message: &'static str,
    },
}

/// A project's stable id: the text of a UUIDv7 in lowercase hyphenated form.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct ProjectId(String);

impl ProjectId {
    pub fn try_new(value: impl Into<String>) -> Result<Self, ProjectIdentityError> {
        let value = value.into();
        if is_lowercase_uuid_v7(&value) {
            Ok(Self(value))
        } else {
            Err(ProjectIdentityError::InvalidProjectId(value))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ProjectId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ProjectId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Self::try_new(value).map_err(serde::de::Error::custom)
    }
}

fn is_lowercase_uuid_v7(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (index, byte) in bytes.iter().enumerate() {
        let ok = match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(byte),
        };
        if !ok {
            return false;
        }
    }
    // Version nibble is the first digit of the third group; the variant is
    // the top two bits of the fourth group's first digit (10xx: 8, 9, a, b).
    bytes[14] == b'7' && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
}

/// The contents of `.impulse/project.json`.
///
/// Fields this build does not know are ignored on read, so a later build can
/// add fields without a schema bump. Impulse never rewrites the file once it
/// exists, so ignored fields are not lost.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "ProjectIdentityRecordWire")]
pub struct ProjectIdentityRecord {
    pub schema_version: u32,
    /// The identity. Never derived from the path.
    pub project_id: ProjectId,
    /// Human label: the project folder's name when the id was minted.
    pub label: String,
    /// The folder-name id records were (and in this release still are)
    /// stored under, kept as a recorded alias.
    pub legacy_id: String,
    /// SHA-256 (64 lowercase hex) of the canonical root path's bytes when the
    /// id was minted. Metadata used to notice a moved or copied folder; never
    /// used to identify the project.
    pub origin_root_sha256: String,
    /// RFC 3339 time the id was minted.
    pub created_at: String,
}

impl ProjectIdentityRecord {
    pub fn validate(&self) -> Result<(), ProjectIdentityError> {
        if self.schema_version != PROJECT_IDENTITY_SCHEMA_VERSION {
            return Err(ProjectIdentityError::UnsupportedSchemaVersion {
                found: self.schema_version,
            });
        }
        if self.label.trim().is_empty() {
            return Err(ProjectIdentityError::InvalidField {
                field: "label",
                message: "must be nonblank",
            });
        }
        if self.legacy_id.trim().is_empty() {
            return Err(ProjectIdentityError::InvalidField {
                field: "legacy_id",
                message: "must be nonblank",
            });
        }
        if !is_lowercase_sha256_hex(&self.origin_root_sha256) {
            return Err(ProjectIdentityError::InvalidField {
                field: "origin_root_sha256",
                message: "must be 64 lowercase hex characters",
            });
        }
        if DateTime::parse_from_rfc3339(&self.created_at).is_err() {
            return Err(ProjectIdentityError::InvalidField {
                field: "created_at",
                message: "must be an RFC 3339 timestamp",
            });
        }
        Ok(())
    }
}

/// Unvalidated shape of the record; deserializing a
/// [`ProjectIdentityRecord`] goes through this and then [`ProjectIdentityRecord::validate`].
#[derive(Deserialize)]
struct ProjectIdentityRecordWire {
    schema_version: u32,
    project_id: ProjectId,
    label: String,
    legacy_id: String,
    origin_root_sha256: String,
    created_at: String,
}

impl TryFrom<ProjectIdentityRecordWire> for ProjectIdentityRecord {
    type Error = ProjectIdentityError;

    fn try_from(wire: ProjectIdentityRecordWire) -> Result<Self, Self::Error> {
        let record = Self {
            schema_version: wire.schema_version,
            project_id: wire.project_id,
            label: wire.label,
            legacy_id: wire.legacy_id,
            origin_root_sha256: wire.origin_root_sha256,
            created_at: wire.created_at,
        };
        record.validate()?;
        Ok(record)
    }
}

fn is_lowercase_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    const V7: &str = "019b4a3e-8c2d-7f10-9a6b-0123456789ab";
    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn record_json() -> serde_json::Value {
        serde_json::json!({
            "schema_version": 1,
            "project_id": V7,
            "label": "my-repo",
            "legacy_id": "my-repo",
            "origin_root_sha256": HASH,
            "created_at": "2026-12-21T10:00:00Z",
        })
    }

    #[test]
    fn project_id_accepts_lowercase_v7() {
        let id = ProjectId::try_new(V7).unwrap();
        assert_eq!(id.as_str(), V7);
        assert_eq!(id.to_string(), V7);
        let parsed: ProjectId = serde_json::from_value(serde_json::json!(V7)).unwrap();
        assert_eq!(parsed, id);
        assert_eq!(serde_json::to_value(&id).unwrap(), serde_json::json!(V7));
    }

    #[test]
    fn project_id_rejects_other_versions_case_and_garbage() {
        for bad in [
            // UUIDv4.
            "019b4a3e-8c2d-4f10-9a6b-0123456789ab",
            // Uppercase.
            "019B4A3E-8C2D-7F10-9A6B-0123456789AB",
            // Wrong variant (c is 110x).
            "019b4a3e-8c2d-7f10-ca6b-0123456789ab",
            // No hyphens.
            "019b4a3e8c2d7f109a6b0123456789ab",
            // Braced.
            "{019b4a3e-8c2d-7f10-9a6b-0123456789ab}",
            // Folder-name id.
            "my-repo",
            "",
            // Non-hex.
            "019b4a3e-8c2d-7f10-9a6b-0123456789ag",
        ] {
            assert!(ProjectId::try_new(bad).is_err(), "{bad} should be refused");
            assert!(
                serde_json::from_value::<ProjectId>(serde_json::json!(bad)).is_err(),
                "{bad} should not deserialize"
            );
        }
    }

    #[test]
    fn record_round_trips_and_tolerates_unknown_fields() {
        let record: ProjectIdentityRecord = serde_json::from_value(record_json()).unwrap();
        assert_eq!(record.project_id.as_str(), V7);
        let back = serde_json::to_value(&record).unwrap();
        assert_eq!(back, record_json());

        let mut newer = record_json();
        newer["workspaces"] = serde_json::json!([{"id": "w"}]);
        let parsed: ProjectIdentityRecord = serde_json::from_value(newer).unwrap();
        assert_eq!(parsed, record);
    }

    #[test]
    fn record_validation_refuses_bad_fields() {
        for (field, value) in [
            ("schema_version", serde_json::json!(2)),
            ("schema_version", serde_json::json!(0)),
            ("project_id", serde_json::json!("my-repo")),
            ("label", serde_json::json!("  ")),
            ("legacy_id", serde_json::json!("")),
            ("origin_root_sha256", serde_json::json!(HASH.to_uppercase())),
            ("origin_root_sha256", serde_json::json!("abc")),
            ("created_at", serde_json::json!("yesterday")),
        ] {
            let mut json = record_json();
            json[field] = value.clone();
            assert!(
                serde_json::from_value::<ProjectIdentityRecord>(json).is_err(),
                "{field} = {value} should be refused"
            );
        }
        let mut missing = record_json();
        missing
            .as_object_mut()
            .unwrap()
            .remove("origin_root_sha256");
        assert!(serde_json::from_value::<ProjectIdentityRecord>(missing).is_err());
    }
}
