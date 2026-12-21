//! Daemon endpoints for reading the ADR-0023 blackboard (protocol v11).
//!
//! - `ListBlackboardEntries` pages live entries in key order, metadata only.
//! - `ReadBlackboardEntry` returns one window of one live entry.
//!
//! Both are reads and open to every connection class. The blackboard is
//! same-user project state that any agent in the project can already read
//! through the file (ADR-0023 "No per-agent ownership"); the endpoint gives
//! the same view to a client without filesystem access, and to the cockpit,
//! which must not open the database itself. The store is opened read-only:
//! nothing here creates the file, writes the schema, purges expired rows or
//! writes a row, so a project with no blackboard answers with an empty page.
//! At most [`MAX_CONCURRENT_READS`] run at once, because a read with a JSON
//! pointer parses the whole payload (up to 16 MiB) and any connection may
//! ask for one.
//!
//! The `project_id` must name this daemon's project. One daemon serves one
//! project, so a request for another is refused with the id it expected,
//! rather than answered from the wrong `.impulse`.
//!
//! Content crosses the wire as the writer stored it. It is tool output and
//! may contain anything a command printed, so a client that puts it in front
//! of a model must treat it as untrusted, as Ion's own wire layer does.

use anyhow::{Context, Result};
use impulse_ops::blackboard_wiring::{
    BlackboardEntryPage, BlackboardReadResponse, ListBlackboardEntriesRequest,
    ReadBlackboardEntryRequest,
};
use impulse_ops::refusal::{RefusalCode, RefusalError};

use tokio::sync::Semaphore;

use super::protocol::{
    respond_err, respond_error_chain, respond_ok, DaemonRequest, DaemonResponse,
};
use crate::state::SharedState;

/// Blackboard lists and reads that may run on blocking threads at once;
/// later requests wait for a slot.
pub(crate) const MAX_CONCURRENT_READS: usize = 4;

static READ_SLOTS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_READS);

/// Accept either project id (ADR-0025 rule 1) and return the folder-name id
/// the blackboard is read under.
fn require_this_project(state: &SharedState, project_id: &str) -> Result<String> {
    let expected = state.accepted_project_ids();
    match expected.resolve(project_id) {
        Some(storage_id) => Ok(storage_id.to_string()),
        None => Err(RefusalError::with_code(
            RefusalCode::ProjectMismatch,
            format!("project_id {project_id:?} is not this daemon's project; it serves {expected}"),
        )
        .into()),
    }
}

async fn list_entries(
    state: &SharedState,
    request: ListBlackboardEntriesRequest,
) -> Result<BlackboardEntryPage> {
    let _slot = READ_SLOTS
        .acquire()
        .await
        .context("blackboard read slots closed")?;
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        let project_id = require_this_project(&state, &request.project_id)?;
        crate::blackboard::inspect::list(
            state.storage().base_path(),
            &project_id,
            &request,
            crate::blackboard::unix_now(),
        )
    })
    .await
    .context("blackboard list worker panicked")?
}

async fn read_entry(
    state: &SharedState,
    request: ReadBlackboardEntryRequest,
) -> Result<BlackboardReadResponse> {
    let _slot = READ_SLOTS
        .acquire()
        .await
        .context("blackboard read slots closed")?;
    let state = state.clone();
    tokio::task::spawn_blocking(move || {
        let project_id = require_this_project(&state, &request.project_id)?;
        crate::blackboard::inspect::read(
            state.storage().base_path(),
            &project_id,
            &request,
            crate::blackboard::unix_now(),
        )
    })
    .await
    .context("blackboard read worker panicked")?
}

