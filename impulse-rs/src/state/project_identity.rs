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
//!
//! The file is machine-local. Whoever creates it also lists it in the
//! repository's `info/exclude` when the project is inside a Git work tree
//! ([`exclude_from_git`]), so a project whose `.impulse/` is partly tracked
//! (initialized before this file existed) does not commit it with
//! `git add -A`.

use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

/// Largest `.impulse/project.json` Impulse reads. A real record is a few
/// hundred bytes; the cap keeps a stray large file from being read on every
/// hook (each one builds a `State`, which loads this file).
pub const MAX_IDENTITY_FILE_BYTES: u64 = 64 * 1024;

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
/// A missing file is `Ok(None)`. Anything else that is not a readable,
/// valid, regular file of at most [`MAX_IDENTITY_FILE_BYTES`] is an error
/// naming the file, and it is left as it is: a symlink (even one to a valid
/// record, or a dangling one), a directory, a FIFO or a device, an oversized
/// file, or one that does not validate. The type is checked before opening,
/// and the open itself neither follows a symlink nor waits on a FIFO, so a
/// name swapped in between cannot make a hook block.
pub fn load(impulse_dir: &Path) -> Result<Option<ProjectIdentity>> {
    let path = identity_path(impulse_dir);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to inspect {}", path.display()))
        }
    };
    if !metadata.file_type().is_file() {
        anyhow::bail!(
            "{} is not a regular file (a symlink, directory, FIFO or device); Impulse reads only a regular file there and never replaces it",
            path.display()
        );
    }
    let bytes = match read_capped(&path)? {
        Some(bytes) => bytes,
        None => return Ok(None),
    };
    parse(&path, &bytes).map(Some)
}

