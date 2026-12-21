//! `impulse-rs blackboard` — read-only inspection of the project's ADR-0023
//! blackboard.
//!
//! `list` pages live entries in key order; `read` prints one window of one
//! entry. Both work directly against `.impulse/blackboard.db` or through the
//! daemon (`--daemon`), and both call the same `blackboard::inspect`
//! functions, so the two paths cannot disagree. Neither creates the file.
//!
//! Content is whatever a tool printed. Text output replaces control
//! characters (other than newline and tab) so stored escape sequences cannot
//! drive the terminal; `--json` returns the content as stored.

use anyhow::{bail, Result};
use impulse_ops::blackboard_wiring::{
    BlackboardEntryPage, BlackboardReadResponse, ListBlackboardEntriesRequest,
    ReadBlackboardEntryRequest,
};

use crate::cli::BlackboardCommands;
use crate::client::DaemonClient;
use crate::state::SharedState;

use super::memory_review::review_project_id;
use super::print_json;

/// Characters of a metadata value shown in `list` text output.
const METADATA_PREVIEW_CHARS: usize = 60;

fn list_request(
    project_id: String,
    prefix: Option<String>,
    after: Option<String>,
    limit: Option<u32>,
) -> ListBlackboardEntriesRequest {
    ListBlackboardEntriesRequest {
        project_id,
        prefix,
        after,
        limit,
    }
}

fn read_request(
    project_id: String,
    key: String,
    offset: u64,
    limit: Option<u32>,
    pointer: Option<String>,
) -> ReadBlackboardEntryRequest {
    ReadBlackboardEntryRequest {
        project_id,
        task_id: key,
        json_pointer: pointer,
        offset,
        limit,
    }
}

/// Replace every control character except newline and tab, so stored tool
/// output cannot move the cursor, change colours or set the window title.
pub(crate) fn terminal_safe(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_control() && ch != '\n' && ch != '\t' {
                '\u{FFFD}'
            } else {
                ch
            }
        })
        .collect()
}

fn time_left(expires_at: Option<i64>, now: i64) -> String {
    let Some(expires_at) = expires_at else {
        return "never".to_string();
    };
    let seconds = (expires_at - now).max(0);
    match seconds {
        0..=59 => format!("in {seconds}s"),
        60..=3599 => format!("in {}m", seconds / 60),
        3600..=86_399 => format!("in {}h", seconds / 3600),
        _ => format!("in {}d", seconds / 86_400),
    }
}

/// A short one-line view of the entry's metadata, e.g. `tool=bash_exec`.
fn metadata_preview(metadata: &serde_json::Value) -> String {
    let flat = match metadata {
        serde_json::Value::Object(map) if map.is_empty() => return String::new(),
        serde_json::Value::Null => return String::new(),
        serde_json::Value::Object(map) => map
            .iter()
            .map(|(key, value)| match value {
                serde_json::Value::String(text) => format!("{key}={text}"),
                other => format!("{key}={other}"),
            })
            .collect::<Vec<_>>()
            .join(" "),
        other => other.to_string(),
    };
    let flat = terminal_safe(&flat.split_whitespace().collect::<Vec<_>>().join(" "));
    if flat.chars().count() <= METADATA_PREVIEW_CHARS {
        return flat;
    }
    let cut: String = flat.chars().take(METADATA_PREVIEW_CHARS - 1).collect();
    format!("{cut}…")
}