/// Entry point for the two blackboard endpoints.
pub(crate) async fn handle_blackboard_request(
    request: DaemonRequest,
    state: &SharedState,
) -> DaemonResponse {
    let result = match request {
        DaemonRequest::ListBlackboardEntries { request } => list_entries(state, request)
            .await
            .map(|page| respond_ok(&page)),
        DaemonRequest::ReadBlackboardEntry { request } => read_entry(state, request)
            .await
            .map(|read| respond_ok(&read)),
        _ => return respond_err("Internal routing error: not a blackboard request"),
    };
    match result {
        Ok(response) => response,
        Err(error) => respond_error_chain(&error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blackboard::{Blackboard, NewEntry};
    use crate::state::test_support::state;

    fn ok_result(response: DaemonResponse) -> serde_json::Value {
        match response {
            DaemonResponse::Ok { result } => result,
            other => panic!("expected Ok, got {other:?}"),
        }
    }

    fn err_message(response: DaemonResponse) -> String {
        match response {
            DaemonResponse::Error { message, .. } => message,
            other => panic!("expected Error, got {other:?}"),
        }
    }

    fn list_request(project_id: &str) -> DaemonRequest {
        DaemonRequest::ListBlackboardEntries {
            request: ListBlackboardEntriesRequest {
                project_id: project_id.to_string(),
                prefix: None,
                after: None,
                limit: None,
            },
        }
    }

    fn read_request(project_id: &str, key: &str) -> DaemonRequest {
        DaemonRequest::ReadBlackboardEntry {
            request: ReadBlackboardEntryRequest {
                project_id: project_id.to_string(),
                task_id: key.to_string(),
                json_pointer: None,
                offset: 0,
                limit: None,
            },
        }
    }

    #[tokio::test]
    async fn test_list_and_read_go_through_the_daemon_state_dir() {
        let (_dir, state) = state();
        let project = state.governed_project_id();
        let impulse_dir = state.storage().base_path().to_path_buf();

        // No file yet: an empty page, and the read does not create one.
        let empty: BlackboardEntryPage = serde_json::from_value(ok_result(
            handle_blackboard_request(list_request(&project), &state).await,
        ))
        .unwrap();
        assert!(!empty.present);
        assert!(!crate::blackboard::db_path(&impulse_dir).exists());

        Blackboard::open(&impulse_dir)
            .unwrap()
            .put(NewEntry {
                task_id: "spill:abc",
                payload: b"stored tool output",
                content_type: "text/plain",
                ttl_seconds: Some(600),
                metadata: serde_json::json!({"tool": "bash_exec"}),
            })
            .unwrap();

        let page: BlackboardEntryPage = serde_json::from_value(ok_result(
            handle_blackboard_request(list_request(&project), &state).await,
        ))
        .unwrap();
        assert!(page.present);
        assert_eq!(page.entries.len(), 1);
        assert_eq!(page.entries[0].task_id, "spill:abc");
        assert_eq!(page.entries[0].bytes, 18);

        let read: BlackboardReadResponse = serde_json::from_value(ok_result(
            handle_blackboard_request(read_request(&project, "spill:abc"), &state).await,
        ))
        .unwrap();
        let window = read.entry.unwrap();
        assert_eq!(window.content, "stored tool output");
        assert_eq!(window.summary.metadata["tool"], "bash_exec");

        let missing: BlackboardReadResponse = serde_json::from_value(ok_result(
            handle_blackboard_request(read_request(&project, "spill:nope"), &state).await,
        ))
        .unwrap();
        assert!(missing.entry.is_none());
    }

    #[tokio::test]
    async fn test_another_project_is_refused_before_reading() {
        let (_dir, state) = state();
        let project = state.governed_project_id();
        let message =
            err_message(handle_blackboard_request(list_request("someone-else"), &state).await);
        assert!(message.contains("not this daemon's project"), "{message}");
        assert!(message.contains(&project), "{message}");
        let message =
            err_message(handle_blackboard_request(read_request("someone-else", "k"), &state).await);
        assert!(message.contains("not this daemon's project"), "{message}");
        assert!(!crate::blackboard::db_path(state.storage().base_path()).exists());
    }

    /// ADR-0025 rule 1: the minted project id reads the same blackboard, and
    /// a refusal names both accepted ids.
    #[tokio::test]
    async fn test_the_minted_project_id_is_accepted() {
        let (_dir, state) = state();
        let legacy = state.governed_project_id();
        let minted = state
            .ensure_project_identity()
            .unwrap()
            .project_id()
            .to_string();
        let page: BlackboardEntryPage = serde_json::from_value(ok_result(
            handle_blackboard_request(list_request(&minted), &state).await,
        ))
        .unwrap();
        assert!(!page.present);
        assert_eq!(page.project_id, legacy);
        let message =
            err_message(handle_blackboard_request(list_request("someone-else"), &state).await);
        assert!(message.contains(&legacy), "{message}");
        assert!(message.contains(&minted), "{message}");
    }

    #[tokio::test]
    async fn test_a_bad_request_is_an_error_not_a_panic() {
        let (_dir, state) = state();
        let project = state.governed_project_id();
        let message =
            err_message(handle_blackboard_request(read_request(&project, "../x"), &state).await);
        assert!(message.contains("invalid blackboard task_id"), "{message}");
    }

    #[tokio::test]
    async fn test_a_request_waits_for_a_free_read_slot() {
        let (_dir, state) = state();
        let project = state.governed_project_id();
        // Hold every slot: a fifth request has to wait for one.
        let held = READ_SLOTS
            .acquire_many(MAX_CONCURRENT_READS as u32)
            .await
            .unwrap();
        let waiting = tokio::spawn({
            let state = state.clone();
            let project = project.clone();
            async move { handle_blackboard_request(list_request(&project), &state).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(
            !waiting.is_finished(),
            "a request ran while every read slot was taken"
        );
        drop(held);
        let page: BlackboardEntryPage = serde_json::from_value(ok_result(
            tokio::time::timeout(std::time::Duration::from_secs(10), waiting)
                .await
                .expect("the waiting request finishes once a slot frees")
                .unwrap(),
        ))
        .unwrap();
        assert!(!page.present);
    }

    #[tokio::test]
    async fn test_a_newer_schema_is_reported_not_read() {
        let (_dir, state) = state();
        let project = state.governed_project_id();
        let impulse_dir = state.storage().base_path().to_path_buf();
        drop(Blackboard::open(&impulse_dir).unwrap());
        let conn = rusqlite::Connection::open(crate::blackboard::db_path(&impulse_dir)).unwrap();
        conn.pragma_update(None, "user_version", crate::blackboard::SCHEMA_VERSION + 1)
            .unwrap();
        drop(conn);
        let db = crate::blackboard::db_path(&impulse_dir);
        let before = std::fs::read(&db).unwrap();

        let message = err_message(handle_blackboard_request(list_request(&project), &state).await);
        assert!(message.contains("newer than the supported"), "{message}");
        let message =
            err_message(handle_blackboard_request(read_request(&project, "k"), &state).await);
        assert!(message.contains("newer than the supported"), "{message}");

        // Neither request wrote to the file: no migration, purge or version change.
        assert_eq!(std::fs::read(&db).unwrap(), before);
    }
}
