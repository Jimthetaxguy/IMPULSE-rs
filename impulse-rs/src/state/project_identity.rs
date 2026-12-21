//! `.impulse/project.json`: the project's minted id (ADR-0025 rule 1).
//!
//! The identity is a UUIDv7 minted once, on `impulse-rs init` or the first
//! daemon start, and never derived from the path afterwards. The record also
//! keeps a SHA-256 of the canonical root path at creation; comparing that with
//! the current root reports a moved, renamed or copied folder
//! ([`RootStatus::Moved`]). That is a fact for callers, not a gate: nothing is
//! refused because of it.
//!
//! In this first step records are still *written* under the folder-name id
//! (`legacy_id`), because clients still send it; requests may name the
//! project by either value. See [`AcceptedProjectIds`].

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use impulse_ops::project_identity::{
    ProjectId, ProjectIdentityRecord, PROJECT_IDENTITY_FILE, PROJECT_IDENTITY_SCHEMA_VERSION,
};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::storage::{unique_temp_token, Storage};

/// A loaded, validated `.impulse/project.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectIdentity {
    record: ProjectIdentityRecord,
}

/// Whether the project's root is still where its id was minted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RootStatus {
    /// The current canonical root hashes to `origin_root_sha256`.
    Original,
    /// It does not: the folder was moved or renamed, or this is a copy that
    /// shares the original's id.
    Moved,
}

impl ProjectIdentity {
    pub fn record(&self) -> &ProjectIdentityRecord {
        &self.record
    }

    pub fn project_id(&self) -> &ProjectId {
        &self.record.project_id
    }

    pub fn label(&self) -> &str {
        &self.record.label
    }

    pub fn legacy_id(&self) -> &str {
        &self.record.legacy_id
    }

    /// Compare the current canonical root with the root the id was minted at.
    pub fn root_status(&self, current_canonical_root: &Path) -> RootStatus {
        if root_sha256(current_canonical_root) == self.record.origin_root_sha256 {
            RootStatus::Original
        } else {
            RootStatus::Moved
        }
    }
}

/// Path of the identity file inside an `.impulse` directory.
pub fn identity_path(impulse_dir: &Path) -> PathBuf {
    impulse_dir.join(PROJECT_IDENTITY_FILE)
}

/// SHA-256 (lowercase hex) of a canonical root path's bytes.
pub fn root_sha256(canonical_root: &Path) -> String {
    #[cfg(unix)]
    let bytes: std::borrow::Cow<'_, [u8]> = {
        use std::os::unix::ffi::OsStrExt;
        std::borrow::Cow::Borrowed(canonical_root.as_os_str().as_bytes())
    };
    // Outside Unix a path is not raw bytes; its lossy UTF-8 form is stable for
    // a given path, which is all the comparison needs.
    #[cfg(not(unix))]
    let bytes: std::borrow::Cow<'_, [u8]> =
        std::borrow::Cow::Owned(canonical_root.to_string_lossy().into_owned().into_bytes());
    format!("{:x}", Sha256::digest(&bytes))
}

/// Read `.impulse/project.json` without creating anything.
///
/// A missing file is `Ok(None)`. A file that exists but cannot be read or
/// does not validate is an error naming the file; it is left as it is.
pub fn load(impulse_dir: &Path) -> Result<Option<ProjectIdentity>> {
    let path = identity_path(impulse_dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read {}", path.display()))
        }
    };
    parse(&path, &bytes).map(Some)
}

fn parse(path: &Path, bytes: &[u8]) -> Result<ProjectIdentity> {
    let record: ProjectIdentityRecord = serde_json::from_slice(bytes).with_context(|| {
        format!(
            "{} is not a valid project identity; fix or remove it by hand (Impulse never overwrites it)",
            path.display()
        )
    })?;
    Ok(ProjectIdentity { record })
}

