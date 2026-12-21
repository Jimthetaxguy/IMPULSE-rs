//! Read-only inspection of a project's blackboard for clients that do not
//! open the file themselves (ADR-0023 addendum, protocol v11).
//!
//! The daemon's `ListBlackboardEntries` and `ReadBlackboardEntry` handlers and
//! the direct `impulse-rs blackboard` CLI both call these two functions, so
//! the socket and the CLI cannot disagree about what a request means. Neither
//! creates a database: a project that has never written one answers with an
//! empty page or "not found".

use std::path::Path;

use anyhow::{Context, Result};
use impulse_ops::blackboard_wiring::{
    BlackboardEntryPage, BlackboardEntrySummary, BlackboardEntryWindow, BlackboardReadResponse,
    ListBlackboardEntriesRequest, ReadBlackboardEntryRequest,
};

use super::projection::{self, Projection};
use super::{validate_key, Blackboard, EntrySummary, MAX_KEY_BYTES};

fn summary(entry: EntrySummary) -> BlackboardEntrySummary {
    BlackboardEntrySummary {
        task_id: entry.task_id,
        content_type: entry.content_type,
        bytes: entry.bytes,
        created_at: entry.created_at,
        expires_at: entry.expires_at,
        metadata: entry.metadata,
    }
}

/// A prefix is any non-empty run of key characters, so it can never match
/// differently from a key comparison.
fn validate_prefix(prefix: &str) -> Result<()> {
    if prefix.is_empty() {
        return Err(invalid_request(
            "prefix must not be empty; omit it to list every entry",
        ));
    }
    if prefix.len() > MAX_KEY_BYTES {
        return Err(invalid_request(format!(
            "prefix is longer than {MAX_KEY_BYTES} bytes"
        )));
    }
    if !prefix
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
    {
        return Err(invalid_request(
            "prefix may contain only letters, digits, '.', '_', ':' and '-'",
        ));
    }
    Ok(())
}

/// A refused request field (page limit, prefix, key, JSON pointer), typed so
/// the daemon answers it as an `InvalidRequest` refusal (ADR-0025 rule 16).
/// The message is unchanged.
fn invalid_request(error: impl std::fmt::Display) -> anyhow::Error {
    impulse_ops::refusal::RefusalError::with_code(
        impulse_ops::refusal::RefusalCode::InvalidRequest,
        error.to_string(),
    )
    .into()
}

/// One page of live entries in key order.
pub fn list(
    impulse_dir: &Path,
    project_id: &str,
    request: &ListBlackboardEntriesRequest,
    now: i64,
) -> Result<BlackboardEntryPage> {
    let limit = request.effective_limit().map_err(invalid_request)? as usize;
    if let Some(prefix) = request.prefix.as_deref() {
        validate_prefix(prefix)?;
    }
    if let Some(after) = request.after.as_deref() {
        validate_key(after)
            .map_err(invalid_request)
            .context("after must be a blackboard key")?;
    }
    let Some(board) = Blackboard::open_read_only(impulse_dir)? else {
        return Ok(BlackboardEntryPage {
            project_id: project_id.to_string(),
            present: false,
            entries: Vec::new(),
            next_after: None,
        });
    };
    // One extra row says whether another page exists without a COUNT(*).
    let mut rows = board.list_at(
        request.prefix.as_deref(),
        request.after.as_deref(),
        limit + 1,
        now,
    )?;
    let more = rows.len() > limit;
    rows.truncate(limit);
    let next_after = if more {
        rows.last().map(|row| row.task_id.clone())
    } else {
        None
    };
    Ok(BlackboardEntryPage {
        project_id: project_id.to_string(),
        present: true,
        entries: rows.into_iter().map(summary).collect(),
        next_after,
    })
}

