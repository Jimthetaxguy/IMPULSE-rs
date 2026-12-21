//! Wire types and paging for the daemon's paged governed-task listing
//! (ADR-0025 rule 17, protocol v12).
//!
//! `ListGovernedTasks` answers with every task in the project, each carrying
//! its full event history, so its response grows without bound. This module
//! adds `ListGovernedTasksPage`, which answers with at most [`MAX_PAGE_LIMIT`]
//! tasks and an opaque cursor for the next page. The old request stays as it
//! is for clients that already use it.
//!
//! Both listings use [`listing_order`]: newest `created_at` first, with the
//! task id, also descending, breaking ties. The cursor names the last task's
//! position in that order rather than the task itself, so the next page is
//! still well defined if tasks are added, or the named task is gone, by the
//! time the client asks for it.
//!
//! The limit counts tasks, not bytes, and each task carries its full event
//! history. A client that reads long-running tasks should ask for a smaller
//! page.

use serde::{Deserialize, Serialize};

use crate::governed_task::GovernedTaskRun;

/// Tasks one page returns when the request names no limit.
pub const DEFAULT_PAGE_LIMIT: u32 = 50;
/// Largest page. Matches the blackboard listing.
pub const MAX_PAGE_LIMIT: u32 = 200;
/// Longest cursor accepted. A cursor this module wrote is far shorter.
pub const MAX_CURSOR_BYTES: usize = 4096;

const CURSOR_PREFIX: &str = "gt1.";

/// Daemon request: one page of the project's governed tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListGovernedTasksPageRequest {
    pub project_id: String,
    /// Resume after the previous page: pass its `next_cursor` unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    /// Page size, 1 to [`MAX_PAGE_LIMIT`]; [`DEFAULT_PAGE_LIMIT`] when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// One page of governed tasks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GovernedTaskPage {
    pub project_id: String,
    pub tasks: Vec<GovernedTaskRun>,
    /// Pass as `cursor` to read the next page; `None` on the last page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Why a page request was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TaskPageError {
    #[error("limit must be between 1 and {MAX_PAGE_LIMIT}, got {0}")]
    InvalidLimit(u32),
    #[error("cursor is not one this daemon issued")]
    InvalidCursor,
}

impl ListGovernedTasksPageRequest {
    /// The page size this request asks for, after validation.
    pub fn effective_limit(&self) -> Result<usize, TaskPageError> {
        match self.limit {
            None => Ok(DEFAULT_PAGE_LIMIT as usize),
            Some(limit) if (1..=MAX_PAGE_LIMIT).contains(&limit) => Ok(limit as usize),
            Some(limit) => Err(TaskPageError::InvalidLimit(limit)),
        }
    }
}

/// A position in listing order: the sort key of the last task a page held.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CursorKey {
    created_at: String,
    task_id: String,
}