/// Read a regular file of at most [`MAX_IDENTITY_FILE_BYTES`]. `None` when it
/// vanished since it was inspected.
fn read_capped(path: &Path) -> Result<Option<Vec<u8>>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    // `O_NONBLOCK`: opening a FIFO swapped in after the type check returns
    // at once instead of waiting for a writer. `O_NOFOLLOW`: a symlink
    // swapped in is refused rather than followed.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to open {}", path.display()))
        }
    };
    let opened = file
        .metadata()
        .with_context(|| format!("Failed to inspect {}", path.display()))?;
    if !opened.is_file() {
        anyhow::bail!(
            "{} is not a regular file; Impulse reads only a regular file there and never replaces it",
            path.display()
        );
    }
    let mut bytes = Vec::new();
    file.take(MAX_IDENTITY_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    if bytes.len() as u64 > MAX_IDENTITY_FILE_BYTES {
        anyhow::bail!(
            "{} is larger than {} KiB, so it is not a project identity; fix or remove it by hand (Impulse never overwrites it)",
            path.display(),
            MAX_IDENTITY_FILE_BYTES / 1024
        );
    }
    Ok(Some(bytes))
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
/// still absent; every Impulse writer of this file holds that lock. The lock
/// wait is bounded (the same wait every state update uses), so a holder that
/// never finishes fails this call instead of hanging it.
///
/// After creating the file, and only then, it is listed in the repository's
/// `info/exclude` when the project is inside a Git work tree; see
/// [`exclude_from_git`]. That step never fails the call.
pub fn load_or_create(impulse_dir: &Path, canonical_root: &Path) -> Result<ProjectIdentity> {
    if let Some(existing) = load(impulse_dir)? {
        return Ok(existing);
    }
    fs::create_dir_all(impulse_dir)
        .with_context(|| format!("Failed to create {}", impulse_dir.display()))?;
    let storage = Storage::new(impulse_dir.to_path_buf());
    let _lock = storage
        .lock_exclusive_within(super::persistence::STATE_LOCK_WAIT)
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
    exclude_from_git(impulse_dir);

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
    publish_no_clobber_with(temp, path, |from, to| fs::hard_link(from, to))
}

/// [`publish_no_clobber`] with the hard-link step passed in, so a test can
/// reach the rename fallback on a filesystem that does support links.
fn publish_no_clobber_with(
    temp: &Path,
    path: &Path,
    hard_link: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<()> {
    match hard_link(temp, path) {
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

/// How long the one `git rev-parse` behind [`exclude_from_git`] may run.
const GIT_EXCLUDE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Output caps for that probe: it prints two paths.
const GIT_EXCLUDE_PROBE_STDOUT_CAP: usize = 64 * 1024;
const GIT_EXCLUDE_PROBE_STDERR_CAP: usize = 16 * 1024;
/// Written once above the entries [`exclude_from_git`] appends.
const GIT_EXCLUDE_COMMENT: &str =
    "# Impulse: machine-local project identity (ADR-0025 rule 1); never commit it";

/// List the identity file and its temp files in the repository's
/// `info/exclude`, when `impulse_dir` is inside a Git work tree.
///
/// `init` gitignores `project.json`, but a project initialized before the
/// file existed may track parts of `.impulse/` (`GENOME.md`, `config.json`)
/// without ignoring the rest, and then the first daemon start would leave an
/// untracked `project.json` for `git add -A` to commit, so a clone would
/// share the id. `info/exclude` is local to this clone, so excluding the file
/// there changes nothing anyone else sees.
///
/// The exclude file is the one Git itself resolves (`git rev-parse
/// --git-path info/exclude`), which is the common one for a linked worktree
/// or a `.git` file. Entries already present are kept as they are, missing
/// ones are appended, and no other line is touched. The Git run is bounded,
/// with hooks, `core.fsmonitor`, global and system config, and the inherited
/// environment (`GIT_DIR` included) all left out. Not being in a work tree,
/// having no `git`, or any failure here is logged and ignored: the identity
/// file exists either way.
pub(crate) fn exclude_from_git(impulse_dir: &Path) {
    match try_exclude_from_git(impulse_dir) {
        Ok(Some(exclude)) => tracing::debug!(
            "Listed the project identity in {}",
            exclude.display()
        ),
        Ok(None) => {}
        Err(error) => tracing::warn!(
            "Could not list {} in the repository's info/exclude; add it there or to .gitignore so it is not committed: {error:#}",
            identity_path(impulse_dir).display()
        ),
    }
}

/// `Ok(None)` when there is no Git work tree (or no `git`) to update.
fn try_exclude_from_git(impulse_dir: &Path) -> Result<Option<PathBuf>> {
    let Some((toplevel, exclude)) = git_toplevel_and_exclude(impulse_dir)? else {
        return Ok(None);
    };
    let impulse_dir = impulse_dir
        .canonicalize()
        .with_context(|| format!("Failed to canonicalize {}", impulse_dir.display()))?;
    let toplevel = toplevel
        .canonicalize()
        .with_context(|| format!("Failed to canonicalize {}", toplevel.display()))?;
    let relative = impulse_dir.strip_prefix(&toplevel).with_context(|| {
        format!(
            "{} is not under the work tree {}",
            impulse_dir.display(),
            toplevel.display()
        )
    })?;
    let entries = exclude_entries(relative)?;
    append_missing_lines(&exclude, &entries)?;
    Ok(Some(exclude))
}

/// The work tree's top level and the `info/exclude` Git uses for it, or
/// `None` outside a work tree.
fn git_toplevel_and_exclude(impulse_dir: &Path) -> Result<Option<(PathBuf, PathBuf)>> {
    let mut command = std::process::Command::new("git");
    command
        .arg("-C")
        .arg(impulse_dir)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(["-c", "core.fsmonitor=false"])
        .args(["rev-parse", "--show-toplevel", "--git-path", "info/exclude"]);
    crate::tooling::env_scrub::scrub_and_allowlist_std_env(&mut command, &[]);
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0");
    let output = match crate::process_util::run_with_limits(
        command,
        GIT_EXCLUDE_PROBE_TIMEOUT,
        GIT_EXCLUDE_PROBE_STDOUT_CAP,
        GIT_EXCLUDE_PROBE_STDERR_CAP,
    ) {
        Ok(output) => output,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("Failed to run `git rev-parse`"),
    };
    // Outside a work tree (no repository, a bare one, or inside `.git`),
    // `--show-toplevel` fails.
    if !output.status.success() {
        return Ok(None);
    }
    let stdout = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    let lines: Vec<&[u8]> = stdout.split(|byte| *byte == b'\n').collect();
    let [toplevel, exclude] = lines.as_slice() else {
        anyhow::bail!(
            "`git rev-parse --show-toplevel --git-path info/exclude` printed {} lines, not 2",
            lines.len()
        );
    };
    // `--git-path` may be relative to the directory Git ran in; joining
    // keeps an absolute one as it is.
    Ok(Some((
        bytes_to_path(toplevel)?,
        impulse_dir.join(bytes_to_path(exclude)?),
    )))
}

fn bytes_to_path(bytes: &[u8]) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        Ok(PathBuf::from(
            std::str::from_utf8(bytes).context("git printed a path that is not UTF-8")?,
        ))
    }
}

/// The two exclude lines for an `.impulse` directory at `relative` (from the
/// work tree's top level): the file, and its temp-file pattern. Both are
/// anchored to the top level, like `init`'s `.gitignore` entries.
fn exclude_entries(relative: &Path) -> Result<[String; 2]> {
    let mut prefix = String::new();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            anyhow::bail!("unexpected path component in {}", relative.display());
        };
        let name = name
            .to_str()
            .with_context(|| format!("{} is not UTF-8", relative.display()))?;
        for (index, character) in name.chars().enumerate() {
            let leads_pattern = prefix.is_empty() && index == 0;
            if matches!(character, '\\' | '*' | '?' | '[')
                || (leads_pattern && matches!(character, '#' | '!'))
            {
                prefix.push('\\');
            }
            prefix.push(character);
        }
        prefix.push('/');
    }
    // An `.impulse` that is itself the top level: anchor with a leading `/`.
    if prefix.is_empty() {
        prefix.push('/');
    }
    Ok([
        format!("{prefix}{PROJECT_IDENTITY_FILE}"),
        format!("{prefix}{PROJECT_IDENTITY_FILE}.tmp.*"),
    ])
}