/// One window of one live entry.
pub fn read(
    impulse_dir: &Path,
    project_id: &str,
    request: &ReadBlackboardEntryRequest,
    now: i64,
) -> Result<BlackboardReadResponse> {
    validate_key(&request.task_id).map_err(invalid_request)?;
    let limit = request.effective_limit().map_err(invalid_request)? as usize;
    request.validate_json_pointer().map_err(invalid_request)?;
    let not_found = || BlackboardReadResponse {
        project_id: project_id.to_string(),
        task_id: request.task_id.clone(),
        entry: None,
    };
    let Some(board) = Blackboard::open_read_only(impulse_dir)? else {
        return Ok(not_found());
    };
    let Some(entry) = board.get_at(&request.task_id, now)? else {
        return Ok(not_found());
    };
    let page = projection::project(
        &entry.payload,
        &entry.content_type,
        &Projection {
            json_pointer: request.json_pointer.clone(),
            offset: usize::try_from(request.offset).unwrap_or(usize::MAX),
            limit: Some(limit),
        },
    )
    .with_context(|| format!("cannot read blackboard entry {}", entry.task_id))?;
    let sha256 = super::sha256_hex(&entry.payload);
    let expires_at = entry.expires_at();
    Ok(BlackboardReadResponse {
        project_id: project_id.to_string(),
        task_id: request.task_id.clone(),
        entry: Some(BlackboardEntryWindow {
            summary: BlackboardEntrySummary {
                task_id: entry.task_id,
                content_type: entry.content_type,
                bytes: entry.payload.len() as u64,
                created_at: entry.created_at,
                expires_at,
                metadata: entry.metadata,
            },
            sha256,
            json_pointer: request.json_pointer.clone(),
            content: page.content,
            total_bytes: page.total_bytes as u64,
            offset: page.offset as u64,
            next_offset: page.next_offset.map(|next| next as u64),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blackboard::NewEntry;

    const NOW: i64 = 1_800_000_000;

    fn put(dir: &Path, key: &str, payload: &str, content_type: &str, ttl: Option<u64>) {
        let board = Blackboard::open(dir).unwrap();
        board
            .put_at(
                NewEntry {
                    task_id: key,
                    payload: payload.as_bytes(),
                    content_type,
                    ttl_seconds: ttl,
                    metadata: serde_json::json!({"tool": "test"}),
                },
                NOW - 10,
            )
            .unwrap();
    }

    fn list_request(
        prefix: Option<&str>,
        after: Option<&str>,
        limit: Option<u32>,
    ) -> ListBlackboardEntriesRequest {
        ListBlackboardEntriesRequest {
            project_id: "demo".into(),
            prefix: prefix.map(str::to_string),
            after: after.map(str::to_string),
            limit,
        }
    }

    fn read_request(key: &str) -> ReadBlackboardEntryRequest {
        ReadBlackboardEntryRequest {
            project_id: "demo".into(),
            task_id: key.into(),
            json_pointer: None,
            offset: 0,
            limit: None,
        }
    }

    #[test]
    fn test_list_without_a_database_is_empty_and_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let page = list(dir.path(), "demo", &list_request(None, None, None), NOW).unwrap();
        assert!(!page.present);
        assert!(page.entries.is_empty());
        assert!(page.next_after.is_none());
        let read = read(dir.path(), "demo", &read_request("k"), NOW).unwrap();
        assert!(read.entry.is_none());
        assert!(!crate::blackboard::db_path(dir.path()).exists());
    }

    #[test]
    fn test_reads_never_purge_or_rewrite_the_database() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "live", "x", "text/plain", None);
        put(dir.path(), "gone", "x", "text/plain", Some(5));

        let page = list(dir.path(), "demo", &list_request(None, None, None), NOW).unwrap();
        assert_eq!(page.entries.len(), 1);
        assert!(read(dir.path(), "demo", &read_request("gone"), NOW)
            .unwrap()
            .entry
            .is_none());

        // The expired row is hidden from reads but still on disk: only a
        // writer's open or `maintain` purges.
        let conn = rusqlite::Connection::open(crate::blackboard::db_path(dir.path())).unwrap();
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM blackboard", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, 2);
    }

    #[test]
    fn test_reads_leave_an_empty_or_foreign_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = crate::blackboard::db_path(dir.path());

        std::fs::write(&path, b"").unwrap();
        let page = list(dir.path(), "demo", &list_request(None, None, None), NOW).unwrap();
        assert!(!page.present);
        assert!(read(dir.path(), "demo", &read_request("k"), NOW)
            .unwrap()
            .entry
            .is_none());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);

        std::fs::remove_file(&path).unwrap();
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE other (x INTEGER);")
            .unwrap();
        drop(conn);
        let page = list(dir.path(), "demo", &list_request(None, None, None), NOW).unwrap();
        assert!(!page.present);
        let conn = rusqlite::Connection::open(&path).unwrap();
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1, "no blackboard table was added");
    }

    #[test]
    fn test_reads_see_committed_rows_while_a_writer_holds_a_transaction() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "done", "x", "text/plain", None);

        // A second process mid-write: its row is not committed yet.
        let writer = rusqlite::Connection::open(crate::blackboard::db_path(dir.path())).unwrap();
        // The store runs in WAL mode; without it an EXCLUSIVE writer would block readers.
        let mode: String = writer
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
        writer
            .execute(
                "INSERT INTO blackboard (task_id, payload, content_type, created_at, ttl_seconds, metadata)
                 VALUES ('pending', x'00', 'text/plain', ?1, NULL, '{}')",
                [NOW - 1],
            )
            .unwrap();

        let started = std::time::Instant::now();
        let page = list(dir.path(), "demo", &list_request(None, None, None), NOW).unwrap();
        let keys: Vec<_> = page.entries.iter().map(|e| e.task_id.as_str()).collect();
        assert_eq!(keys, ["done"]);
        assert!(read(dir.path(), "demo", &read_request("pending"), NOW)
            .unwrap()
            .entry
            .is_none());
        // WAL readers do not wait on an exclusive writer (the busy timeout is 5s).
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "reads waited on the writer: {:?}",
            started.elapsed()
        );

        writer.execute_batch("COMMIT").unwrap();
        let page = list(dir.path(), "demo", &list_request(None, None, None), NOW).unwrap();
        let keys: Vec<_> = page.entries.iter().map(|e| e.task_id.as_str()).collect();
        assert_eq!(keys, ["done", "pending"]);
    }

    #[test]
    fn test_list_combines_prefix_and_cursor() {
        let dir = tempfile::tempdir().unwrap();
        for key in ["spill:a", "spill:b", "spill:c", "spillz", "other"] {
            put(dir.path(), key, "x", "text/plain", None);
        }
        let page = list(
            dir.path(),
            "demo",
            &list_request(Some("spill:"), Some("spill:a"), None),
            NOW,
        )
        .unwrap();
        let keys: Vec<_> = page.entries.iter().map(|e| e.task_id.as_str()).collect();
        assert_eq!(keys, ["spill:b", "spill:c"]);
        assert!(page.next_after.is_none());
    }

    #[test]
    fn test_list_pages_in_key_order_and_skips_expired_rows() {
        let dir = tempfile::tempdir().unwrap();
        for key in ["c", "a", "b", "d"] {
            put(dir.path(), key, "x", "text/plain", None);
        }
        // Expired 5 seconds before NOW: listed nowhere.
        put(dir.path(), "aa-expired", "x", "text/plain", Some(5));

        let first = list(dir.path(), "demo", &list_request(None, None, Some(2)), NOW).unwrap();
        assert!(first.present);
        let keys: Vec<_> = first.entries.iter().map(|e| e.task_id.as_str()).collect();
        assert_eq!(keys, ["a", "b"]);
        assert_eq!(first.next_after.as_deref(), Some("b"));

        let second = list(
            dir.path(),
            "demo",
            &list_request(None, first.next_after.as_deref(), Some(2)),
            NOW,
        )
        .unwrap();
        let keys: Vec<_> = second.entries.iter().map(|e| e.task_id.as_str()).collect();
        assert_eq!(keys, ["c", "d"]);
        assert!(
            second.next_after.is_none(),
            "an exact last page has no cursor"
        );
    }

    #[test]
    fn test_list_prefix_is_literal_not_a_pattern() {
        let dir = tempfile::tempdir().unwrap();
        for key in ["spill:a_b", "spill:axb", "spillover", "claim:t:1"] {
            put(dir.path(), key, "x", "text/plain", None);
        }
        let page = list(
            dir.path(),
            "demo",
            &list_request(Some("spill:"), None, None),
            NOW,
        )
        .unwrap();
        let keys: Vec<_> = page.entries.iter().map(|e| e.task_id.as_str()).collect();
        assert_eq!(keys, ["spill:a_b", "spill:axb"]);
        // `_` would match any character under LIKE; here it matches only `_`.
        let page = list(
            dir.path(),
            "demo",
            &list_request(Some("spill:a_"), None, None),
            NOW,
        )
        .unwrap();
        let keys: Vec<_> = page.entries.iter().map(|e| e.task_id.as_str()).collect();
        assert_eq!(keys, ["spill:a_b"]);
    }

    #[test]
    fn test_list_reports_size_ttl_and_metadata_without_the_payload() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "k", "hello world", "text/plain", Some(3600));
        let page = list(dir.path(), "demo", &list_request(None, None, None), NOW).unwrap();
        let entry = &page.entries[0];
        assert_eq!(entry.bytes, 11);
        assert_eq!(entry.created_at, NOW - 10);
        assert_eq!(entry.expires_at, Some(NOW - 10 + 3600));
        assert_eq!(entry.metadata, serde_json::json!({"tool": "test"}));
    }

    #[test]
    fn test_list_refuses_bad_filters() {
        let dir = tempfile::tempdir().unwrap();
        for request in [
            list_request(Some(""), None, None),
            list_request(Some("a%"), None, None),
            list_request(None, Some("-bad"), None),
            list_request(None, None, Some(0)),
            list_request(None, None, Some(1000)),
        ] {
            assert!(
                list(dir.path(), "demo", &request, NOW).is_err(),
                "{request:?} must be refused"
            );
        }
    }

    /// Every refused filter is an `InvalidRequest` refusal on the wire
    /// (ADR-0025 rule 16), with the message it always had.
    #[test]
    fn test_refused_fields_are_invalid_requests_with_unchanged_messages() {
        use impulse_ops::refusal::{Refusal, RefusalCode};
        let dir = tempfile::tempdir().unwrap();
        let mut errors = vec![
            (
                list(dir.path(), "demo", &list_request(Some(""), None, None), NOW).unwrap_err(),
                "prefix must not be empty; omit it to list every entry".to_string(),
            ),
            (
                list(dir.path(), "demo", &list_request(Some("a%"), None, None), NOW).unwrap_err(),
                "prefix may contain only letters, digits, '.', '_', ':' and '-'".to_string(),
            ),
            (
                list(
                    dir.path(),
                    "demo",
                    &list_request(Some(&"a".repeat(MAX_KEY_BYTES + 1)), None, None),
                    NOW,
                )
                .unwrap_err(),
                format!("prefix is longer than {MAX_KEY_BYTES} bytes"),
            ),
            (
                list(dir.path(), "demo", &list_request(None, Some("-bad"), None), NOW)
                    .unwrap_err(),
                "after must be a blackboard key: invalid blackboard task_id \"-bad\": must start with a letter or digit".to_string(),
            ),
            (
                read(dir.path(), "demo", &read_request("../etc"), NOW).unwrap_err(),
                "invalid blackboard task_id \"../etc\": must start with a letter or digit"
                    .to_string(),
            ),
        ];
        let mut pointer = read_request("k");
        pointer.json_pointer = Some("a".into());
        errors.push((
            read(dir.path(), "demo", &pointer, NOW).unwrap_err(),
            "json_pointer must be empty or start with '/' (RFC 6901)".to_string(),
        ));
        for (error, message) in errors {
            assert_eq!(format!("{error:#}"), message);
            assert_eq!(
                crate::daemon::refusal::refusal_of(&error),
                Some(Refusal::new(RefusalCode::InvalidRequest)),
                "{message}"
            );
        }
    }

    #[test]
    fn test_read_pages_a_text_entry_and_reports_its_hash() {
        let dir = tempfile::tempdir().unwrap();
        let payload = "0123456789".repeat(1000);
        put(dir.path(), "spill:big", &payload, "text/plain", None);
        let mut request = read_request("spill:big");
        request.limit = Some(4096);
        let first = read(dir.path(), "demo", &request, NOW).unwrap();
        let window = first.entry.unwrap();
        assert_eq!(window.content.len(), 4096);
        assert_eq!(window.total_bytes, 10_000);
        assert_eq!(window.next_offset, Some(4096));
        assert_eq!(window.summary.bytes, 10_000);
        assert_eq!(
            window.sha256,
            crate::blackboard::sha256_hex(payload.as_bytes())
        );

        request.offset = 8192;
        let last = read(dir.path(), "demo", &request, NOW)
            .unwrap()
            .entry
            .unwrap();
        assert_eq!(last.content.len(), 10_000 - 8192);
        assert!(last.next_offset.is_none());
    }

    #[test]
    fn test_read_selects_json_with_a_pointer() {
        let dir = tempfile::tempdir().unwrap();
        put(
            dir.path(),
            "results",
            r#"{"results":[{"path":"a.rs"},{"path":"b.rs"}]}"#,
            "application/json",
            None,
        );
        let mut request = read_request("results");
        request.json_pointer = Some("/results/1/path".into());
        let window = read(dir.path(), "demo", &request, NOW)
            .unwrap()
            .entry
            .unwrap();
        assert_eq!(window.content, "b.rs");
        assert_eq!(window.json_pointer.as_deref(), Some("/results/1/path"));
    }

    #[test]
    fn test_read_of_an_expired_or_missing_key_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "gone", "x", "text/plain", Some(5));
        assert!(read(dir.path(), "demo", &read_request("gone"), NOW)
            .unwrap()
            .entry
            .is_none());
        assert!(read(dir.path(), "demo", &read_request("never"), NOW)
            .unwrap()
            .entry
            .is_none());
    }

    #[test]
    fn test_read_refuses_bad_requests_with_a_reason() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "k", "plain text", "text/plain", None);
        let mut bad_key = read_request("../etc");
        bad_key.task_id = "../etc".into();
        assert!(read(dir.path(), "demo", &bad_key, NOW).is_err());

        let mut too_big = read_request("k");
        too_big.limit = Some(9000);
        assert!(read(dir.path(), "demo", &too_big, NOW).is_err());

        let mut not_json = read_request("k");
        not_json.json_pointer = Some("/a".into());
        let error = read(dir.path(), "demo", &not_json, NOW).unwrap_err();
        assert!(format!("{error:#}").contains("not valid JSON"), "{error:#}");

        let mut past_end = read_request("k");
        past_end.offset = 1_000;
        assert!(read(dir.path(), "demo", &past_end, NOW).is_err());
    }
}
