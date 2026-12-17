//! Wire types for the daemon's read-only blackboard endpoints (ADR-0023
//! addendum, protocol v11).
//!
//! Agents share the blackboard through `<impulse>/blackboard.db`. These two
//! requests let a client that cannot, or should not, open that file read it
//! through the daemon instead: the Dioxus cockpit, which must not become a
//! second persistence authority, and external harnesses without filesystem
//! access to the project.
//!
//! - `ListBlackboardEntries` pages live entries in key order, metadata only.
//! - `ReadBlackboardEntry` returns one window (at most
//!   [`MAX_READ_WINDOW_BYTES`]) of one live entry, optionally after selecting a
//!   JSON sub-value with an RFC 6901 pointer, exactly like Ion's
//!   `blackboard_fetch`.
//!
//! Both are reads. Writes stay with the agents that own the file.

use serde::{Deserialize, Serialize};

/// Default number of entries one list page returns.
pub const DEFAULT_LIST_LIMIT: u32 = 50;
/// Largest list page.
pub const MAX_LIST_LIMIT: u32 = 200;
/// Largest window one read returns. Matches `blackboard_fetch`.
pub const MAX_READ_WINDOW_BYTES: u32 = 8 * 1024;
/// Longest accepted JSON pointer.
pub const MAX_JSON_POINTER_BYTES: usize = 1024;

/// Daemon request: page through live blackboard entries in key order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListBlackboardEntriesRequest {
    pub project_id: String,
    /// Only keys that start with this prefix (key charset only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// Resume after this key: pass the previous page's `next_after`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<String>,
    /// Page size, 1 to [`MAX_LIST_LIMIT`]; [`DEFAULT_LIST_LIMIT`] when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// One live entry, without its payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlackboardEntrySummary {
    pub task_id: String,
    pub content_type: String,
    /// Payload size in bytes.
    pub bytes: u64,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds after which the entry reads as absent; `None` never expires.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// The writer's JSON metadata object, or the raw text when it does not
    /// parse.
    pub metadata: serde_json::Value,
}

/// One page of live entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlackboardEntryPage {
    pub project_id: String,
    /// False when the project has never written a blackboard. The daemon does
    /// not create one to answer a read.
    pub present: bool,
    pub entries: Vec<BlackboardEntrySummary>,
    /// Pass as `after` to read the next page; `None` on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after: Option<String>,
}

/// Daemon request: read one window of one live entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadBlackboardEntryRequest {
    pub project_id: String,
    pub task_id: String,
    /// RFC 6901 pointer into a JSON payload, applied before paging.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_pointer: Option<String>,
    /// Byte offset of the window; snapped back to a character boundary.
    #[serde(default)]
    pub offset: u64,
    /// Window size, 1 to [`MAX_READ_WINDOW_BYTES`]; the largest when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// The answer to a read. `entry` is `None` when no live entry has the key,
/// including when it has expired or the project has no blackboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlackboardReadResponse {
    pub project_id: String,
    pub task_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry: Option<BlackboardEntryWindow>,
}

/// One window of a live entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlackboardEntryWindow {
    #[serde(flatten)]
    pub summary: BlackboardEntrySummary,
    /// Lowercase hex SHA-256 of the whole payload, so a reader can match it
    /// against the reference an agent was given.
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_pointer: Option<String>,
    /// The window's text.
    pub content: String,
    /// Size of the projected text (after any JSON pointer), in bytes.
    pub total_bytes: u64,
    /// Byte offset the window actually starts at.
    pub offset: u64,
    /// Where the next window starts, or `None` when this one reaches the end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<u64>,
}

impl ListBlackboardEntriesRequest {
    /// Page size after applying the default; errors outside 1..=MAX.
    pub fn effective_limit(&self) -> Result<u32, String> {
        match self.limit {
            None => Ok(DEFAULT_LIST_LIMIT),
            Some(limit) if (1..=MAX_LIST_LIMIT).contains(&limit) => Ok(limit),
            Some(limit) => Err(format!(
                "limit must be between 1 and {MAX_LIST_LIMIT}, got {limit}"
            )),
        }
    }
}

impl ReadBlackboardEntryRequest {
    /// Window size after applying the default; errors outside 1..=MAX.
    pub fn effective_limit(&self) -> Result<u32, String> {
        match self.limit {
            None => Ok(MAX_READ_WINDOW_BYTES),
            Some(limit) if (1..=MAX_READ_WINDOW_BYTES).contains(&limit) => Ok(limit),
            Some(limit) => Err(format!(
                "limit must be between 1 and {MAX_READ_WINDOW_BYTES}, got {limit}"
            )),
        }
    }