/// The page as an operator reads it.
pub(crate) fn format_page(page: &BlackboardEntryPage, now: i64) -> String {
    if !page.present {
        return format!(
            "No blackboard yet for project {}: nothing has been stored.\n",
            one_line(&page.project_id)
        );
    }
    if page.entries.is_empty() {
        return format!(
            "No live blackboard entries for project {} on this page.\n",
            one_line(&page.project_id)
        );
    }
    let key_width = page
        .entries
        .iter()
        .map(|entry| one_line(&entry.task_id).chars().count())
        .max()
        .unwrap_or(0)
        .max(3);
    let type_width = page
        .entries
        .iter()
        .map(|entry| one_line(&entry.content_type).chars().count())
        .max()
        .unwrap_or(0)
        .max(4);
    let mut out = format!(
        "Blackboard for project {}: {} entr{}\n",
        one_line(&page.project_id),
        page.entries.len(),
        if page.entries.len() == 1 { "y" } else { "ies" }
    );
    out.push_str(&format!(
        "{:key_width$}  {:type_width$}  {:>9}  {:9}  METADATA\n",
        "KEY", "TYPE", "BYTES", "EXPIRES"
    ));
    for entry in &page.entries {
        out.push_str(
            format!(
                "{:key_width$}  {:type_width$}  {:>9}  {:9}  {}",
                one_line(&entry.task_id),
                one_line(&entry.content_type),
                entry.bytes,
                time_left(entry.expires_at, now),
                metadata_preview(&entry.metadata),
            )
            .trim_end(),
        );
        out.push('\n');
    }
    if let Some(next) = &page.next_after {
        out.push_str(&format!("More entries: --after {}\n", one_line(next)));
    }
    out
}

/// Text output for one read: the content on stdout, where the window sits in
/// the payload on stderr so piping the content stays clean.
fn print_read(response: &BlackboardReadResponse) -> Result<()> {
    let Some(window) = &response.entry else {
        bail!(
            "no live blackboard entry {} in project {} (never stored, deleted or expired)",
            one_line(&response.task_id),
            one_line(&response.project_id)
        );
    };
    print!("{}", terminal_safe(&window.content));
    if !window.content.ends_with('\n') {
        println!();
    }
    let end = window.offset + window.content.len() as u64;
    match window.next_offset {
        Some(next) => eprintln!(
            "[bytes {}..{} of {}; more with --offset {next}]",
            window.offset, end, window.total_bytes
        ),
        None if window.offset > 0 => eprintln!(
            "[bytes {}..{} of {}; end]",
            window.offset, end, window.total_bytes
        ),
        None => {}
    }
    Ok(())
}

fn print_page(page: &BlackboardEntryPage, json: bool) -> Result<()> {
    if json {
        print_json(page)
    } else {
        print!("{}", format_page(page, crate::blackboard::unix_now()));
        Ok(())
    }
}

fn print_window(response: &BlackboardReadResponse, json: bool) -> Result<()> {
    if json {
        print_json(response)
    } else {
        print_read(response)
    }
}

/// Direct mode: read `.impulse/blackboard.db` under this project's state dir.
/// [`terminal_safe`] for a value that must stay on one line, such as a key
/// or a project id read back from a database another process may have
/// written: newlines and tabs are replaced too.
fn one_line(text: &str) -> String {
    terminal_safe(text).replace(['\n', '\t'], "\u{FFFD}")
}

/// Direct mode reads this project's own `.impulse`, so it refuses another
/// project's id the same way the daemon does rather than answering for it.
/// Either project id is accepted (ADR-0025 rule 1); the folder-name id the
/// blackboard is read under is returned.
fn direct_project_id(state: &SharedState, given: Option<String>) -> Result<String> {
    let accepted = state.accepted_project_ids();
    match given {
        None => Ok(accepted.storage_id().to_string()),
        Some(given) => match accepted.resolve(&given) {
            Some(storage_id) => Ok(storage_id.to_string()),
            None => bail!(
                "project_id {given:?} is not this project's; this .impulse directory serves {accepted}"
            ),
        },
    }
}