fn encode_cursor(task: &GovernedTaskRun) -> String {
    // Hex keeps the cursor to one URL- and shell-safe token without adding a
    // dependency. The NUL separator cannot appear in either part: task ids are
    // validated, and `created_at` is an RFC 3339 timestamp the daemon wrote.
    let raw = format!("{}\0{}", task.created_at, task.id.as_str());
    let mut out = String::with_capacity(CURSOR_PREFIX.len() + raw.len() * 2);
    out.push_str(CURSOR_PREFIX);
    for byte in raw.as_bytes() {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn decode_cursor(cursor: &str) -> Result<CursorKey, TaskPageError> {
    if cursor.len() > MAX_CURSOR_BYTES {
        return Err(TaskPageError::InvalidCursor);
    }
    let hex = cursor
        .strip_prefix(CURSOR_PREFIX)
        .ok_or(TaskPageError::InvalidCursor)?;
    if hex.len() % 2 != 0 {
        return Err(TaskPageError::InvalidCursor);
    }
    // Byte-wise, so a non-ASCII cursor is refused rather than sliced off a
    // character boundary.
    let bytes = hex
        .as_bytes()
        .chunks_exact(2)
        .map(|pair| Some((hex_value(pair[0])? << 4) | hex_value(pair[1])?))
        .collect::<Option<Vec<u8>>>()
        .ok_or(TaskPageError::InvalidCursor)?;
    let raw = String::from_utf8(bytes).map_err(|_| TaskPageError::InvalidCursor)?;
    let (created_at, task_id) = raw.split_once('\0').ok_or(TaskPageError::InvalidCursor)?;
    if created_at.is_empty() || task_id.is_empty() || task_id.contains('\0') {
        return Err(TaskPageError::InvalidCursor);
    }
    Ok(CursorKey {
        created_at: created_at.to_string(),
        task_id: task_id.to_string(),
    })
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Listing order for governed tasks: newest `created_at` first, then task id
/// descending. `ListGovernedTasks` and `ListGovernedTasksPage` both use it.
pub fn listing_order(left: &GovernedTaskRun, right: &GovernedTaskRun) -> std::cmp::Ordering {
    right
        .created_at
        .cmp(&left.created_at)
        .then_with(|| right.id.as_str().cmp(left.id.as_str()))
}

/// True when `task` comes strictly after `key` in listing order.
fn after_key(task: &GovernedTaskRun, key: &CursorKey) -> bool {
    match task.created_at.as_str().cmp(key.created_at.as_str()) {
        std::cmp::Ordering::Less => true,
        std::cmp::Ordering::Greater => false,
        std::cmp::Ordering::Equal => task.id.as_str() < key.task_id.as_str(),
    }
}

/// Cut one page out of a project's tasks, in any order. Only the tasks on the
/// page are cloned, so a caller can pass borrowed records straight from the
/// ledger.
pub fn page_governed_tasks<'a>(
    project_id: &str,
    tasks: impl IntoIterator<Item = &'a GovernedTaskRun>,
    request: &ListGovernedTasksPageRequest,
) -> Result<GovernedTaskPage, TaskPageError> {
    let limit = request.effective_limit()?;
    let key = request.cursor.as_deref().map(decode_cursor).transpose()?;
    let mut remaining = tasks
        .into_iter()
        .filter(|task| key.as_ref().is_none_or(|key| after_key(task, key)))
        .collect::<Vec<_>>();
    remaining.sort_by(|left, right| listing_order(left, right));
    let has_more = remaining.len() > limit;
    remaining.truncate(limit);
    let tasks = remaining.into_iter().cloned().collect::<Vec<_>>();
    let next_cursor = if has_more {
        tasks.last().map(encode_cursor)
    } else {
        None
    };
    Ok(GovernedTaskPage {
        project_id: project_id.to_string(),
        tasks,
        next_cursor,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: &str, created_at: &str) -> GovernedTaskRun {
        let value = serde_json::json!({
            "id": id,
            "revision": 0,
            "project_id": "demo",
            "workspace_root": "/tmp/demo",
            "task": "do the thing",
            "runtime_id": "runtime",
            "agent_id": "agent",
            "created_at": created_at,
            "updated_at": created_at,
        });
        serde_json::from_value(value).expect("minimal task record")
    }

    fn request(cursor: Option<String>, limit: Option<u32>) -> ListGovernedTasksPageRequest {
        ListGovernedTasksPageRequest {
            project_id: "demo".into(),
            cursor,
            limit,
        }
    }

    fn ids(page: &GovernedTaskPage) -> Vec<&str> {
        page.tasks.iter().map(|task| task.id.as_str()).collect()
    }

    fn sample() -> Vec<GovernedTaskRun> {
        vec![
            task("task-a", "2026-12-01T00:00:00Z"),
            task("task-c", "2026-12-03T00:00:00Z"),
            task("task-b", "2026-12-02T00:00:00Z"),
            // Same timestamp as task-c: the id breaks the tie, descending.
            task("task-d", "2026-12-03T00:00:00Z"),
            task("task-e", "2026-12-04T00:00:00Z"),
        ]
    }

    #[test]
    fn pages_walk_every_task_once_in_listing_order() {
        let mut seen = Vec::new();
        let mut cursor = None;
        loop {
            let page = page_governed_tasks("demo", &sample(), &request(cursor, Some(2))).unwrap();
            assert!(page.tasks.len() <= 2);
            seen.extend(ids(&page).into_iter().map(str::to_string));
            match page.next_cursor {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        assert_eq!(seen, ["task-e", "task-d", "task-c", "task-b", "task-a"]);
    }

    #[test]
    fn last_page_has_no_cursor_even_when_exactly_full() {
        let page = page_governed_tasks("demo", &sample(), &request(None, Some(5))).unwrap();
        assert_eq!(page.tasks.len(), 5);
        assert_eq!(page.next_cursor, None);
    }

    #[test]
    fn default_limit_applies_when_absent() {
        let tasks: Vec<_> = (0..(DEFAULT_PAGE_LIMIT + 3))
            .map(|index| task(&format!("task-{index:03}"), "2026-12-01T00:00:00Z"))
            .collect();
        let page = page_governed_tasks("demo", &tasks, &request(None, None)).unwrap();
        assert_eq!(page.tasks.len(), DEFAULT_PAGE_LIMIT as usize);
        assert!(page.next_cursor.is_some());
    }

    #[test]
    fn out_of_range_limits_are_refused() {
        for limit in [0, MAX_PAGE_LIMIT + 1] {
            assert_eq!(
                page_governed_tasks("demo", &sample(), &request(None, Some(limit))),
                Err(TaskPageError::InvalidLimit(limit))
            );
        }
        assert!(
            page_governed_tasks("demo", &sample(), &request(None, Some(MAX_PAGE_LIMIT))).is_ok()
        );
    }

    #[test]
    fn foreign_or_damaged_cursors_are_refused() {
        let valid = page_governed_tasks("demo", &sample(), &request(None, Some(1)))
            .unwrap()
            .next_cursor
            .unwrap();
        for cursor in [
            String::new(),
            "task-a".to_string(),
            "gt1.zz".to_string(),
            "gt1.abc".to_string(),
            format!("{}0", valid),
            // Valid hex, but no separator.
            format!("gt1.{}", "61626364"),
            // Even length, but a two-byte character straddles a hex pair.
            "gt1.0\u{e9}0".to_string(),
            "gt1.".to_string() + &"61".repeat(MAX_CURSOR_BYTES),
        ] {
            assert_eq!(
                page_governed_tasks("demo", &sample(), &request(Some(cursor.clone()), None)),
                Err(TaskPageError::InvalidCursor),
                "cursor {cursor:?}"
            );
        }
    }

    #[test]
    fn a_task_added_while_paging_does_not_shift_later_pages() {
        let first = page_governed_tasks("demo", &sample(), &request(None, Some(2))).unwrap();
        assert_eq!(ids(&first), ["task-e", "task-d"]);
        // A newer task lands before the second page is read.
        let mut grown = sample();
        grown.push(task("task-f", "2026-12-05T00:00:00Z"));
        let second =
            page_governed_tasks("demo", &grown, &request(first.next_cursor.clone(), Some(2)))
                .unwrap();
        assert_eq!(ids(&second), ["task-c", "task-b"]);
    }

    #[test]
    fn a_cursor_whose_task_is_gone_still_resumes_in_place() {
        let first = page_governed_tasks("demo", &sample(), &request(None, Some(2))).unwrap();
        // task-d, the last task on the first page, disappears from the store.
        let shrunk: Vec<_> = sample()
            .into_iter()
            .filter(|task| task.id.as_str() != "task-d")
            .collect();
        let second =
            page_governed_tasks("demo", &shrunk, &request(first.next_cursor, Some(2))).unwrap();
        assert_eq!(ids(&second), ["task-c", "task-b"]);
    }

    #[test]
    fn an_older_task_added_while_paging_appears_on_a_later_page() {
        let first = page_governed_tasks("demo", &sample(), &request(None, Some(2))).unwrap();
        let mut grown = sample();
        grown.push(task("task-0", "2026-11-30T00:00:00Z"));
        let rest =
            page_governed_tasks("demo", &grown, &request(first.next_cursor, Some(10))).unwrap();
        assert_eq!(ids(&rest), ["task-c", "task-b", "task-a", "task-0"]);
    }

    #[test]
    fn longest_accepted_cursor_is_decoded_not_refused_for_length() {
        // Exactly MAX_CURSOR_BYTES: refused only because it has no separator,
        // which shows the length check let it through.
        let at_limit = format!("gt1.{}", "61".repeat((MAX_CURSOR_BYTES - 4) / 2));
        assert_eq!(at_limit.len(), MAX_CURSOR_BYTES);
        assert_eq!(decode_cursor(&at_limit), Err(TaskPageError::InvalidCursor));
        let with_separator = format!(
            "gt1.{}00{}",
            "61".repeat((MAX_CURSOR_BYTES - 6) / 4),
            "62".repeat((MAX_CURSOR_BYTES - 6) / 4)
        );
        assert!(with_separator.len() <= MAX_CURSOR_BYTES);
        assert!(decode_cursor(&with_separator).is_ok());
    }

    #[test]
    fn request_rejects_unknown_fields() {
        let error = serde_json::from_value::<ListGovernedTasksPageRequest>(serde_json::json!({
            "project_id": "demo",
            "after": "task-a",
        }))
        .unwrap_err();
        assert!(error.to_string().contains("unknown field"), "{error}");
    }
}