/// Return the stored identity, minting and writing one first if none exists.
///
/// `canonical_root` is the project root (the parent of `impulse_dir`),
/// already canonicalized; its hash becomes `origin_root_sha256`, its folder
/// name the label and the legacy id.
///
/// The file is never clobbered. The record is written to a unique temp file
/// in the same directory and synced, then published with `hard_link`, which
/// fails with `AlreadyExists` instead of replacing a file that another
/// process created meanwhile; the loser drops its temp file and returns the
/// winner's record, so every process ends up with the same id. Readers never
/// see a partial file, because the name only ever points at a complete one.
/// Where the filesystem has no hard links, publishing falls back to a rename
/// made under the storage directory lock after re-checking that the file is
/// still absent; every Impulse writer of this file holds that lock.
pub fn load_or_create(impulse_dir: &Path, canonical_root: &Path) -> Result<ProjectIdentity> {
    if let Some(existing) = load(impulse_dir)? {
        return Ok(existing);
    }
    fs::create_dir_all(impulse_dir)
        .with_context(|| format!("Failed to create {}", impulse_dir.display()))?;
    let storage = Storage::new(impulse_dir.to_path_buf());
    let _lock = storage
        .lock_exclusive()
        .context("Failed to lock project state to create the project identity")?;
    if let Some(existing) = load(impulse_dir)? {
        return Ok(existing);
    }

    let record = mint_record(canonical_root)?;
    let mut content = serde_json::to_vec_pretty(&record)?;
    content.push(b'\n');

    let path = identity_path(impulse_dir);
    let temp = impulse_dir.join(format!(
        "{PROJECT_IDENTITY_FILE}.tmp.{}",
        unique_temp_token()
    ));
    let published = write_temp(&temp, &content).and_then(|()| publish_no_clobber(&temp, &path));
    let _ = fs::remove_file(&temp);
    published?;
    sync_dir(impulse_dir);

    load(impulse_dir)?
        .with_context(|| format!("{} disappeared right after it was created", path.display()))
}

fn mint_record(canonical_root: &Path) -> Result<ProjectIdentityRecord> {
    let project_id = ProjectId::try_new(uuid::Uuid::now_v7().hyphenated().to_string())
        .context("uuid produced an id that is not a lowercase UUIDv7")?;
    let label = canonical_root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "impulse-project".to_string());
    let record = ProjectIdentityRecord {
        schema_version: PROJECT_IDENTITY_SCHEMA_VERSION,
        project_id,
        legacy_id: impulse_ops::sanitize_id(&label),
        label,
        origin_root_sha256: root_sha256(canonical_root),
        created_at: impulse_ops::now_rfc3339(),
    };
    record.validate()?;
    Ok(record)
}

fn write_temp(temp: &Path, content: &[u8]) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)
        .with_context(|| format!("Failed to create {}", temp.display()))?;
    file.write_all(content)
        .with_context(|| format!("Failed to write {}", temp.display()))?;
    file.sync_all()
        .with_context(|| format!("Failed to sync {}", temp.display()))?;
    Ok(())
}