pub(crate) fn handle_direct(state: &SharedState, action: BlackboardCommands) -> Result<()> {
    let impulse_dir = state.storage().base_path().to_path_buf();
    let now = crate::blackboard::unix_now();
    match action {
        BlackboardCommands::List {
            prefix,
            after,
            limit,
            project_id,
            json,
        } => {
            let project_id = direct_project_id(state, project_id)?;
            let request = list_request(project_id, prefix, after, limit);
            let page =
                crate::blackboard::inspect::list(&impulse_dir, &request.project_id, &request, now)?;
            print_page(&page, json)
        }
        BlackboardCommands::Read {
            key,
            offset,
            limit,
            pointer,
            project_id,
            json,
        } => {
            let project_id = direct_project_id(state, project_id)?;
            let request = read_request(project_id, key, offset, limit, pointer);
            let response =
                crate::blackboard::inspect::read(&impulse_dir, &request.project_id, &request, now)?;
            print_window(&response, json)
        }
    }
}

/// Daemon mode: the same reads over the socket (protocol v11).
pub(crate) async fn handle_daemon(client: &DaemonClient, action: BlackboardCommands) -> Result<()> {
    match action {
        BlackboardCommands::List {
            prefix,
            after,
            limit,
            project_id,
            json,
        } => {
            let request = list_request(review_project_id(project_id)?, prefix, after, limit);
            let page = client.list_blackboard_entries(request).await?;
            print_page(&page, json)
        }
        BlackboardCommands::Read {
            key,
            offset,
            limit,
            pointer,
            project_id,
            json,
        } => {
            let request = read_request(review_project_id(project_id)?, key, offset, limit, pointer);
            let response = client.read_blackboard_entry(request).await?;
            print_window(&response, json)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use impulse_ops::blackboard_wiring::BlackboardEntrySummary;

    fn summary(
        key: &str,
        expires_at: Option<i64>,
        metadata: serde_json::Value,
    ) -> BlackboardEntrySummary {
        BlackboardEntrySummary {
            task_id: key.to_string(),
            content_type: "text/plain".to_string(),
            bytes: 1234,
            created_at: 1_000,
            expires_at,
            metadata,
        }
    }

    #[test]
    fn test_terminal_safe_keeps_text_and_drops_escapes() {
        assert_eq!(terminal_safe("line 1\n\tline 2"), "line 1\n\tline 2");
        let hostile = "ok\u{1b}[2J\u{1b}]0;title\u{7}\r";
        let safe = terminal_safe(hostile);
        assert!(!safe.contains('\u{1b}'));
        assert!(!safe.contains('\u{7}'));
        assert!(!safe.contains('\r'));
        assert!(safe.starts_with("ok"));
    }

    #[test]
    fn test_format_page_keeps_hostile_keys_on_one_safe_line() {
        let page = BlackboardEntryPage {
            project_id: "demo".into(),
            present: true,
            entries: vec![summary("bad\u{1b}[2J\nkey", None, serde_json::json!({}))],
            next_after: Some("next\u{1b}]0;x\u{7}".into()),
        };
        let text = format_page(&page, 0);
        assert!(!text.contains('\u{1b}'));
        assert!(!text.contains('\u{7}'));
        // Header, column titles, one row and the paging hint: four lines.
        assert_eq!(text.lines().count(), 4, "{text}");
    }

    #[test]
    fn test_direct_mode_accepts_the_minted_project_id() {
        let (_dir, state) = crate::state::test_support::state();
        let own = state.governed_project_id();
        let minted = state
            .ensure_project_identity()
            .unwrap()
            .project_id()
            .to_string();
        assert_eq!(
            direct_project_id(&state, Some(minted.clone())).unwrap(),
            own
        );
        let message = direct_project_id(&state, Some("someone-else".into()))
            .unwrap_err()
            .to_string();
        assert!(message.contains(&own), "{message}");
        assert!(message.contains(&minted), "{message}");
    }

    #[test]
    fn test_direct_mode_refuses_another_projects_id() {
        let (_dir, state) = crate::state::test_support::state();
        let own = state.governed_project_id();
        assert_eq!(direct_project_id(&state, None).unwrap(), own);
        assert_eq!(direct_project_id(&state, Some(own.clone())).unwrap(), own);
        let message = direct_project_id(&state, Some("someone-else".into()))
            .unwrap_err()
            .to_string();
        assert!(message.contains("not this project's"), "{message}");
        assert!(message.contains(&own), "{message}");

        // The CLI's direct path refuses it too, for both commands.
        for action in [
            BlackboardCommands::List {
                prefix: None,
                after: None,
                limit: None,
                project_id: Some("someone-else".into()),
                json: true,
            },
            BlackboardCommands::Read {
                key: "k".into(),
                offset: 0,
                limit: None,
                pointer: None,
                project_id: Some("someone-else".into()),
                json: true,
            },
        ] {
            let message = handle_direct(&state, action).unwrap_err().to_string();
            assert!(message.contains("not this project's"), "{message}");
        }
    }

    #[test]
    fn test_time_left_reads_naturally() {
        assert_eq!(time_left(None, 0), "never");
        assert_eq!(time_left(Some(30), 0), "in 30s");
        assert_eq!(time_left(Some(600), 0), "in 10m");
        assert_eq!(time_left(Some(7_200), 0), "in 2h");
        assert_eq!(time_left(Some(3 * 86_400), 0), "in 3d");
        assert_eq!(time_left(Some(5), 10), "in 0s");
    }

    #[test]
    fn test_format_page_shows_absent_empty_and_paged() {
        let absent = BlackboardEntryPage {
            project_id: "demo".into(),
            present: false,
            entries: Vec::new(),
            next_after: None,
        };
        assert!(format_page(&absent, 0).contains("No blackboard yet"));

        let empty = BlackboardEntryPage {
            present: true,
            ..absent.clone()
        };
        assert!(format_page(&empty, 0).contains("No live blackboard entries"));

        let page = BlackboardEntryPage {
            project_id: "demo".into(),
            present: true,
            entries: vec![
                summary(
                    "spill:a",
                    Some(1_600),
                    serde_json::json!({"tool": "bash_exec"}),
                ),
                summary("spill:b", None, serde_json::json!({})),
            ],
            next_after: Some("spill:b".into()),
        };
        let text = format_page(&page, 1_000);
        assert!(text.contains("2 entries"), "{text}");
        assert!(text.contains("spill:a"), "{text}");
        assert!(text.contains("in 10m"), "{text}");
        assert!(text.contains("tool=bash_exec"), "{text}");
        assert!(text.contains("never"), "{text}");
        assert!(text.contains("--after spill:b"), "{text}");
        assert!(text.lines().all(|line| line == line.trim_end()));
    }

    #[test]
    fn test_metadata_preview_is_one_short_safe_line() {
        let long = serde_json::json!({"note": "x ".repeat(200), "bad": "a\u{1b}[31mb"});
        let preview = metadata_preview(&long);
        assert!(preview.chars().count() <= METADATA_PREVIEW_CHARS);
        assert!(!preview.contains('\u{1b}'));
        assert!(!preview.contains('\n'));
        assert_eq!(metadata_preview(&serde_json::Value::Null), "");
    }

    #[test]
    fn test_print_read_refuses_a_missing_entry_with_its_key() {
        let missing = BlackboardReadResponse {
            project_id: "demo".into(),
            task_id: "spill:gone".into(),
            entry: None,
        };
        let error = print_read(&missing).unwrap_err().to_string();
        assert!(error.contains("spill:gone"), "{error}");
        assert!(error.contains("expired"), "{error}");
    }

    #[test]
    fn test_direct_list_and_read_never_create_the_file() {
        let (_dir, state) = crate::state::test_support::state();
        let impulse_dir = state.storage().base_path().to_path_buf();
        handle_direct(
            &state,
            BlackboardCommands::List {
                prefix: None,
                after: None,
                limit: None,
                project_id: None,
                json: true,
            },
        )
        .unwrap();
        let error = handle_direct(
            &state,
            BlackboardCommands::Read {
                key: "spill:none".into(),
                offset: 0,
                limit: None,
                pointer: None,
                project_id: None,
                json: false,
            },
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("spill:none"), "{error}");
        assert!(!crate::blackboard::db_path(&impulse_dir).exists());
    }
}