    /// Checks the pointer's shape: empty or starting with `/`, bounded, and
    /// free of control characters.
    pub fn validate_json_pointer(&self) -> Result<(), String> {
        let Some(pointer) = self.json_pointer.as_deref() else {
            return Ok(());
        };
        if pointer.len() > MAX_JSON_POINTER_BYTES {
            return Err(format!(
                "json_pointer is longer than {MAX_JSON_POINTER_BYTES} bytes"
            ));
        }
        if !pointer.is_empty() && !pointer.starts_with('/') {
            return Err("json_pointer must be empty or start with '/' (RFC 6901)".to_string());
        }
        if pointer.chars().any(char::is_control) {
            return Err("json_pointer must not contain control characters".to_string());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_list_request_round_trips_and_omits_absent_fields() {
        let request = ListBlackboardEntriesRequest {
            project_id: "demo".into(),
            prefix: None,
            after: None,
            limit: None,
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(json, serde_json::json!({"project_id": "demo"}));
        let full = ListBlackboardEntriesRequest {
            project_id: "demo".into(),
            prefix: Some("spill:".into()),
            after: Some("spill:a".into()),
            limit: Some(10),
        };
        let decoded: ListBlackboardEntriesRequest =
            serde_json::from_value(serde_json::to_value(&full).unwrap()).unwrap();
        assert_eq!(decoded, full);
    }

    #[test]
    fn test_requests_refuse_unknown_fields() {
        assert!(serde_json::from_value::<ListBlackboardEntriesRequest>(
            serde_json::json!({"project_id": "demo", "payload": true})
        )
        .is_err());
        assert!(serde_json::from_value::<ReadBlackboardEntryRequest>(
            serde_json::json!({"project_id": "demo", "task_id": "k", "write": "x"})
        )
        .is_err());
    }

    #[test]
    fn test_limits_default_and_bound() {
        let mut list = ListBlackboardEntriesRequest {
            project_id: "demo".into(),
            prefix: None,
            after: None,
            limit: None,
        };
        assert_eq!(list.effective_limit(), Ok(DEFAULT_LIST_LIMIT));
        list.limit = Some(0);
        assert!(list.effective_limit().is_err());
        list.limit = Some(MAX_LIST_LIMIT + 1);
        assert!(list.effective_limit().is_err());
        list.limit = Some(MAX_LIST_LIMIT);
        assert_eq!(list.effective_limit(), Ok(MAX_LIST_LIMIT));

        let mut read: ReadBlackboardEntryRequest =
            serde_json::from_value(serde_json::json!({"project_id": "demo", "task_id": "k"}))
                .unwrap();
        assert_eq!(read.offset, 0);
        assert_eq!(read.effective_limit(), Ok(MAX_READ_WINDOW_BYTES));
        read.limit = Some(MAX_READ_WINDOW_BYTES + 1);
        assert!(read.effective_limit().is_err());
        read.limit = Some(0);
        assert!(read.effective_limit().is_err());
    }

    #[test]
    fn test_json_pointer_shape_is_checked() {
        let mut read: ReadBlackboardEntryRequest =
            serde_json::from_value(serde_json::json!({"project_id": "demo", "task_id": "k"}))
                .unwrap();
        assert!(read.validate_json_pointer().is_ok());
        for ok in ["", "/a", "/results/0/path"] {
            read.json_pointer = Some(ok.into());
            assert!(read.validate_json_pointer().is_ok(), "{ok:?}");
        }
        for bad in [
            "a/b".to_string(),
            "/a\nb".to_string(),
            format!("/{}", "a".repeat(1024)),
        ] {
            read.json_pointer = Some(bad.clone());
            assert!(read.validate_json_pointer().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn test_window_flattens_the_summary() {
        let window = BlackboardEntryWindow {
            summary: BlackboardEntrySummary {
                task_id: "spill:abc".into(),
                content_type: "text/plain".into(),
                bytes: 12,
                created_at: 100,
                expires_at: None,
                metadata: serde_json::json!({}),
            },
            sha256: "0".repeat(64),
            json_pointer: None,
            content: "hello".into(),
            total_bytes: 12,
            offset: 0,
            next_offset: Some(5),
        };
        let json = serde_json::to_value(&window).unwrap();
        assert_eq!(json["task_id"], "spill:abc");
        assert_eq!(json["next_offset"], 5);
        assert!(json.get("summary").is_none());
        assert!(json.get("expires_at").is_none());
        let decoded: BlackboardEntryWindow = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, window);
    }
}