/// Append each of `entries` that is not already a line of `file`, creating
/// the file (and its directory) if needed. Existing lines are never changed.
fn append_missing_lines(file: &Path, entries: &[String]) -> Result<()> {
    let existing = match fs::read(file) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read {}", file.display()))
        }
    };
    let text = String::from_utf8_lossy(&existing);
    let present: std::collections::HashSet<&str> =
        text.lines().map(|line| line.trim_end()).collect();
    let missing: Vec<&String> = entries
        .iter()
        .filter(|entry| !present.contains(entry.as_str()))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut addition = String::new();
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        addition.push('\n');
    }
    if !present.contains(GIT_EXCLUDE_COMMENT) {
        addition.push_str(GIT_EXCLUDE_COMMENT);
        addition.push('\n');
    }
    for entry in missing {
        addition.push_str(entry);
        addition.push('\n');
    }
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    let mut handle = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(file)
        .with_context(|| format!("Failed to open {}", file.display()))?;
    handle
        .write_all(addition.as_bytes())
        .with_context(|| format!("Failed to append to {}", file.display()))?;
    Ok(())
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

    #[cfg(unix)]
    #[test]
    fn load_refuses_a_symlink_whether_or_not_its_target_exists() {
        let tmp = TempDir::new().unwrap();
        let (root, impulse_dir) = project(&tmp, "repo");
        let real = tmp.path().join("real.json");
        fs::write(
            &real,
            serde_json::to_vec(&mint_record(&root).unwrap()).unwrap(),
        )
        .unwrap();
        let path = identity_path(&impulse_dir);
        for target in [real.clone(), tmp.path().join("missing.json")] {
            std::os::unix::fs::symlink(&target, &path).unwrap();
            let error = format!("{:#}", load(&impulse_dir).unwrap_err());
            assert!(
                error.contains("project.json") && error.contains("not a regular file"),
                "{error}"
            );
            // Creating refuses too, and replaces nothing.
            assert!(load_or_create(&impulse_dir, &root).is_err());
            assert_eq!(fs::read_link(&path).unwrap(), target);
            fs::remove_file(&path).unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn load_refuses_a_fifo_without_blocking() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = TempDir::new().unwrap();
        let (_root, impulse_dir) = project(&tmp, "repo");
        let path = identity_path(&impulse_dir);
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_path` is a valid NUL-terminated path for the call.
        assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
        // A blocking open would wait for a writer forever; fail instead.
        let (sender, receiver) = std::sync::mpsc::channel();
        let dir = impulse_dir.clone();
        std::thread::spawn(move || {
            let _ = sender.send(load(&dir).map(|_| ()).map_err(|e| format!("{e:#}")));
        });
        let result = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("loading a FIFO must not block");
        let error = result.unwrap_err();
        assert!(
            error.contains("project.json") && error.contains("not a regular file"),
            "{error}"
        );
    }

    #[test]
    fn load_refuses_a_file_over_the_size_cap() {
        let tmp = TempDir::new().unwrap();
        let (root, impulse_dir) = project(&tmp, "repo");
        let path = identity_path(&impulse_dir);
        let record = serde_json::to_vec(&mint_record(&root).unwrap()).unwrap();
        let padded = |len: u64| {
            let mut bytes = record.clone();
            bytes.resize(len as usize, b' ');
            bytes
        };
        // Exactly at the cap is still read (trailing whitespace is valid JSON).
        fs::write(&path, padded(MAX_IDENTITY_FILE_BYTES)).unwrap();
        assert!(load(&impulse_dir).unwrap().is_some());
        // One byte more is refused, naming the file, and left alone.
        let oversized = padded(MAX_IDENTITY_FILE_BYTES + 1);
        fs::write(&path, &oversized).unwrap();
        let error = format!("{:#}", load(&impulse_dir).unwrap_err());
        assert!(
            error.contains("project.json") && error.contains("larger than 64 KiB"),
            "{error}"
        );
        assert!(load_or_create(&impulse_dir, &root).is_err());
        assert_eq!(fs::read(&path).unwrap(), oversized);
    }

    #[test]
    fn a_failed_hard_link_falls_back_to_a_rename_that_never_clobbers() {
        let tmp = TempDir::new().unwrap();
        let (root, impulse_dir) = project(&tmp, "repo");
        let path = identity_path(&impulse_dir);
        let no_links = |_: &Path, _: &Path| -> std::io::Result<()> {
            Err(std::io::Error::new(
                ErrorKind::Unsupported,
                "no hard links on this filesystem",
            ))
        };

        // Nothing there: the temp file is renamed into place.
        let record = mint_record(&root).unwrap();
        let temp = impulse_dir.join("first.tmp");
        fs::write(&temp, serde_json::to_vec(&record).unwrap()).unwrap();
        publish_no_clobber_with(&temp, &path, no_links).unwrap();
        assert!(!temp.exists(), "the rename consumed the temp file");
        assert_eq!(load(&impulse_dir).unwrap().unwrap().record(), &record);

        // Something there: it is kept and the temp file is not published.
        let temp = impulse_dir.join("second.tmp");
        fs::write(
            &temp,
            serde_json::to_vec(&mint_record(&root).unwrap()).unwrap(),
        )
        .unwrap();
        publish_no_clobber_with(&temp, &path, no_links).unwrap();
        assert!(temp.exists());
        assert_eq!(load(&impulse_dir).unwrap().unwrap().record(), &record);
    }

    #[test]
    fn exclude_entries_are_anchored_and_escaped() {
        assert_eq!(
            exclude_entries(Path::new(".impulse")).unwrap(),
            [
                ".impulse/project.json".to_string(),
                ".impulse/project.json.tmp.*".to_string()
            ]
        );
        assert_eq!(
            exclude_entries(Path::new("#odd/a*b?[c]/.impulse")).unwrap()[0],
            r"\#odd/a\*b\?\[c]/.impulse/project.json"
        );
        assert_eq!(exclude_entries(Path::new("")).unwrap()[0], "/project.json");
    }

    /// Run `git` in `dir` the way `test_support::init_git_repo` does,
    /// hermetic against the invoking user's configuration.
    #[cfg(unix)]
    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", dir)
            .output()
            .expect("failed to run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    /// A project whose `.impulse/` is partly tracked (initialized before
    /// `project.json` existed) must not see the new file in `git status`.
    #[cfg(unix)]
    #[test]
    fn creating_the_identity_lists_it_in_info_exclude() {
        let repo = crate::test_support::init_git_repo();
        let root = repo.path().canonicalize().unwrap();
        let impulse_dir = root.join(".impulse");
        fs::create_dir_all(&impulse_dir).unwrap();
        fs::write(impulse_dir.join("GENOME.md"), "# genome\n").unwrap();
        git(&root, &["add", ".impulse/GENOME.md"]);
        git(
            &root,
            &["commit", "--quiet", "-m", "track part of .impulse"],
        );
        let exclude = root.join(".git/info/exclude");
        fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        // An existing line with no final newline is kept as it is.
        fs::write(&exclude, "keep-me").unwrap();

        load_or_create(&impulse_dir, &root).unwrap();
        assert!(identity_path(&impulse_dir).exists());
        let content = fs::read_to_string(&exclude).unwrap();
        assert!(content.starts_with("keep-me\n"), "{content}");
        let lines: Vec<&str> = content.lines().collect();
        assert!(lines.contains(&".impulse/project.json"), "{content}");
        assert!(lines.contains(&".impulse/project.json.tmp.*"), "{content}");
        // A temp file left behind is excluded too.
        fs::write(impulse_dir.join("project.json.tmp.1.2.3"), b"{}").unwrap();
        assert_eq!(
            git(&root, &["status", "--porcelain", "--untracked-files=all"]),
            ""
        );

        // Idempotent: nothing is appended twice.
        exclude_from_git(&impulse_dir);
        assert_eq!(fs::read_to_string(&exclude).unwrap(), content);
    }

    /// In a linked worktree `.git` is a file; Git's own resolution finds the
    /// shared exclude, and a project in a subdirectory gets entries anchored
    /// at that subdirectory.
    #[cfg(unix)]
    #[test]
    fn info_exclude_is_resolved_for_a_linked_worktree_and_a_subdirectory() {
        let repo = crate::test_support::init_git_repo();
        let main = repo.path().canonicalize().unwrap();
        let worktrees = TempDir::new().unwrap();
        let worktree = worktrees.path().canonicalize().unwrap().join("wt");
        git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "--detach",
                worktree.to_str().unwrap(),
            ],
        );
        assert!(worktree.join(".git").is_file());
        let root = worktree.join("sub dir");
        let impulse_dir = root.join(".impulse");
        fs::create_dir_all(&impulse_dir).unwrap();

        load_or_create(&impulse_dir, &root.canonicalize().unwrap()).unwrap();
        // `info/` is shared by every worktree: the main repository's.
        let exclude = main.join(".git/info/exclude");
        assert!(!worktree.join("info").exists());
        let content = fs::read_to_string(&exclude).unwrap();
        assert!(
            content
                .lines()
                .any(|line| line == "sub dir/.impulse/project.json"),
            "{}: {content}",
            exclude.display()
        );
        assert_eq!(
            git(
                &worktree,
                &["status", "--porcelain", "--untracked-files=all"]
            ),
            ""
        );
    }

    /// Failing to update `info/exclude` never fails creating the identity.
    #[cfg(unix)]
    #[test]
    fn a_failed_exclude_update_still_creates_the_identity() {
        let repo = crate::test_support::init_git_repo();
        let root = repo.path().canonicalize().unwrap();
        let impulse_dir = root.join(".impulse");
        fs::create_dir_all(&impulse_dir).unwrap();
        // `info` is a file, so `info/exclude` cannot be created.
        let info = root.join(".git/info");
        let _ = fs::remove_dir_all(&info);
        fs::write(&info, b"not a directory").unwrap();

        let identity = load_or_create(&impulse_dir, &root).unwrap();
        assert_eq!(load(&impulse_dir).unwrap().unwrap(), identity);
        assert_eq!(fs::read(&info).unwrap(), b"not a directory");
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