/// Make `temp` visible as `path` only if nothing is at `path`. Losing the race
/// is not an error: the caller re-reads whatever won.
fn publish_no_clobber(temp: &Path, path: &Path) -> Result<()> {
    match fs::hard_link(temp, path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(link_error) => {
            // No hard links here (some network and FAT-style filesystems).
            // The caller holds the storage lock, so only a non-Impulse writer
            // could slip in between this check and the rename.
            if fs::symlink_metadata(path).is_ok() {
                return Ok(());
            }
            fs::rename(temp, path).with_context(|| {
                format!(
                    "Failed to publish {} (hard link failed: {link_error})",
                    path.display()
                )
            })
        }
    }
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(dir) = fs::File::open(dir) {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// The project ids a request may name, and the one records are stored under.
///
/// Records are still written under the folder-name id (`storage_id`) in this
/// step; the minted [`ProjectId`] is accepted as an alias when
/// `.impulse/project.json` exists. Resolving maps either to `storage_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedProjectIds {
    storage_id: String,
    minted: Option<ProjectId>,
}

impl AcceptedProjectIds {
    pub fn new(storage_id: String, minted: Option<ProjectId>) -> Self {
        Self { storage_id, minted }
    }

    /// The id records are written and filtered under.
    pub fn storage_id(&self) -> &str {
        &self.storage_id
    }

    /// `Some(storage_id)` when `received` names this project by either id.
    pub fn resolve(&self, received: &str) -> Option<&str> {
        let matches_minted = self
            .minted
            .as_ref()
            .is_some_and(|minted| minted.as_str() == received);
        (received == self.storage_id || matches_minted).then_some(self.storage_id.as_str())
    }
}

/// Renders every accepted value, for error messages: `` `a` `` or
/// `` `a` or `b` ``.
impl std::fmt::Display for AcceptedProjectIds {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "`{}`", self.storage_id)?;
        if let Some(minted) = &self.minted {
            write!(formatter, " or `{minted}`")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn project(tmp: &TempDir, name: &str) -> (PathBuf, PathBuf) {
        let root = tmp.path().join(name);
        let impulse_dir = root.join(".impulse");
        fs::create_dir_all(&impulse_dir).unwrap();
        (root.canonicalize().unwrap(), impulse_dir)
    }

    #[test]
    fn load_of_a_missing_file_is_none_and_creates_nothing() {
        let tmp = TempDir::new().unwrap();
        let (_root, impulse_dir) = project(&tmp, "repo");
        assert!(load(&impulse_dir).unwrap().is_none());
        assert!(!identity_path(&impulse_dir).exists());
    }

    #[test]
    fn mint_then_reload_keeps_the_same_id() {
        let tmp = TempDir::new().unwrap();
        let (root, impulse_dir) = project(&tmp, "My Repo");
        let created = load_or_create(&impulse_dir, &root).unwrap();
        let record = created.record();
        assert_eq!(record.schema_version, 1);
        assert_eq!(record.label, "My Repo");
        assert_eq!(record.legacy_id, impulse_ops::sanitize_id("My Repo"));
        assert_eq!(record.origin_root_sha256, root_sha256(&root));
        let parsed = uuid::Uuid::parse_str(record.project_id.as_str()).unwrap();
        assert_eq!(parsed.get_version_num(), 7);

        let reloaded = load(&impulse_dir).unwrap().unwrap();
        assert_eq!(reloaded, created);
        let again = load_or_create(&impulse_dir, &root).unwrap();
        assert_eq!(again.project_id(), created.project_id());
        // No temp files are left beside it.
        let names: Vec<_> = fs::read_dir(&impulse_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, vec![PROJECT_IDENTITY_FILE.to_string()]);
    }

    #[test]
    fn concurrent_creators_agree_on_one_id() {
        let tmp = TempDir::new().unwrap();
        let (root, impulse_dir) = project(&tmp, "repo");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (root, impulse_dir, barrier) =
                    (root.clone(), impulse_dir.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    load_or_create(&impulse_dir, &root)
                        .unwrap()
                        .project_id()
                        .clone()
                })
            })
            .collect();
        let ids: std::collections::BTreeSet<_> =
            handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(ids.len(), 1, "{ids:?}");
    }

    #[test]
    fn a_lost_race_returns_the_winners_record() {
        let tmp = TempDir::new().unwrap();
        let (root, impulse_dir) = project(&tmp, "repo");
        let winner = mint_record(&root).unwrap();
        let path = identity_path(&impulse_dir);
        fs::write(&path, serde_json::to_vec(&winner).unwrap()).unwrap();
        let temp = impulse_dir.join("loser.tmp");
        fs::write(&temp, b"{}").unwrap();
        publish_no_clobber(&temp, &path).unwrap();
        let loaded = load(&impulse_dir).unwrap().unwrap();
        assert_eq!(loaded.record(), &winner);
    }

    #[test]
    fn a_corrupt_file_is_an_error_and_is_left_untouched() {
        let tmp = TempDir::new().unwrap();
        let (root, impulse_dir) = project(&tmp, "repo");
        let path = identity_path(&impulse_dir);
        for corrupt in [
            b"{not json".as_slice(),
            br#"{"schema_version":1,"project_id":"repo","label":"repo","legacy_id":"repo","origin_root_sha256":"00","created_at":"2026-12-21T00:00:00Z"}"#,
        ] {
            fs::write(&path, corrupt).unwrap();
            let error = format!("{:#}", load(&impulse_dir).unwrap_err());
            assert!(error.contains("project.json"), "{error}");
            let error = format!("{:#}", load_or_create(&impulse_dir, &root).unwrap_err());
            assert!(error.contains("project.json"), "{error}");
            assert_eq!(fs::read(&path).unwrap(), corrupt);
        }
    }

    #[test]
    fn root_status_reports_a_moved_or_copied_folder() {
        let tmp = TempDir::new().unwrap();
        let (root, impulse_dir) = project(&tmp, "repo");
        let identity = load_or_create(&impulse_dir, &root).unwrap();
        assert_eq!(identity.root_status(&root), RootStatus::Original);

        // Copy `.impulse` to another root: same id, different root.
        let (copy_root, copy_dir) = project(&tmp, "repo-copy");
        fs::copy(identity_path(&impulse_dir), identity_path(&copy_dir)).unwrap();
        let copied = load(&copy_dir).unwrap().unwrap();
        assert_eq!(copied.project_id(), identity.project_id());
        assert_eq!(copied.root_status(&copy_root), RootStatus::Moved);
        assert_eq!(copied.root_status(&root), RootStatus::Original);
    }

    #[test]
    fn accepted_ids_resolve_either_value_to_the_storage_id() {
        let minted = ProjectId::try_new("019b4a3e-8c2d-7f10-9a6b-0123456789ab").unwrap();
        let accepted = AcceptedProjectIds::new("repo".into(), Some(minted.clone()));
        assert_eq!(accepted.resolve("repo"), Some("repo"));
        assert_eq!(accepted.resolve(minted.as_str()), Some("repo"));
        assert_eq!(accepted.resolve("other"), None);
        assert_eq!(
            accepted.to_string(),
            "`repo` or `019b4a3e-8c2d-7f10-9a6b-0123456789ab`"
        );

        let legacy_only = AcceptedProjectIds::new("repo".into(), None);
        assert_eq!(legacy_only.resolve(minted.as_str()), None);
        assert_eq!(legacy_only.to_string(), "`repo`");
    }
}
