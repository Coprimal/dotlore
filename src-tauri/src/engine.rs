//! The sync cycle: add, link, sync, resolve, recover.
//!
//! This is the orchestration layer the desktop app calls.
//! Nothing below it knows about configuration or locking: [`Engine`] takes the
//! home lock exactly once per public entry point, reloads `config.json` under
//! that lock, and then drives [`Repo`] / [`Cloud`] / [`conflict`] through
//! private `*_locked` helpers that assume the guard. A public method never
//! saves from an in-memory config it did not just reload, and no nested call
//! takes the lock a second time (`std::fs::File::lock` is not reentrant, so a
//! second attempt from the same process deadlocks rather than failing).
//!
//! Every change that reaches a live file goes through the durable transaction
//! in [`crate::repo`]: a pending one is always recovered *after* the root has
//! been checked for existence and *before* any new local commit.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::hash::{DefaultHasher, Hash, Hasher};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};

use crate::cloud::{self, Cloud, CloudGate, CloudRefused, CloudTop, Epoch, EpochRead, Manifest};
use crate::config::{self, Config, EpochRef, HomeLock, RejoinPending, Root};
use crate::conflict;
use crate::crypt::{self, IdentityHandle, KdfParams, Recipient};
use crate::git::{self, Git};
use crate::mirror::{self, FileState, Node};
use crate::project::{self, Limits, SensitiveMatcher, Sensitivity, State};
use crate::repo::{
    self, provider_key, remote_ref, unique_id, FetchMode, PlaintextRefused, Repo, ResumeOutcome,
    Transaction,
};
use crate::settings;
use crate::trash;

/// How long one evicted live file waits before `brctl download` is asked
/// for it again. Every poll re-walks a root with an evicted file, and a
/// placeholder that never resolves would otherwise cost one process spawn
/// per file per poll.
const BRCTL_RETRY: Duration = Duration::from_secs(600);

/// The shortest password [`Engine::enable_encryption`] and unlock accept.
pub const MIN_PASSWORD_CHARS: usize = 10;

/// The synced setting that records the encryption choice.
const CHOICE_KEY: &str = "encryption_choice";

/// Why a choice dialog's wipe or record was refused: the cloud is no longer
/// what the dialog showed.
const ALREADY_DECIDED: &str =
    "already decided on another Mac: the cloud folder changed since this dialog opened";

/// The ChaCha20-Poly1305 tag at the end of every envelope.
pub(crate) const POLY1305_TAG_LEN: usize = 16;

/// Files larger than this are not loaded into the webview. A conflict side
/// over it is held by its size only and resolves as binary.
pub const MAX_PREVIEW_BYTES: u64 = 2 * 1024 * 1024;

/// The `_keys/` sequence number of an epoch's first wrap.
const FIRST_WRAP_SEQ: u64 = 1;

/// Where one tracked root stands after a cycle.
///
/// `Checking`, `Pending` and `Retrying` are not errors. `Checking` is the
/// placeholder a listing shows before a cycle reports the root. `Pending` is
/// a linked root whose staging has no `main` yet because no bundle is readable
/// in the cloud. `Retrying` is an apply that raced a live edit, retried on the
/// next cycle with its journal intact.
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "kind", content = "detail")]
pub enum RootStatus {
    Synced,
    Conflicts(usize),
    Checking,
    Pending,
    Retrying,
    RootMissing,
    GitMissing,
    Error(String),
}

/// One conflict sibling, ready to display.
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ConflictView {
    pub live: PathBuf,
    pub sibling: PathBuf,
    pub loser_id8: String,
    /// From `devices/<id>/device.json`; the id8 itself when unknown.
    pub loser_name: String,
    pub loser_is_me: bool,
}

/// One side of a resolution, pinned by the blob the UI actually showed.
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SiblingView {
    pub path: PathBuf,
    pub blob: String,
    pub bytes: Vec<u8>,
    /// `Some(size)` when the side is over [`MAX_PREVIEW_BYTES`]: `bytes` is
    /// then empty, and the side resolves from `blob`, as binary.
    pub too_large: Option<u64>,
    pub loser_id8: String,
    pub loser_name: String,
}

/// Everything a resolver window displayed, exactly as it was displayed.
///
/// [`Engine::resolve_conflict`] re-reads all of it and refuses to touch
/// anything if a single version moved; that is the whole point of the type.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ResolutionSnapshot {
    pub slug: String,
    /// Staging-relative logical path of the live file.
    pub live: PathBuf,
    pub head: String,
    pub live_blob: String,
    pub live_executable: Option<bool>,
    pub live_bytes: Vec<u8>,
    /// As [`SiblingView::too_large`], for the live side.
    pub live_too_large: Option<u64>,
    /// What the real root holds, or `None` when the file is absent there.
    pub root: Option<FileState>,
    pub siblings: Vec<SiblingView>,
}

/// One explicit include-list entry, for management (missing/empty included).
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
#[serde(rename_all = "camelCase")]
pub struct EntryView {
    pub key: String,
    pub kind: EntryKind,
    /// Other explicit tracked keys that still cover this path.
    pub covering: Vec<String>,
}

/// File versus directory, taken from the trailing `/` on the key.
#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum EntryKind {
    File,
    Directory,
}

/// One live or staged file as the tree lists it. Folder sizes are summed
/// later in the frontend from this file list.
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
pub struct TrackedFile {
    pub rel: String,
    pub bytes: u64,
    pub state: FileSync,
    pub sensitivity: Option<Sensitivity>,
}

/// Whether a listed file is on disk and within the per-file limit.
#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileSync {
    Synced,
    TooLarge,
    Pending,
    /// An incoming change waits in the held ledger (see `Repo::held`): the
    /// live file keeps its old bytes until the unlock pass applies it.
    Held,
}

/// File count and byte total of [`Engine::tracked_files`]'s list, without
/// building it. Mirrors `TrackedStats` in `src/lib/roots.ts`.
#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct TrackedStats {
    pub files: usize,
    pub bytes: u64,
}

/// What [`Engine::tracked_plan`] read under the home lock. Running it walks
/// the live root and reads the staging index without the engine.
pub struct TrackedPlan {
    live_path: PathBuf,
    git: Git,
    entries: project::EntryList,
    ignore: String,
    guard: Option<mirror::ReincludeGuard>,
    limits: Limits,
    held: BTreeMap<PathBuf, repo::HeldEntry>,
    matcher: Arc<SensitiveMatcher>,
}

impl TrackedPlan {
    /// Root-relative files, sorted by `rel` (see [`Engine::tracked_files`]).
    pub fn files(&self) -> Result<Vec<TrackedFile>> {
        let (live, staged) = self.walk()?;
        let mut by_rel = BTreeMap::new();
        for (rel, bytes, too_large) in live {
            let state = if too_large {
                FileSync::TooLarge
            } else {
                FileSync::Synced
            };
            by_rel.insert(
                rel.clone(),
                TrackedFile {
                    sensitivity: self.matcher.classify(Path::new(&rel)),
                    rel,
                    bytes,
                    state,
                },
            );
        }
        for rel in staged {
            by_rel.entry(rel.clone()).or_insert(TrackedFile {
                sensitivity: self.matcher.classify(Path::new(&rel)),
                rel,
                bytes: 0,
                state: FileSync::Pending,
            });
        }
        for (rel, e) in &self.held {
            let Some(file) = rel
                .to_str()
                .and_then(|_| by_rel.get_mut(&crate::portable::git_rel(rel)))
            else {
                continue;
            };
            if !e.superseded && file.state != FileSync::TooLarge {
                file.state = FileSync::Held;
            }
        }
        Ok(by_rel.into_values().collect())
    }

    /// Count and byte total of [`TrackedPlan::files`]: a staged path with no
    /// live file counts with 0 bytes, as it lists `Pending` there.
    pub fn stats(&self) -> Result<TrackedStats> {
        let (live, staged) = self.walk()?;
        let bytes = live.iter().map(|(_, bytes, _)| bytes).sum();
        let live: BTreeSet<String> = live.into_iter().map(|(rel, _, _)| rel).collect();
        let pending = staged.iter().filter(|rel| !live.contains(*rel)).count();
        Ok(TrackedStats {
            files: live.len() + pending,
            bytes,
        })
    }

    /// Live include-list files as (`rel`, bytes, too large), from the same
    /// walk as `mirror::walk` (none when the root is missing), and the staged
    /// include-list paths. Both leave out internals.
    fn walk(&self) -> Result<(Vec<(String, u64, bool)>, Vec<String>)> {
        #[cfg(not(any(windows, target_os = "macos")))]
        let staged: Vec<String> = self
            .git
            .ok(&["ls-files", "-z"])?
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
        // Windows and macOS: a name this computer cannot hold (the set `cannot_exist`
        // reports: case collisions and non-UTF-8 names included, so judged
        // on git's raw bytes) is a notice line, never a file left `Pending`.
        #[cfg(any(windows, target_os = "macos"))]
        let staged: Vec<String> = {
            let out = self.git.run(&["ls-files", "-z"])?;
            if !out.status.success() {
                bail!(
                    "git ls-files failed ({}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            let raw: Vec<&[u8]> = out
                .stdout
                .split(|b| *b == 0)
                .filter(|n| !n.is_empty())
                .collect();
            let unheld = crate::portable::Excluded::here(&self.git.repo, raw.iter().copied());
            raw.into_iter()
                .filter(|n| unheld.issue(n).is_none())
                .map(|n| String::from_utf8_lossy(n).into_owned())
                .collect()
        };
        let staged: Vec<String> = staged
            .into_iter()
            .filter(|s| !is_internal(s))
            .filter(|s| crate::portable::rel_path(s).is_ok_and(|p| self.entries.contains_rel(&p)))
            .collect();
        let mut live = Vec::new();
        if root_present(&self.live_path) {
            for (rel, bytes, too_large) in mirror::list_live(
                &self.live_path,
                &self.entries,
                &self.ignore,
                self.limits,
                self.guard.as_ref(),
            )? {
                let rel = crate::portable::git_rel(&rel);
                if !is_internal(&rel) {
                    live.push((rel, bytes, too_large));
                }
            }
        }
        Ok((live, staged))
    }
}

/// What [`Engine::add_root`] seeded, plus files the first mirror skipped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddRootReport {
    pub slug: String,
    pub skipped_folders: Vec<project::Skipped>,
    pub skipped_too_large: Vec<(PathBuf, u64)>,
}

/// A new root whose staging repo exists, but whose pattern files are not
/// copied yet. [`AddSeed::materialize`] does that walk without the engine
/// mutex or the home lock; [`Engine::complete_add_root`] registers it after.
pub struct AddSeed {
    pub slug: String,
    path: PathBuf,
    patterns: Vec<String>,
    ignore: String,
    limits: Limits,
    display_name: String,
    is_agent: bool,
    home: PathBuf,
    home_dir: PathBuf,
    device_name: String,
    device_id: String,
    cloud_base: PathBuf,
    /// The gate of the `Cloud` the add started from: the engine's own, or a
    /// wipe or rejoin re-add permit. Never a fresh open one.
    cloud_gate: CloudGate,
    /// The codec parts, so the seed seals before its first commit: the
    /// joined epoch's recipient, the user's sensitive patterns, the identity.
    recipient: Option<Recipient>,
    sensitive: Arc<SensitiveMatcher>,
    identity: IdentityHandle,
    /// A wipe's re-add or a rejoin's seed: the root's own lists, seeded in
    /// place of `patterns`.
    carried: Option<Carried>,
    /// Exclusive lock held until drop so another process cannot archive this
    /// staging repo while [`AddSeed::materialize`] copies pattern matches.
    _reservation: File,
}

/// A root's committed include-list, never-list and own ignore list, read
/// by a wipe before it deletes the staging repo and re-seeded in place of
/// the defaults: they are the user's choices, not cloud data.
#[derive(Clone, Debug)]
struct Carried {
    project: project::ProjectFile,
    /// `.dotloreignore`; `None` when absent (the default never-list).
    ignore: Option<String>,
    project_ignore: String,
}

impl Carried {
    /// `staging`'s lists, or `None` when it has no `.dotloreproject` (no
    /// staging repo, or a linked root whose history has not arrived).
    fn read(staging: &Path) -> Result<Option<Carried>> {
        if !staging.join(project::PROJECT_FILE).is_file() {
            return Ok(None);
        }
        let text = |name: &str| -> Result<Option<String>> {
            let path = staging.join(name);
            match fs::read_to_string(&path) {
                Ok(text) => Ok(Some(text)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
            }
        };
        Ok(Some(Carried {
            project: project::read(staging)?,
            ignore: text(project::IGNORE_FILE)?,
            project_ignore: text(project::PROJECT_IGNORE_FILE)?.unwrap_or_default(),
        }))
    }
}

/// First step of [`Engine::add_root`]. `Done` already linked an existing slug.
pub enum AddRootStart {
    Done(AddRootReport),
    Seed(AddSeed),
}

impl AddSeed {
    /// Walk include-list patterns, copy matches into staging, and publish.
    /// Does not register the root and does not take the home lock.
    pub fn materialize(&self) -> Result<AddRootReport> {
        let (file, skipped_folders) = match &self.carried {
            Some(c) => (c.project.clone(), Vec::new()),
            None => project::seed(&self.path, &self.patterns, &self.ignore, self.limits)?,
        };
        let mut repo = Repo::open(
            &self.home,
            &self.slug,
            &self.path,
            &self.device_name,
            &self.device_id,
        )?;
        repo.limits = self.limits;
        repo.set_codec(mirror::Codec::new(
            self.recipient,
            self.identity.clone(),
            self.sensitive.clone(),
            &repo.staging,
        ));
        project::write(&repo.staging, &file)?;
        fs::write(repo.staging.join(project::IGNORE_FILE), &self.ignore)?;
        if let Some(c) = self
            .carried
            .as_ref()
            .filter(|c| !c.project_ignore.is_empty())
        {
            fs::write(
                repo.staging.join(project::PROJECT_IGNORE_FILE),
                &c.project_ignore,
            )?;
        }
        // `cloud_base` is already the cloud root (`<provider>/dotlore` or its
        // joined epoch directory). `cloud_at` would append another segment.
        let cloud = Cloud::new(self.cloud_base.clone(), self.cloud_gate.clone());
        cloud.write_manifest_once(&Manifest {
            slug: self.slug.clone(),
            display_name: self.display_name.clone(),
            is_agent: self.is_agent,
        })?;
        cloud.write_device_name(&self.slug, &self.device_id, &self.device_name)?;
        let (_, report) = repo.commit_local(true, &self.home_dir)?;
        repo.publish(&cloud)?;
        Ok(AddRootReport {
            slug: self.slug.clone(),
            skipped_folders,
            skipped_too_large: report.skipped_too_large,
        })
    }
}

impl fmt::Display for AddRootReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.slug)
    }
}

impl PartialEq<str> for AddRootReport {
    fn eq(&self, other: &str) -> bool {
        self.slug == other
    }
}

impl PartialEq<&str> for AddRootReport {
    fn eq(&self, other: &&str) -> bool {
        self.slug == *other
    }
}

/// What [`Engine::import_installed_agents`] added, and the homes it could not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportAgentsReport {
    pub added: Vec<String>,
    pub failed: Vec<(PathBuf, String)>,
}

/// What [`Engine::wipe_cloud_data`] re-added, and the slugs it could not.
#[derive(Debug)]
pub struct WipeReport {
    pub readded: Vec<String>,
    pub failed: Vec<(String, String)>,
    /// False only when [`Engine::enable_encryption`] could not write the key
    /// wrap into the new epoch's `_keys/`: the key is then only on this Mac
    /// and no other device can unlock yet. True for every other wipe.
    pub key_wrap_published: bool,
}

/// The cloud state a choice dialog showed: the joined epoch id (`None` on a
/// never-wiped cloud) and the synced `encryption_choice` (`None` =
/// undecided). A wipe carrying it is refused when the cloud has moved on.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Seen {
    pub epoch_id: Option<String>,
    pub choice: Option<String>,
}

/// What [`Engine::encryption_status`] reads from `Config` and the cloud.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncryptionInfo {
    /// The joined epoch is format 2 with a valid recipient.
    pub enabled: bool,
    /// The synced `encryption_choice`, `None` while undecided.
    pub choice: Option<String>,
    /// A rejoin is pending for this cloud folder.
    pub joining: bool,
    /// The cloud's settings were fully merged since the provider or the
    /// joined epoch last changed, and the write gate is open.
    pub settings_merged: bool,
    /// The cloud root holds data another device published.
    pub cloud_has_peer_data: bool,
    /// The joined epoch id, `None` on a never-wiped cloud.
    pub epoch_id: Option<String>,
    /// The device name that created the joined format-2 epoch.
    pub enabled_by: Option<String>,
    /// `<home>/key-wrap.json` holds a wrap for the joined epoch.
    pub key_cached: bool,
    /// Names of the other devices whose build may not join an encrypted
    /// epoch: no support marker in the cloud root, or, when joined to an
    /// epoch, still writing the legacy layout after it was created.
    pub outdated_devices: Vec<String>,
    /// The re-key / downgrade notice, until dismissed (`Config`).
    pub notice: Option<String>,
    /// A newer epoch this Mac waits to approve before it rejoins.
    pub pending_change: Option<PendingChange>,
    /// Who the waiting epoch claims made it, and when; set only with
    /// `pending_change`. Untrusted cloud input: shown as a claim, never
    /// used to decide trust.
    pub pending_from: Option<PendingFrom>,
}

/// The waiting epoch's own claim about where it comes from (R1): the
/// device name its `created_by` resolves to (`None` when no device of that
/// id is known) and its `created_at` (`None` when unset). Never trusted.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct PendingFrom {
    pub name: Option<String>,
    pub created_at: Option<u64>,
    /// `created_by` is this Mac's own id, which never waits for its own
    /// change: display only, so the UI can call the claim false.
    #[serde(rename = "claimsThisMac")]
    pub claims_this_mac: bool,
}

/// What a pending rejoin would change against this Mac's trusted recipient
/// for the cloud folder: it waits for [`Engine::approve_rekey`] or
/// [`Engine::confirm_downgrade`] and syncs nothing meanwhile.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PendingChange {
    /// The newer epoch is sealed to a key this Mac does not trust.
    Rekey,
    /// The newer epoch is plain while this Mac trusts a key.
    Downgrade,
}

impl PendingChange {
    /// The epoch error every root reports while the change waits.
    fn message(self) -> &'static str {
        #[cfg(target_os = "macos")]
        const REKEY: &str = "Another Mac changed the encryption password. \
                             Enter the new password on this Mac to keep syncing.";
        #[cfg(windows)]
        const REKEY: &str = "Another PC changed the encryption password. \
                             Enter the new password on this PC to keep syncing.";
        #[cfg(target_os = "linux")]
        const REKEY: &str = "Another computer changed the encryption password. \
                             Enter the new password on this computer to keep syncing.";
        #[cfg(target_os = "macos")]
        const DOWNGRADE: &str = "Another Mac turned encryption off. \
                                 Confirm on this Mac to keep syncing without encryption.";
        #[cfg(windows)]
        const DOWNGRADE: &str = "Another PC turned encryption off. \
                                 Confirm on this PC to keep syncing without encryption.";
        #[cfg(target_os = "linux")]
        const DOWNGRADE: &str = "Another computer turned encryption off. \
                                 Confirm on this computer to keep syncing without encryption.";
        match self {
            PendingChange::Rekey => REKEY,
            PendingChange::Downgrade => DOWNGRADE,
        }
    }
}

/// Preview of a path the user may add. `bytes` excludes ignored, unsafe,
/// and over-file-limit content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedEntry {
    pub kind: EntryKind,
    pub bytes: u64,
    pub folder_limit: u64,
    pub confirmation_required: bool,
    pub skipped_too_large: Vec<(PathBuf, u64)>,
    pub sensitivity: Option<Sensitivity>,
    pub secret_descendants: Vec<String>,
    pub secret_descendants_more: bool,
}

/// Result of [`Engine::track_entry`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrackOutcome {
    Done(RootStatus),
    NeedsConfirmation(InspectedEntry),
    ConfirmSensitive { paths: Vec<String>, more: bool },
}

/// Outcome of a save from the resolver.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ResolveOutcome {
    /// Applied to the live root and published. Only this closes the UI.
    Applied(RootStatus),
    /// Something moved between Open and Save; nothing was deleted or written.
    /// Carries the refreshed snapshot so the UI can redisplay.
    Stale(Box<ResolutionSnapshot>),
    /// Nothing finished: either an earlier apply this root still owes, or
    /// this one could not write every path. The next cycle finishes it only
    /// when nothing is blocked — a blocked path comes back as
    /// `RootStatus::Error` on the root, and that message names the remedy.
    /// Never a completed save.
    Pending,
}

/// How [`Engine::restore_from_trash`] treats a live file that differs.
#[derive(Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum RestoreChoice {
    /// Restore only when no live file differs; otherwise report them.
    Ask,
    /// Keep each differing live file in the trash, then overwrite it.
    Replace,
    /// Leave each differing live file alone and write a `.restored` sibling.
    KeepBoth,
}

/// Outcome of [`Engine::restore_from_trash`].
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreResult {
    /// `Ask` only: these live files differ, and nothing was written.
    Existing { rels: Vec<String> },
    Done {
        restored: Vec<RestoredFile>,
        /// The live file already held these bytes.
        unchanged: Vec<String>,
        /// Protected names, symlinks on the path, targets that are not files.
        skipped: Vec<String>,
        /// `KeepBoth` copies outside the include-list, now tracked entries.
        /// Empty when adding them failed; see `track_error`.
        tracked: Vec<String>,
        /// `KeepBoth` copies outside the include-list left untracked because
        /// the copy or its original matches a sensitive pattern, or the user
        /// untracked that path before; the user tracks them explicitly.
        kept_local: Vec<String>,
        /// Adding the copies to the include-list failed after the files were
        /// written; nothing was added.
        track_error: Option<String>,
    },
}

/// One restored file: its rel in the trash pass, and the live rel written
/// (a `.restored` sibling for `KeepBoth`).
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
pub struct RestoredFile {
    pub from: String,
    pub to: String,
}

/// One version of a file in the local staging history, newest first in
/// [`Engine::file_history`].
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
pub struct HistoryVersion {
    pub commit: String,
    /// Committer time, seconds since the epoch.
    pub time: i64,
    pub device_name: String,
    /// The version deleted the file: nothing to preview or restore.
    pub deleted: bool,
    /// Always `None` in a listing: sizing every version would spawn one git
    /// per version. [`Engine::read_history_file`] reports the size.
    pub bytes_len: Option<u64>,
}

/// A tracked file absent from `main`, with the version that deleted it.
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
pub struct DeletedFile {
    pub rel: String,
    pub commit: String,
    pub deleted_at: i64,
    pub device_name: String,
}

/// One version's bytes from [`Engine::read_history_file`]: the size always,
/// the bytes only when they fit the caller's cap.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct HistoryFile {
    pub bytes_len: u64,
    pub bytes: Option<Vec<u8>>,
}

/// One include-list catalog and the lines that apply the next time a folder is added.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PatternCatalog {
    pub id: String,
    pub label: String,
    pub lines: Vec<String>,
}

/// Dropdown order: `projects`, each [`project::AGENT_PATTERNS`] key, then `other`.
fn catalog_ids() -> impl Iterator<Item = &'static str> {
    std::iter::once("projects")
        .chain(project::AGENT_PATTERNS.iter().map(|(id, _)| *id))
        .chain(std::iter::once("other"))
}

fn lines_owned(lines: &[&str]) -> Vec<String> {
    lines.iter().copied().map(str::to_string).collect()
}

/// What a cycle saw besides its status, for the root's change key.
#[derive(Default)]
struct CycleFacts {
    /// The `refs/heads/main` oid: the cycle's own read before capture, then
    /// the one `root_status_at` does at its end. `None` when absent or when
    /// the cycle returned before reading it.
    main: Option<String>,
    skipped_too_large: Vec<(PathBuf, u64)>,
    skipped_symlinks: Vec<PathBuf>,
    evicted: Vec<PathBuf>,
    /// Windows: files the capture could not read because another program
    /// holds them ([`mirror::MirrorReport::in_use`]).
    in_use: Vec<PathBuf>,
    /// The live capture ran and succeeded this cycle.
    captured: bool,
    /// The cycle skipped all git work on its root's clean mark; the fields
    /// above are the mark's.
    skipped: bool,
    /// The skip was a watcher skip: not even the mirror pass ran.
    watch_skipped: bool,
}

/// A root's watcher dirty generation and the all-generation, as the daemon
/// read them right before the root's cycle. Passed only for a root its
/// watcher fully covers; a cycle without one never watcher-skips.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WatchGen {
    pub slug: u64,
    pub all: u64,
}

/// The inputs of a cycle that live outside staging (C6). Any difference
/// from the mark means a full cycle.
#[derive(Clone, PartialEq, Eq, Debug)]
struct SettingsPrint {
    provider_key: String,
    base: PathBuf,
    device_id: String,
    device_name: String,
    /// The live root the mirror pass reads.
    root: PathBuf,
    max_file_mb: u64,
    max_seed_folder_mb: u64,
    sensitive: Vec<String>,
}

/// What the end of a clean daemon cycle saw, so a later cycle that sees the
/// same can skip all git work. In memory only (C8).
#[derive(Clone, Debug)]
struct CleanMark {
    /// Taken after the cycle's last git write and its publish (C3).
    staging: repo::Fingerprint,
    settings: SettingsPrint,
    /// All sorted: the mirror walk pushes them in no fixed order (C5).
    skipped_too_large: Vec<(PathBuf, u64)>,
    skipped_symlinks: Vec<PathBuf>,
    evicted: Vec<PathBuf>,
    /// The slug's whole [`Cloud::bundle_listing`] (C9), taken after the
    /// publish. A superset of this device's own presence: with no own bundle
    /// yet, `publish` decides on the peers' bundles, so they count too.
    listing: cloud::Listing,
    /// Synced or Conflicts, re-emitted as is by a skipped cycle.
    status: RootStatus,
    /// The `main` oid the change key hashed, re-used by a skipped cycle.
    main: Option<String>,
    /// The root's last cycle was a skip. Not compared by [`can_skip`].
    skipped: bool,
    /// That skip was a watcher skip. Not compared either.
    watch_skipped: bool,
    /// The generations read before the last cycle that ended clean, `None`
    /// when the watcher did not cover it or a peer bundle or stub was still
    /// unconsumed (C1, C2). Overwritten by every such cycle.
    watch: Option<WatchGen>,
}

/// What a cycle sees after its mirror pass, for [`can_skip`].
#[derive(Clone, Debug)]
struct Observed {
    /// Taken after the mirror pass.
    staging: repo::Fingerprint,
    settings: SettingsPrint,
    /// The mirror pass's report; all lists sorted.
    changed: bool,
    skipped_too_large: Vec<(PathBuf, u64)>,
    skipped_symlinks: Vec<PathBuf>,
    evicted: Vec<PathBuf>,
    listing: cloud::Listing,
    /// [`Repo::consumed_covers`] on the full listing: C1 and C2 at once,
    /// since it counts other-device stubs as bundles.
    consumed_covers: bool,
    has_journal: bool,
}

/// Whether a cycle may skip all git and brctl work. No I/O. A missing mark,
/// or any doubt, is a full cycle.
fn can_skip(mark: Option<&CleanMark>, seen: &Observed) -> bool {
    let Some(mark) = mark else {
        return false;
    };
    // C7: no journal, and the mark is from a clean cycle.
    !seen.has_journal
        && matches!(mark.status, RootStatus::Synced | RootStatus::Conflicts(_))
        // C1, C2: every other-device bundle, stubs included, is consumed.
        && seen.consumed_covers
        // C3
        && seen.staging == mark.staging
        // C5
        && !seen.changed
        && seen.skipped_too_large == mark.skipped_too_large
        && seen.skipped_symlinks == mark.skipped_symlinks
        && seen.evicted == mark.evicted
        // C6
        && seen.settings == mark.settings
        // C9: the cloud listing is unchanged and still has the manifest, so
        // the skipped `has_bundles` self-heal (C4) and publish would both
        // have had nothing to do.
        && seen.listing == mark.listing
        && seen.listing.manifest
}

/// Whether a cycle may skip its root whole: no mirror pass, no listing, no
/// git. Only when the watcher covered the root and saw nothing since the
/// mark's clean cycle, and staging and the settings are still the mark's,
/// which catches a write behind the watcher's back (another process,
/// `migrate_root`). The caller has already found no journal. No I/O.
fn can_watch_skip(
    mark: &CleanMark,
    watch: Option<WatchGen>,
    staging: &repo::Fingerprint,
    settings: &SettingsPrint,
) -> bool {
    watch.is_some()
        && mark.watch == watch
        && matches!(mark.status, RootStatus::Synced | RootStatus::Conflicts(_))
        && mark.staging == *staging
        && mark.settings == *settings
}

/// Fill `facts` from `mark` for a skipped cycle, so its change key comes out
/// bit-identical, and return the status it re-emits.
fn skip_on(mark: &CleanMark, facts: &mut CycleFacts) -> RootStatus {
    facts.main = mark.main.clone();
    facts.skipped_too_large = mark.skipped_too_large.clone();
    facts.skipped_symlinks = mark.skipped_symlinks.clone();
    facts.evicted = mark.evicted.clone();
    facts.captured = true;
    facts.skipped = true;
    mark.status.clone()
}

/// The sync engine for one state directory.
pub struct Engine {
    pub home: PathBuf,
    pub home_dir: PathBuf,
    pub cfg: Config,
    pub cloud: Cloud,
    /// Slugs reserved by [`Engine::begin_add_root`] until register or cancel.
    /// In memory only, so a second add cannot archive the staging repo while
    /// pattern seeding runs without the home lock.
    pending_adds: Vec<(String, PathBuf)>,
    /// Set when a cycle's apply wrote trash copies; the next `settle` takes
    /// it and prunes the trash to its cap under the lock it already holds.
    trash_written: AtomicBool,
    /// Per-slug change key, set after every cycle of that slug: an opaque
    /// hash of what the UI shows for the root (see [`Engine::change_key`]).
    /// In memory only. Not `Config::root_revs`, the builtin migration rev.
    change_keys: std::collections::HashMap<String, String>,
    /// Bumped and mixed into the key of a root whose cycle ended before the
    /// live capture with a non-synced status, so its key moves every cycle.
    stuck_cycles: u64,
    /// Per-slug clean mark of the idle skip. In memory only: set at the end
    /// of a clean [`Engine::sync_root`] / [`Engine::sync_all`] cycle and
    /// dropped by every other cycle, an error, a remove,
    /// [`Engine::clear_marks`] and [`Engine::clear_mark`].
    /// [`Engine::clear_watch`] drops only its watcher pair.
    marks: std::collections::HashMap<String, CleanMark>,
    /// Per-slug stat cache of the daemon's mirror pass, with the C6 print it
    /// was filled under. In memory only: used and kept by every
    /// [`Engine::sync_root`] / [`Engine::sync_all`] cycle, errors included
    /// (each entry is checked against both files' stat). Dropped by
    /// [`Engine::clear_marks`], [`Engine::clear_mark`], a remove, a recover,
    /// a wipe, any other cycle of the slug, and when the print differs.
    stat_caches: std::collections::HashMap<String, (SettingsPrint, mirror::StatCache)>,
    /// When `brctl download` was last asked for each evicted live file, by
    /// `(slug, rel)`; see [`Engine::ask_icloud`]. In memory only. A `Mutex`
    /// because the cycle holds `&self`, as with `trash_written`.
    icloud_asks: Mutex<std::collections::HashMap<(String, PathBuf), Instant>>,
    /// Set by [`Engine::evaluate_epoch_locked`] when a readable `epoch.json`
    /// has a format this build does not know: every root reports it.
    epoch_error: Option<String>,
    /// Set by [`Engine::evaluate_epoch_locked`] when the joined epoch's
    /// `epoch.json` is gone and its grace has run out:
    /// [`Engine::ensure_epoch`] recreates it from these original values.
    recover_epoch: Option<EpochRef>,
    /// Set by a cycle that refused because this device's own bundles are
    /// gone; [`Engine::run_cycle_from`] persists the folder's grace start.
    grace_wanted: AtomicBool,
    /// The unlocked identity, shared with the session so unlocking never
    /// waits on the engine. Dropped by [`Engine::set_cloud_root`] whenever
    /// the joined epoch's recipient is not its public key.
    identity: IdentityHandle,
    /// The highest `epoch.json` format this build joins (decision table
    /// row 2). Not what a wipe writes.
    supported_format: u32,
    /// The Argon2 cost [`Engine::enable_encryption`] wraps a new key with.
    kdf_params: KdfParams,
    /// Per-slug held paths the last unlock pass left waiting, each with its
    /// reason (sealed to another key, evicted to iCloud, ...). In memory
    /// only; see [`Engine::held_reasons`].
    held_waiting: Mutex<std::collections::HashMap<String, Vec<(PathBuf, String)>>>,
    /// Per-slug report lines, "`<rel>`: cannot exist on this computer
    /// (`<reason>`)", for the tree names and live files this computer
    /// cannot hold (Windows and macOS). In memory only; see [`Engine::cannot_exist`].
    cannot_exist: Mutex<std::collections::HashMap<String, Vec<String>>>,
    /// Per-slug report lines for the peer bundles a cycle held because git
    /// cannot take a name in them here (Windows and macOS), "`<rel>`: cannot exist on
    /// this computer (`<reason>`), changes from `<device>` wait until it is
    /// renamed". In memory only; reported with [`Engine::cannot_exist`].
    held_bundles: Mutex<std::collections::HashMap<String, Vec<String>>>,
    /// Set by [`Engine::sync_settings_locked`] when it imported with the
    /// gate open and no peer's newest settings file was an iCloud stub.
    /// In memory only; reset by [`Engine::set_cloud_root`] when the cloud
    /// folder or the joined epoch changes.
    settings_merged: bool,
    /// `(top provider key, joined epoch id)` the `cloud` field was last set
    /// for, so [`Engine::set_cloud_root`] sees a change.
    cloud_scope: Option<(String, Option<String>)>,
    /// Per-slug memo of [`Engine::own_data_gone`]. In memory only; a `Mutex`
    /// because the cycle holds `&self`.
    own_data: Mutex<std::collections::HashMap<String, OwnDataMemo>>,
    /// The last [`Engine::sensitive_matcher`], keyed by the configured
    /// pattern list it was built from. A `Mutex` because the cycle holds
    /// `&self`.
    matcher: Mutex<Option<(Option<Vec<String>>, Arc<SensitiveMatcher>)>>,
    /// Per slug, the inputs under which [`Engine::migrate_root`] last
    /// refused every builtin addition it checked. In memory only.
    refused: std::collections::HashMap<String, RefusedKey>,
    /// [`Engine::pending_from`]'s name lookup for another Mac's id, keyed by
    /// the waiting epoch id, with when it was looked up. In memory only.
    pending_from_names: Option<(String, Option<String>, std::time::Instant)>,
}

/// How long [`Engine::pending_from`] keeps an unresolved name before it scans
/// the waiting epoch's device folders again.
const PENDING_NAME_RETRY: std::time::Duration = std::time::Duration::from_secs(60);

/// What a [`Engine::migrate_root`] refusal was decided from: the candidate
/// lines, the stat of each one's live path (an entry added to or removed
/// from the folder moves it), the ignore text, the limits and the sensitive
/// list, plus the staging fingerprint, so any staging change checks again.
/// A change deeper in a refused folder alone is seen only then (or after a
/// restart). Read before the checks run, so a change during them moves the
/// next key.
#[derive(PartialEq, Eq)]
struct RefusedKey {
    staging: repo::Fingerprint,
    patterns: Vec<String>,
    live: Vec<Option<DirStat>>,
    ignore: String,
    limits: (u64, u64),
    sensitive: Option<Vec<String>>,
}

/// What [`Engine::own_data_gone`] found for one slug, each part filled when
/// first needed.
#[derive(Default)]
struct OwnDataMemo {
    /// This device's bundle directory, its [`DirStat`] (`None`: absent) and
    /// what `has_bundles` answered for it.
    own: Option<(PathBuf, Option<DirStat>, bool)>,
    /// What `published` and `lost` are valid for.
    key: Option<OwnDataKey>,
    /// [`Repo::published_to`].
    published: Option<bool>,
    /// [`Repo::own_data_lost`].
    lost: Option<bool>,
}

/// A directory as `has_bundles` reads it (symlinks followed). Adding,
/// removing or renaming an entry moves its mtime and ctime; a directory
/// made again moves them too.
#[derive(PartialEq, Eq, Clone, Copy)]
struct DirStat {
    dev: u64,
    ino: u128,
    mtime_ns: i128,
    ctime_ns: i128,
}

/// The [`DirStat`] of `dir`, `None` when it does not exist. Any other
/// failure is an error, so the caller reads the directory instead.
#[cfg(unix)]
fn dir_stat(dir: &Path) -> std::io::Result<Option<DirStat>> {
    use std::os::unix::fs::MetadataExt;
    let m = match fs::metadata(dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let ns = |s: i64, n: i64| i128::from(s) * 1_000_000_000 + i128::from(n);
    Ok(Some(DirStat {
        dev: m.dev(),
        ino: u128::from(m.ino()),
        mtime_ns: ns(m.mtime(), m.mtime_nsec()),
        ctime_ns: ns(m.ctime(), m.ctime_nsec()),
    }))
}

/// Windows: read from the handle of `dir` itself ([`crate::nofollow::path_stat`]).
/// A link, a cloud placeholder or a volume without change times is an
/// error, so the caller reads the directory instead.
#[cfg(windows)]
fn dir_stat(dir: &Path) -> std::io::Result<Option<DirStat>> {
    let s = match crate::nofollow::path_stat(dir) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(Some(DirStat {
        dev: s.volume,
        ino: s.id,
        mtime_ns: s.mtime_ns,
        ctime_ns: s.ctime_ns,
    }))
}

/// What the published / `sent` fallback reads, from stats and directory
/// entries alone: the cloud folder, the staging repo's
/// [`repo::own_data_print`] (delivery state, `main`, `sent`) and the slug's
/// sorted bundle names of every device (`cloud_carries` asks about peers
/// too). Read before the check runs, so a change during it moves the next
/// key.
#[derive(PartialEq, Eq)]
struct OwnDataKey {
    base: PathBuf,
    staging: repo::Fingerprint,
    bundles: Vec<cloud::ListedBundle>,
}

impl Engine {
    /// Requires a configured provider folder; use [`configure_provider`]
    /// first on a fresh install.
    pub fn new(home: &Path, home_dir: &Path, cfg: Config) -> Result<Engine> {
        Engine::assemble(home, home_dir, cfg)
    }

    /// An engine on `cfg`'s cloud root. Its write gate starts closed: the
    /// first [`Engine::reload`] (every entry point) evaluates it.
    fn assemble(home: &Path, home_dir: &Path, cfg: Config) -> Result<Engine> {
        let gate = CloudGate::default();
        gate.set_open(false);
        let mut e = Engine {
            home: home.to_path_buf(),
            home_dir: home_dir.to_path_buf(),
            cloud: Cloud::new(PathBuf::new(), gate),
            cfg,
            pending_adds: Vec::new(),
            trash_written: AtomicBool::new(false),
            change_keys: std::collections::HashMap::new(),
            stuck_cycles: 0,
            marks: std::collections::HashMap::new(),
            stat_caches: std::collections::HashMap::new(),
            icloud_asks: Mutex::new(std::collections::HashMap::new()),
            epoch_error: None,
            recover_epoch: None,
            grace_wanted: AtomicBool::new(false),
            identity: IdentityHandle::default(),
            supported_format: cloud::EPOCH_FORMAT_ENCRYPTED,
            kdf_params: KdfParams::DEFAULT,
            held_waiting: Mutex::new(std::collections::HashMap::new()),
            cannot_exist: Mutex::new(std::collections::HashMap::new()),
            held_bundles: Mutex::new(std::collections::HashMap::new()),
            settings_merged: false,
            cloud_scope: None,
            own_data: Mutex::new(std::collections::HashMap::new()),
            matcher: Mutex::new(None),
            refused: std::collections::HashMap::new(),
            pending_from_names: None,
        };
        e.set_cloud_root()?;
        Ok(e)
    }

    /// Share `handle` as this engine's identity (the session's, so unlock
    /// and lock reach it without the engine mutex). A loaded identity that
    /// is not the joined epoch's key is dropped at once.
    pub fn set_identity_handle(&mut self, handle: IdentityHandle) {
        self.identity = handle;
        self.drop_foreign_identity();
    }

    /// The highest epoch format this engine joins.
    pub fn set_supported_format(&mut self, format: u32) {
        self.supported_format = format;
    }

    /// The Argon2 cost of the key wraps this engine writes.
    pub fn set_kdf_params(&mut self, params: KdfParams) {
        self.kdf_params = params;
    }

    /// Unlock: install the joined epoch's key, unwrapped with `password`.
    /// See [`unlock_identity`].
    pub fn unlock(&self, password: &str) -> Result<()> {
        unlock_identity(&self.home, &self.identity, password)
    }

    /// Approve the pending re-key (R1) with the new epoch's `password`:
    /// open the newest key wrap in that epoch's own `_keys/`, then trust its
    /// recipient, run the rejoin and install the key as an unlock does. A
    /// wrong password changes nothing.
    pub fn approve_rekey(&mut self, password: &str) -> Result<()> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let (top, key, target) = self.waiting_change(PendingChange::Rekey)?;
        let wrap = pending_wrap(&top, &target)?;
        let identity = wrap.open(password)?;
        let previous = self
            .cfg
            .trusted_recipients
            .insert(key.clone(), wrap.recipient.to_hex());
        self.restart_rejoin_grace(&key);
        self.save(&g)?;
        if let Err(e) = self.rejoin_locked(&g, &top, &key) {
            // Not joined: no trust in the new key may outlive the failure.
            // Read the config back first, so the rollback keeps whatever the
            // failed rejoin saved.
            let rollback = Config::load(&self.home).and_then(|cfg| {
                self.cfg = cfg;
                if self.cfg.joined_epoch.get(&key) == Some(&target) {
                    return Ok(());
                }
                match previous {
                    Some(r) => self.cfg.trusted_recipients.insert(key.clone(), r),
                    None => self.cfg.trusted_recipients.remove(&key),
                };
                self.save(&g)
            });
            if let Err(undo) = rollback {
                bail!("{e:#} and could not restore the previous trusted key: {undo:#}");
            }
            return Err(e);
        }
        self.reload(&g)?;
        if self.cfg.joined_epoch.get(&key) == Some(&target) {
            *self
                .identity
                .write()
                .unwrap_or_else(PoisonError::into_inner) = Some(identity);
            let id = target.id.as_str();
            if let Err(e) = config::save_cached_wrap(&self.home, id, &wrap.to_cached(), Some(id)) {
                eprintln!("dotlore: caching the key wrap: {e:#}");
            }
        }
        Ok(())
    }

    /// Confirm the pending downgrade (R1): forget the trusted recipient of
    /// this cloud folder and run the rejoin into the plain epoch.
    pub fn confirm_downgrade(&mut self) -> Result<()> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let (top, key, _) = self.waiting_change(PendingChange::Downgrade)?;
        self.cfg.trusted_recipients.remove(&key);
        self.restart_rejoin_grace(&key);
        self.save(&g)?;
        // No reload before the join: it would seed the trust back from the
        // still-joined (or carried) encrypted epoch.
        self.rejoin_locked(&g, &top, &key)?;
        self.reload(&g)
    }

    /// An approval may come long after the pending epoch was first read:
    /// the rejoin's download grace starts at the approval, so the manifests
    /// and bundles it waits for (never asked for while it was held) get it.
    fn restart_rejoin_grace(&mut self, key: &str) {
        if let Some(p) = self.cfg.rejoin_pending.get_mut(key) {
            p.first_read_at = unix_now();
        }
    }

    /// The cloud top, its key and the pending epoch when `want` is the only
    /// thing that holds the rejoin back (after a reload).
    fn waiting_change(&self, want: PendingChange) -> Result<(CloudTop, String, EpochRef)> {
        let (_, top) = self.provider_top()?;
        let key = top_key(&top.base);
        let waiting = self.pending_change(&key) == Some(want)
            && self.epoch_error.as_deref() == Some(want.message());
        let target = match self.cfg.rejoin_pending.get(&key) {
            Some(p) if waiting => p.epoch.clone(),
            _ => match want {
                PendingChange::Rekey => bail!("no new encryption password is waiting"),
                PendingChange::Downgrade => bail!("no encryption downgrade is waiting"),
            },
        };
        if !self.pending_adds.is_empty() {
            bail!("an add is in progress");
        }
        if !matches!(top.read_epoch(&target.id), EpochRead::Present(_)) {
            bail!("the new epoch is still downloading; try again shortly");
        }
        Ok((top, key, target))
    }

    /// What the pending rejoin of `key` would change against this Mac's
    /// trusted recipient there (R1), from `cfg` alone. `None` with no
    /// trusted recipient (never encrypted here), once the rejoin joined its
    /// target, or when the target is sealed to the trusted key. A recipient
    /// that does not parse counts as a re-key.
    fn pending_change(&self, key: &str) -> Option<PendingChange> {
        let p = self.cfg.rejoin_pending.get(key)?;
        let trusted = self.cfg.trusted_recipients.get(key)?;
        if self.cfg.joined_epoch.get(key) == Some(&p.epoch) {
            return None;
        }
        if p.epoch.format != cloud::EPOCH_FORMAT_ENCRYPTED {
            return Some(PendingChange::Downgrade);
        }
        let parse = |hex: &str| Recipient::parse(hex).ok();
        match (p.epoch.recipient.as_deref().and_then(parse), parse(trusted)) {
            (Some(to), Some(t)) if to == t => None,
            _ => Some(PendingChange::Rekey),
        }
    }

    /// Lock: forget the key.
    pub fn lock(&self) {
        *self
            .identity
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    // --- public entry points ----------------------------------------------

    /// Start tracking `path`, or link to it when the cloud already knows the
    /// slug. Surfaces seed-folder skips and files over the per-file limit.
    ///
    /// Pattern seeding and the first copy run without the home lock so the
    /// rest of the app can keep reading other roots. The lock is taken again
    /// only to register. Those takes are sequential, not nested.
    pub fn add_root(&mut self, path: &Path, slug: Option<&str>) -> Result<AddRootReport> {
        self.add_root_with(path, slug, None, None)
    }

    /// [`Engine::add_root`], writing through `permit` (a wipe's re-add
    /// permit on the joined epoch directory) instead of the engine's cloud,
    /// and seeding `carried` (a wipe's) in place of the default patterns.
    fn add_root_with(
        &mut self,
        path: &Path,
        slug: Option<&str>,
        permit: Option<&Cloud>,
        carried: Option<Carried>,
    ) -> Result<AddRootReport> {
        match self.begin_add_root_with(path, slug, permit, carried)? {
            AddRootStart::Done(report) => Ok(report),
            AddRootStart::Seed(seed) => {
                let report = match seed.materialize() {
                    Ok(report) => report,
                    Err(err) => {
                        self.cancel_add_root(&seed.slug);
                        return Err(err);
                    }
                };
                if let Err(err) = self.complete_add_root(&seed) {
                    self.cancel_add_root(&seed.slug);
                    return Err(err);
                }
                Ok(report)
            }
        }
    }

    /// Validate, init the staging repo, and either link an existing slug or
    /// hand back an [`AddSeed`] the caller materializes without this lock.
    pub fn begin_add_root(&mut self, path: &Path, slug: Option<&str>) -> Result<AddRootStart> {
        self.begin_add_root_with(path, slug, None, None)
    }

    fn begin_add_root_with(
        &mut self,
        path: &Path,
        slug: Option<&str>,
        permit: Option<&Cloud>,
        carried: Option<Carried>,
    ) -> Result<AddRootStart> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = match permit {
            Some(p) => Cloud::new(p.base.clone(), p.gate().clone()),
            None => self.cloud(),
        };

        // Every rejection happens before the first byte is written anywhere.
        let path = resolve_target(path)?;
        let md = fs::symlink_metadata(&path)
            .with_context(|| format!("{} is unreadable", path.display()))?;
        if !md.is_dir() {
            bail!("{} is not a directory", path.display());
        }
        let slug = match slug {
            Some(s) => s.to_string(),
            None => config::default_slug(&path, &self.home_dir),
        };
        check_slug(&slug)?;
        self.check_placement(&path)?;
        self.check_unregistered(&slug, &path)?;
        self.check_not_pending(&slug, &path)?;

        // The cloud decides first: a slug another device already created is a
        // Link, never a second unrelated history. A manifest we cannot read is
        // not evidence that the slug is free.
        match cloud.read_manifest(&slug) {
            Some(_) => {
                self.link_root_locked(&g, &cloud, &slug, &path)?;
                return Ok(AddRootStart::Done(AddRootReport {
                    slug,
                    skipped_folders: Vec::new(),
                    skipped_too_large: Vec::new(),
                }));
            }
            None if cloud.slug_dir(&slug)?.join("manifest.json").exists() => bail!(
                "the manifest for {slug} exists but could not be read; retry once the \
                 provider has finished downloading it"
            ),
            // A new project: an epoch directory's name is not a slug it may
            // take. Re-adds of an existing slug (wipe, rejoin) are exempt.
            None if permit.is_none() && cloud::epoch_dir_id(&slug).is_some() => {
                bail!("{slug} is a reserved name; pick another slug")
            }
            None => {}
        }

        self.pending_adds.push((slug.clone(), path.clone()));
        let prepared = self.prepare_seed(&cloud, &slug, &path, carried);
        match prepared {
            Ok(seed) => Ok(AddRootStart::Seed(seed)),
            Err(err) => {
                self.cancel_add_root(&slug);
                Err(err)
            }
        }
    }

    /// Init `slug`'s staging repo and hand back the seed that copies `path`'s
    /// pattern matches and publishes them through `cloud`. Takes the add
    /// reservation; does not register the root.
    fn prepare_seed(
        &self,
        cloud: &Cloud,
        slug: &str,
        path: &Path,
        carried: Option<Carried>,
    ) -> Result<AddSeed> {
        // First: an unusable recipient stops the seed before anything moves.
        let recipient = self.joined_recipient()?;
        let reservation = Self::reserve_add(&self.home, slug)?;
        self.archive_stale_staging(slug)?;
        Repo::init(
            &self.home,
            slug,
            path,
            &self.cfg.device_name,
            &self.cfg.device_id,
        )?;
        let display_name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| slug.to_string());
        let root = Root {
            slug: slug.to_string(),
            path: path.to_path_buf(),
            initializing: false,
        };
        // Written before the first commit so both arrive with the history
        // every other device links to. `link_root_locked` writes neither.
        let ignore = match carried.as_ref().and_then(|c| c.ignore.clone()) {
            Some(text) => text,
            None => self
                .cfg
                .default_ignore
                .as_deref()
                .unwrap_or(project::DEFAULT_NEVER_IGNORE)
                .to_string(),
        };
        let patterns = project::patterns_for(&root, &self.home_dir, &self.cfg);
        Ok(AddSeed {
            slug: slug.to_string(),
            path: path.to_path_buf(),
            patterns,
            ignore,
            limits: Limits::from_config(&self.cfg),
            display_name,
            is_agent: root.is_agent(&self.home_dir),
            home: self.home.clone(),
            home_dir: self.home_dir.clone(),
            device_name: self.cfg.device_name.clone(),
            device_id: self.cfg.device_id.clone(),
            cloud_base: cloud.base.clone(),
            cloud_gate: cloud.gate().clone(),
            recipient,
            sensitive: self.sensitive_matcher(),
            identity: self.identity.clone(),
            carried,
            _reservation: reservation,
        })
    }

    /// Register a root whose staging history [`AddSeed::materialize`] already
    /// published. Reloads config under a fresh home lock.
    pub fn complete_add_root(&mut self, seed: &AddSeed) -> Result<()> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        self.check_unregistered(&seed.slug, &seed.path)?;
        self.register(
            &g,
            Root {
                slug: seed.slug.clone(),
                path: seed.path.clone(),
                initializing: false,
            },
        )?;
        self.cancel_add_root(&seed.slug);
        // Provisional until the root's first real cycle replaces it.
        self.set_change_key(&seed.slug, &RootStatus::Checking, &CycleFacts::default());
        Ok(())
    }

    /// Drop a reservation left by [`Engine::begin_add_root`] when seeding fails.
    pub fn cancel_add_root(&mut self, slug: &str) {
        self.pending_adds.retain(|(pending, _)| pending != slug);
    }

    /// Cross-process hold on `<home>/adding/<slug>`. Released when the file
    /// is dropped. A crash drops it too, so the next add can take the slug.
    fn reserve_add(home: &Path, slug: &str) -> Result<File> {
        let dir = home.join("adding");
        fs::create_dir_all(&dir)?;
        // Elsewhere there are no mode bits: the default per-user ACLs of the
        // state dir apply.
        #[cfg(unix)]
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let file = opts.open(dir.join(slug))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(fs::TryLockError::WouldBlock) => bail!("{slug} is already being added"),
            Err(fs::TryLockError::Error(err)) => {
                Err(err).context(format!("locking add reservation for {slug}"))
            }
        }
    }

    fn check_not_pending(&self, slug: &str, path: &Path) -> Result<()> {
        if let Some((other, _)) = self
            .pending_adds
            .iter()
            .find(|(_, pending)| pending == path)
        {
            bail!("{} is already being added as {other}", path.display());
        }
        if self.pending_adds.iter().any(|(pending, _)| pending == slug) {
            bail!("{slug} is already being added");
        }
        Ok(())
    }

    /// Add each installed catalog agent home that is not already tracked or
    /// dismissed. One failure is recorded and the rest still run.
    ///
    /// The home lock is taken only to reload the skip lists. [`add_root`]
    /// locks again itself, and that lock is not reentrant.
    pub fn import_installed_agents(&mut self) -> Result<ImportAgentsReport> {
        let known = {
            let g = config::lock(&self.home)?;
            self.reload(&g)?;
            let mut known: Vec<PathBuf> = self.cfg.roots.iter().map(|r| r.path.clone()).collect();
            known.extend(self.cfg.dismissed_agents.iter().cloned());
            drop(g);
            known
        };

        let mut added = Vec::new();
        let mut failed = Vec::new();
        for path in project::installed_agent_dirs(&self.home_dir) {
            if known.iter().any(|stored| same_agent_path(stored, &path)) {
                continue;
            }
            match self.add_root(&path, None) {
                Ok(report) => added.push(report.slug),
                Err(e) => failed.push((path, e.to_string())),
            }
        }
        Ok(ImportAgentsReport { added, failed })
    }

    /// Adopt an existing cloud slug onto a local path.
    pub fn link_root(&mut self, slug: &str, path: &Path) -> Result<RootStatus> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        self.link_root_locked(&g, &cloud, slug, path)
    }

    /// Point a tracked project whose folder is missing at the folder it moved
    /// to, keeping its slug: Unlink + Link under one home lock (never through
    /// [`Engine::remove_root`], whose lock is not re-entrant). Every check
    /// runs before the first change; the changes are Link's own, so the old
    /// staging repo moves to `recovery/` before the new path is registered.
    /// Agents are refused; display names and pins are untouched.
    pub fn relocate_root(&mut self, slug: &str, path: &Path) -> Result<RootStatus> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        let path = self.check_relocate(&cloud, slug, path)?;
        // What this engine remembers of the old folder goes with it; the
        // config entry is replaced by `register`.
        self.marks.remove(slug);
        self.stat_caches.remove(slug);
        self.change_keys.remove(slug);
        for map in [&self.cannot_exist, &self.held_bundles] {
            map.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(slug);
        }
        self.link_tail(&g, &cloud, slug, path)
    }

    /// One full cycle for one root.
    pub fn sync_root(&mut self, slug: &str) -> Result<RootStatus> {
        self.sync_root_watched(slug, None)
    }

    /// [`Engine::sync_root`] that may skip the root whole when `watch`
    /// equals the generations its clean mark recorded. `watch` must be read
    /// before the call: an event after the read then moves the generation
    /// past the recorded one.
    pub fn sync_root_watched(&mut self, slug: &str, watch: Option<WatchGen>) -> Result<RootStatus> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        self.sync_root_locked(&g, &cloud, slug, watch)
    }

    /// Reload config under the home lock and list the registered roots, so a
    /// caller can sync them one [`Engine::sync_root`] at a time.
    pub fn root_slugs(&mut self) -> Result<Vec<String>> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        Ok(self.cfg.roots.iter().map(|r| r.slug.clone()).collect())
    }

    /// One cycle for every currently registered root, under one lock, after
    /// [`Engine::ensure_epoch`] (which takes the lock itself, so it runs
    /// first).
    pub fn sync_all(&mut self) -> Result<Vec<(String, RootStatus)>> {
        // Best-effort: the gate `reload` evaluates below still holds every
        // write back while the epoch state is unsettled.
        if let Err(e) = self.ensure_epoch() {
            eprintln!("dotlore: epoch: {e:#}");
        }
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        // Settings are best-effort: a failure here must not stop root sync.
        if let Err(e) = self.sync_settings_locked(&g, &cloud) {
            eprintln!("dotlore: settings sync: {e:#}");
        }
        let slugs: Vec<String> = self.cfg.roots.iter().map(|r| r.slug.clone()).collect();
        let mut out = Vec::new();
        for slug in slugs {
            let status = self.sync_root_locked(&g, &cloud, &slug, None)?;
            out.push((slug, status));
        }
        Ok(out)
    }

    /// Import the global settings every other device published, then make
    /// sure this device's own snapshot in the cloud matches its local ones.
    /// Returns whether local config changed. Imported patterns and never-list
    /// only apply to roots added later, with one exception: an existing root
    /// tracks the [`project::BUILTIN_ADDITIONS`] lines its effective catalog
    /// holds (see [`Engine::migrate_root`]).
    pub fn sync_settings(&mut self) -> Result<bool> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        self.sync_settings_locked(&g, &cloud)
    }

    /// Nothing while the cloud gate is closed: settings are neither read
    /// from an epoch this device is leaving nor written anywhere.
    fn sync_settings_locked(&mut self, g: &HomeLock, cloud: &Cloud) -> Result<bool> {
        if !cloud.gate().is_open() {
            return Ok(false);
        }
        let (changed, stubbed) = self.import_settings_locked(g, cloud)?;
        self.settings_merged = !stubbed;
        match self.republish_settings(cloud) {
            Err(e) if !is_refused(&e) => Err(e),
            _ => Ok(changed),
        }
    }

    /// The import half of [`Engine::sync_settings_locked`]: apply every other
    /// device's newest snapshot under `cloud`. Returns whether config changed
    /// and whether any peer's newest settings file is still an iCloud stub
    /// (so what was merged may not be its newest word).
    fn import_settings_locked(&mut self, g: &HomeLock, cloud: &Cloud) -> Result<(bool, bool)> {
        let trash_cap = self.trash_max_mb();
        let mut changed = false;
        let mut stubbed = false;
        for dev in cloud.settings_devices() {
            if dev == self.cfg.device_id {
                continue;
            }
            // `newest_settings` falls back past a stub or unparseable newest file.
            let read = cloud.newest_settings(&dev);
            stubbed |= read.newest_is_stub;
            let Some(snap) = read.readable.as_deref().and_then(settings::parse) else {
                continue;
            };
            changed |= settings::apply(&mut self.cfg, &snap);
        }
        if changed {
            self.save(g)?;
        }
        if self.trash_max_mb() != trash_cap {
            self.prune_trash_locked(g);
        }
        Ok((changed, stubbed))
    }

    /// Publish this device's settings snapshot under the next seq unless its
    /// newest readable one already equals it. Nothing while the newest file
    /// is still an iCloud stub, and nothing for an all-builtin device: a key
    /// never goes back to gen 0, so an empty local set has nothing to say.
    fn republish_settings(&self, cloud: &Cloud) -> Result<()> {
        let local = settings::local(&self.cfg);
        if local.fields.is_empty() {
            return Ok(());
        }
        let own = &self.cfg.device_id;
        let newest = cloud.newest_settings(own);
        if newest.newest_is_stub {
            return Ok(());
        }
        if newest
            .readable
            .as_deref()
            .and_then(settings::parse)
            .as_ref()
            == Some(&local)
        {
            return Ok(());
        }
        let seq = cloud.settings_max_seq(own) + 1;
        cloud.publish_settings(own, seq, &local.to_bytes())
    }

    /// Stop tracking a root. The staging repo is kept, so re-linking is cheap
    /// and nothing that was never published is thrown away.
    ///
    /// A removed catalog agent home is appended to `dismissed_agents` so a
    /// later import leaves it out. Other roots are not.
    ///
    /// An untracked slug that still has a cloud manifest is an unlinked row:
    /// it is appended to `dismissed_slugs` so the listing hides it on this
    /// device. The cloud itself is never touched.
    pub fn remove_root(&mut self, slug: &str) -> Result<()> {
        self.remove_root_inner(slug, false)
    }

    /// [`Engine::remove_root`], then hide the slug's cloud row on this device
    /// in the same lock, as a second remove would. The cloud is not touched.
    pub fn forget_root(&mut self, slug: &str) -> Result<()> {
        self.remove_root_inner(slug, true)
    }

    fn remove_root_inner(&mut self, slug: &str, forget: bool) -> Result<()> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        self.marks.remove(slug);
        self.stat_caches.remove(slug);
        let tracked = self.cfg.roots.iter().find(|r| r.slug == slug).cloned();
        // Its report lines (Windows and macOS) go with it: a root added again under
        // this slug starts with none.
        for map in [&self.cannot_exist, &self.held_bundles] {
            map.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(slug);
        }
        let listed = (tracked.is_none() || forget)
            && self.cloud().slug_dir(slug)?.join("manifest.json").is_file();
        if let Some(removed) = tracked {
            self.cfg.roots.retain(|r| r.slug != slug);
            self.cfg.root_revs.remove(slug);
            self.change_keys.remove(slug);
            if is_catalog_agent(&self.home_dir, &removed.path)
                && !self
                    .cfg
                    .dismissed_agents
                    .iter()
                    .any(|p| same_agent_path(p, &removed.path))
            {
                self.cfg.dismissed_agents.push(removed.path);
            }
        } else if !listed {
            bail!("no tracked root with slug {slug}");
        }
        if listed && !self.cfg.dismissed_slugs.iter().any(|s| s == slug) {
            self.cfg.dismissed_slugs.push(slug.to_string());
        }
        self.save(&g)
    }

    /// Start a new epoch `<provider>/dotlore/e-<id>/` for every device,
    /// delete everything else in `<provider>/dotlore`, then this device's
    /// `repos/`, `recovery/` and `tmp/`, and add every registered root again
    /// into the new epoch. Each root keeps its include-list and its own
    /// ignore list; only a root with no staging list re-seeds from the
    /// current patterns.
    /// `config.json` and the lock files are kept. See
    /// [`Engine::wipe_cloud_data_with`].
    pub fn wipe_cloud_data(&mut self) -> Result<WipeReport> {
        self.wipe_cloud_data_with(cloud::EPOCH_FORMAT, None, None, |_| Ok(()), |_| Ok(()))
    }

    /// Turn encryption on: a wipe into a new format-2 epoch whose recipient
    /// is a fresh key, wrapped under `password`. The key is saved durably
    /// (`<home>/key-wrap.json`) before the recipient is published, its wrap
    /// is written to the epoch's `_keys/`, and it is installed only once the
    /// new epoch is joined; every root then re-seeds sealed. `seen` is the
    /// cloud state the dialog showed (see [`Engine::wipe_cloud_data_with`]).
    pub fn enable_encryption(&mut self, password: &str, seen: Option<Seen>) -> Result<WipeReport> {
        self.enable_encryption_with(password, seen, Cloud::write_key_wrap)
    }

    /// [`Engine::enable_encryption`], writing the wrap into `_keys/` with
    /// `write_wrap` (the unit test simulates a crash right after the
    /// recipient is published with a writer that writes nothing).
    fn enable_encryption_with(
        &mut self,
        password: &str,
        seen: Option<Seen>,
        write_wrap: fn(&Cloud, &str, u64, &crypt::KeyWrap) -> Result<()>,
    ) -> Result<WipeReport> {
        if password.chars().count() < MIN_PASSWORD_CHARS {
            bail!("the password must have at least {MIN_PASSWORD_CHARS} characters");
        }
        ensure!(
            self.supported_format >= cloud::EPOCH_FORMAT_ENCRYPTED,
            "this build cannot join an encrypted epoch"
        );
        let identity = crypt::generate().map_err(|e| anyhow!("generating a key: {e}"))?;
        let recipient = identity.recipient();
        let fingerprint: String = crypt::fingerprint(&recipient)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let (home, device_id, params) = (
            self.home.clone(),
            self.cfg.device_id.clone(),
            self.kdf_params,
        );
        let handle = self.identity.clone();
        // The wrap `before_publish` saved, and the `_keys/` write result of
        // `before_readd` (`None` until it ran).
        let saved: std::cell::RefCell<Option<config::CachedWrap>> = Default::default();
        let written: std::cell::RefCell<Option<Result<()>>> = Default::default();

        let before_publish = |epoch: &Epoch| -> Result<()> {
            let wrap = crypt::wrap_with(&identity, password, &epoch.id, params)
                .map_err(|e| anyhow!("wrapping the key: {e}"))?;
            let cached = config::CachedWrap {
                seq: FIRST_WRAP_SEQ,
                fingerprint: fingerprint.clone(),
                wrap,
            };
            // The wipe reloaded the config under the lock it still holds.
            let cfg = Config::load(&home)?;
            let joined = cfg.provider_dir.as_deref().and_then(|p| {
                cfg.joined_epoch
                    .get(&top_key(&cloud_folder(p)))
                    .map(|j| j.id.clone())
            });
            config::save_cached_wrap(&home, &epoch.id, &cached, joined.as_deref())?;
            *saved.borrow_mut() = Some(cached);
            Ok(())
        };
        let before_readd = |permit: &Cloud| -> Result<()> {
            // Always `Ok`: the wipe already deleted every staging repo, and
            // an error here would leave each root without one.
            let res = match saved.borrow().as_ref() {
                Some(c) => write_wrap(permit, &device_id, c.seq, &c.wrap),
                None => Err(anyhow!("no key wrap was saved")),
            };
            *written.borrow_mut() = Some(res);
            *handle.write().unwrap_or_else(PoisonError::into_inner) = Some(identity.clone());
            Ok(())
        };
        let report = self.wipe_cloud_data_with(
            cloud::EPOCH_FORMAT_ENCRYPTED,
            Some(recipient.to_hex()),
            seen,
            before_publish,
            before_readd,
        );
        // Only when the hook ran (so `self.cloud()` is the new epoch) and its
        // write failed: retry once with the same wrap. A still-failing write
        // is reported as `key_wrap_published: false`. Recovery: the cached
        // wrap in `<home>/key-wrap.json` stays the durable copy, and
        // `ensure_epoch`'s repair (`repair_key_wrap`) re-writes `_keys/` from it.
        let published = match written.into_inner() {
            Some(Ok(())) => true,
            Some(Err(e)) => {
                eprintln!("dotlore: writing the key wrap: {e:#}");
                match saved.into_inner() {
                    Some(c) => {
                        match write_wrap(&self.cloud(), &self.cfg.device_id, c.seq, &c.wrap) {
                            Ok(()) => true,
                            Err(e) => {
                                eprintln!("dotlore: writing the key wrap again: {e:#}");
                                false
                            }
                        }
                    }
                    None => false,
                }
            }
            None => false,
        };
        report.map(|r| WipeReport {
            key_wrap_published: published,
            ..r
        })
    }

    /// [`Engine::wipe_cloud_data`] with the new epoch's `format` and
    /// `recipient`. A `seen` wipe (a choice dialog's) is refused with
    /// "already decided on another Mac" unless the cloud still is what the
    /// dialog showed (see [`Engine::check_seen_locked`]); the check runs
    /// under the same home lock as the wipe, so the two are atomic. Once the
    /// new epoch is joined, the same save records the synced choice:
    /// `encrypted` for format 2, `plain` otherwise. `before_publish` runs with the fully built epoch right
    /// before its `epoch.json` is written, under the config lock and before
    /// anything is deleted: an `Err` there aborts the wipe with nothing
    /// published or deleted. `before_readd` runs on the new epoch directory
    /// (with the re-add permit) after it is joined and before any root is
    /// added.
    ///
    /// The one scoped exception to "the cloud is immutable", reached only when
    /// the user asks for it. Never call it from a sync path. Every target is
    /// checked before the first write: a symlink or a non-directory stops
    /// the wipe with nothing written or removed. `e-<new>/epoch.json` is
    /// written first, so an interrupted delete still leaves the new epoch in
    /// place, and its `created_at` outranks every epoch known before. The
    /// home lock is dropped before each re-add because [`add_root`] locks
    /// again itself. A root that cannot be added again is left unregistered
    /// and reported in `failed`.
    pub fn wipe_cloud_data_with(
        &mut self,
        format: u32,
        recipient: Option<String>,
        seen: Option<Seen>,
        before_publish: impl FnOnce(&Epoch) -> Result<()>,
        before_readd: impl FnOnce(&Cloud) -> Result<()>,
    ) -> Result<WipeReport> {
        let g = config::lock(&self.home)?;
        // `reload` already refuses a config without a provider folder.
        self.reload(&g)?;
        if let Some(seen) = &seen {
            self.check_seen_locked(&g, seen)?;
        }
        if !self.pending_adds.is_empty() {
            bail!("an add is in progress");
        }
        let (provider, top) = self.provider_top()?;
        if !provider.is_dir() {
            bail!("provider folder {} is missing", provider.display());
        }
        self.marks.clear();
        self.stat_caches.clear();

        let mut targets = vec![top.base.clone()];
        targets.extend(["repos", "recovery", "tmp"].map(|d| self.home.join(d)));
        let mut present = Vec::new();
        for t in &targets[1..] {
            if removable_dir(t)? {
                present.push(t);
            }
        }
        removable_dir(&top.base)?;

        let key = top_key(&top.base);
        let now = unix_now();
        // A date past `too_new` is not a real epoch: outranking it would
        // date this wipe after it, past every later wipe.
        let known = top
            .epoch_dirs()
            .iter()
            .filter_map(|n| cloud::epoch_dir_id(n))
            .filter_map(|id| match top.read_epoch(id) {
                EpochRead::Present(e) => Some(e.created_at),
                _ => None,
            })
            .chain(self.cfg.joined_epoch.get(&key).map(|j| j.created_at))
            .chain(
                self.cfg
                    .rejoin_pending
                    .get(&key)
                    .map(|p| p.epoch.created_at),
            )
            .filter(|&k| !too_new(k, now))
            .max();
        let roots = self.cfg.roots.clone();
        // Read before anything is written: a list that cannot be read stops
        // the wipe rather than re-seed that root from the default patterns.
        let mut carried = BTreeMap::new();
        for r in &roots {
            if let Some(c) = Carried::read(&self.home.join("repos").join(&r.slug))? {
                carried.insert(r.slug.clone(), c);
            }
        }
        let epoch = Epoch {
            id: new_epoch_id()?,
            format,
            created_at: known.map_or(now, |k| now.max(k.saturating_add(1))),
            created_by: self.cfg.device_id.clone(),
            recipient,
            slugs: roots
                .iter()
                .filter(|r| root_present(&r.path))
                .map(|r| r.slug.clone())
                .collect(),
        };
        before_publish(&epoch)?;
        // The new epoch goes first: with it in place, no device can mistake
        // what follows for anything but a wipe.
        top.write_epoch_once(&epoch)?;
        let epoch_dir = top.epoch_dir(&epoch.id)?;
        let keep = epoch_dir.file_name().map(|n| n.to_os_string());
        for entry in
            fs::read_dir(&top.base).with_context(|| format!("listing {}", top.base.display()))?
        {
            let entry = entry?;
            if Some(entry.file_name()) == keep {
                continue;
            }
            let p = entry.path();
            // `symlink_metadata`: a symlink is removed, never followed.
            let res = if fs::symlink_metadata(&p)?.is_dir() {
                fs::remove_dir_all(&p)
            } else {
                fs::remove_file(&p)
            };
            res.with_context(|| format!("deleting {}", p.display()))?;
        }
        for t in present {
            fs::remove_dir_all(t).with_context(|| format!("deleting {}", t.display()))?;
        }

        // Joined before the first re-add, with nothing left that closes the
        // gate: a wipe during a grace or a pending rejoin keeps every root.
        self.cfg.rejoin_pending.remove(&key);
        self.cfg.epoch_timers.remove(&key);
        // This Mac made the new epoch, so its recipient is trusted; a plain
        // wipe leaves none to trust here.
        match epoch
            .recipient
            .clone()
            .filter(|_| format == cloud::EPOCH_FORMAT_ENCRYPTED)
        {
            Some(r) => self.cfg.trusted_recipients.insert(key.clone(), r),
            None => self.cfg.trusted_recipients.remove(&key),
        };
        self.cfg.joined_epoch.insert(key, EpochRef::from(&epoch));
        // Recorded with the join, never before: a wipe that failed earlier
        // decided nothing, and one that joined keeps its choice even if a
        // re-add below fails.
        let choice = if format == cloud::EPOCH_FORMAT_ENCRYPTED {
            "encrypted"
        } else {
            "plain"
        };
        let chose = self.cfg.encryption_choice.as_deref() != Some(choice);
        if chose {
            let before = settings::gen_of(&self.cfg, CHOICE_KEY);
            self.cfg.encryption_choice = Some(choice.to_string());
            settings::bump(&mut self.cfg, CHOICE_KEY, before);
        }
        self.save(&g)?;
        self.set_cloud_root()?;
        self.cloud.gate().set_open(true);
        if chose {
            if let Err(e) = self.republish_settings(&self.cloud()) {
                eprintln!("dotlore: settings publish: {e:#}");
            }
        }
        drop(g);

        let permit = Cloud::new(epoch_dir, CloudGate::default());
        before_readd(&permit)?;

        // Each root leaves the config only right before it is added again, so
        // a crash mid-loop loses at most the root in flight; the rest stay
        // registered and a second wipe picks them up.
        let mut readded = Vec::new();
        let mut failed = Vec::new();
        for root in roots {
            let g = config::lock(&self.home)?;
            self.reload(&g)?;
            self.cfg.roots.retain(|r| r.slug != root.slug);
            self.save(&g)?;
            drop(g);
            let lists = carried.remove(&root.slug);
            match self.add_root_with(&root.path, Some(&root.slug), Some(&permit), lists) {
                Ok(_) => readded.push(root.slug),
                Err(e) if is_refused(&e) => {
                    // The permit's gate is open, so this is not expected;
                    // should it happen, register the root again (it left the
                    // config above) so the next cycle retries it.
                    let g = config::lock(&self.home)?;
                    self.reload(&g)?;
                    if !self.cfg.roots.iter().any(|r| r.slug == root.slug) {
                        self.cfg.roots.push(root);
                        self.save(&g)?;
                    }
                }
                Err(e) => failed.push((root.slug, format!("{e:#}"))),
            }
        }
        Ok(WipeReport {
            readded,
            failed,
            key_wrap_published: true,
        })
    }

    /// Refuse a choice dialog's wipe unless the cloud still is what it
    /// showed: the gate is open, the peers' settings are merged (imported
    /// again here, so a choice that arrived since the dialog opened counts)
    /// with none still an iCloud stub, no `e-*` directory other than the
    /// joined one is a newer valid epoch or still in flight, and the joined
    /// epoch id and the merged choice equal `seen`'s. Older valid epochs and
    /// `ignored` directories never refuse. On a never-wiped cloud any valid
    /// or in-flight `e-*` directory refuses (another Mac wipes or wiped).
    /// Runs under the caller's home lock; never takes it again.
    fn check_seen_locked(&mut self, g: &HomeLock, seen: &Seen) -> Result<()> {
        let cloud = self.cloud();
        if !cloud.gate().is_open() {
            bail!(ALREADY_DECIDED);
        }
        let (_, stubbed) = self.import_settings_locked(g, &cloud)?;
        if stubbed {
            bail!(ALREADY_DECIDED);
        }
        let (_, top) = self.provider_top()?;
        let key = top_key(&top.base);
        let joined = self.cfg.joined_epoch.get(&key).cloned();
        let ignored = self
            .cfg
            .epoch_timers
            .get(&key)
            .map(|t| t.ignored.clone())
            .unwrap_or_default();
        let now = unix_now();
        for name in top.epoch_dirs() {
            let Some(id) = cloud::epoch_dir_id(&name) else {
                continue;
            };
            if joined.as_ref().is_some_and(|j| j.id == id) {
                continue;
            }
            match top.read_epoch(id) {
                EpochRead::Present(e) if !too_new(e.created_at, now) => {
                    if joined.as_ref().is_none_or(|j| newer(&e, j)) {
                        bail!(ALREADY_DECIDED);
                    }
                }
                _ if ignored.contains(&name) => {}
                _ => bail!(ALREADY_DECIDED),
            }
        }
        if joined.map(|j| j.id) != seen.epoch_id || self.cfg.encryption_choice != seen.choice {
            bail!(ALREADY_DECIDED);
        }
        Ok(())
    }

    /// Record the synced encryption choice, `plain` or `encrypted`, without
    /// a wipe. Refused while the joined epoch is format 2: turning
    /// encryption off is a wipe. A `seen` choice (a dialog's) is refused
    /// with "already decided on another Mac" unless the cloud still is what
    /// the dialog showed (see [`Engine::check_seen_locked`]), under the same
    /// home lock as the write.
    pub fn set_encryption_choice(&mut self, choice: &str, seen: Option<Seen>) -> Result<()> {
        if !matches!(choice, "plain" | "encrypted") {
            bail!("the encryption choice must be plain or encrypted, not {choice:?}");
        }
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        if let Some(seen) = &seen {
            self.check_seen_locked(&g, seen)?;
        }
        let (_, top) = self.provider_top()?;
        let format2 = self
            .cfg
            .joined_epoch
            .get(&top_key(&top.base))
            .is_some_and(|j| j.format == cloud::EPOCH_FORMAT_ENCRYPTED);
        if format2 {
            bail!("encryption is on for this cloud folder; turning it off needs a wipe");
        }
        let before = settings::gen_of(&self.cfg, CHOICE_KEY);
        if self.cfg.encryption_choice.as_deref() == Some(choice) {
            return Ok(());
        }
        self.cfg.encryption_choice = Some(choice.to_string());
        self.save_setting(&g, CHOICE_KEY, before)
    }

    /// Change the password of the joined epoch's key: unwrap the newest wrap
    /// with `old`, wrap the same key under `new` and write it as the next
    /// seq into the epoch's `_keys/` (gate-checked), then cache it. The
    /// Argon2 work runs before the home lock is taken. Old wraps stay in the
    /// immutable cloud until the next wipe.
    pub fn change_password(&mut self, old: &str, new: &str) -> Result<()> {
        if new.chars().count() < MIN_PASSWORD_CHARS {
            bail!("the password must have at least {MIN_PASSWORD_CHARS} characters");
        }
        let current = current_wrap(&self.home, &Config::load(&self.home)?)?;
        let identity = current.open(old)?;
        let wrap = crypt::wrap_with(&identity, new, &current.epoch_id, self.kdf_params)
            .map_err(|e| anyhow!("wrapping the key: {e}"))?;
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let (_, top) = self.provider_top()?;
        let joined = self.cfg.joined_epoch.get(&top_key(&top.base));
        if joined.map(|j| &j.id) != Some(&current.epoch_id) {
            bail!("the cloud folder changed while the password was being changed; try again");
        }
        let cloud = self.cloud();
        let seq = cloud
            .key_wrap_max_seq()
            .max(current.seq)
            .max(current.cached.as_ref().map_or(0, |c| c.seq))
            .saturating_add(1);
        cloud.write_key_wrap(&self.cfg.device_id, seq, &wrap)?;
        let cached = config::CachedWrap {
            seq,
            fingerprint: current.fingerprint.clone(),
            wrap,
        };
        let id = current.epoch_id.as_str();
        config::save_cached_wrap(&self.home, id, &cached, Some(id))?;
        drop(g);
        Ok(())
    }

    /// The encryption facts the UI decides on, read under the home lock
    /// after a reload (so the write gate is fresh).
    pub fn encryption_status(&mut self) -> Result<EncryptionInfo> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let (_, top) = self.provider_top()?;
        let key = top_key(&top.base);
        let joined = self.cfg.joined_epoch.get(&key).cloned();
        let own = self.cfg.device_id.clone();
        let devices = self.cloud().devices();
        let enabled_by = joined
            .as_ref()
            .filter(|j| j.format == cloud::EPOCH_FORMAT_ENCRYPTED)
            .and_then(|j| {
                if j.created_by == own {
                    Some(self.cfg.device_name.clone())
                } else {
                    devices
                        .iter()
                        .find(|d| d.id == j.created_by)
                        .map(|d| d.name.clone())
                }
            });
        let key_cached = joined
            .as_ref()
            .is_some_and(|j| config::load_cached_wrap(&self.home).contains_key(&j.id));
        let outdated_devices = self.outdated_devices(&top, joined.as_ref(), &devices);
        let info = EncryptionInfo {
            outdated_devices,
            notice: self.cfg.encryption_notice.clone(),
            enabled: encryption_on(&self.cfg),
            choice: self.cfg.encryption_choice.clone(),
            joining: self.cfg.rejoin_pending.contains_key(&key),
            settings_merged: self.settings_merged && self.cloud.gate().is_open(),
            cloud_has_peer_data: devices.iter().any(|d| d.id != own),
            epoch_id: joined.map(|j| j.id),
            enabled_by,
            key_cached,
            pending_change: self.pending_change(&key),
            pending_from: self.pending_from(&top, &key, &devices),
        };
        drop(g);
        Ok(info)
    }

    /// Who the epoch waiting for `key` claims made it (R1), only while a
    /// change waits. The name is this Mac's for its own id, else looked up
    /// as notices do, in the waiting epoch's own directory (a wipe deleted
    /// the joined one), then in `devices` (the joined cloud's). That lookup
    /// is kept per waiting epoch id, so a poll does not rescan the epoch's
    /// directory; it is dropped once no change waits. Every name is shown
    /// as one clean, short line. The claim is never trusted.
    fn pending_from(
        &mut self,
        top: &CloudTop,
        key: &str,
        devices: &[cloud::DeviceInfo],
    ) -> Option<PendingFrom> {
        let waiting = self
            .pending_change(key)
            .and_then(|_| self.cfg.rejoin_pending.get(key))
            .map(|p| p.epoch.clone());
        let Some(epoch) = waiting else {
            self.pending_from_names = None;
            return None;
        };
        let by = &epoch.created_by;
        let claims_this_mac = *by == self.cfg.device_id;
        let name = match &self.pending_from_names {
            _ if claims_this_mac => Some(self.cfg.device_name.clone()),
            // An unresolved name is looked up again after a minute: the other
            // Mac's device files may reach the new epoch folder after it.
            Some((id, name, at))
                if *id == epoch.id && (name.is_some() || at.elapsed() < PENDING_NAME_RETRY) =>
            {
                name.clone()
            }
            _ => {
                let name = top
                    .epoch_dir(&epoch.id)
                    .ok()
                    .and_then(|dir| {
                        Cloud::new_open(dir)
                            .devices()
                            .into_iter()
                            .find(|d| d.id == *by)
                            .map(|d| d.name)
                    })
                    .or_else(|| devices.iter().find(|d| d.id == *by).map(|d| d.name.clone()));
                self.pending_from_names =
                    Some((epoch.id.clone(), name.clone(), std::time::Instant::now()));
                name
            }
        };
        Some(PendingFrom {
            // Cleaned to one line; a name left blank reads as unknown.
            name: name
                .map(|n| {
                    let n = cloud::clean_name(&n.split_whitespace().collect::<Vec<_>>().join(" "));
                    n.split_whitespace().collect::<Vec<_>>().join(" ")
                })
                .filter(|n| !n.is_empty()),
            created_at: Some(epoch.created_at).filter(|&t| t > 0),
            claims_this_mac,
        })
    }

    /// Names of the other devices of the cloud root (`devices`, read from
    /// `self.cloud()`) without a support marker there, plus, when joined to
    /// an epoch, those that wrote into the legacy top-level layout after it
    /// was created. Sorted by device id.
    fn outdated_devices(
        &self,
        top: &CloudTop,
        joined: Option<&EpochRef>,
        devices: &[cloud::DeviceInfo],
    ) -> Vec<String> {
        let own = &self.cfg.device_id;
        let cloud = self.cloud();
        let mut out: BTreeMap<String, String> = devices
            .iter()
            .filter(|d| d.id != *own && !cloud.has_client_marker(&d.id))
            .map(|d| (d.id.clone(), d.name.clone()))
            .collect();
        if let Some(j) = joined {
            for d in Cloud::new_open(top.base.clone()).devices() {
                if d.id != *own && d.last_seen.is_some_and(|t| t > j.created_at) {
                    out.entry(d.id).or_insert(d.name);
                }
            }
        }
        out.into_values().collect()
    }

    /// Whether any of `blobs` (staged blob ids of `slug`) is an envelope.
    pub fn staged_sealed(&mut self, slug: &str, blobs: &[&str]) -> Result<bool> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let repo = self.repo_for(&self.root_cfg(slug)?)?;
        for oid in blobs {
            // The magic is all `is_envelope` reads.
            let cap = crypt::MAGIC.len() as u64;
            let (head, _) = repo.git.run_capped(&["cat-file", "blob", oid], cap)?;
            if crypt::is_envelope(&head) {
                return Ok(true);
            }
        }
        drop(g);
        Ok(false)
    }

    /// Rebuild a damaged staging repo from a verified backup plus the cloud.
    pub fn recover_root(&mut self, slug: &str) -> Result<RootStatus> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        self.recover_root_locked(&g, &cloud, slug)
    }

    /// The root's change key from its last cycle in this process, or `None`
    /// before its first one. Equal keys mean its status, `main`, skipped
    /// files and the settings that shape its file rows are all unchanged.
    pub fn change_key(&self, slug: &str) -> Option<String> {
        self.change_keys.get(slug).cloned()
    }

    /// How many incoming changes of `slug` wait in its held ledger (see
    /// `Repo::held`), read from the ledger file itself: one file read, no
    /// git. 0 without a staging repo or a ledger; an unreadable ledger is an
    /// error.
    pub fn held_count(&self, slug: &str) -> Result<usize> {
        repo::held_count_in(&self.home.join("repos").join(slug))
    }

    /// The held paths of `slug` the last unlock pass left waiting while
    /// unlocked, each with its reason (sealed to another key, evicted to
    /// iCloud, ...). Empty before one ran.
    pub fn held_reasons(&self, slug: &str) -> Vec<(PathBuf, String)> {
        self.held_waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(slug)
            .cloned()
            .unwrap_or_default()
    }

    /// The names `slug`'s last full cycle found that this computer cannot
    /// hold, one "`<rel>`: cannot exist on this computer (`<reason>`)" line
    /// each, sorted: names in `main`'s tree it never writes, and live files
    /// it never stages; then one line per name that holds a peer's bundle
    /// back ("…, changes from `<device>` wait until it is renamed"). They
    /// never stop the root's sync. Always empty on Linux.
    pub fn cannot_exist(&self, slug: &str) -> Vec<String> {
        let mut lines = self
            .cannot_exist
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(slug)
            .cloned()
            .unwrap_or_default();
        lines.extend(
            self.held_bundles
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(slug)
                .cloned()
                .unwrap_or_default(),
        );
        lines
    }

    /// Tests: keep `lines` as `slug`'s report, as a Windows cycle would.
    #[cfg(test)]
    pub(crate) fn seed_cannot_exist(&self, slug: &str, lines: Vec<String>) {
        self.cannot_exist
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(slug.to_string(), lines);
    }

    /// Whether the root's last cycle in this process skipped all git work
    /// on its clean mark.
    pub fn last_cycle_skipped(&self, slug: &str) -> bool {
        self.marks.get(slug).is_some_and(|m| m.skipped)
    }

    /// Whether that skip was a watcher skip, with no mirror pass either.
    pub fn last_cycle_watch_skipped(&self, slug: &str) -> bool {
        self.marks.get(slug).is_some_and(|m| m.watch_skipped)
    }

    /// Drop every clean mark, so each root's next cycle is a full one, and
    /// every stat cache, so its mirror pass reads every file again.
    pub fn clear_marks(&mut self) {
        self.marks.clear();
        self.stat_caches.clear();
    }

    /// Drop the root's watcher pair, so its next cycle cannot watcher-skip:
    /// it runs the mirror pass and may still skip on C1-C9. Its clean mark
    /// and stat cache are kept.
    pub fn clear_watch(&mut self, slug: &str) {
        if let Some(mark) = self.marks.get_mut(slug) {
            mark.watch = None;
        }
    }

    /// Drop the root's clean mark and stat cache, so its next cycle is a
    /// full one that reads every file again.
    pub fn clear_mark(&mut self, slug: &str) {
        self.marks.remove(slug);
        self.stat_caches.remove(slug);
    }

    /// Every unresolved conflict in a root's staging repo.
    pub fn conflicts(&mut self, slug: &str) -> Result<Vec<ConflictView>> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        let repo = self.repo_for(&self.root_cfg(slug)?)?;
        let names = cloud.device_names(slug);
        let mut out = Vec::new();
        for c in open_conflicts(&repo)? {
            out.push(ConflictView {
                loser_name: device_name(&names, &c.loser_id8),
                loser_is_me: c.loser_id8 == repo.id8(),
                live: PathBuf::from(crate::portable::git_rel(&c.live)),
                sibling: PathBuf::from(crate::portable::git_rel(&c.sibling)),
                loser_id8: c.loser_id8,
            });
        }
        drop(g);
        Ok(out)
    }

    /// Root-relative files currently tracked for `slug`, sorted by `rel`.
    ///
    /// Live files come from the same include-list walk as `mirror::walk`.
    /// Over-limit files never reach staging, so they are listed here as
    /// `TooLarge`. Staged paths with no live file (or a missing root) are
    /// `Pending`, except, on Windows and macOS, a name this computer cannot hold, which
    /// is left out ([`Engine::cannot_exist`] reports it). A path with an
    /// incoming change in the held ledger is `Held`, whether or not its live
    /// file exists. A file a locked mirror
    /// pass could not compare with its staged envelope
    /// (`MirrorReport::locked`) has no incoming change waiting and no
    /// record outside that pass, so it lists as usual.
    pub fn tracked_files(&mut self, slug: &str) -> Result<Vec<TrackedFile>> {
        self.tracked_plan(slug)?.files()
    }

    /// The inputs of [`Engine::tracked_files`], read under the home lock.
    /// The walk and `git ls-files` run in [`TrackedPlan::files`] or
    /// [`TrackedPlan::stats`], so a caller can release the engine mutex
    /// first.
    pub fn tracked_plan(&mut self, slug: &str) -> Result<TrackedPlan> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let root = self.root_cfg(slug)?;
        let repo = self.repo_for(&root)?;
        let plan = TrackedPlan {
            entries: repo.project_file()?.tracked(),
            ignore: repo.ignore_text(&self.home_dir),
            guard: repo.reinclude_guard()?,
            limits: Limits::from_config(&self.cfg),
            held: repo.held()?,
            live_path: root.path.clone(),
            matcher: self.sensitive_matcher(),
            git: repo.git,
        };
        drop(g);
        Ok(plan)
    }

    /// Explicit include-list keys for `slug`, including missing/empty entries.
    pub fn list_entries(&mut self, slug: &str) -> Result<Vec<EntryView>> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let repo = self.repo_for(&self.root_cfg(slug)?)?;
        let file = repo.project_file()?;
        drop(g);
        let mut out: Vec<EntryView> = file
            .entries
            .iter()
            .filter(|(key, rec)| rec.state == State::Tracked && project::usable_key(key))
            .map(|(key, _)| EntryView {
                covering: file.covering_keys(key),
                kind: if key.ends_with('/') {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                },
                key: key.clone(),
            })
            .collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    /// Preview `rel` under `slug`. Read-only: a cancelled add does not mutate.
    pub fn inspect_entry(&mut self, slug: &str, rel: &Path) -> Result<InspectedEntry> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let root = self.root_cfg(slug)?;
        let repo = self.repo_for(&root)?;
        let limits = Limits::from_config(&self.cfg);
        let ignore = repo.ignore_text(&self.home_dir);
        let matcher = self.sensitive_matcher();
        drop(g);
        inspect_live(&root.path, rel, &ignore, limits, &matcher)
    }

    /// Track `rel` under `slug`. Uses safe live-path inspection.
    ///
    /// An oversized folder requires `confirmed_folder_bytes` of at least the
    /// newly measured total. Confirmation never overrides the per-file limit.
    pub fn track_entry(
        &mut self,
        slug: &str,
        rel: &Path,
        confirmed_folder_bytes: Option<u64>,
    ) -> Result<TrackOutcome> {
        self.track_entry_with_sensitive_confirmation(slug, rel, confirmed_folder_bytes, true)
    }

    /// Track with a sensitive-path confirmation checked before any mutation.
    pub fn track_entry_with_sensitive_confirmation(
        &mut self,
        slug: &str,
        rel: &Path,
        confirmed_folder_bytes: Option<u64>,
        confirmed_sensitive: bool,
    ) -> Result<TrackOutcome> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        let root = self.root_cfg(slug)?;
        if !plain_rel(rel) {
            bail!("unsafe path {}", rel.display());
        }
        let limits = Limits::from_config(&self.cfg);
        let repo = self.repo_for(&root)?;
        let ignore = repo.ignore_text(&self.home_dir);
        let preview = inspect_live(&root.path, rel, &ignore, limits, &self.sensitive_matcher())?;
        if preview.kind == EntryKind::File {
            if let Some((_, len)) = preview.skipped_too_large.first() {
                bail!(
                    "{} is {len} bytes (limit {} bytes)",
                    rel.display(),
                    limits.max_file_bytes
                );
            }
        }
        if !confirmed_sensitive {
            let (paths, more) = if preview.sensitivity == Some(Sensitivity::Secret) {
                (vec![rel.to_string_lossy().into_owned()], false)
            } else {
                (
                    preview.secret_descendants.clone(),
                    preview.secret_descendants_more,
                )
            };
            if !paths.is_empty() {
                return Ok(TrackOutcome::ConfirmSensitive { paths, more });
            }
        }
        match preview.kind {
            EntryKind::File => {}
            EntryKind::Directory => {
                if preview.confirmation_required {
                    let approved = confirmed_folder_bytes.unwrap_or(0);
                    if approved < preview.bytes {
                        return Ok(TrackOutcome::NeedsConfirmation(preview));
                    }
                }
            }
        }
        let key = match preview.kind {
            EntryKind::Directory => format!("{}/", trim_rel(rel).display()),
            EntryKind::File => trim_rel(rel).display().to_string(),
        };
        let mut file = repo.project_file()?;
        let gen = file
            .entries
            .values()
            .map(|e| e.gen)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        file.entries.insert(
            key,
            project::EntryRecord {
                gen,
                state: State::Tracked,
            },
        );
        project::write(&repo.staging, &file)?;
        let status = self.run_cycle(&cloud, &root, FetchMode::Normal);
        self.settle(&g, slug, &status)?;
        Ok(TrackOutcome::Done(status))
    }

    /// Tombstone one include path. Inherited paths under a tracked directory
    /// become a hole in that parent. Lexical when the live path is missing.
    pub fn untrack_entry(&mut self, slug: &str, rel: &Path) -> Result<RootStatus> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        let root = self.root_cfg(slug)?;
        if !plain_rel(rel) {
            bail!("unsafe path {}", rel.display());
        }
        let repo = self.repo_for(&root)?;
        let as_dir = root.path.join(rel).is_dir() || repo.staging.join(rel).is_dir();
        let mut file = repo.project_file()?;
        file.untrack_as(rel, Some(as_dir))?;
        project::write(&repo.staging, &file)?;
        let status = self.run_cycle(&cloud, &root, FetchMode::Normal);
        self.settle(&g, slug, &status)?;
        Ok(status)
    }

    /// Effective project seed patterns (`None` in config → `DEFAULT_PATTERNS`).
    pub fn default_patterns(&self) -> Vec<String> {
        match &self.cfg.default_patterns {
            Some(p) => p.clone(),
            None => project::DEFAULT_PATTERNS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }
    }

    pub fn set_default_patterns(&mut self, patterns: Vec<String>) -> Result<()> {
        self.set_pattern_catalog("projects", patterns)
    }

    /// Every builtin catalog, in dropdown order, with its effective lines.
    pub fn pattern_catalogs(&self) -> Vec<PatternCatalog> {
        let mut catalogs = Vec::new();
        for id in catalog_ids() {
            let Some(label) = project::catalog_label(id) else {
                continue;
            };
            let lines = if id == "projects" {
                self.default_patterns()
            } else if let Some(over) = self.cfg.agent_patterns.get(id) {
                over.clone()
            } else {
                match project::builtin_lines(id) {
                    Some(builtin) => lines_owned(builtin),
                    None => continue,
                }
            };
            catalogs.push(PatternCatalog {
                id: id.to_string(),
                label: label.to_string(),
                lines,
            });
        }
        catalogs
    }

    /// Store one catalog. A list equal to that catalog's builtin clears the override.
    /// An unknown id returns an error and does not write config.
    pub fn set_pattern_catalog(&mut self, catalog: &str, patterns: Vec<String>) -> Result<()> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        if project::builtin_lines(catalog).is_none() {
            bail!("unknown pattern catalog {catalog}");
        }
        let key = format!("patterns.{catalog}");
        let before = settings::gen_of(&self.cfg, &key);
        let stored = settings::catalog_override(catalog, patterns);
        let old = if catalog == "projects" {
            self.cfg.default_patterns.clone()
        } else {
            self.cfg.agent_patterns.get(catalog).cloned()
        };
        if stored == old {
            return Ok(());
        }
        match (catalog, stored) {
            ("projects", stored) => self.cfg.default_patterns = stored,
            (_, Some(lines)) => {
                self.cfg.agent_patterns.insert(catalog.to_string(), lines);
            }
            (_, None) => {
                self.cfg.agent_patterns.remove(catalog);
            }
        }
        self.save_setting(&g, &key, before)
    }

    /// Track every path `slug`'s catalog patterns now match and the list does
    /// not already hold. A key the user untracked keeps its tombstone.
    pub fn apply_default_patterns(&mut self, slug: &str) -> Result<RootStatus> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        let root = self.root_cfg(slug)?;
        let repo = self.repo_for(&root)?;
        let mut file = repo.project_file()?;
        if root_present(&root.path) {
            let patterns = project::patterns_for(&root, &self.home_dir, &self.cfg);
            self.track_new_matches(&root, &repo, &mut file, &patterns)?;
            project::write(&repo.staging, &file)?;
        }
        let status = self.run_cycle(&cloud, &root, FetchMode::Normal);
        self.settle(&g, slug, &status)?;
        Ok(status)
    }

    /// Add to `file` every path `patterns` seed in `root` that the list does
    /// not already hold. A key the user untracked keeps its tombstone.
    /// Returns whether anything was added.
    fn track_new_matches(
        &self,
        root: &Root,
        repo: &Repo,
        file: &mut project::ProjectFile,
        patterns: &[String],
    ) -> Result<bool> {
        let ignore = repo.ignore_text(&self.home_dir);
        let limits = Limits::from_config(&self.cfg);
        let (seeded, _) = project::seed(&root.path, patterns, &ignore, limits)?;
        let tracked = file.tracked();
        let mut gen = file.entries.values().map(|e| e.gen).max().unwrap_or(0);
        let mut added = false;
        for key in seeded.entries.into_keys() {
            if file.entries.contains_key(&key) || tracked.contains_rel(Path::new(&key)) {
                continue;
            }
            gen = gen.saturating_add(1);
            file.entries.insert(
                key,
                project::EntryRecord {
                    gen,
                    state: State::Tracked,
                },
            );
            added = true;
        }
        Ok(added)
    }

    /// Once per device, at startup: give the global overrides what each newer
    /// [`project::BUILTIN_REV`] added, so roots added later get it too. An
    /// overridden catalog gets the new builtin lines appended; a
    /// `default_ignore` override gets the never-list line rewritten. A line the
    /// user removes afterwards stays removed, and no root auto-tracks it.
    /// Existing roots are brought up to date by [`Engine::migrate_root`].
    pub fn migrate_builtins(&mut self) -> Result<()> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let from = self.cfg.builtin_rev;
        if from >= project::BUILTIN_REV {
            return Ok(());
        }
        for (rev, catalog, lines) in project::BUILTIN_ADDITIONS {
            if *rev <= from {
                continue;
            }
            let over = if *catalog == "projects" {
                self.cfg.default_patterns.clone()
            } else {
                self.cfg.agent_patterns.get(*catalog).cloned()
            };
            let Some(mut over) = over else { continue };
            let before_len = over.len();
            for line in lines.iter() {
                if !over.iter().any(|o| o == line) {
                    over.push((*line).to_string());
                }
            }
            if over.len() == before_len {
                continue;
            }
            // An override equal to the old builtin now equals the new one.
            match (*catalog, settings::catalog_override(catalog, over)) {
                ("projects", stored) => self.cfg.default_patterns = stored,
                (id, Some(stored)) => {
                    self.cfg.agent_patterns.insert(id.to_string(), stored);
                }
                (id, None) => {
                    self.cfg.agent_patterns.remove(id);
                }
            }
            let key = format!("patterns.{catalog}");
            let before = settings::gen_of(&self.cfg, &key);
            self.save_setting(&g, &key, before)?;
        }
        let migrated = self
            .cfg
            .default_ignore
            .as_deref()
            .and_then(project::migrate_never_ignore);
        if let Some(text) = migrated {
            self.cfg.default_ignore = settings::ignore_override(text);
            let before = settings::gen_of(&self.cfg, "default_ignore");
            self.save_setting(&g, "default_ignore", before)?;
        }
        self.cfg.builtin_rev = project::BUILTIN_REV;
        self.save(&g)
    }

    /// Bring `root` up to the builtins before a cycle, which then commits and
    /// publishes the change.
    ///
    /// Once per root, while `Config::root_revs` holds a rev below
    /// [`project::BUILTIN_REV`] (a root from before revs): rewrite the
    /// pre-rev-1 never-list line of a `claude` root, then record the rev. A
    /// root added or linked later is current from the start, so a never-list
    /// the user set is never rewritten.
    ///
    /// Every cycle: track each [`project::BUILTIN_ADDITIONS`] line of its
    /// catalog that the effective catalog still holds (removing the line is
    /// the opt-out), that exists and has no key yet; a folder that appears
    /// later (`~/.codex/memories/`) is picked up on the next cycle, and a
    /// tombstone is never re-tracked. Unlike a manual track there is no
    /// warning to confirm, so a folder holding a Secret file is skipped and
    /// left for the user to track by hand. A current root with nothing to
    /// add runs no `git`. A refusal is remembered under a [`RefusedKey`], so
    /// an unchanged root is not walked again every cycle; a change deeper
    /// than the folder's own entries (a secret removed, a file shrunk under
    /// the limits) is seen after the next staging change.
    ///
    /// Waits while the root is missing or its first history has not arrived:
    /// writing then would fork the history its peers publish.
    fn migrate_root(&mut self, g: &HomeLock, root: &Root) -> Result<()> {
        let staging = self.home.join("repos").join(&root.slug);
        // A staging repo from before `Repo::init` set `core.symlinks=false`:
        // a plain read every cycle, `git` only while the line is missing.
        if fs::read_to_string(staging.join(".git/config")).is_ok_and(|t| !symlinks_off(&t)) {
            let set = Repo::open(
                &self.home,
                &root.slug,
                &root.path,
                &self.cfg.device_name,
                &self.cfg.device_id,
            )
            .and_then(|r| r.git.ok(&["config", "core.symlinks", "false"]));
            if let Err(e) = set {
                eprintln!("dotlore: {}: setting core.symlinks: {e:#}", root.slug);
            }
        }
        if root.initializing || !root_present(&root.path) {
            return Ok(());
        }
        let current =
            self.cfg.root_revs.get(&root.slug).copied().unwrap_or(0) >= project::BUILTIN_REV;
        let ignore_path = staging.join(project::IGNORE_FILE);
        let catalog = project::catalog_for(root, &self.home_dir);
        // Only Claude has `projects/`; other roots would only mint a commit.
        let new_ignore = if !current && catalog == "claude" {
            fs::read_to_string(&ignore_path)
                .ok()
                .and_then(|t| project::migrate_never_ignore(&t))
        } else {
            None
        };
        let mut file = project::read(&staging)?;
        let effective = project::patterns_for(root, &self.home_dir, &self.cfg);
        let mut patterns: Vec<String> = project::BUILTIN_ADDITIONS
            .iter()
            .filter(|(_, id, _)| *id == catalog)
            .flat_map(|(_, _, lines)| lines.iter())
            .filter(|l| effective.iter().any(|e| e == **l))
            .filter(|l| !file.entries.contains_key(**l))
            .filter(|l| fs::symlink_metadata(root.path.join(l.trim_end_matches('/'))).is_ok())
            .map(|l| (*l).to_string())
            .collect();
        if current && patterns.is_empty() {
            return Ok(());
        }
        // Plain file reads up to `has_main`: a current root whose additions
        // are all refused must not pay for a `git` call every cycle.
        let repo = self.repo_for(root)?;
        if !patterns.is_empty() {
            // Stats before the reads and checks they key.
            let staging_print = repo.staging_fingerprint();
            let live = patterns
                .iter()
                .map(|l| dir_stat(&root.path.join(l.trim_end_matches('/'))).unwrap_or(None))
                .collect();
            let never = new_ignore
                .clone()
                .unwrap_or_else(|| repo.never_ignore_text());
            let ignore = repo::join_ignore(&never, &repo.project_ignore_text());
            let limits = Limits::from_config(&self.cfg);
            let key = RefusedKey {
                staging: staging_print,
                patterns: patterns.clone(),
                live,
                ignore: ignore.clone(),
                limits: (limits.max_file_bytes, limits.max_seed_folder_bytes),
                sensitive: self.cfg.sensitive_patterns.clone(),
            };
            if self.refused.get(&root.slug) == Some(&key) {
                patterns.clear();
            } else {
                let (seeded, _) = project::seed(&root.path, &patterns, &ignore, limits)?;
                let matcher = self.sensitive_matcher();
                let mut failed = false;
                patterns.retain(|key| {
                    if !seeded.entries.contains_key(key) {
                        return false;
                    }
                    if !key.ends_with('/') {
                        return true;
                    }
                    let rel = Path::new(key.trim_end_matches('/'));
                    match secret_descendants(&root.path, rel, &ignore, limits, &matcher) {
                        Ok((secrets, _)) if secrets.is_empty() => true,
                        Ok((secrets, _)) => {
                            eprintln!(
                                "dotlore: {}: not tracking {key}, it holds secrets: {}",
                                root.slug,
                                secrets.join(", ")
                            );
                            false
                        }
                        Err(e) => {
                            eprintln!("dotlore: {}: checking {key}: {e:#}", root.slug);
                            failed = true;
                            false
                        }
                    }
                });
                // A failed check is tried again next cycle.
                if patterns.is_empty() && !failed {
                    self.refused.insert(root.slug.clone(), key);
                } else {
                    self.refused.remove(&root.slug);
                }
            }
        }
        if current && patterns.is_empty() {
            return Ok(());
        }
        if !repo.has_main() {
            return Ok(());
        }
        if let Some(text) = new_ignore {
            fs::write(&ignore_path, text)?;
        }
        if !patterns.is_empty() && self.track_new_matches(root, &repo, &mut file, &patterns)? {
            project::write(&repo.staging, &file)?;
        }
        if !current {
            self.cfg
                .root_revs
                .insert(root.slug.clone(), project::BUILTIN_REV);
            self.save(g)?;
        }
        Ok(())
    }

    /// Effective sensitive patterns (`None` in config → `SECRET_PATTERNS`).
    pub fn sensitive_patterns(&self) -> Vec<String> {
        match &self.cfg.sensitive_patterns {
            Some(p) => p.clone(),
            None => lines_owned(project::SECRET_PATTERNS),
        }
    }

    /// Store the sensitive list: trimmed, empties dropped, deduplicated.
    /// An invalid line is rejected without writing config. A list equal to
    /// the builtin clears the override. While encryption is locked only an
    /// append of lines not starting with `!` is accepted (the UI gates it
    /// too): dropping a custom line, adding a `!` line or reordering would
    /// unmark files without the password. Builtin lines stay in the floor
    /// whatever the list says.
    pub fn set_sensitive_patterns(&mut self, patterns: Vec<String>) -> Result<()> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let key = "sensitive_patterns";
        let before = settings::gen_of(&self.cfg, key);
        let stored = settings::sensitive_override(&patterns)?;
        if stored == self.cfg.sensitive_patterns {
            return Ok(());
        }
        let locked = encryption_on(&self.cfg)
            && self
                .identity
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none();
        let next = stored
            .clone()
            .unwrap_or_else(|| lines_owned(project::SECRET_PATTERNS));
        let current = self.sensitive_patterns();
        let drops_custom = current
            .iter()
            .filter(|l| !project::SECRET_PATTERNS.contains(&l.as_str()))
            .any(|l| !next.contains(l));
        if locked && drops_custom {
            bail!("Unlock Dotlore to remove a sensitive pattern");
        }
        // A `!` line, or a reorder that moves one last (the last match wins),
        // shrinks what counts as sensitive too: only a plain append may pass.
        let appends =
            next.starts_with(&current) && next[current.len()..].iter().all(|l| !l.starts_with('!'));
        if locked && !appends {
            bail!("Unlock Dotlore to change sensitive exceptions");
        }
        self.cfg.sensitive_patterns = stored;
        self.save_setting(&g, key, before)
    }

    /// Matcher for the effective sensitive list. A stored list that no longer
    /// builds falls back to the builtin one. Built once per pattern list and
    /// shared: the key is compared on every call, so a reload or a settings
    /// merge that changes the list builds a new one.
    pub(crate) fn sensitive_matcher(&self) -> Arc<SensitiveMatcher> {
        let mut memo = self.matcher.lock().unwrap_or_else(PoisonError::into_inner);
        match &*memo {
            Some((key, m)) if *key == self.cfg.sensitive_patterns => Arc::clone(m),
            _ => {
                let m = Arc::new(sensitive_matcher_of(&self.cfg));
                *memo = Some((self.cfg.sensitive_patterns.clone(), Arc::clone(&m)));
                m
            }
        }
    }

    /// `slug`'s include-list and ignore text, the two inputs of the mirror walk.
    pub(crate) fn include_filter(&self, slug: &str) -> Result<(project::EntryList, String)> {
        let repo = self.repo_for(&self.root_cfg(slug)?)?;
        Ok((
            repo.project_file()?.tracked(),
            repo.ignore_text(&self.home_dir),
        ))
    }

    /// `slug`'s capture guard (see [`Repo::reinclude_guard`]).
    pub(crate) fn reinclude_guard(&self, slug: &str) -> Result<Option<mirror::ReincludeGuard>> {
        self.repo_for(&self.root_cfg(slug)?)?.reinclude_guard()
    }

    /// Effective ignore text (`None` in config → `DEFAULT_NEVER_IGNORE`).
    pub fn default_ignore(&self) -> String {
        self.cfg
            .default_ignore
            .clone()
            .unwrap_or_else(|| project::DEFAULT_NEVER_IGNORE.to_string())
    }

    pub fn set_default_ignore(&mut self, ignore: String) -> Result<()> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let key = "default_ignore";
        let before = settings::gen_of(&self.cfg, key);
        let stored = settings::ignore_override(ignore);
        if stored == self.cfg.default_ignore {
            return Ok(());
        }
        self.cfg.default_ignore = stored;
        self.save_setting(&g, key, before)
    }

    /// Write the global never-list into `slug`'s `.dotloreignore` and untrack
    /// every tracked path it now matches. Untracking (not deleting) is what
    /// lets peers keep their live copies when the change syncs.
    pub fn apply_default_ignore(&mut self, slug: &str) -> Result<RootStatus> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        let root = self.root_cfg(slug)?;
        let repo = self.repo_for(&root)?;
        let old = repo.ignore_text(&self.home_dir);
        let new = self.default_ignore();
        // The project list still follows, so its paths stay untracked.
        let effective = repo::join_ignore(&new, &repo.project_ignore_text());
        let ignore = mirror::build_ignore(&root.path, &effective)?;
        let file = self.untrack_newly_ignored(&root, &repo, &old, &ignore)?;
        project::write(&repo.staging, &file)?;
        fs::write(repo.staging.join(project::IGNORE_FILE), &new)?;
        let status = self.run_cycle(&cloud, &root, FetchMode::Normal);
        self.settle(&g, slug, &status)?;
        Ok(status)
    }

    /// `slug`'s own ignore list, on top of the never-list ("" when it has none).
    pub fn project_ignore(&self, slug: &str) -> Result<String> {
        Ok(self.repo_for(&self.root_cfg(slug)?)?.project_ignore_text())
    }

    /// Write `slug`'s own ignore list and untrack every tracked path the
    /// effective list now matches, like `apply_default_ignore`. The text is
    /// validated before anything is written: a committed line that does not
    /// build would fail every later cycle.
    pub fn set_project_ignore(&mut self, slug: &str, text: String) -> Result<RootStatus> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        let root = self.root_cfg(slug)?;
        let repo = self.repo_for(&root)?;
        let old = repo.ignore_text(&self.home_dir);
        let new = repo::join_ignore(&repo.never_ignore_text(), &text);
        let ignore = mirror::build_ignore(&root.path, &new)?;
        if text == repo.project_ignore_text() {
            return root_status(&repo);
        }
        let file = self.untrack_newly_ignored(&root, &repo, &old, &ignore)?;
        project::write(&repo.staging, &file)?;
        fs::write(repo.staging.join(project::PROJECT_IGNORE_FILE), &text)?;
        let status = self.run_cycle(&cloud, &root, FetchMode::Normal);
        self.settle(&g, slug, &status)?;
        Ok(status)
    }

    /// `root`'s include-list with every path `ignore` matches untracked:
    /// staged paths, plus the live ones the `old` ignore text let through.
    /// Untracking (not deleting) is what lets peers keep their live copies.
    fn untrack_newly_ignored(
        &self,
        root: &Root,
        repo: &Repo,
        old: &str,
        ignore: &ignore::gitignore::Gitignore,
    ) -> Result<project::ProjectFile> {
        let mut file = repo.project_file()?;
        let entries = file.tracked();
        // Staged paths too: a peer may hold them live even when this root does not.
        let mut rels: BTreeSet<PathBuf> = repo
            .git
            .ok(&["ls-files", "-z"])?
            .split('\0')
            .filter(|s| !s.is_empty() && !is_internal(s))
            .map(PathBuf::from)
            .filter(|p| entries.contains_rel(p))
            .collect();
        if root_present(&root.path) {
            let limits = Limits::from_config(&self.cfg);
            for (rel, _, _) in mirror::list_live(&root.path, &entries, old, limits, None)? {
                rels.insert(rel);
            }
        }
        let hits: BTreeSet<(PathBuf, bool)> = rels
            .iter()
            .filter_map(|rel| ignored_prefix(ignore, rel))
            .collect();
        for (rel, is_dir) in &hits {
            file.untrack_as(rel, Some(*is_dir))?;
        }
        Ok(file)
    }

    /// Effective per-file ceiling in MiB (`None` in config → 50).
    pub fn max_file_mb(&self) -> u64 {
        self.cfg.max_file_mb.unwrap_or(Limits::DEFAULT_MAX_FILE_MB)
    }

    pub fn set_max_file_mb(&mut self, mb: u64) -> Result<()> {
        // Peers drop a 0 limit on import, so it must never be stored.
        if mb == 0 {
            bail!("max file size must be at least 1 MB");
        }
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let key = "max_file_mb";
        let before = settings::gen_of(&self.cfg, key);
        if self.cfg.max_file_mb == Some(mb) {
            return Ok(());
        }
        self.cfg.max_file_mb = Some(mb);
        self.save_setting(&g, key, before)
    }

    /// Effective seed/add folder ceiling in MiB (`None` in config → 200).
    pub fn max_seed_folder_mb(&self) -> u64 {
        self.cfg
            .max_seed_folder_mb
            .unwrap_or(Limits::DEFAULT_MAX_SEED_FOLDER_MB)
    }

    pub fn set_max_seed_folder_mb(&mut self, mb: u64) -> Result<()> {
        // Peers drop a 0 limit on import, so it must never be stored.
        if mb == 0 {
            bail!("max folder size must be at least 1 MB");
        }
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let key = "max_seed_folder_mb";
        let before = settings::gen_of(&self.cfg, key);
        if self.cfg.max_seed_folder_mb == Some(mb) {
            return Ok(());
        }
        self.cfg.max_seed_folder_mb = Some(mb);
        self.save_setting(&g, key, before)
    }

    /// Effective trash size cap in MiB (`None` in config → 500).
    pub fn trash_max_mb(&self) -> u64 {
        self.cfg.trash_max_mb.unwrap_or(trash::DEFAULT_MAX_MB)
    }

    /// Store the trash cap and prune the trash down to it.
    pub fn set_trash_max_mb(&mut self, mb: u64) -> Result<()> {
        // Peers drop a cap under the floor on import, so it must never be stored.
        if mb < trash::MIN_MAX_MB {
            bail!(
                "the trash size limit must be at least {} MB",
                trash::MIN_MAX_MB
            );
        }
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let key = "trash_max_mb";
        let before = settings::gen_of(&self.cfg, key);
        if self.cfg.trash_max_mb == Some(mb) {
            return Ok(());
        }
        self.cfg.trash_max_mb = Some(mb);
        self.save_setting(&g, key, before)?;
        self.prune_trash_locked(&g);
        Ok(())
    }

    /// Rename project `slug` on every device, tracked here or only seen in
    /// the cloud. `None` or a blank name clears the override, so the project
    /// shows its default name again. An agent keeps its folder name.
    pub fn set_root_name(&mut self, slug: &str, name: Option<&str>) -> Result<()> {
        check_slug(slug)?;
        let name = name.map(str::trim).filter(|n| !n.is_empty());
        // Peers drop a name `clean_name` would change, so it must never be stored.
        if name.is_some_and(|n| cloud::clean_name(n) != n) {
            bail!("a project name can have at most 64 characters and no control characters");
        }
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        // A tracked root is checked first: `read_manifest` may sleep under the lock.
        let is_agent = match self.cfg.roots.iter().find(|r| r.slug == slug) {
            Some(root) => root.is_agent(&self.home_dir),
            None => match self.cloud().read_manifest(slug) {
                Some(m) => m.is_agent,
                None => bail!("no project with slug {slug}"),
            },
        };
        if is_agent {
            bail!("an agent keeps its folder name");
        }
        let key = format!("names.{slug}");
        let before = settings::gen_of(&self.cfg, &key);
        if self.cfg.display_names.get(slug).map(String::as_str) == name {
            return Ok(());
        }
        let names = &mut self.cfg.display_names;
        match name {
            Some(n) => names.insert(slug.to_string(), n.to_string()),
            None => names.remove(slug),
        };
        self.save_setting(&g, &key, before)
    }

    /// Prune the trash to its cap; the daemon runs this at startup.
    pub fn prune_trash(&mut self) -> Result<()> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        self.prune_trash_locked(&g);
        Ok(())
    }

    pub fn device_name(&self) -> String {
        self.cfg.device_name.clone()
    }

    pub fn device_id(&self) -> String {
        self.cfg.device_id.clone()
    }

    /// Saves this Mac's name and records it under every linked slug. A slug
    /// the cloud cannot take right now gets it on its next sync. Returns the
    /// name as stored, after trimming and `clean_name`.
    pub fn set_device_name(&mut self, name: &str) -> Result<String> {
        let name = cloud::clean_name(name.trim()).trim().to_string();
        if name.is_empty() {
            bail!("the device name cannot be empty");
        }
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        self.cfg.device_name = name.clone();
        self.save(&g)?;
        let cloud = self.cloud();
        for root in &self.cfg.roots {
            let _ = cloud.write_device_name(&root.slug, &self.cfg.device_id, &self.cfg.device_name);
        }
        Ok(name)
    }

    /// Every device the cloud folder knows of, this one included once it has
    /// a linked project.
    pub fn devices(&mut self) -> Result<Vec<cloud::DeviceInfo>> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let out = self.cloud().devices();
        drop(g);
        Ok(out)
    }

    /// The bytes of one exact `(live, sibling)` pair, envelopes opened when the codec can.
    pub fn conflict_sides(
        &mut self,
        slug: &str,
        live: &Path,
        sibling: &Path,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let repo = self.repo_for(&self.root_cfg(slug)?)?;
        let pair = conflict::list(&repo.git)?
            .into_iter()
            .find(|c| c.live == live && c.sibling == sibling)
            .ok_or_else(|| {
                anyhow!(
                    "{} is not a conflict sibling of {}",
                    sibling.display(),
                    live.display()
                )
            })?;
        let live_bytes = blob_bytes(&repo.git, &tree_entry(&repo.git, "HEAD", &pair.live)?.0)?;
        let live_bytes = opened(&repo, &pair.live, live_bytes);
        let other = blob_bytes(&repo.git, &tree_entry(&repo.git, "HEAD", &pair.sibling)?.0)?;
        let other = opened(&repo, &pair.sibling, other);
        drop(g);
        Ok((live_bytes, other))
    }

    /// Capture every version the resolver is about to display.
    pub fn open_resolution(&mut self, slug: &str, live: &Path) -> Result<ResolutionSnapshot> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        let root = self.root_cfg(slug)?;
        let repo = self.repo_for(&root)?;
        let snap = self.snapshot(&repo, &cloud, slug, live)?;
        drop(g);
        Ok(snap)
    }

    /// The whole plaintext of one conflict side by its pinned `blob`, for a
    /// side the snapshot held by size only. One this Mac cannot open is
    /// refused ([`mirror::Locked`]), never returned sealed.
    pub fn conflict_blob(&mut self, slug: &str, rel: &Path, blob: &str) -> Result<Vec<u8>> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let repo = self.repo_for(&self.root_cfg(slug)?)?;
        let bytes = opened(&repo, rel, blob_bytes(&repo.git, blob)?);
        drop(g);
        if crypt::is_envelope(&bytes) {
            return Err(anyhow::Error::new(mirror::Locked {
                paths: vec![rel.to_path_buf()],
            }));
        }
        Ok(bytes)
    }

    /// Save a resolution, but only if every version still matches `snapshot`.
    ///
    /// `selected_siblings` must be a subset of the siblings the snapshot
    /// displayed for exactly this live path; nothing else is ever deleted.
    pub fn resolve_conflict(
        &mut self,
        slug: &str,
        snapshot: &ResolutionSnapshot,
        selected_siblings: &[PathBuf],
        content: &[u8],
    ) -> Result<ResolveOutcome> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let cloud = self.cloud();
        if snapshot.slug != slug {
            bail!("snapshot belongs to {}, not {slug}", snapshot.slug);
        }
        let root = self.root_cfg(slug)?;
        let repo = self.repo_for(&root)?;

        // Finish whatever the last cycle left owing before reading versions.
        if let Some(mut tx) = repo.pending_tx(conflict::resolve_index)? {
            let outcome = tx.resume(&repo, &self.home_dir);
            // Read before `?`: `resume` runs an apply pass of its own.
            if tx.wrote_trash() {
                self.trash_written.store(true, Ordering::Relaxed);
            }
            match outcome? {
                // A closed gate only defers the publish to a later cycle.
                ResumeOutcome::Finished => self.publish_unless_refused(&repo, &cloud, slug)?,
                ResumeOutcome::Pending(_) => return Ok(ResolveOutcome::Pending),
                // A journal is still open, so no new transaction can start.
                // Re-show the refreshed state rather than claim a save.
                ResumeOutcome::Restart => {
                    let fresh = self.snapshot(&repo, &cloud, slug, &snapshot.live)?;
                    return Ok(ResolveOutcome::Stale(Box::new(fresh)));
                }
            }
        }

        let fresh = self.snapshot(&repo, &cloud, slug, &snapshot.live)?;
        if !same_versions(&fresh, snapshot) {
            return Ok(ResolveOutcome::Stale(Box::new(fresh)));
        }
        for s in selected_siblings {
            if !fresh.siblings.iter().any(|v| &v.path == s) {
                bail!(
                    "{} was not one of the siblings shown for {}",
                    s.display(),
                    snapshot.live.display()
                );
            }
        }
        // `conflict::resolve` commits unconditionally, and an empty commit is
        // an error; a no-op save is simply already done.
        // Not when the live side was over the cap: `live_bytes` is then an
        // empty placeholder, not the file.
        if selected_siblings.is_empty()
            && snapshot.live_too_large.is_none()
            && content == snapshot.live_bytes
        {
            return Ok(ResolveOutcome::Applied(root_status(&repo)?));
        }

        let key = provider_key(&cloud);
        let mut tx = repo.begin_tx(&key, "HEAD", conflict::resolve_index)?;
        conflict::resolve(&tx, &snapshot.live, selected_siblings, content)?;
        tx.set_target(&repo)?;
        let left = tx.apply(&repo, &self.home_dir);
        // Read before `?`, so a pending or failed apply still counts (the
        // flag is set even when a pass fails part-way).
        if tx.wrote_trash() {
            self.trash_written.store(true, Ordering::Relaxed);
        }
        if !left?.is_empty() {
            return Ok(ResolveOutcome::Pending);
        }
        tx.finalize(&repo)?;
        self.publish_unless_refused(&repo, &cloud, slug)?;
        let status = root_status(&repo)?;
        self.settle(&g, slug, &status)?;
        Ok(ResolveOutcome::Applied(status))
    }

    /// Restore a trash pass, or the file or folder at `rel` inside it, into
    /// the live root of `slug` on the user's request. Restored copies stay in
    /// the trash; the next cycle publishes what was written. A `KeepBoth`
    /// copy the include-list does not cover becomes a tracked entry, and a
    /// cycle runs at once. If that step fails, the result is still `Done`,
    /// with `tracked` empty and the error in `track_error`.
    ///
    /// `Ask` writes nothing at all when any live file differs, and returns
    /// those rels so the user can pick `Replace` or `KeepBoth` for the batch.
    /// A removed project, an initializing root and a missing root folder are
    /// refused. Every write goes through [`mirror::restore_to_root`], and its
    /// first error aborts: a failed trash copy of a displaced file is never
    /// swallowed.
    pub fn restore_from_trash(
        &mut self,
        slug: &str,
        day: &str,
        pass: &str,
        rel: Option<&str>,
        choice: RestoreChoice,
    ) -> Result<RestoreResult> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let Some(root) = self.cfg.roots.iter().find(|r| r.slug == slug).cloned() else {
            bail!("{slug} was removed from Dotlore; its trash can no longer be restored");
        };
        if root.initializing {
            bail!("cannot restore into {slug} yet; wait until this project finishes linking");
        }
        if !fs::symlink_metadata(&root.path).is_ok_and(|md| md.is_dir()) {
            bail!("the project folder {} is missing", root.path.display());
        }
        let pass_dir = trash::pass_dir(&self.home, slug, day, pass)?;
        if let Some(rel) = rel {
            trash::item_path(&self.home, slug, day, pass, rel)?;
        }
        let rels = trash::files_under(&pass_dir, rel)?;
        if rels.is_empty() {
            bail!("nothing to restore in this trash item");
        }

        // Through the codec: a trash copy kept sealed (locked at the time)
        // is restored as its plaintext.
        let staging = self.home.join("repos").join(slug);
        let codec = self.codec_for(&staging)?;
        if choice == RestoreChoice::Ask {
            let mut existing = Vec::new();
            for rel in &rels {
                let preview = mirror::restore_preview_codec(
                    &root.path,
                    Path::new(rel),
                    &pass_dir.join(rel),
                    Some(&codec),
                )?;
                if preview == mirror::Restored::Exists {
                    existing.push(rel.clone());
                }
            }
            if !existing.is_empty() {
                return Ok(RestoreResult::Existing { rels: existing });
            }
        }
        let on_existing = match choice {
            RestoreChoice::Ask => mirror::OnExisting::Ask,
            RestoreChoice::Replace => mirror::OnExisting::Replace,
            RestoreChoice::KeepBoth => mirror::OnExisting::KeepBoth,
        };
        let displaced = repo::trash_dir(&self.home, slug, SystemTime::now());
        let (mut restored, mut unchanged, mut skipped) = (Vec::new(), Vec::new(), Vec::new());
        for rel in rels {
            let src = pass_dir.join(&rel);
            match mirror::restore_to_root_codec(
                &root.path,
                Path::new(&rel),
                &src,
                &displaced,
                on_existing,
                Some(&codec),
            )? {
                mirror::Restored::Written(to) => restored.push(RestoredFile {
                    to: crate::portable::git_rel(&to),
                    from: rel,
                }),
                mirror::Restored::Same => unchanged.push(rel),
                // `Exists` only if a live file changed after the `Ask` preview.
                mirror::Restored::Skipped | mirror::Restored::Exists => skipped.push(rel),
            }
        }
        // The files are written: a tracking failure is reported, never
        // returned, or the user would retry and get a second `.restored` copy.
        let (tracked, kept_local, track_error) =
            match self.track_restored_copies(&g, &root, &restored) {
                Ok((tracked, kept_local)) => (tracked, kept_local, None),
                Err(e) => (Vec::new(), Vec::new(), Some(format!("{e:#}"))),
            };
        Ok(RestoreResult::Done {
            restored,
            unchanged,
            skipped,
            tracked,
            kept_local,
            track_error,
        })
    }

    /// Add each `KeepBoth` copy the include-list does not cover as a tracked
    /// file entry, then run a cycle so it syncs. Runs under the caller's
    /// lock; returns the rels it added and the copies it left untracked
    /// (sensitive, or under a `Removed` record), so a secret is never
    /// published without the confirmation [`Engine::track_entry`] asks for.
    ///
    /// Every fallible step runs before or at `project::write`: the cycle
    /// reports through its status, and `settle` can only fail saving the
    /// config for an initializing root, which `restore_from_trash` refuses.
    /// So an error means nothing was added.
    fn track_restored_copies(
        &mut self,
        g: &HomeLock,
        root: &Root,
        restored: &[RestoredFile],
    ) -> Result<(Vec<String>, Vec<String>)> {
        if restored.iter().all(|r| r.to == r.from) {
            return Ok((Vec::new(), Vec::new()));
        }
        let repo = self.repo_for(root)?;
        let mut file = repo.project_file()?;
        let entries = file.tracked();
        let matcher = self.sensitive_matcher();
        let secret = |rel: &str| matcher.classify(Path::new(rel)) == Some(Sensitivity::Secret);
        // A copy of a secret is still one: the `.restored` rename stops
        // exact-name patterns such as `auth.json` from matching the copy.
        // An explicit untrack of the copy's path or a parent folder stands.
        let untracked = |rel: &str| {
            Path::new(rel).ancestors().any(|p| {
                let key = p.to_string_lossy();
                [key.to_string(), format!("{key}/")].iter().any(|k| {
                    file.entries
                        .get(k)
                        .is_some_and(|rec| rec.state == State::Removed)
                })
            })
        };
        let (kept, added): (Vec<&RestoredFile>, Vec<&RestoredFile>) = restored
            .iter()
            .filter(|r| r.to != r.from && !entries.contains_rel(Path::new(&r.to)))
            .partition(|r| secret(&r.from) || secret(&r.to) || untracked(&r.to));
        let kept_local: Vec<String> = kept.into_iter().map(|r| r.to.clone()).collect();
        let tracked: Vec<String> = added.into_iter().map(|r| r.to.clone()).collect();
        if tracked.is_empty() {
            return Ok((tracked, kept_local));
        }
        let gen = file
            .entries
            .values()
            .map(|e| e.gen)
            .max()
            .unwrap_or(0)
            .saturating_add(1);
        for rel in &tracked {
            file.entries.insert(
                rel.clone(),
                project::EntryRecord {
                    gen,
                    state: State::Tracked,
                },
            );
        }
        project::write(&repo.staging, &file)?;
        let status = self.run_cycle(&self.cloud(), root, FetchMode::Normal);
        self.settle(g, &root.slug, &status)?;
        Ok((tracked, kept_local))
    }

    /// The versions of `rel` in the local staging history of `main`, newest
    /// first, at most 200. Only history this Mac's staging repo holds.
    pub fn file_history(&mut self, slug: &str, rel: &str) -> Result<Vec<HistoryVersion>> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let repo = self.repo_for(&self.root_cfg(slug)?)?;
        let rel = Path::new(rel);
        check_history_rel(&repo, rel)?;
        if !repo.has_main() {
            return Ok(Vec::new());
        }
        let names = self.history_names(slug);
        Ok(repo
            .path_log(MAIN, rel, 200)?
            .into_iter()
            .map(|e| HistoryVersion {
                device_name: event_device_name(&names, &e),
                deleted: e.blob.is_none(),
                bytes_len: None,
                time: e.time,
                commit: e.commit,
            })
            .collect())
    }

    /// Tracked files absent from `main`, newest deletion first, at most 500.
    pub fn deleted_files(&mut self, slug: &str) -> Result<Vec<DeletedFile>> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let repo = self.repo_for(&self.root_cfg(slug)?)?;
        let names = self.history_names(slug);
        Ok(repo
            .deleted_paths(500)?
            .into_iter()
            .map(|(rel, e)| DeletedFile {
                rel: crate::portable::git_rel(&rel),
                device_name: event_device_name(&names, &e),
                deleted_at: e.time,
                commit: e.commit,
            })
            .collect())
    }

    /// The bytes of `rel` at `commit`, which must be on `main`. Over
    /// `max_bytes` only the size is read, so a huge blob is never loaded.
    /// An envelope is opened and both size and bytes are its plaintext's;
    /// one this Mac cannot open is a [`mirror::Locked`] error.
    pub fn read_history_file(
        &mut self,
        slug: &str,
        rel: &str,
        commit: &str,
        max_bytes: u64,
    ) -> Result<HistoryFile> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let repo = self.repo_for(&self.root_cfg(slug)?)?;
        let (oid, _) = history_blob(&repo, Path::new(rel), commit)?;
        let size = repo.git.ok(&["cat-file", "-s", &oid])?;
        let mut bytes_len: u64 = size
            .parse()
            .with_context(|| format!("unexpected blob size {size:?}"))?;
        // An envelope's plaintext is this much shorter, so one that may
        // still fit is read whole.
        let overhead = (crypt::HEADER_LEN + POLY1305_TAG_LEN) as u64;
        if bytes_len > max_bytes.saturating_add(overhead) {
            return Ok(HistoryFile {
                bytes_len,
                bytes: None,
            });
        }
        let mut bytes = blob_bytes(&repo.git, &oid)?;
        if crypt::is_envelope(&bytes) {
            let rel = Path::new(rel);
            bytes = match repo.codec() {
                Some(codec) => codec.open(rel, &bytes)?,
                None => None,
            }
            .ok_or_else(|| {
                anyhow::Error::new(mirror::Locked {
                    paths: vec![rel.to_path_buf()],
                })
            })?;
            bytes_len = bytes.len() as u64;
        }
        Ok(HistoryFile {
            bytes_len,
            bytes: (bytes_len <= max_bytes).then_some(bytes),
        })
    }

    /// Write the version of `rel` at `commit` into the live root, with the
    /// guards and choices of [`Engine::restore_from_trash`]. `commit` must be
    /// on `main` and leave a regular file at `rel`; a version that deleted
    /// the file has nothing to restore. The next cycle commits and publishes
    /// the write.
    pub fn restore_from_history(
        &mut self,
        slug: &str,
        rel: &str,
        commit: &str,
        choice: RestoreChoice,
    ) -> Result<RestoreResult> {
        let g = config::lock(&self.home)?;
        self.reload(&g)?;
        let Some(root) = self.cfg.roots.iter().find(|r| r.slug == slug).cloned() else {
            bail!("{slug} was removed from Dotlore; its history can no longer be restored");
        };
        if root.initializing {
            bail!("cannot restore into {slug} yet; wait until this project finishes linking");
        }
        if !fs::symlink_metadata(&root.path).is_ok_and(|md| md.is_dir()) {
            bail!("the project folder {} is missing", root.path.display());
        }
        let repo = self.repo_for(&root)?;
        let rel_path = Path::new(rel);
        let (oid, executable) = history_blob(&repo, rel_path, commit)?;
        let state = FileState {
            bytes: blob_bytes(&repo.git, &oid)?,
            executable,
        };
        let on_existing = match choice {
            RestoreChoice::Ask => mirror::OnExisting::Ask,
            RestoreChoice::Replace => mirror::OnExisting::Replace,
            RestoreChoice::KeepBoth => mirror::OnExisting::KeepBoth,
        };
        let displaced = repo::trash_dir(&self.home, slug, SystemTime::now());
        let out = mirror::restore_state_to_root_codec(
            &root.path,
            rel_path,
            &state,
            &displaced,
            on_existing,
            repo.codec(),
        )?;
        // Only a `Replace` that kept the live file creates the pass folder;
        // one left by an earlier write this second only costs a prune.
        if displaced.is_dir() {
            self.trash_written.store(true, Ordering::Relaxed);
        }
        let (mut restored, mut unchanged, mut skipped) = (Vec::new(), Vec::new(), Vec::new());
        match out {
            mirror::Restored::Exists if choice == RestoreChoice::Ask => {
                return Ok(RestoreResult::Existing {
                    rels: vec![rel.to_string()],
                });
            }
            mirror::Restored::Written(to) => restored.push(RestoredFile {
                to: crate::portable::git_rel(&to),
                from: rel.to_string(),
            }),
            mirror::Restored::Same => unchanged.push(rel.to_string()),
            mirror::Restored::Skipped | mirror::Restored::Exists => skipped.push(rel.to_string()),
        }
        // As in `restore_from_trash`: the file is written, so a tracking
        // failure is reported, never returned.
        let (tracked, kept_local, track_error) =
            match self.track_restored_copies(&g, &root, &restored) {
                Ok((tracked, kept_local)) => (tracked, kept_local, None),
                Err(e) => (Vec::new(), Vec::new(), Some(format!("{e:#}"))),
            };
        Ok(RestoreResult::Done {
            restored,
            unchanged,
            skipped,
            tracked,
            kept_local,
            track_error,
        })
    }

    /// Device id to display name for history rows: the cloud's names, with
    /// this Mac's current name for its own id.
    fn history_names(&self, slug: &str) -> std::collections::HashMap<String, String> {
        let mut names = self.cloud().device_names(slug);
        names.insert(self.cfg.device_id.clone(), self.cfg.device_name.clone());
        names
    }

    // --- locked helpers ---------------------------------------------------

    fn link_root_locked(
        &mut self,
        g: &HomeLock,
        cloud: &Cloud,
        slug: &str,
        path: &Path,
    ) -> Result<RootStatus> {
        let path = self.check_link_target(cloud, slug, path)?;
        self.check_unregistered(slug, &path)?;
        self.link_tail(g, cloud, slug, path)
    }

    /// The checks Link and relocate share: a valid slug with a readable
    /// manifest, and a resolved target that is a directory outside the state
    /// home and the provider folder. Returns the resolved target.
    fn check_link_target(&self, cloud: &Cloud, slug: &str, path: &Path) -> Result<PathBuf> {
        check_slug(slug)?;
        cloud.read_manifest(slug).ok_or_else(|| {
            anyhow!(
                "no readable manifest for {slug} in {}",
                cloud.base.display()
            )
        })?;
        let path = resolve_target(path)?;
        match fs::symlink_metadata(&path) {
            Ok(md) if md.is_dir() => {}
            Ok(_) => bail!("{} is not a directory", path.display()),
            Err(e) => return Err(e).with_context(|| format!("{} is missing", path.display())),
        }
        self.check_placement(&path)?;
        Ok(path)
    }

    /// The relocate-only checks around [`Engine::check_link_target`], all
    /// read-only: the slug is a tracked project whose folder is missing, the
    /// new folder would not be an agent, cloud writes and git are available,
    /// no rejoin is pending, the new folder is no other root's, and no sync
    /// left a journal behind (a missing staging repo has none, so a relocate
    /// that failed half-way can be retried). Returns the resolved target.
    fn check_relocate(&self, cloud: &Cloud, slug: &str, path: &Path) -> Result<PathBuf> {
        let root = self.root_cfg(slug)?;
        if root_present(&root.path) {
            bail!(
                "{slug} is not missing: {} still exists",
                root.path.display()
            );
        }
        if root.is_agent(&self.home_dir) || is_catalog_agent(&self.home_dir, &root.path) {
            bail!("{slug} is an agent folder and cannot move");
        }
        if !cloud.gate().is_open() {
            return Err(anyhow::Error::new(CloudRefused));
        }
        if let Some(msg) = &self.epoch_error {
            bail!("{msg}");
        }
        if self.awaiting_rejoin(slug) {
            bail!("{slug} is waiting to rejoin the cloud folder");
        }
        if git::which_git().is_none() {
            bail!("git was not found");
        }
        let path = self.check_link_target(cloud, slug, path)?;
        let target = Root {
            slug: slug.to_string(),
            path: path.clone(),
            initializing: true,
        };
        if target.is_agent(&self.home_dir) || is_catalog_agent(&self.home_dir, &path) {
            bail!("{} is an agent folder", path.display());
        }
        if crate::portable::same_path(&root.path, &path) {
            bail!("{slug} is already tracked at {}", path.display());
        }
        if let Some(r) = self
            .cfg
            .roots
            .iter()
            .find(|r| crate::portable::same_path(&r.path, &path))
        {
            bail!("{} is already tracked as {}", path.display(), r.slug);
        }
        let journal = self
            .home
            .join("repos")
            .join(slug)
            .join(".git")
            .join("dotlore-apply.json");
        match fs::symlink_metadata(&journal) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            _ => bail!(
                "A sync of this project did not finish. Put the folder back at its old path \
                 and retry, or unlink it and link it again."
            ),
        }
        Ok(path)
    }

    /// The changes Link and relocate share, in this order: archive the old
    /// staging repo, start a fresh one, name this device in the cloud,
    /// register `path` (replacing any same-slug entry), then one cycle.
    fn link_tail(
        &mut self,
        g: &HomeLock,
        cloud: &Cloud,
        slug: &str,
        path: PathBuf,
    ) -> Result<RootStatus> {
        // No `.dotloreignore`, no `.dotloreproject`, and no local first
        // commit: all three arrive with the history the creating device
        // published.
        self.archive_stale_staging(slug)?;
        Repo::init(
            &self.home,
            slug,
            &path,
            &self.cfg.device_name,
            &self.cfg.device_id,
        )?;
        cloud.write_device_name(slug, &self.cfg.device_id, &self.cfg.device_name)?;
        let root = Root {
            slug: slug.to_string(),
            path,
            initializing: true,
        };
        self.register(g, root.clone())?;
        let status = self.run_cycle(cloud, &root, FetchMode::Normal);
        self.settle(g, slug, &status)?;
        Ok(status)
    }

    /// The only cycle that may skip on a clean mark, and the only one that
    /// sets one. The mark is taken out first, so any early return or error
    /// leaves the root without one.
    fn sync_root_locked(
        &mut self,
        g: &HomeLock,
        cloud: &Cloud,
        slug: &str,
        watch: Option<WatchGen>,
    ) -> Result<RootStatus> {
        let mark = self.marks.remove(slug);
        let root = self.root_cfg(slug)?;
        // A rejoin re-adds it later; its repo is not opened before then.
        if self.epoch_error.is_none() && self.awaiting_rejoin(slug) {
            self.stat_caches.remove(slug);
            self.record_change_key(slug, &RootStatus::Pending, &CycleFacts::default(), false);
            return Ok(RootStatus::Pending);
        }
        // Best-effort: a failure here must not stop the root's sync.
        if let Err(e) = self.migrate_root(g, &root) {
            eprintln!("dotlore: migrate {slug}: {e:#}");
        }
        let print = self.settings_print(cloud, &root);
        let mut cache = match self.stat_caches.remove(slug) {
            Some((was, cache)) if was == print => cache,
            _ => mirror::StatCache::default(),
        };
        let (status, facts) = self.run_cycle_from(
            cloud,
            &root,
            FetchMode::Normal,
            mark.as_ref(),
            watch,
            Some(&mut cache),
        );
        self.stat_caches.insert(slug.to_string(), (print, cache));
        self.settle(g, slug, &status)?;
        match mark {
            // Either skip is a clean finish against `watch`: a watcher skip
            // already holds it, and a C1-C9 skip's mirror pass ran after
            // the read. Without this, a publish echo or a light sweep would
            // end watcher skips until the next full cycle.
            Some(mut mark) if facts.skipped => {
                mark.skipped = true;
                mark.watch_skipped = facts.watch_skipped;
                // Same rule as `mark_clean`: a root with an evicted file keeps
                // running its mirror pass, so `ask_icloud` keeps asking.
                mark.watch = watch.filter(|_| mark.evicted.is_empty());
                self.marks.insert(slug.to_string(), mark);
            }
            _ => self.mark_clean(cloud, &root, &status, facts, watch),
        }
        Ok(status)
    }

    /// Record `root`'s clean mark after a full cycle and its settle: after
    /// the last git write and the publish, so neither moves it. Nothing for
    /// a status other than Synced or Conflicts, a cycle that did not capture
    /// the live root, or a slug with no manifest in the cloud. `watch` is
    /// the pair read before the cycle, never one read now, and is dropped
    /// while another device's bundle or stub is not consumed yet.
    fn mark_clean(
        &mut self,
        cloud: &Cloud,
        root: &Root,
        status: &RootStatus,
        facts: CycleFacts,
        watch: Option<WatchGen>,
    ) {
        if !matches!(status, RootStatus::Synced | RootStatus::Conflicts(_)) || !facts.captured {
            return;
        }
        // Windows: a file another program held was not read. No mark, so
        // the next cycle runs its mirror pass and captures it once released
        // (closing a file is no watcher event).
        if !facts.in_use.is_empty() {
            return;
        }
        let Ok(repo) = self.repo_for(root) else {
            return;
        };
        if repo.has_journal() {
            return;
        }
        let listing = cloud.bundle_listing(&root.slug);
        if !listing.manifest {
            return;
        }
        // C1, C2: an unconsumed peer bundle or stub keeps the root off the
        // watcher skip, so each poll's full cycle asks brctl for it again.
        // So does an evicted live file: its mirror pass asks for it.
        let covers = repo.consumed_covers(
            &listing,
            &provider_key(cloud),
            &cloud.base,
            &self.cfg.device_id,
        );
        let mut skipped_too_large = facts.skipped_too_large;
        skipped_too_large.sort();
        let mut skipped_symlinks = facts.skipped_symlinks;
        skipped_symlinks.sort();
        let mut evicted = facts.evicted;
        evicted.sort();
        let watched = covers && evicted.is_empty();
        let mark = CleanMark {
            staging: repo.staging_fingerprint(),
            settings: self.settings_print(cloud, root),
            skipped_too_large,
            skipped_symlinks,
            evicted,
            listing,
            status: status.clone(),
            main: facts.main,
            skipped: false,
            watch_skipped: false,
            watch: watch.filter(|_| watched),
        };
        self.marks.insert(root.slug.clone(), mark);
    }

    /// The C6 inputs of a cycle of `root` against `cloud`.
    fn settings_print(&self, cloud: &Cloud, root: &Root) -> SettingsPrint {
        SettingsPrint {
            provider_key: provider_key(cloud),
            base: cloud.base.clone(),
            device_id: self.cfg.device_id.clone(),
            device_name: self.cfg.device_name.clone(),
            root: root.path.clone(),
            max_file_mb: self.max_file_mb(),
            max_seed_folder_mb: self.max_seed_folder_mb(),
            sensitive: self.sensitive_patterns(),
        }
    }

    fn recover_root_locked(
        &mut self,
        g: &HomeLock,
        cloud: &Cloud,
        slug: &str,
    ) -> Result<RootStatus> {
        self.marks.remove(slug);
        self.stat_caches.remove(slug);
        // The registration is preserved: recovery is not remove + re-link.
        let root = self.root_cfg(slug)?;
        if git::which_git().is_none() {
            self.set_change_key(slug, &RootStatus::GitMissing, &CycleFacts::default());
            return Ok(RootStatus::GitMissing);
        }
        let staging = self.home.join("repos").join(slug);

        if staging.exists() {
            let dst = self
                .home
                .join("recovery")
                .join(format!("{slug}-{}", unique_id()));
            copy_tree(&staging, &dst)?;
            verify_copy(&staging, &dst)
                .with_context(|| format!("verifying the backup at {}", dst.display()))?;
            // Fail closed: unpublished work we cannot read is not work the
            // cloud has. Both the backup and the live root stay untouched.
            for name in ["dotlore-apply.json", "dotlore-state.json"] {
                let p = dst.join(".git").join(name);
                if p.exists()
                    && serde_json::from_slice::<serde_json::Value>(&fs::read(&p)?).is_err()
                {
                    bail!(
                        "{name} could not be read; the staging repo was copied to {} and \
                         nothing was changed",
                        dst.display()
                    );
                }
            }
            let bg = Git::new(dst.clone(), &self.cfg.device_name, &self.cfg.device_id);
            if !bg.run(&["rev-parse", "--git-dir"])?.status.success() {
                bail!(
                    "the staging repo for {slug} is unreadable; it was copied to {} and \
                     nothing was changed. Unpublished commits there cannot be recovered \
                     automatically.",
                    dst.display()
                );
            }
        }

        let usable = Repo::open(
            &self.home,
            slug,
            &root.path,
            &self.cfg.device_name,
            &self.cfg.device_id,
        )
        .map(|r| {
            r.git
                .run(&["rev-parse", "--git-dir"])
                .map(|o| o.status.success())
                .unwrap_or(false)
        })
        .unwrap_or(false);

        // A staging repo that is present but unopenable never reaches here:
        // the backup is a byte copy of it, so the check above already refused.
        // What is left is the staging directory being gone entirely, and then
        // the cloud — this device's own bundles included — is the history.
        if !usable {
            Repo::init(
                &self.home,
                slug,
                &root.path,
                &self.cfg.device_name,
                &self.cfg.device_id,
            )?;
        }

        // Recovery fetches this device's own bundles too; a normal cycle has
        // no use for them, but here they may be the only copy left.
        let status = self.run_cycle(cloud, &root, FetchMode::Recovery);
        self.settle(g, slug, &status)?;
        Ok(status)
    }

    /// The cycle, with any failure turned into `Error` so the journal and the
    /// pinned objects survive for the next attempt. Records the root's
    /// change key whatever the outcome. Never skips, and drops the root's
    /// clean mark.
    fn run_cycle(&mut self, cloud: &Cloud, root: &Root, mode: FetchMode) -> RootStatus {
        self.marks.remove(&root.slug);
        self.stat_caches.remove(&root.slug);
        self.run_cycle_from(cloud, root, mode, None, None, None).0
    }

    /// [`Engine::run_cycle`] that may skip on `mark` (whole, when `watch`
    /// allows) and reads the live root through `cache` when given,
    /// returning the facts.
    /// A skip fills `facts` from the mark, so the change key comes out
    /// bit-identical and the stuck counter does not move.
    fn run_cycle_from(
        &mut self,
        cloud: &Cloud,
        root: &Root,
        mode: FetchMode,
        mark: Option<&CleanMark>,
        watch: Option<WatchGen>,
        cache: Option<&mut mirror::StatCache>,
    ) -> (RootStatus, CycleFacts) {
        let mut facts = CycleFacts::default();
        // A closed gate is a wait, not a failure: `Pending`, no clean mark
        // (only Synced and Conflicts get one) and no stuck bump.
        let mut refused = false;
        let status = match self.cycle(cloud, root, mode, mark, watch, cache, &mut facts) {
            Ok(s) => s,
            Err(e) if is_refused(&e) => {
                refused = true;
                RootStatus::Pending
            }
            // Sealing missed a Secret path: the reseal rule fixes the tip on
            // the next cycle, so wait rather than fail.
            Err(e) if e.downcast_ref::<PlaintextRefused>().is_some() => {
                eprintln!("dotlore: {}: {e:#}", root.slug);
                RootStatus::Pending
            }
            Err(e) => RootStatus::Error(format!("{e:#}")),
        };
        if self.grace_wanted.swap(false, Ordering::SeqCst) {
            if let Err(e) = self.start_grace() {
                eprintln!("dotlore: epoch grace: {e:#}");
            }
        }
        self.record_change_key(&root.slug, &status, &facts, !refused);
        (status, facts)
    }

    /// Hash `status`, `facts`, the root's held count, its "cannot exist"
    /// report lines and the settings that shape its file rows into its
    /// change key. No git; one file read.
    fn set_change_key(&mut self, slug: &str, status: &RootStatus, facts: &CycleFacts) {
        self.record_change_key(slug, status, facts, true);
    }

    /// [`Engine::set_change_key`]; `stuck` false never bumps the stuck
    /// counter (a cycle that waited on the cloud gate is not stuck).
    fn record_change_key(
        &mut self,
        slug: &str,
        status: &RootStatus,
        facts: &CycleFacts,
        stuck: bool,
    ) {
        let mut too_large = facts.skipped_too_large.clone();
        too_large.sort();
        let mut symlinks = facts.skipped_symlinks.clone();
        symlinks.sort();
        let mut evicted = facts.evicted.clone();
        evicted.sort();
        let mut h = DefaultHasher::new();
        serde_json::to_string(status)
            .unwrap_or_default()
            .hash(&mut h);
        facts.main.as_deref().unwrap_or("").hash(&mut h);
        too_large.hash(&mut h);
        symlinks.hash(&mut h);
        evicted.hash(&mut h);
        self.max_file_mb().hash(&mut h);
        self.sensitive_patterns().hash(&mut h);
        // From the ledger file, never from `facts`: a skipped cycle rebuilds
        // those from the clean mark, and the count must not flip `rev` there.
        self.held_count(slug).ok().hash(&mut h);
        // Only when there are any (never on Linux), so a Mac key is
        // unchanged.
        let cannot_exist = self.cannot_exist(slug);
        if !cannot_exist.is_empty() {
            cannot_exist.hash(&mut h);
        }
        // Nothing above came from the live folder, yet the UI still lists it.
        if stuck
            && !facts.captured
            && !matches!(status, RootStatus::Synced | RootStatus::Conflicts(_))
        {
            self.stuck_cycles += 1;
            self.stuck_cycles.hash(&mut h);
        }
        self.change_keys
            .insert(slug.to_string(), format!("{:016x}", h.finish()));
    }

    fn cycle(
        &self,
        cloud: &Cloud,
        root: &Root,
        mode: FetchMode,
        mark: Option<&CleanMark>,
        watch: Option<WatchGen>,
        cache: Option<&mut mirror::StatCache>,
        facts: &mut CycleFacts,
    ) -> Result<RootStatus> {
        if git::which_git().is_none() {
            return Ok(RootStatus::GitMissing);
        }
        if let Some(msg) = &self.epoch_error {
            return Ok(RootStatus::Error(msg.clone()));
        }
        if !self
            .home
            .join("repos")
            .join(&root.slug)
            .join(".git")
            .exists()
        {
            bail!("{} has no staging repo; re-link this project", root.slug);
        }
        let repo = self.repo_for(root)?;

        // Before resuming anything: `mirror::apply_to_root` creates missing
        // parent directories and treats a missing file as "absent", so
        // resuming a journalled apply against a root the user deleted would
        // quietly recreate it. A project folder must already exist; a missing
        // one is a root the user moved, never a deletion to publish.
        if !root_present(&root.path) {
            return Ok(RootStatus::RootMissing);
        }
        // An unmounted cloud folder (a Google account signed out) must not be
        // recreated as a plain local folder the provider never uploads.
        let provider = match &self.cfg.provider_dir {
            Some(p) => canonical(p),
            None => cloud.base.parent().unwrap_or(&cloud.base).to_path_buf(),
        };
        if !provider.is_dir() {
            bail!("provider folder {} is missing", provider.display());
        }
        // Nothing is written or fetched through a closed gate, and own
        // bundles vanishing since the gate was evaluated close it here,
        // before this cycle's first write.
        self.refuse_if_lost(cloud, &root.slug)?;
        cloud.write_device_name(&root.slug, &self.cfg.device_id, &self.cfg.device_name)?;
        let key = provider_key(cloud);

        // The mirror must never run while a journalled apply is pending: that
        // path resumes first, exactly as before, and captures afterwards.
        let journal = repo.has_journal();
        // The unlock pass, with no journal pending: before the watcher skip
        // and the mirror pass, so the pass then captures the files it wrote
        // with the codec cache already filled. Whatever it changed must reach
        // the publish below, so this cycle skips nothing.
        let (mark, watch) = if !journal && self.unlock_pass(&repo, &root.slug) {
            (None, None)
        } else {
            (mark, watch)
        };
        let report = if journal {
            None
        } else {
            // The watcher skip first: it saves the mirror pass too.
            if let Some(mark) = mark.filter(|_| watch.is_some()) {
                let staging = repo.staging_fingerprint();
                if can_watch_skip(mark, watch, &staging, &self.settings_print(cloud, root)) {
                    facts.watch_skipped = true;
                    return Ok(skip_on(mark, facts));
                }
            }
            let report = match cache {
                Some(cache) => repo.mirror_pass_cached(&self.home_dir, cache)?,
                None => repo.mirror_pass(&self.home_dir)?,
            };
            // Before any skip: a placeholder that is still there is asked
            // for again once its throttle has run out.
            self.ask_icloud(&repo, &root.slug, &report.evicted, true);
            // Windows: a file another program holds was not read, so the
            // report cannot say it is unchanged. The full cycle then records
            // no mark (`mark_clean`), and the released file is captured
            // without waiting for an unrelated watcher event.
            if let Some(mark) = mark.filter(|_| report.in_use.is_empty()) {
                let seen = self.observe(&repo, cloud, &key, root, &report);
                if can_skip(Some(mark), &seen) {
                    return Ok(skip_on(mark, facts));
                }
            }
            Some(report)
        };

        // The cloud lost this slug under us: list it again so other devices
        // can link it; `publish` then sends the whole history.
        facts.main = repo.git.rev("refs/heads/main");
        #[cfg(feature = "bench-counters")]
        if facts.main.is_some() {
            eprintln!("dotlore-bench: has_bundles {}", root.slug);
        }
        if facts.main.is_some() && !cloud.has_bundles(&root.slug, &self.cfg.device_id)? {
            cloud.write_manifest_once(&Manifest {
                slug: root.slug.clone(),
                display_name: root
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| root.slug.clone()),
                is_agent: root.is_agent(&self.home_dir),
            })?;
            cloud.write_device_name(&root.slug, &self.cfg.device_id, &self.cfg.device_name)?;
        }

        let pending_tx = if journal {
            repo.pending_tx(conflict::resolve_index)?
        } else {
            None
        };
        let pending = match pending_tx {
            Some(mut tx) => {
                let outcome = tx.resume(&repo, &self.home_dir);
                // Read before `?`: `resume` runs an apply pass of its own.
                if tx.wrote_trash() {
                    self.trash_written.store(true, Ordering::Relaxed);
                }
                match outcome? {
                    // Nothing was applied and `main` never moved: redo the
                    // merges on this transaction. No `commit_local` — the
                    // journal's baseline is the one the live root still
                    // matches, and local edits are picked up by the apply's
                    // reconciliation or by the next cycle.
                    ResumeOutcome::Restart => Some(tx),
                    ResumeOutcome::Finished => {
                        self.refuse_if_lost(cloud, &root.slug)?;
                        // The journal is gone: the unlock pass may run, and
                        // this publish carries its commit.
                        self.unlock_pass(&repo, &root.slug);
                        repo.publish(cloud)?;
                        None
                    }
                    ResumeOutcome::Pending(_) => {
                        self.ask_icloud(&repo, &root.slug, tx.evicted(), false);
                        return Ok(stalled(&root.slug, &tx));
                    }
                }
            }
            None => None,
        };

        if pending.is_none() && root_present(&root.path) {
            // This cycle's mirror pass when it ran one, so the root is
            // walked once per cycle; after a resumed journal, a fresh one.
            let captured = match report {
                Some(report) => repo.stage_and_commit(false, &report).map(|_| report),
                None => repo.commit_local(false, &self.home_dir).map(|(_, r)| r),
            };
            // Read before `?`: the capture may have trashed deletions first.
            if repo.wrote_trash() {
                self.trash_written.store(true, Ordering::Relaxed);
            }
            let report = captured?;
            self.ask_icloud(&repo, &root.slug, &report.evicted, true);
            facts.skipped_too_large = report.skipped_too_large;
            facts.skipped_symlinks = report.skipped_symlinks;
            facts.evicted = report.evicted;
            facts.in_use = report.in_use;
            facts.captured = true;
        }
        // Without a local `main` (a relink after the staging repo was moved
        // aside), this device's own bundles may be the only history there is.
        let mode = if repo.has_main() {
            mode
        } else {
            FetchMode::Recovery
        };
        // Decided against durable `main`, before anything is merged, so the
        // answer does not depend on this transaction succeeding or on the
        // order the devices happen to come in.
        let mut ahead = Vec::new();
        for d in repo.fetch_bundles(cloud, mode)? {
            if needs_merge(&repo, &key, &d)? {
                ahead.push(d);
            }
        }
        // Windows and macOS: before any transaction starts, so a held bundle writes
        // nothing and every arm below (resume, merge, bootstrap) skips it.
        // The hold lines are kept once per cycle, merge aborts included.
        #[cfg(any(windows, target_os = "macos"))]
        let mut held = self.hold_refused(&repo, cloud, &key, &root.slug, &mut ahead);

        let (mut tx, to_merge) = match pending {
            Some(tx) => (tx, ahead),
            None if repo.has_main() => {
                if ahead.is_empty() {
                    #[cfg(any(windows, target_os = "macos"))]
                    {
                        self.note_held_bundles(&root.slug, held);
                        self.note_cannot_exist(&repo, &root.slug);
                    }
                    self.refuse_if_lost(cloud, &root.slug)?;
                    repo.publish(cloud)?;
                    return root_status_at(&repo, &mut facts.main);
                }
                (repo.begin_tx(&key, "HEAD", conflict::resolve_index)?, ahead)
            }
            // Bootstrap: no local history at all. Adopt the first readable
            // remote head and merge the rest onto it. A manifest without a
            // readable bundle yet is normal, not an error.
            None => {
                let Some((first, rest)) = ahead.split_first() else {
                    #[cfg(any(windows, target_os = "macos"))]
                    self.note_held_bundles(&root.slug, held);
                    return Ok(RootStatus::Pending);
                };
                let tx = repo.begin_tx(&key, &remote_ref(&key, first), conflict::resolve_index)?;
                (tx, rest.to_vec())
            }
        };

        for d in &to_merge {
            match repo.merge_remote(&tx, d) {
                Ok(_) => {}
                // Windows and macOS: git stopped before merging anything of `d`'s head
                // (the index is still the transaction's `HEAD`): that bundle
                // is held like a refused one, and the other peers still merge.
                #[cfg(any(windows, target_os = "macos"))]
                Err(e) if e.downcast_ref::<crate::repo::MergeAborted>().is_some() => {
                    let why = e
                        .downcast_ref::<crate::repo::MergeAborted>()
                        .map(|a| a.detail.clone())
                        .unwrap_or_default();
                    held.push(crate::portable::merge_waits(
                        &peer_label(cloud, &root.slug, d),
                        &why,
                    ));
                }
                Err(e) => return Err(e),
            }
        }
        #[cfg(any(windows, target_os = "macos"))]
        self.note_held_bundles(&root.slug, held);
        tx.set_target(&repo)?;
        let left = tx.apply(&repo, &self.home_dir);
        // Read before `?`, so a pending or failed apply still counts (the
        // flag is set even when a pass fails part-way).
        if tx.wrote_trash() {
            self.trash_written.store(true, Ordering::Relaxed);
        }
        if !left?.is_empty() {
            // Journal intact; nothing is published until the root agrees.
            self.ask_icloud(&repo, &root.slug, tx.evicted(), false);
            return Ok(stalled(&root.slug, &tx));
        }
        tx.finalize(&repo)?;
        #[cfg(any(windows, target_os = "macos"))]
        self.note_cannot_exist(&repo, &root.slug);
        self.refuse_if_lost(cloud, &root.slug)?;
        repo.publish(cloud)?;
        root_status_at(&repo, &mut facts.main)
    }

    /// The unlock pass ([`Repo::apply_held`]) over `repo`'s held ledger,
    /// when an identity is loaded and the ledger is not empty. The caller
    /// has made sure no journal is pending. Returns whether the pass may
    /// have changed anything (applied, kept, committed, or failed part-way),
    /// so the cycle must not skip.
    ///
    /// An error is logged, not returned: the rest of the root keeps syncing
    /// and the held paths stay held for the next cycle (an entry the pass
    /// already wrote then reads as applied). Paths it leaves waiting are
    /// kept, with their reasons, for [`Engine::held_reasons`].
    fn unlock_pass(&self, repo: &Repo, slug: &str) -> bool {
        let unlocked = self
            .identity
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        // An unreadable ledger fails the mirror pass, which reports it.
        let empty = repo.held().map_or(true, |l| l.is_empty());
        if empty {
            self.note_held_waiting(slug, Vec::new());
        }
        if !unlocked || empty {
            return false;
        }
        let outcome = repo.apply_held();
        // Read before the match: a pass that failed part-way may have kept
        // trash copies.
        if repo.wrote_trash() {
            self.trash_written.store(true, Ordering::Relaxed);
        }
        match outcome {
            Ok(out) => {
                self.note_held_waiting(slug, out.waiting);
                out.committed || !out.applied.is_empty() || !out.kept.is_empty()
            }
            Err(e) => {
                eprintln!("dotlore: {slug}: held files: {e:#}");
                true
            }
        }
    }

    /// Windows and macOS: keep `repo`'s [`Repo::cannot_exist`] as `slug`'s report
    /// lines, logging them only when the list changed: a name that cannot
    /// exist here never stops the root's sync, so it is reported, not an
    /// `Error`. A list that cannot be read keeps the last one.
    #[cfg(any(windows, target_os = "macos"))]
    fn note_cannot_exist(&self, repo: &Repo, slug: &str) {
        let lines: Vec<String> = match repo.cannot_exist() {
            Ok(list) => list
                .into_iter()
                .map(|(rel, issue)| crate::portable::cannot_exist(&rel, issue))
                .collect(),
            Err(e) => {
                eprintln!("dotlore: {slug}: names this computer cannot hold: {e:#}");
                return;
            }
        };
        let mut map = self
            .cannot_exist
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if map.get(slug).map_or(&[][..], Vec::as_slice) == lines.as_slice() {
            return;
        }
        for line in &lines {
            eprintln!("dotlore: {slug}: {line}");
        }
        if lines.is_empty() {
            map.remove(slug);
        } else {
            map.insert(slug.to_string(), lines);
        }
    }

    /// Windows and macOS: drop from `ahead` each peer whose newest head this computer
    /// cannot merge at all ([`Repo::held_bundle`]): its bundle is held, not
    /// merged, and asked about again in every cycle that reaches here, so a
    /// newer bundle that renames the name merges as usual. A head whose
    /// tree cannot be read is held the same way. Returns the hold lines for
    /// [`Engine::note_held_bundles`]. Never writes to staging or the cloud.
    #[cfg(any(windows, target_os = "macos"))]
    fn hold_refused(
        &self,
        repo: &Repo,
        cloud: &Cloud,
        key: &str,
        slug: &str,
        ahead: &mut Vec<String>,
    ) -> Vec<String> {
        let mut lines = Vec::new();
        let mut keep = Vec::new();
        for d in ahead.drain(..) {
            match repo.held_bundle(key, &d) {
                Ok(refused) if refused.is_empty() => keep.push(d),
                Ok(refused) => {
                    let device = peer_label(cloud, slug, &d);
                    lines.extend(refused.into_iter().map(|(rel, issue)| {
                        crate::portable::waits_for_rename(&rel, issue, &device)
                    }));
                }
                // That head's tree could not be read: held like the others
                // (never merged half-known), asked again in the next cycle;
                // the other peers still merge.
                Err(e) => lines.push(crate::portable::merge_waits(
                    &peer_label(cloud, slug, &d),
                    &format!("{e:#}"),
                )),
            }
        }
        *ahead = keep;
        lines
    }

    /// Windows and macOS: keep `lines` as `slug`'s hold lines ([`Engine::hold_refused`]
    /// and merge aborts), logging them only when they changed.
    #[cfg(any(windows, target_os = "macos"))]
    fn note_held_bundles(&self, slug: &str, lines: Vec<String>) {
        let mut map = self
            .held_bundles
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if map.get(slug).map_or(&[][..], Vec::as_slice) != lines.as_slice() {
            for line in &lines {
                eprintln!("dotlore: {slug}: {line}");
            }
            if lines.is_empty() {
                map.remove(slug);
            } else {
                map.insert(slug.to_string(), lines);
            }
        }
    }

    /// Keep `waiting` as `slug`'s held reasons, logging a list that changed.
    fn note_held_waiting(&self, slug: &str, waiting: Vec<(PathBuf, String)>) {
        let mut map = self
            .held_waiting
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if map.get(slug).map_or(&[][..], Vec::as_slice) == waiting.as_slice() {
            return;
        }
        for (rel, why) in &waiting {
            eprintln!("dotlore: {slug}: {} stays held: {why}", rel.display());
        }
        if waiting.is_empty() {
            map.remove(slug);
        } else {
            map.insert(slug.to_string(), waiting);
        }
    }

    /// Ask iCloud for each of `slug`'s evicted live files `rels`, at most
    /// once per [`BRCTL_RETRY`] per file. With `all`, `rels` is the root's
    /// whole evicted set from a mirror pass, and files no longer in it are
    /// forgotten, so one evicted again is asked for at once.
    fn ask_icloud(&self, repo: &Repo, slug: &str, rels: &[PathBuf], all: bool) {
        let now = Instant::now();
        let mut asks = self
            .icloud_asks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if all {
            asks.retain(|(s, rel), _| s != slug || rels.contains(rel));
        }
        for rel in rels {
            let key = (slug.to_string(), rel.clone());
            if asks
                .get(&key)
                .is_some_and(|at| now.duration_since(*at) < BRCTL_RETRY)
            {
                continue;
            }
            repo.request_download(rel);
            asks.insert(key, now);
        }
    }

    /// What a cycle sees after its mirror pass: stat keys, directory
    /// entries and one state-file read. No git, no brctl.
    fn observe(
        &self,
        repo: &Repo,
        cloud: &Cloud,
        key: &str,
        root: &Root,
        report: &mirror::MirrorReport,
    ) -> Observed {
        let listing = cloud.bundle_listing(&root.slug);
        let mut skipped_too_large = report.skipped_too_large.clone();
        skipped_too_large.sort();
        let mut skipped_symlinks = report.skipped_symlinks.clone();
        skipped_symlinks.sort();
        let mut evicted = report.evicted.clone();
        evicted.sort();
        Observed {
            staging: repo.staging_fingerprint(),
            settings: self.settings_print(cloud, root),
            changed: report.changed,
            skipped_too_large,
            skipped_symlinks,
            evicted,
            consumed_covers: repo.consumed_covers(&listing, key, &cloud.base, &self.cfg.device_id),
            listing,
            has_journal: repo.has_journal(),
        }
    }

    // --- small shared pieces ----------------------------------------------

    /// Reload config, point the cloud at its root and evaluate the epoch
    /// state, so every entry point starts from a fresh write gate.
    fn reload(&mut self, g: &HomeLock) -> Result<()> {
        self.reload_with(g, false)
    }

    /// [`Engine::reload`]; `full` runs signal (b)'s git check for every
    /// root, which [`Engine::ensure_epoch`] asks for once per pass.
    fn reload_with(&mut self, g: &HomeLock, full: bool) -> Result<()> {
        self.cfg = Config::load(&self.home)?;
        self.set_cloud_root()?;
        self.seed_trusted_recipient(g)?;
        if let Err(e) = self.evaluate_epoch_locked(g, full) {
            self.cloud.gate().set_open(false);
            eprintln!("dotlore: epoch check: {e:#}");
        }
        Ok(())
    }

    /// A config with no trusted recipient for this cloud folder (one written
    /// before the field existed) trusts the joined encrypted epoch's
    /// recipient, or the one a provider switch carried there before any
    /// join, saved at once: it runs before any rejoin, so it is never taken
    /// from an epoch this Mac has not joined yet. Never overwrites.
    fn seed_trusted_recipient(&mut self, g: &HomeLock) -> Result<()> {
        let Some(provider) = self.cfg.provider_dir.as_deref() else {
            return Ok(());
        };
        let key = top_key(&cloud_folder(provider));
        if self.cfg.trusted_recipients.contains_key(&key) {
            return Ok(());
        }
        let joined = self.cfg.joined_epoch.get(&key);
        let Some(r) = joined
            .or_else(|| self.cfg.carried_from.get(&key))
            .and_then(|j| {
                j.recipient
                    .clone()
                    .filter(|_| j.format == cloud::EPOCH_FORMAT_ENCRYPTED)
            })
        else {
            return Ok(());
        };
        self.cfg.trusted_recipients.insert(key, r);
        self.save(g)
    }

    /// The one place the `cloud` field is set: the joined epoch directory
    /// `<provider>/dotlore/e-<id>`, or `<provider>/dotlore` for a legacy
    /// cloud. The gate handle is kept, so every `Cloud` handed out before
    /// still follows it.
    fn set_cloud_root(&mut self) -> Result<()> {
        let provider = self
            .cfg
            .provider_dir
            .clone()
            .ok_or_else(|| anyhow!("no provider folder is configured"))?;
        let gate = self.cloud.gate().clone();
        self.cloud = Cloud::new(cloud_root(&self.cfg, &provider), gate);
        let key = top_key(&cloud_folder(&provider));
        let scope = (
            key.clone(),
            self.cfg.joined_epoch.get(&key).map(|j| j.id.clone()),
        );
        if self.cloud_scope.as_ref() != Some(&scope) {
            // Merged settings belong to the cloud they were read from.
            self.settings_merged = false;
            self.cloud_scope = Some(scope);
        }
        self.drop_foreign_identity();
        Ok(())
    }

    /// The joined epoch's recipient string, from `joined_epoch[top key]`;
    /// `None` for a plain or legacy cloud.
    fn joined_recipient_hex(&self) -> Option<String> {
        let provider = self.cfg.provider_dir.as_deref()?;
        self.cfg
            .joined_epoch
            .get(&top_key(&cloud_folder(provider)))?
            .recipient
            .clone()
    }

    /// The joined epoch's recipient. A recipient that does not parse is an
    /// error, never "no encryption": that would publish plaintext.
    fn joined_recipient(&self) -> Result<Option<Recipient>> {
        self.joined_recipient_hex()
            .map(|hex| {
                Recipient::parse(&hex)
                    .map_err(|e| anyhow!("the joined epoch's recipient is unusable: {e}"))
            })
            .transpose()
    }

    /// Identity follows the epoch: drop a loaded identity when the joined
    /// epoch has no recipient or another one.
    fn drop_foreign_identity(&self) {
        let want = self
            .joined_recipient_hex()
            .and_then(|hex| Recipient::parse(&hex).ok());
        let mut id = self
            .identity
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        if id.as_ref().is_some_and(|i| Some(i.recipient()) != want) {
            *id = None;
        }
    }

    /// The codec of the staging repo at `staging`, sealing to the joined
    /// epoch's recipient.
    fn codec_for(&self, staging: &Path) -> Result<mirror::Codec> {
        Ok(mirror::Codec::new(
            self.joined_recipient()?,
            self.identity.clone(),
            self.sensitive_matcher(),
            staging,
        ))
    }

    /// The canonical provider folder and its top `<provider>/dotlore`.
    fn provider_top(&self) -> Result<(PathBuf, CloudTop)> {
        let provider = self
            .cfg
            .provider_dir
            .as_deref()
            .map(canonical)
            .ok_or_else(|| anyhow!("no provider folder is configured"))?;
        let base = provider.join("dotlore");
        Ok((provider, CloudTop { base }))
    }

    /// `<provider>/dotlore`, the folder that holds the epoch directories,
    /// for the daemon to watch. `None` without a provider.
    pub fn cloud_top_dir(&self) -> Option<PathBuf> {
        self.provider_top().ok().map(|(_, top)| top.base)
    }

    // --- epochs -------------------------------------------------------------

    /// The read-only half of [`Engine::ensure_epoch`]: the decision table's
    /// rows 1-10 for this engine's cloud folder. Sets the write gate, keeps
    /// the folder's timers and `ignored` records, and may record a
    /// `rejoin_pending` (or drop one whose not-yet-joined target is gone);
    /// never runs a rejoin and never writes to the cloud.
    /// Signal (b)'s git check runs only when `full` or while a grace runs.
    fn evaluate_epoch_locked(&mut self, g: &HomeLock, full: bool) -> Result<()> {
        let gate = self.cloud.gate().clone();
        gate.set_open(false);
        self.epoch_error = None;
        self.recover_epoch = None;
        let (provider, top) = self.provider_top()?;
        // Row 1: no timer starts or advances while the provider is gone.
        if !provider.is_dir() {
            return Ok(());
        }
        let key = top_key(&top.base);
        let now = unix_now();
        let joined = self.cfg.joined_epoch.get(&key).cloned();
        let before = self.cfg.epoch_timers.get(&key).cloned().unwrap_or_default();
        let pending_before = self.cfg.rejoin_pending.get(&key).cloned();
        let mut timers = before.clone();

        let mut candidates: Vec<Epoch> = Vec::new();
        let mut unreadable: Vec<String> = Vec::new();
        let mut joined_read = EpochRead::Absent;
        for name in top.epoch_dirs() {
            let Some(id) = cloud::epoch_dir_id(&name) else {
                continue;
            };
            let read = top.read_epoch(id);
            if let Some(j) = joined.as_ref().filter(|j| j.id == id) {
                // Write-once: another date in the joined directory is a
                // rewrite, never a newer epoch to rejoin.
                if let EpochRead::Present(e) = &read {
                    if e.created_at == j.created_at {
                        candidates.push(e.clone());
                    }
                }
                joined_read = read;
                continue;
            }
            match read {
                // Dated in the future: like an invalid file, not an epoch.
                EpochRead::Present(e) if !too_new(e.created_at, now) => candidates.push(e),
                _ => unreadable.push(name),
            }
        }
        // A record goes with its directory, or once its epoch.json reads.
        timers.ignored.retain(|n| unreadable.contains(n));
        timers.in_flight.retain(|n, _| unreadable.contains(n));
        let newest = candidates
            .iter()
            .max_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));

        let open = 'rows: {
            // Row 2.
            if candidates.iter().any(|e| e.format > self.supported_format) {
                self.epoch_error = Some("Update Dotlore to sync this cloud folder".to_string());
                break 'rows false;
            }
            let slugs: Vec<String> = self.cfg.roots.iter().map(|r| r.slug.clone()).collect();
            // Row 3: retarget onto a newer epoch; `ensure_epoch` finishes it.
            // A gone target falls through: rows 4-8 decide (a newer epoch,
            // one in flight, or the joined epoch's recovery after its grace).
            if let Some(p) = self.cfg.rejoin_pending.get_mut(&key) {
                if let Some(n) = newest.filter(|n| newer(n, &p.epoch)) {
                    *p = RejoinPending {
                        epoch: EpochRef::from(n),
                        roots_left: slugs.clone(),
                        first_read_at: now,
                    };
                }
                // A future target (recorded before it was refused) reads as
                // gone, unless it is already joined.
                let future = too_new(p.epoch.created_at, now) && joined.as_ref() != Some(&p.epoch);
                if !future && top.read_epoch(&p.epoch.id) != EpochRead::Absent {
                    break 'rows false;
                }
                // Not joined yet: no staging repo was dropped, so drop the
                // rejoin. Joined: keep it, so `roots_left` stays pending
                // re-add (by a newer epoch's rejoin, or this one once row 8
                // recovers it); the gate stays closed below.
                if joined.as_ref() != Some(&p.epoch) {
                    self.cfg.rejoin_pending.remove(&key);
                }
            }
            // Row 4.
            if let Some(n) = newest.filter(|n| joined.as_ref().is_none_or(|j| newer(n, j))) {
                self.cfg.rejoin_pending.insert(
                    key.clone(),
                    RejoinPending {
                        epoch: EpochRef::from(n),
                        roots_left: slugs,
                        first_read_at: now,
                    },
                );
                break 'rows false;
            }
            // Rows 5 and 6.
            let mut in_flight = false;
            for name in &unreadable {
                if timers.ignored.contains(name) {
                    continue;
                }
                let since = *timers.in_flight.entry(name.clone()).or_insert(now);
                if grace_expired(since, now) {
                    timers.in_flight.remove(name);
                    timers.ignored.insert(name.clone());
                } else {
                    in_flight = true;
                }
            }
            if in_flight {
                break 'rows false;
            }
            // Rows 7 and 8. A stub of the joined epoch.json is the same
            // write-once file, so it still counts as there.
            let epoch_lost = joined.is_some() && joined_read == EpochRead::Absent;
            // Signal (b)'s git check (a root that never published) runs once
            // per pass, while a grace runs (to keep its timer), and in
            // `refuse_if_lost` with each write; never on every entry point.
            let with_git = full || timers.suspected_wipe_since.is_some();
            let suspected = epoch_lost
                || self.cfg.roots.iter().any(|r| {
                    self.own_data_gone(&self.cloud, &r.slug, with_git, false)
                        .unwrap_or(false)
                });
            if !suspected {
                timers.suspected_wipe_since = None;
                break 'rows true;
            }
            let since = *timers.suspected_wipe_since.get_or_insert(now);
            if !grace_expired(since, now) {
                break 'rows false;
            }
            if epoch_lost {
                self.recover_epoch = joined.clone();
            }
            true
        };
        // R1: a rejoin that would re-key or drop this Mac's trusted
        // recipient waits for the user; its pending record keeps the gate
        // closed and `ensure_epoch` from running it.
        if self.epoch_error.is_none() {
            self.epoch_error = self.pending_change(&key).map(|c| c.message().to_string());
        }
        // A pending rejoin closes the gate, whatever rows 4-8 found.
        let open = open && !self.cfg.rejoin_pending.contains_key(&key);
        // Switched here from an encrypted epoch and joined none here yet: a
        // legacy-layout sync would publish Secret files in plaintext.
        let carried = joined.is_none() && self.cfg.carried_from.contains_key(&key);
        if open && carried {
            self.epoch_error = Some(
                "Encryption is on, but this cloud folder holds no readable epoch yet: \
                 wait for it to finish downloading, and wipe cloud data to sync here \
                 only if it never does"
                    .to_string(),
            );
        }
        let open = open && !carried;

        let mut changed = self.cfg.rejoin_pending.get(&key) != pending_before.as_ref();
        if joined.is_some() && self.cfg.carried_from.remove(&key).is_some() {
            changed = true;
        }
        if timers != before {
            if timers == config::EpochTimers::default() {
                self.cfg.epoch_timers.remove(&key);
            } else {
                self.cfg.epoch_timers.insert(key, timers);
            }
            changed = true;
        }
        if changed {
            self.save(g)?;
        }
        gate.set_open(open);
        Ok(())
    }

    /// Settle this device's epoch: evaluate the gate, recreate the joined
    /// epoch's `epoch.json` after its grace (row 8), and finish, retarget or
    /// start a rejoin. Takes the home lock itself: call it before any
    /// guard is held (the daemon once per pass, [`Engine::sync_all`] first).
    pub fn ensure_epoch(&mut self) -> Result<()> {
        let g = config::lock(&self.home)?;
        self.reload_with(&g, true)?;
        let (provider, top) = self.provider_top()?;
        if !provider.is_dir() {
            return Ok(());
        }
        if let Some(e) = self.recover_epoch.take() {
            // Original identity, never a new `created_at`: a recovered epoch
            // can never outrank a newer one.
            top.write_epoch_once(&e.to_epoch())?;
            self.reload(&g)?;
        }
        let key = top_key(&top.base);
        if self.epoch_error.is_none() && self.cfg.rejoin_pending.contains_key(&key) {
            self.rejoin_locked(&g, &top, &key)?;
            self.reload(&g)?;
        }
        if self.cloud.gate().is_open() {
            let cloud = self.cloud();
            if let Err(e) = cloud.write_client_marker(&self.cfg.device_id) {
                eprintln!("dotlore: support marker: {e:#}");
            }
            if let Err(e) = self.repair_key_wrap(&cloud) {
                eprintln!("dotlore: key wrap repair: {e:#}");
            }
        }
        Ok(())
    }

    /// On a joined format-2 epoch whose `_keys/` holds no candidate wrap
    /// (none at all: a stub is still downloading), write the cached wrap
    /// back. Repairs a failed enable-time write and a lost `_keys/`. The seq
    /// is past every name already there, so no `(seq, device)` is reused.
    fn repair_key_wrap(&self, cloud: &Cloud) -> Result<()> {
        let Some(joined) = self.cloud_top_dir().and_then(|t| {
            self.cfg
                .joined_epoch
                .get(&top_key(&t))
                .filter(|j| j.format == cloud::EPOCH_FORMAT_ENCRYPTED)
                .cloned()
        }) else {
            return Ok(());
        };
        let Some(recipient) = self.joined_recipient()? else {
            return Ok(());
        };
        if cloud.newest_key_wrap(&joined.id, &recipient) != cloud::KeyLookup::None {
            return Ok(());
        }
        let fingerprint = fingerprint_hex(&recipient);
        let Some(cached) = config::load_cached_wrap(&self.home)
            .remove(&joined.id)
            .filter(|c| c.fingerprint == fingerprint && c.wrap.epoch_id == joined.id)
        else {
            return Ok(());
        };
        let seq = cached.seq.max(cloud.key_wrap_max_seq().saturating_add(1));
        cloud.write_key_wrap(&self.cfg.device_id, seq, &cached.wrap)
    }

    /// The README "Rejoin" steps 1-5 for the pending rejoin of `key`. Every
    /// step is idempotent, so a crash or a quit resumes it on the next call.
    fn rejoin_locked(&mut self, g: &HomeLock, top: &CloudTop, key: &str) -> Result<()> {
        // A seed running without the lock owns its staging repo.
        if !self.pending_adds.is_empty() {
            return Ok(());
        }
        // R1: never past the user's approval (see `pending_change`).
        if self.pending_change(key).is_some() {
            return Ok(());
        }
        let Some(mut p) = self.cfg.rejoin_pending.get(key).cloned() else {
            return Ok(());
        };
        let now = unix_now();
        let grace_over = grace_expired(p.first_read_at, now);
        if too_new(p.epoch.created_at, now) && self.cfg.joined_epoch.get(key) != Some(&p.epoch) {
            return Ok(());
        }
        // A gone target is never recreated here: only row 8's recovery of
        // the joined epoch may, after the in-flight and wipe graces.
        let listed = match top.read_epoch(&p.epoch.id) {
            EpochRead::Present(e) => e.slugs,
            EpochRead::Stub | EpochRead::Absent => return Ok(()),
        };

        // Step 1: no pre-epoch staging repo survives into the new epoch.
        // Each is moved into `recovery/`, never deleted: it may hold the
        // only copy of unpublished work (and the cloud may be lying). Its
        // lists are read first, for a root step 4 seeds again.
        let mut carried = BTreeMap::new();
        for slug in &p.roots_left {
            self.marks.remove(slug);
            self.stat_caches.remove(slug);
            let staging = self.home.join("repos").join(slug);
            if removable_dir(&staging)? {
                match Carried::read(&staging) {
                    Ok(Some(c)) => {
                        carried.insert(slug.clone(), c);
                    }
                    Ok(None) => {}
                    // The archived copy keeps them; this seed uses defaults.
                    Err(e) => eprintln!("dotlore: rejoin {slug} lists: {e:#}"),
                }
                self.archive_stale_staging(slug)?;
            }
        }
        let tmp = self.home.join("tmp");
        if removable_dir(&tmp)? {
            fs::remove_dir_all(&tmp).with_context(|| format!("deleting {}", tmp.display()))?;
        }

        // Step 2, with the re-key / downgrade notice in the same save.
        let permit = Cloud::new(top.epoch_dir(&p.epoch.id)?, CloudGate::default());
        // First join after a provider switch: the epoch this device left.
        let before = self
            .cfg
            .joined_epoch
            .get(key)
            .or_else(|| self.cfg.carried_from.get(key))
            .cloned();
        if let Some(notice) = before
            .filter(|b| *b != p.epoch)
            .and_then(|b| epoch_notice(&self.cfg.device_id, &b, &p.epoch, &permit))
        {
            self.cfg.encryption_notice = Some(notice);
        }
        self.cfg
            .joined_epoch
            .insert(key.to_string(), p.epoch.clone());
        self.cfg.carried_from.remove(key);
        self.save(g)?;
        self.set_cloud_root()?;

        // Step 3: import only; the settings republish waits for a normal cycle.
        if let Err(e) = self.import_settings_locked(g, &permit) {
            eprintln!("dotlore: rejoin settings: {e:#}");
        }

        // Step 4.
        for slug in p.roots_left.clone() {
            let Some(root) = self.cfg.roots.iter().find(|r| r.slug == slug).cloned() else {
                p.roots_left.retain(|s| *s != slug);
                continue;
            };
            let manifest = permit.bundle_listing(&slug).manifest;
            let readable = permit.read_manifest(&slug).is_some();
            if manifest && !readable {
                if !grace_over {
                    // Still downloading; asked for by the listing above.
                    continue;
                }
                // Never readable for the whole grace (bad JSON, another
                // slug's, a stub that never downloads): a failed re-add.
                eprintln!("dotlore: rejoin {slug}: the manifest could not be read");
                p.roots_left.retain(|s| *s != slug);
                self.cfg.rejoin_pending.insert(key.to_string(), p.clone());
                self.save(g)?;
                continue;
            }
            let link = if listed.contains(&slug) {
                let arrived = readable
                    && !permit
                        .list_bundles_requesting(&slug, cloud::StubRequest::All)
                        .is_empty();
                if !arrived && !grace_over {
                    continue;
                }
                readable
            } else {
                readable
            };
            let lists = carried.remove(&slug);
            if let Err(e) = self.readd_root_locked(g, &permit, &root, link, lists) {
                eprintln!("dotlore: rejoin {slug}: {e:#}");
            }
            p.roots_left.retain(|s| *s != slug);
            self.cfg.rejoin_pending.insert(key.to_string(), p.clone());
            self.save(g)?;
        }

        // Step 5.
        if p.roots_left.is_empty() {
            self.cfg.rejoin_pending.remove(key);
        } else {
            self.cfg.rejoin_pending.insert(key.to_string(), p);
        }
        self.save(g)
    }

    /// Re-add a still-registered root into the joined epoch through
    /// `permit`: link onto the epoch's history, or seed it from live with
    /// its `carried` lists (the defaults when `None`). A failure leaves the
    /// root registered without a staging repo.
    fn readd_root_locked(
        &mut self,
        g: &HomeLock,
        permit: &Cloud,
        root: &Root,
        link: bool,
        carried: Option<Carried>,
    ) -> Result<()> {
        let slug = &root.slug;
        if !root_present(&root.path) {
            bail!("{} is missing", root.path.display());
        }
        let res = (|| -> Result<()> {
            if link {
                Repo::init(
                    &self.home,
                    slug,
                    &root.path,
                    &self.cfg.device_name,
                    &self.cfg.device_id,
                )?;
                permit.write_device_name(slug, &self.cfg.device_id, &self.cfg.device_name)?;
                let root = self.set_initializing(g, slug, true)?;
                let status = self.run_cycle(permit, &root, FetchMode::Normal);
                self.settle(g, slug, &status)
            } else {
                let seed = self.prepare_seed(permit, slug, &root.path, carried)?;
                seed.materialize()?;
                self.set_initializing(g, slug, false)?;
                self.set_change_key(slug, &RootStatus::Checking, &CycleFacts::default());
                Ok(())
            }
        })();
        if res.is_err() {
            let staging = self.home.join("repos").join(slug);
            if removable_dir(&staging).unwrap_or(false) {
                let _ = fs::remove_dir_all(&staging);
            }
        }
        res
    }

    /// Set a registered root's `initializing` flag and save; the root as
    /// it now stands.
    fn set_initializing(&mut self, g: &HomeLock, slug: &str, on: bool) -> Result<Root> {
        let root = self
            .cfg
            .roots
            .iter_mut()
            .find(|r| r.slug == slug)
            .ok_or_else(|| anyhow!("no tracked root with slug {slug}"))?;
        root.initializing = on;
        let root = root.clone();
        self.save(g)?;
        Ok(root)
    }

    /// A root the pending rejoin has not re-added yet: no staging repo.
    fn awaiting_rejoin(&self, slug: &str) -> bool {
        let Some(key) = self.cloud_top_dir().map(|t| top_key(&t)) else {
            return false;
        };
        self.cfg
            .rejoin_pending
            .get(&key)
            .is_some_and(|p| p.roots_left.iter().any(|s| s == slug))
            && !self.home.join("repos").join(slug).join(".git").exists()
    }

    /// Whether none of this device's own bundles of `slug` is in `cloud` any
    /// more (an iCloud placeholder counts as there) while it either published
    /// there or its `sent` is carried by nothing left ([`Repo::own_data_lost`]).
    /// The directory listing goes first, then the staging state; git (the
    /// `sent` check) runs last, and only `with_git`.
    /// Stricter than `own_data_lost` alone: once we published, a peer's
    /// bundle carrying what we sent does not count, since a wipe deletes
    /// those too, just later.
    ///
    /// Memoized per slug in two stages, each under a key read before its
    /// check runs. `has_bundles` for this device is kept while its bundle
    /// directory stats the same (one stat, as cheap as the readdir it
    /// saves). Only without own bundles, the published / `sent` fallback is
    /// kept under an [`OwnDataKey`]. An idle pass then re-checks unchanged
    /// state from stats and directory entries alone. `fresh` reads this
    /// device's bundle directory again whatever the memo holds: every write
    /// asks that way.
    fn own_data_gone(
        &self,
        cloud: &Cloud,
        slug: &str,
        with_git: bool,
        fresh: bool,
    ) -> Result<bool> {
        // `None` when the directory cannot be keyed: `has_bundles` runs.
        let own_dir = cloud
            .slug_dir(slug)
            .ok()
            .map(|d| d.join("devices").join(&self.cfg.device_id));
        let own_stat = own_dir.as_deref().and_then(|d| dir_stat(d).ok());
        let mut memo = self.own_data.lock().unwrap_or_else(PoisonError::into_inner);
        let m = memo.entry(slug.to_string()).or_default();
        let kept = match (&m.own, &own_dir, own_stat) {
            (Some((dir, stat, own)), Some(d), Some(s)) if !fresh && dir == d && *stat == s => {
                Some(*own)
            }
            _ => None,
        };
        let own = match kept {
            Some(own) => own,
            None => {
                #[cfg(feature = "bench-counters")]
                eprintln!("dotlore-bench: has_bundles {slug}");
                let own = cloud.has_bundles(slug, &self.cfg.device_id)?;
                m.own = own_dir.zip(own_stat).map(|(d, s)| (d, s, own));
                own
            }
        };
        let staging = self.home.join("repos").join(slug);
        if own || !staging.join(".git").exists() {
            return Ok(false);
        }
        let Some(root) = self.cfg.roots.iter().find(|r| r.slug == slug) else {
            return Ok(false);
        };
        let key = OwnDataKey {
            base: cloud.base.clone(),
            staging: repo::own_data_print(&staging, cloud),
            bundles: cloud.bundle_listing(slug).entries,
        };
        if m.key.as_ref() != Some(&key) {
            m.key = Some(key);
            m.published = None;
            m.lost = None;
        }
        // Published here, or `sent` (set by adoption too) carried by nothing
        // left in the cloud; git runs only for the second.
        let mut repo = None;
        let published = match m.published {
            Some(p) => p,
            None => *m
                .published
                .insert(repo.insert(self.repo_for(root)?).published_to(cloud)?),
        };
        if published || !with_git {
            return Ok(published);
        }
        if m.lost.is_none() {
            let repo = match repo {
                Some(r) => r,
                None => self.repo_for(root)?,
            };
            m.lost = Some(repo.own_data_lost(cloud)?);
        }
        Ok(m.lost == Some(true))
    }

    /// Refuse a cycle's next cloud write when the gate is closed, or when
    /// this device's own bundles of `slug` vanished (a wipe arriving file by
    /// file) and the folder's grace has not run out: that closes the gate
    /// and asks [`Engine::run_cycle_from`] to start the grace.
    fn refuse_if_lost(&self, cloud: &Cloud, slug: &str) -> Result<()> {
        if !cloud.gate().is_open() {
            return Err(anyhow::Error::new(CloudRefused));
        }
        if !self.own_data_gone(cloud, slug, true, true)? {
            return Ok(());
        }
        let since = self
            .cloud_top_dir()
            .and_then(|t| self.cfg.epoch_timers.get(&top_key(&t)))
            .and_then(|t| t.suspected_wipe_since);
        if since.is_some_and(|s| grace_expired(s, unix_now())) {
            // Grace over and nothing newer: send the whole history again,
            // even where a peer's bundle carries it, so this device's own
            // bundles are back and the suspicion (and its timer) clears.
            // Otherwise an expired timer would outlive the episode and let
            // the next real wipe through without a grace.
            let sent = format!("refs/dotlore/sent/{}", provider_key(cloud));
            let git = Git::new(
                self.home.join("repos").join(slug),
                &self.cfg.device_name,
                &self.cfg.device_id,
            );
            if git.rev(&sent).is_some() {
                git.ok(&["update-ref", "-d", &sent])?;
            }
            return Ok(());
        }
        cloud.gate().set_open(false);
        self.cloud.gate().set_open(false);
        self.grace_wanted.store(true, Ordering::SeqCst);
        Err(anyhow::Error::new(CloudRefused))
    }

    /// Publish `main` after [`Engine::refuse_if_lost`], leaving it to a
    /// later cycle when the gate is closed or own bundles vanished.
    fn publish_unless_refused(&mut self, repo: &Repo, cloud: &Cloud, slug: &str) -> Result<()> {
        let res = self
            .refuse_if_lost(cloud, slug)
            .and_then(|()| repo.publish(cloud));
        if self.grace_wanted.swap(false, Ordering::SeqCst) {
            self.start_grace()?;
        }
        match res {
            // Sealing missed a Secret path: the reseal rule fixes the tip on
            // the next cycle, so wait rather than fail.
            Err(e) if e.downcast_ref::<PlaintextRefused>().is_some() => {
                eprintln!("dotlore: {slug}: {e:#}");
                Ok(())
            }
            Err(e) if !is_refused(&e) => Err(e),
            _ => Ok(()),
        }
    }

    /// Persist the folder's suspected-wipe grace start, unless one runs.
    /// Every caller of [`Engine::run_cycle_from`] holds the home lock.
    fn start_grace(&mut self) -> Result<()> {
        let Some(key) = self.cloud_top_dir().map(|t| top_key(&t)) else {
            return Ok(());
        };
        let timers = self.cfg.epoch_timers.entry(key).or_default();
        if timers.suspected_wipe_since.is_none() {
            timers.suspected_wipe_since = Some(unix_now());
            self.cfg.save(&self.home)?;
        }
        Ok(())
    }

    /// A `Cloud` of our own, so a `&mut self` method can still pass one down.
    fn cloud(&self) -> Cloud {
        Cloud::new(self.cloud.base.clone(), self.cloud.gate().clone())
    }

    fn save(&self, _g: &HomeLock) -> Result<()> {
        self.cfg.save(&self.home)
    }

    /// Save a setter's change to synced `key`: bump its gen past `before`
    /// (its gen ahead of the write), save, republish. A publish failure is
    /// logged, never returned; the next settings sync publishes again.
    fn save_setting(&mut self, g: &HomeLock, key: &str, before: u64) -> Result<()> {
        settings::bump(&mut self.cfg, key, before);
        self.save(g)?;
        if let Err(e) = self.republish_settings(&self.cloud()) {
            eprintln!("dotlore: settings publish: {e:#}");
        }
        Ok(())
    }

    /// Remove the oldest trash passes until the trash fits its cap. A failure
    /// is logged, never returned: it must not fail a cycle or a setter.
    fn prune_trash_locked(&self, g: &HomeLock) {
        let cap = self.trash_max_mb().saturating_mul(1024 * 1024);
        if let Err(e) = trash::prune_to_cap(g, &self.home, cap) {
            eprintln!("dotlore: trash prune: {e:#}");
        }
    }

    fn root_cfg(&self, slug: &str) -> Result<Root> {
        self.cfg
            .roots
            .iter()
            .find(|r| r.slug == slug)
            .cloned()
            .ok_or_else(|| anyhow!("no tracked root with slug {slug}"))
    }

    fn repo_for(&self, root: &Root) -> Result<Repo> {
        let mut repo = Repo::open(
            &self.home,
            &root.slug,
            &root.path,
            &self.cfg.device_name,
            &self.cfg.device_id,
        )?;
        repo.limits = Limits::from_config(&self.cfg);
        repo.sensitive = self.sensitive_matcher();
        let codec = self.codec_for(&repo.staging)?;
        repo.set_codec(codec);
        Ok(repo)
    }

    /// `self.cfg` was loaded under the guard we still hold, so it is the
    /// freshest config there is; no other process can have written since.
    fn register(&mut self, g: &HomeLock, root: Root) -> Result<()> {
        self.cfg
            .roots
            .retain(|r| r.slug != root.slug && r.path != root.path);
        // Adding the path again is the only way back onto the import list.
        // Cleared here so the root and the shorter dismissal list share this save.
        self.cfg
            .dismissed_agents
            .retain(|p| !same_agent_path(p, &root.path));
        self.cfg.dismissed_slugs.retain(|s| *s != root.slug);
        // Added or linked now: it starts from the current builtins.
        self.cfg
            .root_revs
            .insert(root.slug.clone(), project::BUILTIN_REV);
        self.cfg.roots.push(root);
        self.save(g)
    }

    /// Clear `initializing` once — and only once — a cycle has actually
    /// applied and published.
    ///
    /// First, whatever the status, prune the trash if a cycle wrote to it.
    fn settle(&mut self, g: &HomeLock, slug: &str, status: &RootStatus) -> Result<()> {
        if self.trash_written.swap(false, Ordering::Relaxed) {
            self.prune_trash_locked(g);
        }
        if !matches!(status, RootStatus::Synced | RootStatus::Conflicts(_)) {
            return Ok(());
        }
        let mut changed = false;
        for r in &mut self.cfg.roots {
            if r.slug == slug && r.initializing {
                r.initializing = false;
                changed = true;
            }
        }
        if changed {
            self.save(g)?;
        }
        Ok(())
    }

    /// Move a staging repo left behind by an earlier `remove_root` out of the
    /// way before Add or Link reuses the slug (and a rejoin's pre-epoch one).
    ///
    /// `Repo::init` adopts an existing `.git`, and the first `commit_local`
    /// against that old `main` would mirror the new (possibly empty) root over
    /// it and commit a mass deletion — then publish it to every device. The
    /// old repo is kept, never deleted: it may hold unpublished commits.
    fn archive_stale_staging(&self, slug: &str) -> Result<()> {
        let staging = self.home.join("repos").join(slug);
        if !staging.exists() {
            return Ok(());
        }
        let to = self
            .home
            .join("recovery")
            .join(format!("{slug}-{}", unique_id()));
        fs::create_dir_all(self.home.join("recovery"))?;
        fs::rename(&staging, &to).with_context(|| format!("moving {} aside", staging.display()))?;
        Ok(())
    }

    fn check_unregistered(&self, slug: &str, path: &Path) -> Result<()> {
        if let Some(r) = self.cfg.roots.iter().find(|r| r.slug == slug) {
            bail!("{slug} is already tracked at {}", r.path.display());
        }
        if let Some(r) = self
            .cfg
            .roots
            .iter()
            .find(|r| crate::portable::same_path(&r.path, path))
        {
            bail!("{} is already tracked as {}", path.display(), r.slug);
        }
        Ok(())
    }

    /// A tracked root may not contain, or sit inside, the state home or the
    /// provider folder.
    fn check_placement(&self, path: &Path) -> Result<()> {
        let home = canonical(&self.home);
        if related(path, &home) {
            bail!(
                "{} overlaps the state directory {}",
                path.display(),
                home.display()
            );
        }
        if let Some(p) = &self.cfg.provider_dir {
            let p = canonical(p);
            if related(path, &p) {
                bail!(
                    "{} overlaps the provider folder {}",
                    path.display(),
                    p.display()
                );
            }
        }
        Ok(())
    }

    fn snapshot(
        &self,
        repo: &Repo,
        cloud: &Cloud,
        slug: &str,
        live: &Path,
    ) -> Result<ResolutionSnapshot> {
        let head = repo
            .git
            .rev("HEAD")
            .ok_or_else(|| anyhow!("{slug} has no commit yet"))?;
        let (live_blob, live_executable) = tree_entry(&repo.git, "HEAD", live)?;
        let (live_bytes, live_too_large) = conflict_side(repo, live, &live_blob)?;
        let names = cloud.device_names(slug);
        let mut siblings = Vec::new();
        for c in conflict::list(&repo.git)? {
            if c.live != live {
                continue;
            }
            let (blob, _) = tree_entry(&repo.git, "HEAD", &c.sibling)?;
            let (bytes, too_large) = conflict_side(repo, &c.sibling, &blob)?;
            siblings.push(SiblingView {
                bytes,
                too_large,
                blob,
                path: c.sibling,
                loser_name: device_name(&names, &c.loser_id8),
                loser_id8: c.loser_id8,
            });
        }
        siblings.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(ResolutionSnapshot {
            slug: slug.to_string(),
            live: live.to_path_buf(),
            head,
            live_blob,
            live_executable,
            live_bytes,
            live_too_large,
            root: root_state(&live_root_path(repo, live)?)?,
            siblings,
        })
    }
}

// --- provider configuration -----------------------------------------------

/// Select (or change) the provider folder. Callable before any [`Engine`]
/// exists, which is what first launch needs.
///
/// The transition is resumable by construction rather than by a second
/// journal: the saved provider is the commit point, and every later cycle
/// finishes the bootstrap because the destination namespace has no
/// `refs/dotlore/sent/<key>` yet (so `publish` bundles `main` whole) and no
/// consumed state (so every destination bundle is fetched).
pub fn configure_provider(
    home: &Path,
    home_dir: &Path,
    path: &Path,
) -> Result<Vec<(String, RootStatus)>> {
    configure_provider_with(home, home_dir, path, IdentityHandle::default())
}

/// [`configure_provider`] whose engines share `identity`.
pub fn configure_provider_with(
    home: &Path,
    home_dir: &Path,
    path: &Path,
    identity: IdentityHandle,
) -> Result<Vec<(String, RootStatus)>> {
    let g = config::lock(home)?;
    let mut cfg = Config::load(home)?;
    let dest = crate::portable::canonicalize(path)
        .with_context(|| format!("provider folder {} is unreadable", path.display()))?;
    if !dest.is_dir() {
        bail!("provider folder {} is not a directory", dest.display());
    }
    if crate::portable::verbatim_only(&dest) {
        bail!("provider folder {}", verbatim_only_reason(&dest));
    }
    let home_c = canonical(home);
    if related(&dest, &home_c) {
        bail!(
            "provider folder {} overlaps the state directory {}",
            dest.display(),
            home_c.display()
        );
    }
    for r in &cfg.roots {
        if related(&dest, &r.path) {
            bail!(
                "provider folder {} overlaps tracked root {}",
                dest.display(),
                r.path.display()
            );
        }
    }
    if cfg
        .provider_dir
        .as_deref()
        .is_some_and(|p| crate::portable::same_path(p, &dest))
    {
        return Ok(Vec::new());
    }

    // Finish anything owed on the source before its state stops being read.
    if cfg.provider_dir.is_some() {
        let mut e = Engine::assemble(home, home_dir, cfg)?;
        e.set_identity_handle(identity.clone());
        e.evaluate_epoch_locked(&g, true)?;
        let src_cloud = e.cloud();
        for slug in e
            .cfg
            .roots
            .iter()
            .map(|r| r.slug.clone())
            .collect::<Vec<_>>()
        {
            match e.sync_root_locked(&g, &src_cloud, &slug, None)? {
                RootStatus::Synced | RootStatus::Conflicts(_) => {}
                other => bail!(
                    "cannot switch provider: {slug} is {other:?} on the current provider; \
                     the provider folder was left unchanged"
                ),
            }
        }
        cfg = e.cfg;
    }

    // Joined to an encrypted epoch: the new folder keeps it, so a root never
    // syncs there with no recipient (see `carry_epoch`). A record left from
    // an earlier visit to that folder no longer applies. Joined to none yet
    // since an earlier switch, the epoch that switch carried goes on.
    cfg.carried_from.remove(&top_key(&cloud_folder(&dest)));
    let source = cfg.provider_dir.as_deref().and_then(|p| {
        let key = top_key(&cloud_folder(p));
        match cfg.joined_epoch.get(&key) {
            Some(j) => Some((Some(cloud_root(&cfg, p)), j.clone())),
            None => cfg.carried_from.get(&key).map(|c| (None, c.clone())),
        }
        .filter(|(_, j)| j.format == cloud::EPOCH_FORMAT_ENCRYPTED)
    });
    if let Some((src_dir, src)) = &source {
        carry_epoch(home, &mut cfg, src_dir.as_deref(), src, &dest)?;
    }

    cfg.provider_dir = Some(dest.clone());
    cfg.save(home)?;

    let mut e = Engine::assemble(home, home_dir, cfg)?;
    e.set_identity_handle(identity);
    // Before anything is written there: a destination that holds epochs
    // gets no legacy-layout writes. Joined to its newest epoch already, it
    // syncs on; otherwise a rejoin is recorded for `ensure_epoch` to run
    // once this guard is released.
    e.evaluate_epoch_locked(&g, true)?;
    let holds_epochs = !CloudTop {
        base: cloud_folder(&dest),
    }
    .epoch_dirs()
    .is_empty();
    let dest_cloud = e.cloud();
    // The provider switch is already committed; settings are best-effort.
    if !holds_epochs {
        if let Err(err) = e.sync_settings_locked(&g, &dest_cloud) {
            eprintln!("dotlore: settings sync: {err:#}");
        }
    }
    let mut out = Vec::new();
    for root in e.cfg.roots.clone() {
        if !holds_epochs {
            let listed = dest_cloud
                .write_manifest_once(&Manifest {
                    slug: root.slug.clone(),
                    display_name: root
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| root.slug.clone()),
                    is_agent: root.is_agent(home_dir),
                })
                .and_then(|()| {
                    dest_cloud.write_device_name(&root.slug, &e.cfg.device_id, &e.cfg.device_name)
                });
            // A closed gate defers these to the root's next cycle.
            match listed {
                Err(err) if !is_refused(&err) => return Err(err),
                _ => {}
            }
        }
        // Never a sync with another key (or none) than the source's.
        let status = if source
            .as_ref()
            .is_some_and(|(_, src)| e.joined_recipient_hex() != src.recipient)
        {
            RootStatus::Pending
        } else {
            e.sync_root_locked(&g, &dest_cloud, &root.slug, None)?
        };
        out.push((root.slug, status));
    }
    Ok(out)
}

/// [`configure_provider`] while joined to encrypted epoch `src` (its
/// directory `src_dir`; `None` when only carried there, so `src` itself and
/// the cached wrap stand in): a destination with no `e-*` directory (empty,
/// or legacy data, which is then ignored) gets the same `e-<id>/` (its
/// `epoch.json` and newest key wrap) and joins it; one whose newest epoch is
/// `src` joins it without a rejoin. Any other epoch is left to the rejoin
/// the gate check records, with the re-key / downgrade notice when it is
/// plain or has another key and another device made it. An epoch joined
/// there on an earlier visit that is plain or has another key is forgotten
/// first, so it is rejoined like that. Joining none here,
/// `src` is kept in `carried_from`: the gate stays closed until a join (the
/// target may vanish first) and the later rejoin's notice compares with it.
/// Runs under the caller's home lock, before `cfg` is saved with the new
/// folder.
fn carry_epoch(
    home: &Path,
    cfg: &mut Config,
    src_dir: Option<&Path>,
    src: &EpochRef,
    dest: &Path,
) -> Result<()> {
    let top = CloudTop {
        base: cloud_folder(dest),
    };
    let key = top_key(&top.base);
    // The key this Mac takes along is the one it trusts there, joined now
    // or by the later rejoin, which waits for approval to change it.
    match src.recipient.clone() {
        Some(r) => cfg.trusted_recipients.insert(key.clone(), r),
        None => cfg.trusted_recipients.remove(&key),
    };
    // An epoch joined there on an earlier visit counts only with `src`'s
    // key: plain or another key, it would let the gate open there with
    // none, so the folder is joined afresh, as on a first visit.
    if cfg
        .joined_epoch
        .get(&key)
        .is_some_and(|j| j.format != cloud::EPOCH_FORMAT_ENCRYPTED || j.recipient != src.recipient)
    {
        cfg.joined_epoch.remove(&key);
    }
    let names = top.epoch_dirs();
    if names.is_empty() {
        let read = src_dir.map(|d| {
            CloudTop {
                base: d.parent().unwrap_or(d).to_path_buf(),
            }
            .read_epoch(&src.id)
        });
        let epoch = match read {
            Some(EpochRead::Present(e)) if EpochRef::from(&e) == *src => e,
            _ => src.to_epoch(),
        };
        top.write_epoch_once(&epoch)?;
        let permit = Cloud::new(top.epoch_dir(&src.id)?, CloudGate::default());
        if let Err(e) = copy_key_wrap(home, cfg, src_dir, src, &permit) {
            // `ensure_epoch`'s repair writes the cached wrap later.
            eprintln!("dotlore: copying the key wrap: {e:#}");
        }
        cfg.joined_epoch.insert(key, src.clone());
        return Ok(());
    }
    let newest = names
        .iter()
        .filter_map(|n| cloud::epoch_dir_id(n))
        .filter_map(|id| match top.read_epoch(id) {
            EpochRead::Present(e) if !too_new(e.created_at, unix_now()) => Some(e),
            _ => None,
        })
        .max_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
    match newest {
        Some(n) if n.id == src.id => {
            cfg.joined_epoch.insert(key, src.clone());
        }
        Some(n) => {
            let permit = Cloud::new_open(top.epoch_dir(&n.id)?);
            if let Some(notice) = epoch_notice(&cfg.device_id, src, &EpochRef::from(&n), &permit) {
                cfg.encryption_notice = Some(notice);
            }
            // Until the rejoin joins `n`: should it vanish first, the gate
            // must not open on the legacy layout with no recipient.
            cfg.carried_from.insert(key, src.clone());
        }
        // Every `e-*` directory unreadable yet (a stub, or invalid): keep
        // `src` for the gate and for the notice of the later rejoin.
        None => {
            cfg.carried_from.insert(key, src.clone());
        }
    }
    Ok(())
}

/// Write `src`'s newest key wrap into `permit` (the new folder's copy of
/// its directory) under its own name, or the cached wrap when the source
/// has no readable one (or there is no source directory).
fn copy_key_wrap(
    home: &Path,
    cfg: &Config,
    src_dir: Option<&Path>,
    src: &EpochRef,
    permit: &Cloud,
) -> Result<()> {
    let recipient = src
        .recipient
        .as_deref()
        .map(Recipient::parse)
        .transpose()
        .map_err(|e| anyhow!("the joined epoch's recipient: {e}"))?
        .ok_or_else(|| anyhow!("the joined epoch names no recipient"))?;
    if let Some(cloud::KeyLookup::Found { seq, device, wrap }) =
        src_dir.map(|d| Cloud::new_open(d.to_path_buf()).newest_key_wrap(&src.id, &recipient))
    {
        return permit.write_key_wrap(&device, seq, &wrap);
    }
    let fingerprint = fingerprint_hex(&recipient);
    match config::load_cached_wrap(home)
        .remove(&src.id)
        .filter(|c| c.fingerprint == fingerprint && c.wrap.epoch_id == src.id)
    {
        Some(c) => permit.write_key_wrap(&cfg.device_id, c.seq, &c.wrap),
        None => bail!("no key wrap to copy"),
    }
}

// --- free helpers ----------------------------------------------------------

/// The transport root, `<provider_dir>/dotlore`, with `/dotlore` added once.
///
/// The provider path is canonicalized here so that the delivery namespace
/// (`provider_key`, `refs/dotlore/sent/<key>`, `consumed`) is derived from the
/// real directory: a config that records `/var/…` and one that records
/// `/private/var/…` for the same folder must not become two providers.
/// Where this provider's bundles live: `<provider_dir>/dotlore`, canonicalized.
pub fn cloud_folder(provider_dir: &Path) -> PathBuf {
    cloud_at(provider_dir).base
}

fn cloud_at(provider_dir: &Path) -> Cloud {
    Cloud::new_open(canonical(provider_dir).join("dotlore"))
}

/// The cloud root `cfg` syncs through: its joined epoch directory
/// `<provider>/dotlore/e-<id>`, or `<provider>/dotlore` for a legacy cloud.
pub fn cloud_root(cfg: &Config, provider_dir: &Path) -> PathBuf {
    let top = cloud_folder(provider_dir);
    match cfg.joined_epoch.get(&top_key(&top)) {
        Some(j) => CloudTop { base: top.clone() }
            .epoch_dir(&j.id)
            .unwrap_or(top),
        None => top,
    }
}

/// Matcher for `cfg`'s effective sensitive list; see
/// [`Engine::sensitive_matcher`].
pub(crate) fn sensitive_matcher_of(cfg: &Config) -> SensitiveMatcher {
    match &cfg.sensitive_patterns {
        Some(p) => SensitiveMatcher::new(p).unwrap_or_else(|_| SensitiveMatcher::default_secret()),
        None => SensitiveMatcher::default_secret(),
    }
}

/// Whether encryption is on for `cfg`'s cloud folder: its joined epoch is
/// format 2 with a recipient that parses.
pub fn encryption_on(cfg: &Config) -> bool {
    let Some(provider) = cfg.provider_dir.as_deref() else {
        return false;
    };
    cfg.joined_epoch
        .get(&top_key(&cloud_folder(provider)))
        .is_some_and(|j| {
            j.format == cloud::EPOCH_FORMAT_ENCRYPTED
                && j.recipient
                    .as_deref()
                    .is_some_and(|hex| Recipient::parse(hex).is_ok())
        })
}

/// Lowercase hex of `recipient`'s fingerprint, as key wraps name it.
fn fingerprint_hex(recipient: &Recipient) -> String {
    crypt::fingerprint(recipient)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The joined epoch's newest key wrap, as [`unlock_identity`] and
/// [`Engine::change_password`] pick it.
struct CurrentWrap {
    epoch_id: String,
    recipient: Recipient,
    fingerprint: String,
    seq: u64,
    wrap: crypt::KeyWrap,
    /// The cached wrap of this epoch and recipient, if any.
    cached: Option<config::CachedWrap>,
}

impl CurrentWrap {
    /// Unwrap with `password` and check the key against the recipient.
    fn open(&self, password: &str) -> Result<crypt::Identity> {
        crypt::unwrap(&self.wrap, password, &self.recipient).map_err(|e| match e {
            crypt::CryptError::Decrypt => anyhow!("wrong password"),
            e => anyhow!("unlocking: {e}"),
        })
    }

    /// What `<home>/key-wrap.json` keeps for this wrap.
    fn to_cached(&self) -> config::CachedWrap {
        config::CachedWrap {
            seq: self.seq,
            fingerprint: self.fingerprint.clone(),
            wrap: self.wrap.clone(),
        }
    }
}

/// Find the joined epoch's newest key wrap: its `_keys/` first, the cached
/// wrap when that one is newer (a password changed here whose wrap never
/// reached the cloud) or `_keys/` has no candidate (absent or still a stub).
/// A stub with a higher seq than the cached wrap may be a password changed
/// on another Mac: it is asked to download and "still downloading" returned.
fn current_wrap(home: &Path, cfg: &Config) -> Result<CurrentWrap> {
    let provider = cfg
        .provider_dir
        .as_deref()
        .ok_or_else(|| anyhow!("no provider folder is configured"))?;
    let joined = cfg
        .joined_epoch
        .get(&top_key(&cloud_folder(provider)))
        .ok_or_else(|| anyhow!("encryption is not on for this cloud folder"))?;
    let hex = joined
        .recipient
        .as_deref()
        .ok_or_else(|| anyhow!("encryption is not on for this cloud folder"))?;
    let recipient =
        Recipient::parse(hex).map_err(|e| anyhow!("the joined epoch's recipient: {e}"))?;
    let fingerprint = fingerprint_hex(&recipient);
    let cached = config::load_cached_wrap(home)
        .remove(&joined.id)
        .filter(|c| c.fingerprint == fingerprint && c.wrap.epoch_id == joined.id);
    let cloud = Cloud::new_open(cloud_root(cfg, provider));
    let (seq, wrap) = match cloud.newest_key_wrap(&joined.id, &recipient) {
        cloud::KeyLookup::Found { seq, wrap, .. } => match &cached {
            Some(c) if c.seq > seq => (c.seq, c.wrap.clone()),
            _ => (seq, wrap),
        },
        lookup => {
            let stub_newer = lookup == cloud::KeyLookup::Stub
                && cached
                    .as_ref()
                    .is_none_or(|c| cloud.key_wrap_max_seq() > c.seq);
            match &cached {
                _ if stub_newer => {
                    bail!("the key for this epoch is still downloading; try again shortly")
                }
                Some(c) => (c.seq, c.wrap.clone()),
                None => bail!("no key exists for this epoch — wipe again with a new password"),
            }
        }
    };
    Ok(CurrentWrap {
        epoch_id: joined.id.clone(),
        recipient,
        fingerprint,
        seq,
        wrap,
        cached,
    })
}

/// The newest key wrap of `epoch` (a pending one, never joined here) in
/// its own `_keys/` under `top`: no cached wrap stands in for it.
fn pending_wrap(top: &CloudTop, epoch: &EpochRef) -> Result<CurrentWrap> {
    let hex = epoch
        .recipient
        .as_deref()
        .ok_or_else(|| anyhow!("the new epoch names no recipient"))?;
    let recipient = Recipient::parse(hex).map_err(|e| anyhow!("the new epoch's recipient: {e}"))?;
    let cloud = Cloud::new_open(top.epoch_dir(&epoch.id)?);
    let (seq, wrap) = match cloud.newest_key_wrap(&epoch.id, &recipient) {
        cloud::KeyLookup::Found { seq, wrap, .. } => (seq, wrap),
        cloud::KeyLookup::Stub => {
            bail!("the key for the new epoch is still downloading; try again shortly")
        }
        cloud::KeyLookup::None => bail!("no key exists for the new epoch"),
    };
    Ok(CurrentWrap {
        epoch_id: epoch.id.clone(),
        fingerprint: fingerprint_hex(&recipient),
        recipient,
        seq,
        wrap,
        cached: None,
    })
}

/// Unlock: load `Config`, find the joined epoch's key wrap (see
/// [`current_wrap`]), unwrap it with `password`, check it against the
/// joined recipient and install it into `handle`. A wrap that differs from
/// the cached one is cached (`<home>/key-wrap.json`, not `Config`). Never
/// takes the engine mutex or the home lock.
pub fn unlock_identity(home: &Path, handle: &IdentityHandle, password: &str) -> Result<()> {
    let cfg = Config::load(home)?;
    let current = current_wrap(home, &cfg)?;
    let identity = current.open(password)?;
    *handle.write().unwrap_or_else(PoisonError::into_inner) = Some(identity);
    let newest = current.to_cached();
    if current.cached.as_ref() != Some(&newest) {
        let id = current.epoch_id.as_str();
        if let Err(e) = config::save_cached_wrap(home, id, &newest, Some(id)) {
            eprintln!("dotlore: caching the key wrap: {e:#}");
        }
    }
    Ok(())
}

/// The notice for leaving encrypted epoch `from` for `to`: `to` is plain,
/// or names another recipient, and a device other than `own` created it.
/// The creator's name comes from `to`'s directory (`cloud`), else the
/// start of its id.
fn epoch_notice(own: &str, from: &EpochRef, to: &EpochRef, cloud: &Cloud) -> Option<String> {
    let parse = |r: &EpochRef| {
        r.recipient
            .as_deref()
            .and_then(|hex| Recipient::parse(hex).ok())
    };
    let had = parse(from).filter(|_| from.format == cloud::EPOCH_FORMAT_ENCRYPTED)?;
    if to.created_by == own {
        return None;
    }
    let encrypted = to.format == cloud::EPOCH_FORMAT_ENCRYPTED;
    if encrypted && parse(to) == Some(had) {
        return None;
    }
    let name = cloud
        .devices()
        .into_iter()
        .find(|d| d.id == to.created_by)
        .map(|d| d.name)
        .unwrap_or_else(|| to.created_by.chars().take(8).collect());
    Some(if encrypted {
        format!("The encryption key was changed by {name}")
    } else {
        format!("Encryption was turned off by {name}")
    })
}

/// The key epoch state is stored under: the provider key of the top
/// `<provider>/dotlore`, never of an epoch directory inside it.
fn top_key(top: &Path) -> String {
    provider_key(&Cloud::new_open(top.to_path_buf()))
}

/// Whether `e` orders after `than` by `(created_at, id)`.
fn newer(e: &Epoch, than: &EpochRef) -> bool {
    (e.created_at, &e.id) > (than.created_at, &than.id)
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Whether an epoch dated `created_at` lies too far in the future to be
/// real: a peer's clock may run ahead by up to [`config::EPOCH_MAX_SKEW_SECS`].
/// Such a date is untrusted cloud input that would outrank every later wipe.
fn too_new(created_at: u64, now: u64) -> bool {
    created_at > now.saturating_add(config::EPOCH_MAX_SKEW_SECS)
}

/// Whether a grace or in-flight wait started at `since` has run out.
fn grace_expired(since: u64, now: u64) -> bool {
    now >= since.saturating_add(config::EPOCH_GRACE_SECS)
}

/// A fresh epoch id: 16 lowercase hex digits from [`unique_id`].
fn new_epoch_id() -> Result<String> {
    let id: String = unique_id()
        .chars()
        .filter(|c| c.is_ascii_digit() || c.is_ascii_lowercase())
        .take(16)
        .collect();
    if cloud::epoch_dir_id(&format!("e-{id}")).is_none() {
        bail!("could not make an epoch id");
    }
    Ok(id)
}

/// A cloud write refused by a closed gate, as opposed to a real failure.
fn is_refused(e: &anyhow::Error) -> bool {
    e.downcast_ref::<CloudRefused>().is_some()
}

/// Why an apply did not finish, as a status a user can act on.
///
/// A path that raced a live edit is `Retrying` — the next cycle picks it up.
/// A path blocked by a symlink in the live root or by a target entry that is
/// not a regular file is re-skipped on every attempt forever: the whole root
/// then stops committing and publishing behind a status with nothing to act
/// on. That one is `Error` naming the paths, and so is a live file evicted
/// to an iCloud placeholder, which may never come back on its own.
///
/// The root stays frozen as a whole while any path is blocked: finalizing the
/// unblocked paths would advance `main` past a root that does not match it,
/// which is the invariant the transaction exists to hold.
fn stalled(slug: &str, tx: &Transaction) -> RootStatus {
    match stall_message(slug, tx.blocked(), tx.evicted()) {
        Some(m) => RootStatus::Error(m),
        None => RootStatus::Retrying,
    }
}

/// Windows and macOS: how a hold line names peer `device` of `slug`: its device name,
/// else the first 8 characters of its id.
#[cfg(any(windows, target_os = "macos"))]
fn peer_label(cloud: &Cloud, slug: &str, device: &str) -> String {
    cloud
        .device_name(slug, device)
        .unwrap_or_else(|| device.chars().take(8).collect())
}

/// The blocked-path message: a live path the user can move aside, plus the
/// recover hinge for when that does not apply.
///
/// `cycle` returns `stalled` *before* `fetch_bundles`, so while the journal
/// stands this device never fetches and a peer's corrective commit cannot
/// arrive. Rebuilding the staging repo is then the only exit, so the message
/// names it rather than promising a next sync that cannot happen.
///
/// A file macOS evicted to an iCloud placeholder that does not come back
/// (iCloud offline or signed out, or a plain `.<name>.icloud` an older
/// Dotlore published) stalls the same way, with nothing written or deleted.
/// Its remedy is local, so it is named on its own: open the file, or delete
/// a leftover placeholder, and the next sync continues.
///
/// Separate from [`stalled`] because a `Transaction`'s blocked list can only
/// be produced by a real apply, and this text is the part worth asserting on.
fn stall_message(slug: &str, blocked: &[PathBuf], evicted: &[PathBuf]) -> Option<String> {
    let mut parts = Vec::new();
    if !blocked.is_empty() {
        let names = blocked
            .iter()
            .map(|p| crate::portable::git_rel(p))
            .collect::<Vec<_>>()
            .join(", ");
        parts.push(format!(
            "cannot write {names} in the live root of {slug}: the live path is a symlink or a \
             directory, or the peer's version of it is not a regular file. Nothing was \
             overwritten; if it is a path you put there, move it aside and the next sync \
             continues. If that does not apply or does not help, sync for {slug} stays stopped: \
             while this apply stands the device never fetches, so a peer's correction cannot \
             even arrive. Once one is published, move repos/{slug} aside under the dotlore \
             home and run `dotlore recover {slug}`; recover on its own only re-reads the same \
             stopped apply."
        ));
    }
    if !evicted.is_empty() {
        let names = evicted
            .iter()
            .map(|p| {
                let mut stub = std::ffi::OsString::from(".");
                stub.push(p.file_name().unwrap_or_default());
                stub.push(".icloud");
                format!(
                    "{} is offloaded to iCloud: open it in Finder to download it, or delete {} \
                     if it is a leftover",
                    crate::portable::git_rel(p),
                    crate::portable::git_rel(&p.with_file_name(stub))
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        parts.push(format!(
            "cannot apply a peer's change in the live root of {slug}: {names}. Nothing was \
             written or deleted; once the file is back or the placeholder is gone, the next \
             sync continues."
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

fn root_status(repo: &Repo) -> Result<RootStatus> {
    root_status_at(repo, &mut None)
}

/// [`root_status`], keeping the `main` oid its one read found in `main`.
fn root_status_at(repo: &Repo, main: &mut Option<String>) -> Result<RootStatus> {
    *main = repo.git.rev("refs/heads/main");
    if main.is_none() {
        return Ok(RootStatus::Pending);
    }
    match open_conflicts(repo)?
        .iter()
        .filter(|c| !is_ignore_file(&c.live))
        .count()
    {
        0 => Ok(RootStatus::Synced),
        n => Ok(RootStatus::Conflicts(n)),
    }
}

/// Conflicts whose live path is still in the include-list, plus the ignore
/// files'. An untracked path keeps its staged blobs, siblings included, so
/// they are left out rather than counted forever.
fn open_conflicts(repo: &Repo) -> Result<Vec<conflict::Conflict>> {
    let entries = repo.project_file()?.tracked();
    Ok(conflict::list(&repo.git)?
        .into_iter()
        .filter(|c| is_ignore_file(&c.live) || entries.contains_rel(&c.live))
        .collect())
}

/// The never-list or the per-project list: listed, but not in the badge.
fn is_ignore_file(p: &Path) -> bool {
    p == Path::new(crate::project::IGNORE_FILE)
        || p == Path::new(crate::project::PROJECT_IGNORE_FILE)
}

/// Local-only record that a remote commit's content is already in `main`.
/// Keyed by the exact commit, so it lapses the moment that device moves on.
fn settled_ref(provider_key: &str, device_id: &str) -> String {
    format!("refs/dotlore/settled/{provider_key}/{device_id}")
}

/// Is this device's head something `main` does not already contain?
///
/// Two devices can mint equivalent merge commits — same parents, identical
/// trees. The convergence rule keeps the smaller hash, but the discarded one
/// stays published forever and this device's remote ref keeps pointing at it.
/// While the trees match, `merge_remote` answers `AlreadyMerged` and nothing
/// happens; one local commit later the trees differ and that stale head turns
/// into a *real* merge against a base older than everything both sides already
/// resolved, which resurrects deleted conflict siblings. So the equivalence is
/// recorded here, once, by exact commit id.
///
/// Only a head that has diverged from `main` can be settled. A head that
/// descends from `main` is a fast-forward: no three-way merge runs, nothing
/// can resurrect, and its tree matching `main`'s says nothing about the
/// commits in between (a delete followed by a restore). Settling it would
/// drop those commits from this head while a peer still delivers them on
/// their own, so a descendant is always merged, marker or not.
///
/// Judged against durable `main` only, and before any merge runs, so the
/// answer does not depend on the order heads are merged in. A head whose hash
/// sorts *below* ours is still merged — that is the adoption case, and it is
/// what keeps both devices on one commit.
///
/// Identical trees are not enough when each side holds user events the other
/// lacks (two devices deleting the same file): settling would drop the other
/// side's events from every later presence decision, so that head is merged
/// into a real merge with the same tree. Two such merges differ only in merge
/// commits, so the next round settles or adopts as above.
///
/// Where the guarantee ends: the marker suppresses that exact commit, here.
/// A third device that merged the discarded commit into a non-identical head
/// before the equivalence was settled still carries it as a real ancestor, so
/// merging *that* device later reaches the old fork point again. Deterministic
/// and non-looping — at worst a resurrected sibling, never data loss.
fn needs_merge(repo: &Repo, key: &str, device: &str) -> Result<bool> {
    let r = remote_ref(key, device);
    let Some(rev) = repo.git.rev(&r) else {
        return Ok(false);
    };
    if repo.git.is_ancestor(&r, "refs/heads/main") {
        return Ok(false);
    }
    let Some(main) = repo.git.rev("refs/heads/main") else {
        return Ok(true);
    };
    // Before the marker: a fast-forward is always taken, so a marker 0.9.x
    // wrote for a descendant head is ignored and that device heals.
    if repo.git.is_ancestor("refs/heads/main", &r) {
        return Ok(true);
    }
    if repo.git.rev(&settled_ref(key, device)).as_deref() == Some(rev.as_str()) {
        return Ok(false);
    }
    let identical = repo
        .git
        .run(&["diff", "--quiet", "--end-of-options", &main, &r])?
        .status
        .success();
    if identical && rev > main && !crate::repo::histories_differ(&repo.git, &main, &rev)? {
        repo.git
            .ok(&["update-ref", &settled_ref(key, device), &rev])?;
        return Ok(false);
    }
    Ok(true)
}

/// True when `stored` is one of the catalog locations, whether or not that
/// directory still exists. Comparison uses the canonical form [`add_root`]
/// stores (`resolve_target`), including a missing final component.
fn is_catalog_agent(home_dir: &Path, stored: &Path) -> bool {
    project::agent_catalog(home_dir)
        .iter()
        .any(|candidate| same_agent_path(candidate, stored))
}

/// Path equality after the canonicalization [`add_root`] applies.
///
/// The final component is not followed, so a removed directory and a
/// symlink left in its place still match the path that was stored.
fn same_agent_path(a: &Path, b: &Path) -> bool {
    if crate::portable::same_path(a, b) {
        return true;
    }
    match (catalog_stored_path(a), catalog_stored_path(b)) {
        (Some(a), Some(b)) => crate::portable::same_path(&a, &b),
        _ => false,
    }
}

fn catalog_stored_path(path: &Path) -> Option<PathBuf> {
    let name = path.file_name()?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty())?;
    Some(crate::portable::canonicalize(parent).ok()?.join(name))
}

/// Shortest prefix of `rel` that `ignore` matches, and whether it is a folder.
fn ignored_prefix(ignore: &ignore::gitignore::Gitignore, rel: &Path) -> Option<(PathBuf, bool)> {
    let comps: Vec<_> = rel.components().collect();
    let mut acc = PathBuf::new();
    for (i, c) in comps.iter().enumerate() {
        acc.push(c);
        let is_dir = i + 1 < comps.len();
        if ignore.matched(&acc, is_dir).is_ignore() {
            return Some((acc, is_dir));
        }
    }
    None
}

/// Whether git config text sets `symlinks = false` in its `[core]` section.
fn symlinks_off(config: &str) -> bool {
    let mut core = false;
    config.lines().map(str::trim).any(|line| {
        if line.starts_with('[') {
            core = line.eq_ignore_ascii_case("[core]");
            return false;
        }
        core && line
            .split_whitespace()
            .collect::<String>()
            .eq_ignore_ascii_case("symlinks=false")
    })
}

fn root_present(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(md) => md.is_dir(),
        Err(_) => false,
    }
}

/// `[a-z0-9]+(-[a-z0-9]+)*`: rejected rather than silently sanitized, and the
/// shape that makes a slug safe as a single cloud path component.
fn check_slug(s: &str) -> Result<()> {
    let ok = !s.is_empty()
        && !s.starts_with('-')
        && !s.ends_with('-')
        && !s.contains("--")
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !ok {
        bail!("invalid slug {s:?}: expected [a-z0-9]+(-[a-z0-9]+)*");
    }
    // `repos/<slug>` and the cloud folder hold it as a name: a Mac's `con`
    // is a device here.
    #[cfg(windows)]
    if let Some(issue) = crate::portable::name_issue(s) {
        bail!("{}", crate::portable::cannot_exist(s, issue));
    }
    Ok(())
}

/// An absolute, symlink-free path for a tracked root.
///
/// An existing path is canonicalized. A Link target that does not exist yet
/// keeps its final component and canonicalizes the parent, which must exist.
fn resolve_target(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        bail!("empty path");
    }
    let resolved = match fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() => {
            bail!("{} is a symlink", path.display())
        }
        Ok(_) => crate::portable::canonicalize(path)
            .with_context(|| format!("resolving {}", path.display())),
        Err(_) => {
            let name = path
                .file_name()
                .ok_or_else(|| anyhow!("{} has no final path component", path.display()))?;
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
            if !parent.is_dir() {
                bail!("{} does not exist", parent.display());
            }
            Ok(crate::portable::canonicalize(parent)
                .with_context(|| format!("resolving {}", parent.display()))?
                .join(name))
        }
    }?;
    if crate::portable::verbatim_only(&resolved) {
        bail!("{}", verbatim_only_reason(&resolved));
    }
    Ok(resolved)
}

/// Why a [`crate::portable::verbatim_only`] path is refused (Windows).
fn verbatim_only_reason(path: &Path) -> String {
    format!(
        "{} cannot be used: Windows names it only in its \\\\?\\ form, which git cannot \
         take (a path of 260 characters or more, a name ending in a dot or a space, a \
         reserved device name such as CON, or a name that is not valid Unicode)",
        path.display()
    )
}

/// Staging-private names: never listed as tracked files.
fn is_internal(path: &str) -> bool {
    Path::new(path).components().any(|c| match c {
        Component::Normal(n) => crate::project::staging_private(&n.to_string_lossy()),
        _ => true,
    })
}

fn canonical(p: &Path) -> PathBuf {
    crate::portable::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// Equal, or one inside the other, whether or not either has a `\\?\`
/// prefix.
fn related(a: &Path, b: &Path) -> bool {
    let (a, b) = (
        crate::portable::without_verbatim(a),
        crate::portable::without_verbatim(b),
    );
    a.starts_with(&b) || b.starts_with(&a)
}

fn device_name(names: &std::collections::HashMap<String, String>, id8: &str) -> String {
    names
        .iter()
        .find(|(id, _)| id.starts_with(id8))
        .map(|(_, n)| n.clone())
        .unwrap_or_else(|| id8.to_string())
}

/// The real file a staging entry maps to.
fn live_root_path(repo: &Repo, rel: &Path) -> Result<PathBuf> {
    if !plain_rel(rel) {
        bail!("unsafe path {}", rel.display());
    }
    Ok(repo.root.join(rel))
}

fn root_state(path: &Path) -> Result<Option<FileState>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        Ok(md) if md.is_file() => Ok(Some(FileState {
            bytes: fs::read(path)?,
            executable: mirror::exec_of(&md),
        })),
        Ok(_) => bail!("{} is not a regular file", path.display()),
    }
}

/// `(blob id, executable)` for one tracked path at a commit; the exec bit
/// as [`mirror::exec_bit`] reads it.
pub(crate) fn tree_entry(git: &Git, rev: &str, rel: &Path) -> Result<(String, Option<bool>)> {
    let spec = rel
        .to_str()
        .filter(|_| plain_rel(rel))
        .ok_or_else(|| anyhow!("unsafe path {}", rel.display()))?;
    let out = git.ok(&[
        "ls-tree",
        "--end-of-options",
        rev,
        "--",
        &format!(":(literal){spec}"),
    ])?;
    // "<mode> <type> <oid>\t<path>"
    let meta = out
        .lines()
        .next()
        .and_then(|l| l.split('\t').next())
        .ok_or_else(|| anyhow!("{} is not tracked at {rev}", rel.display()))?;
    let mut it = meta.split_whitespace();
    let (Some(mode), Some(_ty), Some(oid)) = (it.next(), it.next(), it.next()) else {
        bail!("unparseable ls-tree entry for {}", rel.display());
    };
    if !mode.starts_with("100") {
        bail!("{} is not a regular file at {rev}", rel.display());
    }
    Ok((oid.to_string(), mirror::exec_bit(mode == "100755")))
}

/// Raw blob bytes. `Git::ok` trims and lossily decodes, which would corrupt
/// any file we are about to show or write.
pub(crate) fn blob_bytes(git: &Git, oid: &str) -> Result<Vec<u8>> {
    let out = git.run(&["cat-file", "blob", oid])?;
    if !out.status.success() {
        bail!(
            "git cat-file blob {oid} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// `bytes` as the resolver shows them: an envelope the repo's codec can
/// open becomes its plaintext; anything else (no codec, locked, another
/// key, a damaged envelope) is returned as it is.
fn opened(repo: &Repo, rel: &Path, bytes: Vec<u8>) -> Vec<u8> {
    match repo.codec() {
        Some(codec) if crate::crypt::is_envelope(&bytes) => {
            codec.open(rel, &bytes).ok().flatten().unwrap_or(bytes)
        }
        _ => bytes,
    }
}

/// One conflict side as the resolver holds it: its bytes as [`opened`]
/// returns them, or no bytes and `Some(size)` when they are over
/// [`MAX_PREVIEW_BYTES`]. An over-cap blob is never read whole. One that is
/// an envelope this Mac cannot open keeps its header instead, so the
/// resolver refuses it as it does a smaller one.
fn conflict_side(repo: &Repo, rel: &Path, oid: &str) -> Result<(Vec<u8>, Option<u64>)> {
    // An envelope's plaintext is this much shorter, so one that may still
    // fit is read whole.
    let overhead = (crypt::HEADER_LEN + POLY1305_TAG_LEN) as u64;
    let cap = MAX_PREVIEW_BYTES.saturating_add(overhead);
    let (mut bytes, over) = repo.git.run_capped(&["cat-file", "blob", oid], cap)?;
    if over {
        let sealed = crypt::is_envelope(&bytes);
        if sealed && !repo.codec().is_some_and(|c| repo::can_open(c, &bytes)) {
            bytes.truncate(crypt::HEADER_LEN);
            return Ok((bytes, None));
        }
        let size = repo.git.ok(&["cat-file", "-s", oid])?;
        let size: u64 = size
            .parse()
            .with_context(|| format!("unexpected blob size {size:?}"))?;
        let size = if sealed {
            size.saturating_sub(overhead)
        } else {
            size
        };
        return Ok((Vec::new(), Some(size)));
    }
    let bytes = opened(repo, rel, bytes);
    let len = bytes.len() as u64;
    // Still sealed: kept, so the resolver refuses it.
    if len > MAX_PREVIEW_BYTES && !crypt::is_envelope(&bytes) {
        return Ok((Vec::new(), Some(len)));
    }
    Ok((bytes, None))
}

const MAIN: &str = "refs/heads/main";

/// A history rel must be plain and covered by the include-list: an
/// untracked path's history is a tombstone, not something to restore.
fn check_history_rel(repo: &Repo, rel: &Path) -> Result<()> {
    if !plain_rel(rel) {
        bail!("unsafe path {}", rel.display());
    }
    if !repo.project_file()?.tracked().contains_rel(rel) {
        bail!("{} is not tracked in this project", rel.display());
    }
    Ok(())
}

/// `(blob id, executable)` of `rel` at a user-chosen `commit`, which must be
/// a full id on `main` that leaves a regular file at `rel`.
fn history_blob(repo: &Repo, rel: &Path, commit: &str) -> Result<(String, Option<bool>)> {
    if !repo::is_commit_id(commit) {
        bail!("invalid commit id {commit:?}");
    }
    check_history_rel(repo, rel)?;
    if !repo.git.is_ancestor(commit, MAIN) {
        bail!("{commit} is not in this project's history");
    }
    tree_entry(&repo.git, commit, rel).map_err(|e| {
        let spec = format!("{commit}:{}", crate::portable::git_rel(rel));
        let present = repo
            .git
            .run(&["cat-file", "-e", "--end-of-options", &spec])
            .is_ok_and(|o| o.status.success());
        if present {
            e
        } else {
            anyhow!(
                "{} is deleted in this version; there is nothing to restore",
                rel.display()
            )
        }
    })
}

/// The display name of the device behind a history event. Every string
/// here was written by some device, so it is display data only.
fn event_device_name(
    names: &std::collections::HashMap<String, String>,
    event: &repo::PathEvent,
) -> String {
    if let Some(name) = event.device_id.as_ref().and_then(|id| names.get(id)) {
        return name.clone();
    }
    let author = cloud::clean_name(event.author.trim());
    if !author.is_empty() {
        return author;
    }
    event
        .device_id
        .as_deref()
        .map(|id| id.chars().take(8).collect())
        .unwrap_or_default()
}

fn plain_rel(rel: &Path) -> bool {
    !rel.as_os_str().is_empty() && rel.components().all(|c| matches!(c, Component::Normal(_)))
}

fn trim_rel(rel: &Path) -> PathBuf {
    PathBuf::from(rel.as_os_str().to_string_lossy().trim_end_matches('/'))
}

/// Safe, ignore-aware preview of a live path. Over-limit files are excluded
/// from `bytes` and listed in `skipped_too_large`.
fn inspect_live(
    root: &Path,
    rel: &Path,
    ignore_text: &str,
    limits: Limits,
    matcher: &SensitiveMatcher,
) -> Result<InspectedEntry> {
    if !plain_rel(rel) {
        bail!("unsafe path {}", rel.display());
    }
    let trimmed = trim_rel(rel);
    if trimmed.as_os_str().is_empty() {
        bail!("unsafe path {}", rel.display());
    }
    match mirror::inspect(root, &trimmed)? {
        Node::Missing => bail!("{} is missing", root.join(&trimmed).display()),
        Node::Opaque => bail!(
            "{} is a symlink or not a regular file or directory",
            root.join(&trimmed).display()
        ),
        Node::File { len } => {
            let over = len > limits.max_file_bytes;
            let measured = mirror::measure_tree(root, &trimmed, ignore_text, limits)?;
            Ok(InspectedEntry {
                kind: EntryKind::File,
                bytes: if over { 0 } else { measured.bytes },
                folder_limit: limits.max_seed_folder_bytes,
                confirmation_required: false,
                skipped_too_large: if over {
                    vec![(trimmed, len)]
                } else {
                    measured.skipped_too_large
                },
                sensitivity: matcher.classify(rel),
                secret_descendants: Vec::new(),
                secret_descendants_more: false,
            })
        }
        Node::Dir => {
            let measured = mirror::measure_tree(root, &trimmed, ignore_text, limits)?;
            let (secret_descendants, secret_descendants_more) =
                secret_descendants(root, &trimmed, ignore_text, limits, matcher)?;
            Ok(InspectedEntry {
                kind: EntryKind::Directory,
                bytes: measured.bytes,
                folder_limit: limits.max_seed_folder_bytes,
                confirmation_required: measured.bytes > limits.max_seed_folder_bytes,
                skipped_too_large: measured.skipped_too_large,
                sensitivity: None,
                secret_descendants,
                secret_descendants_more,
            })
        }
    }
}

fn secret_descendants(
    root: &Path,
    rel: &Path,
    ignore_text: &str,
    limits: Limits,
    matcher: &SensitiveMatcher,
) -> Result<(Vec<String>, bool)> {
    let mut entries = project::ProjectFile::default();
    entries.entries.insert(
        format!("{}/", crate::portable::git_rel(rel)),
        project::EntryRecord {
            gen: 1,
            state: State::Tracked,
        },
    );
    let mut paths: Vec<String> =
        mirror::list_live(root, &entries.tracked(), ignore_text, limits, None)?
            .into_iter()
            .filter(|(path, _, _)| matcher.classify(path) == Some(Sensitivity::Secret))
            .map(|(path, _, _)| crate::portable::git_rel(&path))
            .collect();
    paths.sort();
    let more = paths.len() > 20;
    paths.truncate(20);
    Ok((paths, more))
}

/// Every version the resolver showed, still exactly as it was shown. Bytes are
/// derived from the blob ids, so comparing ids is comparing content.
fn same_versions(a: &ResolutionSnapshot, b: &ResolutionSnapshot) -> bool {
    a.head == b.head
        && a.live == b.live
        && a.live_blob == b.live_blob
        && a.live_executable == b.live_executable
        && a.root == b.root
        && a.siblings.len() == b.siblings.len()
        && a.siblings
            .iter()
            .zip(&b.siblings)
            .all(|(x, y)| x.path == y.path && x.blob == y.blob)
}

/// Recursive copy, never following a symlink.
fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src).with_context(|| format!("reading {}", src.display()))? {
        let entry = entry?;
        let md = fs::symlink_metadata(entry.path())?;
        let to = dst.join(entry.file_name());
        if md.file_type().is_symlink() {
            continue;
        }
        if md.is_dir() {
            copy_tree(&entry.path(), &to)?;
        } else if md.is_file() {
            fs::copy(entry.path(), &to)
                .with_context(|| format!("copying {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// Whether `path` is a real directory [`Engine::wipe_cloud_data`] may
/// delete. Missing is `false`; a symlink or any other entry is refused.
fn removable_dir(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(md) if md.file_type().is_symlink() => {
            bail!("{} is a symlink; refusing to delete it", path.display())
        }
        Ok(md) if md.is_dir() => Ok(true),
        Ok(_) => bail!(
            "{} is not a directory; refusing to delete it",
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Byte-compare a backup against its source before anything is rebuilt: a
/// backup nobody checked is not a backup.
fn verify_copy(src: &Path, dst: &Path) -> Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let md = fs::symlink_metadata(entry.path())?;
        let to = dst.join(entry.file_name());
        if md.file_type().is_symlink() {
            continue;
        }
        if md.is_dir() {
            verify_copy(&entry.path(), &to)?;
        } else if md.is_file() && fs::read(entry.path())? != fs::read(&to)? {
            bail!("backup of {} differs from the original", to.display());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    use tempfile::TempDir;

    /// Windows: a slug this computer cannot hold as a folder name (a Mac's
    /// project named `con`) is refused with the report line, before Add or
    /// Link writes anything.
    #[cfg(windows)]
    #[test]
    fn a_slug_windows_cannot_hold_is_reported() {
        for slug in ["con", "nul", "com1", "lpt9"] {
            let err = check_slug(slug).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "{slug}: cannot exist on this computer (is a reserved Windows device name)"
                )
            );
        }
        for slug in ["con-notes", "com10", "console"] {
            check_slug(slug).unwrap();
        }
    }

    struct Dev {
        home: TempDir,
        root: TempDir,
        engine: Engine,
    }

    /// A device with its own state home and root, sharing `provider`.
    fn device(provider: &Path, letter: char) -> Dev {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        // `default_patterns` is hooked here so seeding tests can override it
        // on the hand-built Config before `cfg.save`.
        let cfg = Config {
            device_id: letter.to_string().repeat(32),
            device_name: format!("Mac {letter} Pro"),
            provider_dir: Some(provider.to_path_buf()),
            roots: Vec::new(),
            default_patterns: None,
            default_ignore: None,
            ..Default::default()
        };
        cfg.save(home.path()).unwrap();
        let engine = Engine::new(home.path(), home.path(), cfg).unwrap();
        Dev { home, root, engine }
    }

    fn write(dev: &Dev, rel: &str, body: &[u8]) {
        let p = dev.root.path().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn add(dev: &mut Dev) -> String {
        let path = dev.root.path().to_path_buf();
        dev.engine
            .add_root(&path, Some("proj-claude"))
            .unwrap()
            .slug
    }

    fn cloud_of(dev: &Dev) -> Cloud {
        Cloud::new_open(dev.engine.cloud.base.clone())
    }

    fn staging(dev: &Dev) -> PathBuf {
        dev.home.path().join("repos/proj-claude")
    }

    fn rels(files: &[TrackedFile]) -> Vec<String> {
        files.iter().map(|f| f.rel.clone()).collect()
    }

    #[test]
    fn root_status_serializes_with_a_uniform_shape() {
        assert_eq!(
            serde_json::to_string(&RootStatus::Synced).unwrap(),
            r#"{"kind":"Synced"}"#
        );
        assert_eq!(
            serde_json::to_string(&RootStatus::Conflicts(2)).unwrap(),
            r#"{"kind":"Conflicts","detail":2}"#
        );
        assert_eq!(
            serde_json::to_string(&RootStatus::Error("boom".into())).unwrap(),
            r#"{"kind":"Error","detail":"boom"}"#
        );
    }

    #[test]
    fn a_second_engine_cannot_take_a_slug_while_it_is_seeding() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        let seed = match a
            .engine
            .begin_add_root(a.root.path(), Some("proj-claude"))
            .unwrap()
        {
            AddRootStart::Seed(seed) => seed,
            AddRootStart::Done(_) => panic!("expected a new root to seed"),
        };

        let cfg = Config::load(a.home.path()).unwrap();
        let mut other = Engine::new(a.home.path(), a.home.path(), cfg).unwrap();
        let err = match other.begin_add_root(a.root.path(), Some("proj-claude")) {
            Ok(_) => panic!("a second add took a slug that is still seeding"),
            Err(err) => err,
        };
        assert!(err.to_string().contains("already being added"), "{err:#}");
        assert!(
            a.home.path().join("repos/proj-claude/.git").is_dir(),
            "the in-progress staging repo must stay put"
        );
        drop(seed);
    }

    #[test]
    fn add_root_registers_publishes_and_is_quiescent() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");

        assert_eq!(add(&mut a), "proj-claude");
        let cfg = Config::load(a.home.path()).unwrap();
        assert_eq!(cfg.roots.len(), 1);
        assert!(!cfg.roots[0].initializing);
        assert!(staging(&a).join(".dotloreignore").is_file());
        assert!(!a.root.path().join(".dotloreignore").exists());

        let cloud = cloud_of(&a);
        let manifest = cloud.read_manifest("proj-claude").unwrap();
        assert_eq!(
            manifest.display_name,
            a.root
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .as_ref()
        );
        assert!(!manifest.is_agent);
        assert_eq!(cloud.list_bundles("proj-claude").len(), 1);

        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(cloud.list_bundles("proj-claude").len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_change_key_moves_only_when_what_the_ui_shows_moves() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"a\n");
        add(&mut a);
        let main = |a: &Dev| {
            let root = a.engine.root_cfg("proj-claude").unwrap();
            a.engine.repo_for(&root).unwrap().git.rev("refs/heads/main")
        };

        a.engine.sync_root("proj-claude").unwrap();
        let idle = a.engine.change_key("proj-claude").unwrap();
        a.engine.sync_root("proj-claude").unwrap();
        assert!(a.engine.last_cycle_skipped("proj-claude"));
        assert_eq!(a.engine.change_key("proj-claude").unwrap(), idle);

        write(&a, "CLAUDE.md", b"two, longer\n");
        a.engine.sync_root("proj-claude").unwrap();
        assert!(!a.engine.last_cycle_skipped("proj-claude"));
        let edited = a.engine.change_key("proj-claude").unwrap();
        assert_ne!(edited, idle);

        // Neither the status nor `main` moves: only the skip list does.
        let before = main(&a);
        let live = a.root.path().join("docs/a.md");
        let elsewhere = a.home.path().join("elsewhere.md");
        fs::write(&elsewhere, b"a\n").unwrap();
        fs::remove_file(&live).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &live).unwrap();
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(main(&a), before);
        let linked = a.engine.change_key("proj-claude").unwrap();
        assert_ne!(linked, edited);

        // Stuck before capture: nothing in the key comes from the live
        // folder, so it moves every cycle to keep live edits visible.
        let provider_dir = cloud_of(&a).base.parent().unwrap().to_path_buf();
        fs::remove_dir_all(&provider_dir).unwrap();
        let mut stuck = Vec::new();
        for _ in 0..2 {
            let status = a.engine.sync_root("proj-claude").unwrap();
            assert!(matches!(status, RootStatus::Error(_)), "{status:?}");
            stuck.push(a.engine.change_key("proj-claude").unwrap());
        }
        assert_ne!(stuck[0], stuck[1]);

        fs::remove_dir_all(a.root.path()).unwrap();
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::RootMissing
        );
        assert_ne!(a.engine.change_key("proj-claude").unwrap(), linked);
    }

    /// A "cannot exist on this computer" line moves the change key, so the
    /// UI refreshes when one comes or goes; none leaves it as it was.
    #[test]
    fn the_change_key_moves_with_the_cannot_exist_lines() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let key = |a: &mut Dev| {
            a.engine
                .set_change_key("proj", &RootStatus::Synced, &CycleFacts::default());
            a.engine.change_key("proj").unwrap()
        };
        let none = key(&mut a);
        assert_eq!(key(&mut a), none);
        a.engine.seed_cannot_exist(
            "proj",
            vec!["a:b.md: cannot exist on this computer (contains \":\")".into()],
        );
        let one = key(&mut a);
        assert_ne!(one, none);
        a.engine.seed_cannot_exist("proj", Vec::new());
        assert_eq!(key(&mut a), none);
    }

    /// The idle skip's gate: no mark, or any one condition broken, means a
    /// full cycle. C1 and C2 both reach `can_skip` through
    /// `Repo::consumed_covers`, so their rows differ only in the listing.
    #[test]
    fn can_skip_needs_a_mark_and_every_condition() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let mut b = device(provider.path(), 'b');
        let b_root = b.root.path().to_path_buf();
        b.engine.link_root("proj-claude", &b_root).unwrap();
        // A linked device that never edited has no bundle of its own, and
        // its idle cycles still skip.
        b.engine.sync_root("proj-claude").unwrap();
        assert!(!b.engine.last_cycle_skipped("proj-claude"), "no mark yet");
        b.engine.sync_root("proj-claude").unwrap();
        assert!(b.engine.last_cycle_skipped("proj-claude"), "idle b skips");

        let cloud = cloud_of(&b);
        let key = provider_key(&cloud);
        let own_id = b.engine.cfg.device_id.clone();
        let root = b.engine.root_cfg("proj-claude").unwrap();
        let repo = b.engine.repo_for(&root).unwrap();
        let listing = cloud.bundle_listing("proj-claude");
        assert!(listing.manifest && !listing.entries.is_empty());
        let covers = |extra: cloud::ListedBundle| {
            let mut l = listing.clone();
            l.entries.push(extra);
            repo.consumed_covers(&l, &key, &cloud.base, &own_id)
        };
        let peer = |seq: u64, is_stub: bool| cloud::ListedBundle {
            device: "a".repeat(32),
            seq,
            is_stub,
        };
        assert!(
            covers(peer(1, true)),
            "a stub b already consumed is ignored"
        );

        let mark = CleanMark {
            staging: repo.staging_fingerprint(),
            settings: b.engine.settings_print(&cloud, &root),
            skipped_too_large: vec![(PathBuf::from("big.bin"), 9)],
            skipped_symlinks: vec![PathBuf::from("link")],
            evicted: vec![PathBuf::from("away.md")],
            listing: listing.clone(),
            status: RootStatus::Synced,
            main: None,
            skipped: false,
            watch_skipped: false,
            watch: None,
        };
        let clean = Observed {
            staging: mark.staging.clone(),
            settings: mark.settings.clone(),
            changed: false,
            skipped_too_large: mark.skipped_too_large.clone(),
            skipped_symlinks: mark.skipped_symlinks.clone(),
            evicted: mark.evicted.clone(),
            listing: listing.clone(),
            consumed_covers: repo.consumed_covers(&listing, &key, &cloud.base, &own_id),
            has_journal: false,
        };
        assert!(can_skip(Some(&mark), &clean), "every condition holds");
        assert!(!can_skip(None, &clean), "no mark");
        let retrying = CleanMark {
            status: RootStatus::Retrying,
            ..mark.clone()
        };
        assert!(!can_skip(Some(&retrying), &clean), "C7 last status");

        fs::write(staging(&b).join(project::PROJECT_IGNORE_FILE), b"x\n").unwrap();
        let moved = repo.staging_fingerprint();
        let mut renamed = mark.settings.clone();
        renamed.device_name.push('!');
        // b's own bundle, as if it had published once and then lost it.
        let owned = CleanMark {
            listing: cloud::Listing {
                manifest: true,
                entries: [
                    listing.entries.clone(),
                    vec![cloud::ListedBundle {
                        device: own_id.clone(),
                        seq: 1,
                        is_stub: false,
                    }],
                ]
                .concat(),
            },
            ..mark.clone()
        };
        assert!(!can_skip(Some(&owned), &clean), "C9 own bundle gone");
        let mut unlisted = listing.clone();
        unlisted.manifest = false;
        let unlisted_mark = CleanMark {
            listing: unlisted.clone(),
            ..mark.clone()
        };
        let mut peer_gone = listing.clone();
        peer_gone.entries.clear();
        let broken = [
            (
                "C1 newer peer bundle",
                Observed {
                    consumed_covers: covers(peer(2, false)),
                    ..clean.clone()
                },
            ),
            (
                "C2 newer peer stub",
                Observed {
                    consumed_covers: covers(peer(2, true)),
                    ..clean.clone()
                },
            ),
            (
                "C3 staging moved",
                Observed {
                    staging: moved,
                    ..clean.clone()
                },
            ),
            (
                "C5 live changed",
                Observed {
                    changed: true,
                    ..clean.clone()
                },
            ),
            (
                "C5 too-large list",
                Observed {
                    skipped_too_large: Vec::new(),
                    ..clean.clone()
                },
            ),
            (
                "C5 symlink list",
                Observed {
                    skipped_symlinks: Vec::new(),
                    ..clean.clone()
                },
            ),
            (
                "C5 evicted list",
                Observed {
                    evicted: Vec::new(),
                    ..clean.clone()
                },
            ),
            (
                "C6 settings",
                Observed {
                    settings: renamed,
                    ..clean.clone()
                },
            ),
            (
                "C7 journal",
                Observed {
                    has_journal: true,
                    ..clean.clone()
                },
            ),
            (
                "C9 peer bundle gone",
                Observed {
                    listing: peer_gone,
                    ..clean.clone()
                },
            ),
            (
                "C9 manifest gone",
                Observed {
                    listing: unlisted.clone(),
                    ..clean.clone()
                },
            ),
        ];
        for (why, seen) in &broken {
            assert!(!can_skip(Some(&mark), seen), "{why}");
        }
        let still_unlisted = Observed {
            listing: unlisted,
            ..clean.clone()
        };
        assert!(
            !can_skip(Some(&unlisted_mark), &still_unlisted),
            "C9 no manifest at all"
        );
    }

    /// `clear_mark` drops the stat cache too, so the deep sweep's full cycle
    /// reads an edit the stat key cannot see. The edit's blind key is planted.
    #[test]
    fn clear_mark_drops_the_stat_cache() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        a.engine.sync_root("proj-claude").unwrap();
        a.engine.sync_root("proj-claude").unwrap();
        assert!(a.engine.last_cycle_skipped("proj-claude"));

        write(&a, "CLAUDE.md", b"two\n");
        let rel = Path::new("CLAUDE.md");
        let (root, staged) = (a.root.path().to_path_buf(), staging(&a));
        let cache = &mut a.engine.stat_caches.get_mut("proj-claude").unwrap().1;
        cache.plant(&root, &staged, rel);
        a.engine.sync_root("proj-claude").unwrap();
        assert!(a.engine.last_cycle_skipped("proj-claude"), "the plant hit");
        assert_eq!(fs::read(staged.join(rel)).unwrap(), b"one\n");

        a.engine.clear_mark("proj-claude");
        a.engine.sync_root("proj-claude").unwrap();
        assert!(!a.engine.last_cycle_skipped("proj-claude"));
        assert_eq!(fs::read(staged.join(rel)).unwrap(), b"two\n");
    }

    /// A clean cycle that saw an unconsumed peer stub leaves a mark the
    /// watcher may never skip on: only the C1-C9 path, which fails C2, keeps
    /// asking brctl for it every poll.
    #[test]
    fn a_pending_peer_stub_is_never_watcher_skipped() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let mut b = device(provider.path(), 'b');
        let b_root = b.root.path().to_path_buf();
        b.engine.link_root("proj-claude", &b_root).unwrap();
        b.engine.sync_root("proj-claude").unwrap();

        let seen = WatchGen { slug: 1, all: 0 };
        for _ in 0..2 {
            b.engine
                .sync_root_watched("proj-claude", Some(seen))
                .unwrap();
        }
        assert!(
            b.engine.last_cycle_watch_skipped("proj-claude"),
            "control: an idle watched root skips"
        );

        let a_dir = cloud_of(&b)
            .slug_dir("proj-claude")
            .unwrap()
            .join("devices")
            .join("a".repeat(32));
        fs::write(a_dir.join(".000002.bundle.icloud"), b"").unwrap();
        let event = WatchGen { slug: 2, all: 0 };
        assert_eq!(
            b.engine
                .sync_root_watched("proj-claude", Some(event))
                .unwrap(),
            RootStatus::Synced
        );
        b.engine
            .sync_root_watched("proj-claude", Some(event))
            .unwrap();
        assert!(!b.engine.last_cycle_watch_skipped("proj-claude"));
        assert!(
            !b.engine.last_cycle_skipped("proj-claude"),
            "a full cycle asks brctl again"
        );
    }

    /// The watcher skip's engine-side guards, for changes FSEvents never
    /// reports. Each row breaks one condition with the generations held
    /// equal. The journal is checked by the caller, not here.
    #[test]
    fn can_watch_skip_needs_the_pair_and_every_guard() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let cloud = cloud_of(&a);
        let root = a.engine.root_cfg("proj-claude").unwrap();
        let repo = a.engine.repo_for(&root).unwrap();
        let staging_now = repo.staging_fingerprint();
        let settings = a.engine.settings_print(&cloud, &root);
        let pair = WatchGen { slug: 3, all: 1 };
        let mark = CleanMark {
            staging: staging_now.clone(),
            settings: settings.clone(),
            skipped_too_large: Vec::new(),
            skipped_symlinks: Vec::new(),
            evicted: Vec::new(),
            listing: cloud.bundle_listing("proj-claude"),
            status: RootStatus::Synced,
            main: None,
            skipped: false,
            watch_skipped: false,
            watch: Some(pair),
        };
        assert!(can_watch_skip(&mark, Some(pair), &staging_now, &settings));
        let conflicts = CleanMark {
            status: RootStatus::Conflicts(1),
            ..mark.clone()
        };
        assert!(can_watch_skip(
            &conflicts,
            Some(pair),
            &staging_now,
            &settings
        ));

        // A write behind the watcher's back.
        fs::write(staging(&a).join(project::PROJECT_IGNORE_FILE), b"x\n").unwrap();
        let moved = repo.staging_fingerprint();
        assert_ne!(moved, staging_now);
        let mut renamed = settings.clone();
        renamed.device_name.push('!');
        let unwatched = CleanMark {
            watch: None,
            ..mark.clone()
        };
        let retrying = CleanMark {
            status: RootStatus::Retrying,
            ..mark.clone()
        };
        let rows = [
            (
                "pair differs",
                &mark,
                Some(WatchGen { slug: 4, all: 1 }),
                &staging_now,
                &settings,
            ),
            (
                "mark has no pair",
                &unwatched,
                Some(pair),
                &staging_now,
                &settings,
            ),
            (
                "no pair either side",
                &unwatched,
                None,
                &staging_now,
                &settings,
            ),
            ("staging moved", &mark, Some(pair), &moved, &settings),
            ("settings differ", &mark, Some(pair), &staging_now, &renamed),
            (
                "last status",
                &retrying,
                Some(pair),
                &staging_now,
                &settings,
            ),
        ];
        for (why, m, watch, staging, settings) in rows {
            assert!(!can_watch_skip(m, watch, staging, settings), "{why}");
        }
    }

    #[test]
    fn tracked_files_lists_nested_paths_without_internals() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"a\n");
        write(&a, "docs/nested/b.md", b"b\n");
        add(&mut a);
        a.engine.sync_root("proj-claude").unwrap();

        let files = a.engine.tracked_files("proj-claude").unwrap();
        assert_eq!(rels(&files), ["CLAUDE.md", "docs/a.md", "docs/nested/b.md"]);
        assert!(!files.iter().any(|f| f.rel.contains(".dotloreignore")));
        assert!(!files.iter().any(|f| f.rel.contains(".dotloreproject")));
        assert!(files.iter().all(|f| f.state == FileSync::Synced));
    }

    #[test]
    fn add_root_seeds_the_include_list_from_the_default_patterns() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        a.engine.cfg.default_patterns = Some(vec!["CLAUDE.md".into(), "docs/".into()]);
        a.engine.cfg.save(a.home.path()).unwrap();

        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"a\n");
        write(&a, "README.md", b"nope\n");
        add(&mut a);

        let file = crate::project::read(&staging(&a)).unwrap();
        let tracked = file.tracked();
        assert!(tracked.is_explicit(Path::new("CLAUDE.md")));
        assert!(tracked.is_explicit(Path::new("docs")));
        assert!(!tracked.contains_rel(Path::new("README.md")));

        let files = a.engine.tracked_files("proj-claude").unwrap();
        assert_eq!(rels(&files), ["CLAUDE.md", "docs/a.md"]);
        assert!(!files.iter().any(|f| f.rel == "README.md"));
    }

    #[test]
    fn add_root_writes_the_default_never_list_into_dotloreignore() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let got = fs::read_to_string(staging(&a).join(".dotloreignore")).unwrap();
        assert_eq!(got, crate::project::DEFAULT_NEVER_IGNORE);
    }

    fn builtin_vec(catalog: &str) -> Vec<String> {
        lines_owned(crate::project::builtin_lines(catalog).unwrap())
    }

    #[test]
    fn set_pattern_catalog_equal_to_builtin_clears_the_override() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        a.engine
            .set_pattern_catalog("projects", vec!["CLAUDE.md".into()])
            .unwrap();
        a.engine
            .set_pattern_catalog("claude", vec!["custom.md".into()])
            .unwrap();
        let cfg = Config::load(a.home.path()).unwrap();
        assert_eq!(cfg.default_patterns, Some(vec!["CLAUDE.md".into()]));
        assert_eq!(
            cfg.agent_patterns.get("claude").cloned(),
            Some(vec!["custom.md".into()])
        );

        a.engine
            .set_default_patterns(builtin_vec("projects"))
            .unwrap();
        a.engine
            .set_pattern_catalog("claude", builtin_vec("claude"))
            .unwrap();
        let cfg = Config::load(a.home.path()).unwrap();
        assert_eq!(cfg.default_patterns, None);
        assert!(!cfg.agent_patterns.contains_key("claude"));
    }

    #[test]
    fn pattern_catalogs_returns_a_claude_override() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let custom = vec!["custom.md".into(), "rules/".into()];
        a.engine
            .set_pattern_catalog("claude", custom.clone())
            .unwrap();

        let catalogs = a.engine.pattern_catalogs();
        let ids: Vec<&str> = catalogs.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids.first().copied(), Some("projects"));
        assert_eq!(ids.last().copied(), Some("other"));
        assert!(
            ids.iter().position(|id| *id == "claude") < ids.iter().position(|id| *id == "codex")
        );

        let claude = catalogs.iter().find(|c| c.id == "claude").unwrap();
        assert_eq!(claude.label, "Claude");
        assert_eq!(claude.lines, custom);
        let projects = catalogs.iter().find(|c| c.id == "projects").unwrap();
        assert_eq!(projects.lines, builtin_vec("projects"));
    }

    #[test]
    fn set_pattern_catalog_rejects_an_unknown_id_without_writing() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        a.engine
            .set_default_patterns(vec!["CLAUDE.md".into()])
            .unwrap();
        let before = fs::read(a.home.path().join("config.json")).unwrap();
        let err = a
            .engine
            .set_pattern_catalog("nope", vec!["x".into()])
            .unwrap_err();
        assert!(err.to_string().contains("unknown pattern catalog"));
        let after = fs::read(a.home.path().join("config.json")).unwrap();
        assert_eq!(before, after);
        let cfg = Config::load(a.home.path()).unwrap();
        assert_eq!(cfg.default_patterns, Some(vec!["CLAUDE.md".into()]));
        assert!(cfg.agent_patterns.is_empty());
    }

    #[test]
    fn set_default_ignore_of_the_builtin_text_stores_none() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        a.engine.set_default_ignore("*.secret\n".into()).unwrap();
        assert_eq!(
            Config::load(a.home.path())
                .unwrap()
                .default_ignore
                .as_deref(),
            Some("*.secret\n")
        );
        a.engine
            .set_default_ignore(crate::project::DEFAULT_NEVER_IGNORE.to_string())
            .unwrap();
        assert_eq!(Config::load(a.home.path()).unwrap().default_ignore, None);
    }

    #[test]
    fn add_root_of_an_agent_folder_uses_the_claude_override() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let user_home = TempDir::new().unwrap();
        a.engine.home_dir = crate::portable::canonicalize(user_home.path()).unwrap();
        let claude = a.engine.home_dir.join(".claude");
        fs::create_dir_all(&claude).unwrap();
        fs::write(claude.join("custom.md"), "hi\n").unwrap();
        fs::write(claude.join("settings.json"), "{}\n").unwrap();
        a.engine
            .set_pattern_catalog("claude", vec!["custom.md".into()])
            .unwrap();

        a.engine.add_root(&claude, Some("claude-agent")).unwrap();

        let staging = a.home.path().join("repos/claude-agent");
        let file = crate::project::read(&staging).unwrap();
        let tracked = file.tracked();
        assert!(tracked.is_explicit(Path::new("custom.md")));
        assert!(!tracked.is_explicit(Path::new("settings.json")));
        assert!(cloud_of(&a).read_manifest("claude-agent").unwrap().is_agent);
    }

    /// Device `a` with `~/.claude` tracked as `slug` as a pre-rev-1 app left
    /// it: old `/projects/` never-list line, no `projects/` entry,
    /// `agent-memory/` untracked, `builtin_rev` 0, no `root_revs` entry.
    /// Committed without a cycle, which would migrate it.
    fn pre_rev1_claude(provider: &Path, slug: &str) -> (Dev, TempDir) {
        let mut a = device(provider, 'a');
        let user_home = TempDir::new().unwrap();
        a.engine.home_dir = crate::portable::canonicalize(user_home.path()).unwrap();
        let claude = a.engine.home_dir.join(".claude");
        for (rel, body) in [
            ("CLAUDE.md", "c\n"),
            ("projects/-Users-a-p/memory/MEMORY.md", "m\n"),
            ("projects/-Users-a-p/s1.jsonl", "{}\n"),
            ("agent-memory/r/MEMORY.md", "r\n"),
        ] {
            let p = claude.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        a.engine.add_root(&claude, Some(slug)).unwrap();
        let mut cfg = Config::load(a.home.path()).unwrap();
        cfg.root_revs.remove(slug);
        cfg.save(a.home.path()).unwrap();
        a.engine.cfg.root_revs.remove(slug);
        let staging = a.home.path().join("repos").join(slug);
        let ignore = staging.join(crate::project::IGNORE_FILE);
        let text = fs::read_to_string(&ignore).unwrap().replace(
            "/projects/*\n!/projects/-*/\n/projects/*/*\n!/projects/*/memory/\n",
            "/projects/\n",
        );
        fs::write(&ignore, text).unwrap();
        let mut file = crate::project::read(&staging).unwrap();
        file.entries.remove("projects/");
        file.entries.get_mut("agent-memory/").unwrap().state = crate::project::State::Removed;
        crate::project::write(&staging, &file).unwrap();
        let root = a.engine.root_cfg(slug).unwrap();
        let home_dir = a.engine.home_dir.clone();
        a.engine
            .repo_for(&root)
            .unwrap()
            .commit_local(false, &home_dir)
            .unwrap();
        assert_eq!(Config::load(a.home.path()).unwrap().builtin_rev, 0);
        (a, user_home)
    }

    #[test]
    fn an_existing_claude_root_tracks_its_memory_on_its_next_cycle() {
        let provider = TempDir::new().unwrap();
        let (mut a, _user) = pre_rev1_claude(provider.path(), "home-claude");
        let staging = a.home.path().join("repos/home-claude");
        let git = crate::git::Git::new(staging.clone(), "n", &"a".repeat(32));
        assert!(!git
            .ok(&["show", "HEAD:.dotloreproject"])
            .unwrap()
            .contains("projects/"));

        a.engine.sync_root("home-claude").unwrap();
        let ignore = git.ok(&["show", "HEAD:.dotloreignore"]).unwrap();
        assert!(ignore.contains("\n!/projects/*/memory/\n"), "{ignore}");
        assert!(!ignore.lines().any(|l| l == "/projects/"));
        let file = crate::project::read(&staging).unwrap();
        assert_eq!(
            file.entries["projects/"].state,
            crate::project::State::Tracked
        );
        assert_eq!(
            file.entries["agent-memory/"].state,
            crate::project::State::Removed,
            "a tombstone is never re-tracked"
        );
        assert_eq!(
            rels(&a.engine.tracked_files("home-claude").unwrap()),
            ["CLAUDE.md", "projects/-Users-a-p/memory/MEMORY.md"]
        );
        assert!(git
            .ok(&["ls-files"])
            .unwrap()
            .lines()
            .any(|l| l == "projects/-Users-a-p/memory/MEMORY.md"));
        assert_eq!(
            Config::load(a.home.path()).unwrap().root_revs["home-claude"],
            crate::project::BUILTIN_REV
        );

        // Current now: another cycle mints nothing.
        let before = git.ok(&["rev-parse", "HEAD"]).unwrap();
        a.engine.sync_root("home-claude").unwrap();
        assert_eq!(git.ok(&["rev-parse", "HEAD"]).unwrap(), before);
    }

    #[test]
    fn an_overridden_catalog_still_gets_the_new_builtin_lines() {
        let provider = TempDir::new().unwrap();
        let (mut a, _user) = pre_rev1_claude(provider.path(), "home-claude");
        a.engine
            .set_pattern_catalog("claude", vec!["CLAUDE.md".into()])
            .unwrap();
        a.engine
            .set_default_ignore("/auth.json\n/projects/\n".into())
            .unwrap();
        let gen = settings::gen_of(&Config::load(a.home.path()).unwrap(), "patterns.claude");

        a.engine.migrate_builtins().unwrap();
        let cfg = Config::load(a.home.path()).unwrap();
        assert_eq!(cfg.builtin_rev, crate::project::BUILTIN_REV);
        assert_eq!(
            cfg.agent_patterns["claude"],
            ["CLAUDE.md", "agent-memory/", "projects/"]
        );
        assert!(
            settings::gen_of(&cfg, "patterns.claude") > gen,
            "the change syncs"
        );
        assert_eq!(
            cfg.default_ignore.as_deref(),
            Some("/auth.json\n/projects/*\n!/projects/-*/\n/projects/*/*\n!/projects/*/memory/\n")
        );

        // Once per device: a line removed afterwards stays removed.
        a.engine
            .set_pattern_catalog("claude", vec!["CLAUDE.md".into()])
            .unwrap();
        a.engine.migrate_builtins().unwrap();
        let cfg = Config::load(a.home.path()).unwrap();
        assert_eq!(cfg.agent_patterns["claude"], ["CLAUDE.md"]);

        // Removing the line is the opt-out: the existing root migrates its
        // never-list but does not track `projects/`.
        a.engine.sync_root("home-claude").unwrap();
        assert_eq!(
            rels(&a.engine.tracked_files("home-claude").unwrap()),
            ["CLAUDE.md"]
        );
        let ignore =
            fs::read_to_string(a.home.path().join("repos/home-claude/.dotloreignore")).unwrap();
        assert!(!ignore.lines().any(|l| l == "/projects/"), "{ignore}");
    }

    /// A new Mac joining an existing setup imports the peers' settings
    /// before its first `migrate_builtins`: a fresh config starts current, so
    /// a line the user removed everywhere is not appended back and synced.
    #[test]
    fn a_new_device_keeps_an_imported_opt_out_of_a_builtin_line() {
        let provider = TempDir::new().unwrap();
        let mut peer = device(provider.path(), 'b');
        let opted_out: Vec<String> = lines_owned(crate::project::builtin_lines("claude").unwrap())
            .into_iter()
            .filter(|l| l != "projects/")
            .collect();
        peer.engine
            .set_pattern_catalog("claude", opted_out.clone())
            .unwrap();
        peer.engine.sync_settings().unwrap();

        let fresh = TempDir::new().unwrap();
        configure_provider(fresh.path(), fresh.path(), provider.path()).unwrap();
        let imported = Config::load(fresh.path()).unwrap();
        assert_eq!(imported.agent_patterns["claude"], opted_out);
        let gen = settings::gen_of(&imported, "patterns.claude");

        let mut engine = Engine::new(fresh.path(), fresh.path(), imported).unwrap();
        engine.migrate_builtins().unwrap();
        let cfg = Config::load(fresh.path()).unwrap();
        assert_eq!(cfg.builtin_rev, crate::project::BUILTIN_REV);
        assert_eq!(cfg.agent_patterns.get("claude"), Some(&opted_out));
        assert_eq!(settings::gen_of(&cfg, "patterns.claude"), gen);
    }

    #[test]
    fn a_root_added_after_the_upgrade_keeps_its_user_set_never_list() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let user_home = TempDir::new().unwrap();
        a.engine.home_dir = crate::portable::canonicalize(user_home.path()).unwrap();
        let claude = a.engine.home_dir.join(".claude");
        for rel in ["CLAUDE.md", "projects/-Users-a-p/memory/MEMORY.md"] {
            let p = claude.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, "x\n").unwrap();
        }
        a.engine
            .set_default_ignore("/auth.json\n/projects/\n".into())
            .unwrap();
        a.engine.add_root(&claude, Some("home-claude")).unwrap();
        a.engine.sync_root("home-claude").unwrap();

        let ignore =
            fs::read_to_string(a.home.path().join("repos/home-claude/.dotloreignore")).unwrap();
        assert!(ignore.lines().any(|l| l == "/projects/"), "{ignore}");
        assert_eq!(
            rels(&a.engine.tracked_files("home-claude").unwrap()),
            ["CLAUDE.md"]
        );
    }

    /// A staging repo from an older build lacks `core.symlinks=false`:
    /// `migrate_root` sets it, and a later run leaves the config as it is.
    #[test]
    fn migrate_root_turns_symlinks_off_in_an_old_staging_repo_once() {
        let provider = TempDir::new().unwrap();
        let (mut a, _user) = pre_rev1_claude(provider.path(), "home-claude");
        let staging = a.home.path().join("repos/home-claude");
        let git = crate::git::Git::new(staging.clone(), "n", &"a".repeat(32));
        git.ok(&["config", "--unset", "core.symlinks"]).unwrap();
        let cfg_path = staging.join(".git/config");
        assert!(!symlinks_off(&fs::read_to_string(&cfg_path).unwrap()));
        let root = a.engine.root_cfg("home-claude").unwrap();

        let g = config::lock(a.home.path()).unwrap();
        a.engine.migrate_root(&g, &root).unwrap();
        assert_eq!(
            git.ok(&["config", "--get", "core.symlinks"]).unwrap(),
            "false"
        );
        let once = fs::read(&cfg_path).unwrap();
        a.engine.migrate_root(&g, &root).unwrap();

        assert_eq!(fs::read(&cfg_path).unwrap(), once);
    }

    /// Only `symlinks = false` inside `[core]` counts as set.
    #[test]
    fn symlinks_off_reads_only_core_symlinks_false() {
        for (text, want) in [
            ("[core]\n\tbare = false\n\tsymlinks = false\n", true),
            ("[core]\n\tbare = false\n", false),
            ("[core]\n\tsymlinks = true\n", false),
            ("[other]\n\tsymlinks = false\n", false),
        ] {
            assert_eq!(symlinks_off(text), want, "{text:?}");
        }
    }

    /// Writing before a root's first history arrives would fork it: an
    /// initializing root, or one whose staging has no `main`, is left as is.
    #[test]
    fn a_root_without_its_history_is_not_migrated() {
        let provider = TempDir::new().unwrap();
        let (mut a, _user) = pre_rev1_claude(provider.path(), "home-claude");
        let staging = a.home.path().join("repos/home-claude");
        let read = |name: &str| fs::read_to_string(staging.join(name)).unwrap();
        let (ignore, project) = (read(".dotloreignore"), read(".dotloreproject"));
        let mut root = a.engine.root_cfg("home-claude").unwrap();

        let g = config::lock(a.home.path()).unwrap();
        root.initializing = true;
        a.engine.migrate_root(&g, &root).unwrap();
        root.initializing = false;
        crate::git::Git::new(staging.clone(), "n", &"a".repeat(32))
            .ok(&["update-ref", "-d", "refs/heads/main"])
            .unwrap();
        a.engine.migrate_root(&g, &root).unwrap();

        assert_eq!(read(".dotloreignore"), ignore);
        assert_eq!(read(".dotloreproject"), project);
        assert!(!a.engine.cfg.root_revs.contains_key("home-claude"));
        assert!(!Config::load(a.home.path())
            .unwrap()
            .root_revs
            .contains_key("home-claude"));
    }

    #[test]
    fn an_override_equal_to_the_old_builtin_clears_after_migrating() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let old_codex: Vec<String> = lines_owned(crate::project::builtin_lines("codex").unwrap())
            .into_iter()
            .filter(|l| l != "memories/")
            .collect();
        a.engine.set_pattern_catalog("codex", old_codex).unwrap();
        assert!(Config::load(a.home.path())
            .unwrap()
            .agent_patterns
            .contains_key("codex"));

        a.engine.migrate_builtins().unwrap();
        let cfg = Config::load(a.home.path()).unwrap();
        assert!(!cfg.agent_patterns.contains_key("codex"), "{cfg:?}");
    }

    #[test]
    fn a_builtin_folder_that_appears_later_is_tracked_on_the_next_cycle() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let user_home = TempDir::new().unwrap();
        a.engine.home_dir = crate::portable::canonicalize(user_home.path()).unwrap();
        let codex = a.engine.home_dir.join(".codex");
        fs::create_dir_all(&codex).unwrap();
        fs::write(codex.join("AGENTS.md"), "a\n").unwrap();
        a.engine.add_root(&codex, Some("home-codex")).unwrap();
        a.engine.sync_root("home-codex").unwrap();
        assert_eq!(
            rels(&a.engine.tracked_files("home-codex").unwrap()),
            ["AGENTS.md"]
        );

        fs::create_dir_all(codex.join("memories")).unwrap();
        fs::write(codex.join("memories/MEMORY.md"), "m\n").unwrap();
        // A secret inside skips the folder: no warning was shown for it.
        fs::write(codex.join("memories/auth.json"), "{}\n").unwrap();
        a.engine.sync_root("home-codex").unwrap();
        assert_eq!(
            rels(&a.engine.tracked_files("home-codex").unwrap()),
            ["AGENTS.md"]
        );

        fs::remove_file(codex.join("memories/auth.json")).unwrap();
        a.engine.sync_root("home-codex").unwrap();
        assert_eq!(
            rels(&a.engine.tracked_files("home-codex").unwrap()),
            ["AGENTS.md", "memories/MEMORY.md"]
        );
    }

    /// A refusal is remembered while nothing it was decided from moves. A
    /// secret removed deep in the folder leaves the folder's own stat as it
    /// was, so the next staging change is what checks again.
    #[test]
    fn a_refused_builtin_folder_is_checked_again_after_a_staging_change() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let user_home = TempDir::new().unwrap();
        a.engine.home_dir = crate::portable::canonicalize(user_home.path()).unwrap();
        let codex = a.engine.home_dir.join(".codex");
        fs::create_dir_all(&codex).unwrap();
        fs::write(codex.join("AGENTS.md"), "a\n").unwrap();
        a.engine.add_root(&codex, Some("home-codex")).unwrap();
        fs::create_dir_all(codex.join("memories/deep")).unwrap();
        fs::write(codex.join("memories/MEMORY.md"), "m\n").unwrap();
        fs::write(codex.join("memories/deep/auth.json"), "{}\n").unwrap();
        a.engine.sync_root("home-codex").unwrap();
        assert_eq!(
            rels(&a.engine.tracked_files("home-codex").unwrap()),
            ["AGENTS.md"]
        );
        // Settles the staging fingerprint the refusal is remembered under.
        a.engine.sync_root("home-codex").unwrap();

        fs::remove_file(codex.join("memories/deep/auth.json")).unwrap();
        fs::write(codex.join("AGENTS.md"), "b\n").unwrap();
        // The first cycle commits the edit; the next one sees it.
        a.engine.sync_root("home-codex").unwrap();
        a.engine.sync_root("home-codex").unwrap();
        assert_eq!(
            rels(&a.engine.tracked_files("home-codex").unwrap()),
            ["AGENTS.md", "memories/MEMORY.md"]
        );
    }

    #[test]
    fn set_pattern_catalog_after_add_root_leaves_the_include_list_unchanged() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        a.engine
            .set_pattern_catalog("projects", vec!["CLAUDE.md".into(), "docs/".into()])
            .unwrap();
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"a\n");
        write(&a, "README.md", b"nope\n");
        add(&mut a);

        let before = fs::read(staging(&a).join(".dotloreproject")).unwrap();
        a.engine
            .set_pattern_catalog("projects", vec!["README.md".into()])
            .unwrap();
        let after = fs::read(staging(&a).join(".dotloreproject")).unwrap();
        assert_eq!(before, after);

        let file = crate::project::read(&staging(&a)).unwrap();
        let tracked = file.tracked();
        assert!(tracked.is_explicit(Path::new("CLAUDE.md")));
        assert!(tracked.is_explicit(Path::new("docs")));
        assert!(!tracked.contains_rel(Path::new("README.md")));
    }

    #[test]
    fn apply_default_patterns_tracks_new_matches_and_keeps_untracked_keys() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        a.engine
            .set_pattern_catalog("projects", vec!["CLAUDE.md".into(), "docs/".into()])
            .unwrap();
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"a\n");
        write(&a, "README.md", b"readme\n");
        write(&a, "AGENTS.md", b"agents\n");
        add(&mut a);
        a.engine
            .untrack_entry("proj-claude", Path::new("CLAUDE.md"))
            .unwrap();

        a.engine
            .set_pattern_catalog(
                "projects",
                vec![
                    "CLAUDE.md".into(),
                    "docs/".into(),
                    "README.md".into(),
                    "missing.md".into(),
                ],
            )
            .unwrap();
        assert_eq!(
            a.engine.apply_default_patterns("proj-claude").unwrap(),
            RootStatus::Synced
        );

        let file = crate::project::read(&staging(&a)).unwrap();
        assert_eq!(
            file.entries["CLAUDE.md"].state,
            crate::project::State::Removed
        );
        assert!(!file.entries.contains_key("missing.md"));
        assert_eq!(
            rels(&a.engine.tracked_files("proj-claude").unwrap()),
            ["README.md", "docs/a.md"]
        );
    }

    #[test]
    fn tracked_files_lists_only_include_list_entries() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"a\n");
        write(&a, "README.md", b"nope\n");
        add(&mut a);
        a.engine.sync_root("proj-claude").unwrap();

        let files = a.engine.tracked_files("proj-claude").unwrap();
        assert_eq!(rels(&files), ["CLAUDE.md", "docs/a.md"]);
        assert!(!files.iter().any(|f| f.rel == "README.md"));
    }

    #[test]
    fn tracked_files_reports_sensitivity() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/credentials.json", b"{}\n");
        write(&a, "docs/.mcp.json", b"{}\n");
        write(&a, "docs/notes.md", b"notes\n");
        add(&mut a);

        let files = a.engine.tracked_files("proj-claude").unwrap();
        let tier = |rel: &str| files.iter().find(|f| f.rel == rel).unwrap().sensitivity;
        assert_eq!(
            tier("docs/credentials.json"),
            Some(project::Sensitivity::Secret)
        );
        assert_eq!(
            tier("docs/.mcp.json"),
            Some(project::Sensitivity::TokenHint)
        );
        assert_eq!(tier("docs/notes.md"), None);
    }

    #[test]
    fn a_custom_sensitive_list_adds_to_the_builtin_secret_patterns() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/x.secret", b"s\n");
        write(&a, "docs/.env", b"K=V\n");
        add(&mut a);
        a.engine
            .set_sensitive_patterns(vec!["  *.secret ".into(), "".into(), "*.secret".into()])
            .unwrap();
        assert_eq!(a.engine.sensitive_patterns(), vec!["*.secret".to_string()]);
        assert_eq!(
            Config::load(a.home.path()).unwrap().sensitive_patterns,
            Some(vec!["*.secret".into()])
        );

        let files = a.engine.tracked_files("proj-claude").unwrap();
        let tier = |rel: &str| files.iter().find(|f| f.rel == rel).unwrap().sensitivity;
        assert_eq!(tier("docs/x.secret"), Some(project::Sensitivity::Secret));
        assert_eq!(tier("docs/.env"), Some(project::Sensitivity::Secret));

        // A custom `!` line cannot unmark a builtin match.
        a.engine
            .set_sensitive_patterns(vec!["*.secret".into(), "!.env".into()])
            .unwrap();
        let files = a.engine.tracked_files("proj-claude").unwrap();
        let tier = |rel: &str| files.iter().find(|f| f.rel == rel).unwrap().sensitivity;
        assert_eq!(tier("docs/.env"), Some(project::Sensitivity::Secret));
    }

    #[test]
    fn set_sensitive_patterns_equal_to_builtin_clears_the_override() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        a.engine
            .set_sensitive_patterns(vec!["*.secret".into()])
            .unwrap();
        a.engine
            .set_sensitive_patterns(lines_owned(project::SECRET_PATTERNS))
            .unwrap();
        assert_eq!(
            Config::load(a.home.path()).unwrap().sensitive_patterns,
            None
        );
        assert_eq!(
            a.engine.sensitive_patterns(),
            lines_owned(project::SECRET_PATTERNS)
        );
    }

    #[test]
    fn set_sensitive_patterns_rejects_an_invalid_line_without_writing() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        a.engine
            .set_sensitive_patterns(vec!["*.secret".into()])
            .unwrap();
        let before = fs::read(a.home.path().join("config.json")).unwrap();
        let err = a
            .engine
            .set_sensitive_patterns(vec!["*.pem".into(), "bad[z-a]".into()])
            .unwrap_err();
        assert!(format!("{err:#}").contains("bad[z-a]"), "{err:#}");
        let after = fs::read(a.home.path().join("config.json")).unwrap();
        assert_eq!(before, after);
        assert_eq!(a.engine.sensitive_patterns(), vec!["*.secret".to_string()]);
    }

    /// While encryption is locked a write may add sensitive lines, never
    /// drop a custom one: that would unmark files without the password.
    #[test]
    fn a_locked_mac_cannot_remove_a_sensitive_pattern() {
        let provider = TempDir::new().unwrap();
        let mut a = r1_encrypted(provider.path());
        let mut lines = lines_owned(project::SECRET_PATTERNS);
        lines.push("*.secret".into());
        a.engine.set_sensitive_patterns(lines.clone()).unwrap();
        a.engine.lock();
        let config = a.home.path().join("config.json");
        let before = fs::read(&config).unwrap();

        let err = a
            .engine
            .set_sensitive_patterns(lines_owned(project::SECRET_PATTERNS))
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Unlock Dotlore to remove a sensitive pattern"
        );
        assert_eq!(fs::read(&config).unwrap(), before);

        // Nor shrink what counts: an added `!` line, or a reorder that moves
        // a negation last (in gitignore the last match wins).
        let mut negated = lines.clone();
        negated.push("!notes.secret".into());
        let mut reordered = lines.clone();
        let at = reordered.iter().position(|l| l.starts_with('!')).unwrap();
        let negation = reordered.remove(at);
        reordered.push(negation);
        for refused in [negated, reordered] {
            let err = a.engine.set_sensitive_patterns(refused).unwrap_err();
            assert_eq!(
                err.to_string(),
                "Unlock Dotlore to change sensitive exceptions"
            );
            assert_eq!(fs::read(&config).unwrap(), before);
        }

        lines.push("*.vault".into());
        a.engine.set_sensitive_patterns(lines.clone()).unwrap();
        assert_eq!(a.engine.sensitive_patterns(), lines);
    }

    #[test]
    fn track_entry_asks_to_confirm_a_custom_sensitive_match() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        write(&a, "notes/x.secret", b"s\n");
        a.engine
            .set_sensitive_patterns(vec!["*.secret".into()])
            .unwrap();

        let outcome = a
            .engine
            .track_entry_with_sensitive_confirmation(
                "proj-claude",
                Path::new("notes/x.secret"),
                None,
                false,
            )
            .unwrap();
        match outcome {
            TrackOutcome::ConfirmSensitive { paths, more } => {
                assert_eq!(paths, vec!["notes/x.secret".to_string()]);
                assert!(!more);
            }
            _ => panic!("expected ConfirmSensitive"),
        }
    }

    #[test]
    fn tracked_files_reports_a_size_for_every_entry() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"aaaa");
        add(&mut a);
        a.engine.sync_root("proj-claude").unwrap();

        assert_eq!(
            a.engine.tracked_files("proj-claude").unwrap(),
            vec![
                TrackedFile {
                    rel: "CLAUDE.md".into(),
                    bytes: 4,
                    state: FileSync::Synced,
                    sensitivity: None,
                },
                TrackedFile {
                    rel: "docs/a.md".into(),
                    bytes: 4,
                    state: FileSync::Synced,
                    sensitivity: None,
                },
            ]
        );
    }

    #[test]
    fn tracked_files_reports_a_staged_path_with_no_live_file_as_pending() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        a.engine.sync_root("proj-claude").unwrap();
        fs::remove_file(a.root.path().join("CLAUDE.md")).unwrap();

        assert_eq!(
            a.engine.tracked_files("proj-claude").unwrap(),
            vec![TrackedFile {
                rel: "CLAUDE.md".into(),
                bytes: 0,
                state: FileSync::Pending,
                sensitivity: None,
            }]
        );
    }

    /// Bug regression (Windows): a peer's staged name this computer cannot
    /// hold (`docs/CON.md`, `docs/trail.`) is reported by `cannot_exist`,
    /// never listed as a tracked file left `Pending` forever. An ordinary
    /// staged path with no live file (`docs/ghost.md`) still lists.
    #[cfg(windows)]
    #[test]
    fn tracked_files_leaves_out_a_staged_name_this_computer_cannot_hold() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"a\n");
        add(&mut a);
        a.engine.sync_root("proj-claude").unwrap();
        fs::remove_file(a.root.path().join("CLAUDE.md")).unwrap();
        let repo = staging_repo(&a);
        let oid = repo.git.ok(&["rev-parse", "HEAD:CLAUDE.md"]).unwrap();
        for rel in [
            "docs/CON.md",
            "docs/trail.",
            "docs/Dup.md",
            "docs/dup.md",
            "docs/ghost.md",
        ] {
            let info = format!("100644,{oid},{rel}");
            repo.git
                .ok(&[
                    "-c",
                    "core.protectNTFS=false",
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &info,
                ])
                .unwrap();
        }
        // A name that is not UTF-8 goes in as raw bytes.
        let mut info = format!("100644 {oid}\t").into_bytes();
        info.extend_from_slice(b"docs/caf\xe9.md\0");
        let out = repo
            .git
            .run_input(
                &[
                    "-c",
                    "core.protectNTFS=false",
                    "update-index",
                    "-z",
                    "--index-info",
                ],
                &info,
            )
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        repo.git
            .ok(&["commit", "-q", "-m", &format!("local {}", repo.id8())])
            .unwrap();

        assert_eq!(
            a.engine.tracked_files("proj-claude").unwrap(),
            vec![
                TrackedFile {
                    rel: "CLAUDE.md".into(),
                    bytes: 0,
                    state: FileSync::Pending,
                    sensitivity: None,
                },
                TrackedFile {
                    rel: "docs/a.md".into(),
                    bytes: 2,
                    state: FileSync::Synced,
                    sensitivity: None,
                },
                TrackedFile {
                    rel: "docs/ghost.md".into(),
                    bytes: 0,
                    state: FileSync::Pending,
                    sensitivity: None,
                },
            ]
        );
    }

    #[test]
    fn tracked_files_on_a_missing_root_lists_staged_paths_as_pending() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"a\n");
        add(&mut a);
        a.engine.sync_root("proj-claude").unwrap();
        fs::remove_dir_all(a.root.path()).unwrap();

        let files = a.engine.tracked_files("proj-claude").unwrap();
        assert_eq!(
            files,
            vec![
                TrackedFile {
                    rel: "CLAUDE.md".into(),
                    bytes: 0,
                    state: FileSync::Pending,
                    sensitivity: None,
                },
                TrackedFile {
                    rel: "docs/a.md".into(),
                    bytes: 0,
                    state: FileSync::Pending,
                    sensitivity: None,
                },
            ]
        );
    }

    #[test]
    fn tracked_files_reports_an_over_limit_file_as_too_large() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"a\n");
        add(&mut a);
        a.engine.set_max_file_mb(1).unwrap();
        write(&a, "docs/huge.bin", &vec![b'x'; 1024 * 1024 + 1]);

        let files = a.engine.tracked_files("proj-claude").unwrap();
        let huge = files
            .iter()
            .find(|f| f.rel == "docs/huge.bin")
            .expect("over-limit file must be listed");
        assert_eq!(huge.bytes, 1024 * 1024 + 1);
        assert_eq!(huge.state, FileSync::TooLarge);

        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        let staged = repo.git.ok(&["ls-files"]).unwrap();
        assert!(
            !staged.lines().any(|l| l == "docs/huge.bin"),
            "too-large file must not be in git ls-files:\n{staged}"
        );
    }

    #[test]
    fn tracked_stats_match_the_tracked_file_list() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "README.md", b"not in the include-list\n");
        write(&a, "docs/a.md", b"aaaa");
        write(&a, "docs/gone.md", b"staged, then deleted\n");
        write(&a, "docs/credentials.json", b"{}\n");
        write(&a, "docs/cache/x.md", b"ignored\n");
        add(&mut a);
        a.engine
            .set_project_ignore("proj-claude", "docs/cache/\n".into())
            .unwrap();
        a.engine.set_max_file_mb(1).unwrap();
        write(&a, "docs/huge.bin", &vec![b'x'; 1024 * 1024 + 1]);
        fs::remove_file(a.root.path().join("docs/gone.md")).unwrap();

        let files = a.engine.tracked_files("proj-claude").unwrap();
        let tier = |rel: &str| files.iter().find(|f| f.rel == rel).map(|f| f.state);
        assert_eq!(tier("docs/gone.md"), Some(FileSync::Pending));
        assert_eq!(tier("docs/huge.bin"), Some(FileSync::TooLarge));
        assert!(files
            .iter()
            .any(|f| f.sensitivity == Some(project::Sensitivity::Secret)));
        assert_eq!(tier("docs/cache/x.md"), None);
        assert_eq!(tier("README.md"), None);

        let stats = a
            .engine
            .tracked_plan("proj-claude")
            .unwrap()
            .stats()
            .unwrap();
        assert_eq!(
            stats,
            TrackedStats {
                files: files.len(),
                bytes: files.iter().map(|f| f.bytes).sum(),
            }
        );
    }

    #[test]
    fn track_entry_publishes_the_entry() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        write(&a, "notes.md", b"notes\n");

        let status = a
            .engine
            .track_entry("proj-claude", Path::new("notes.md"), None)
            .unwrap();
        assert_eq!(status, TrackOutcome::Done(RootStatus::Synced));
        assert_eq!(
            rels(&a.engine.tracked_files("proj-claude").unwrap()),
            ["CLAUDE.md", "notes.md"]
        );
        assert_eq!(cloud_of(&a).list_bundles("proj-claude").len(), 2);

        let listed = a.engine.list_entries("proj-claude").unwrap();
        assert!(listed
            .iter()
            .any(|e| e.key == "notes.md" && e.kind == EntryKind::File));
        assert!(listed.iter().any(|e| e.key == "CLAUDE.md"));
    }

    #[test]
    fn untrack_entry_does_not_commit_a_deletion() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        a.engine.cfg.default_patterns = Some(vec!["CLAUDE.md".into(), "notes.md".into()]);
        a.engine.cfg.save(a.home.path()).unwrap();
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "notes.md", b"keep me\n");
        add(&mut a);

        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        let before = repo.git.rev("refs/heads/main").unwrap();
        let blob_before = repo.git.ok(&["rev-parse", "HEAD:notes.md"]).unwrap();

        assert_eq!(
            a.engine
                .untrack_entry("proj-claude", Path::new("notes.md"))
                .unwrap(),
            RootStatus::Synced
        );

        let after = repo.git.rev("refs/heads/main").unwrap();
        assert_ne!(before, after, "untrack must commit the tombstone");
        let log = repo.git.ok(&["log", "--format=%s", "-1"]).unwrap();
        assert!(
            log.starts_with("local aaaaaaaa"),
            "a local commit containing the manifest update is required: {log}"
        );

        let file = crate::project::read(&staging(&a)).unwrap();
        assert_eq!(
            file.entries["notes.md"].state,
            crate::project::State::Removed
        );
        let blob_after = repo.git.ok(&["rev-parse", "HEAD:notes.md"]).unwrap();
        assert_eq!(blob_before, blob_after, "content blob must be unchanged");

        let diff = repo
            .git
            .ok(&["diff", "--name-status", &before, &after])
            .unwrap();
        assert!(
            !diff
                .lines()
                .any(|l| l.starts_with('D') && l.contains("notes.md")),
            "untrack committed a deletion:\n{diff}"
        );
        assert!(
            a.root.path().join("notes.md").is_file(),
            "live file must stay"
        );
        assert_eq!(
            rels(&a.engine.tracked_files("proj-claude").unwrap()),
            ["CLAUDE.md"]
        );
        assert_eq!(cloud_of(&a).list_bundles("proj-claude").len(), 2);
    }

    #[test]
    fn untrack_entry_punches_a_hole_in_an_inherited_only_path() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "docs/a.md", b"a\n");
        write(&a, "docs/b.md", b"b\n");
        add(&mut a);

        assert_eq!(
            a.engine
                .untrack_entry("proj-claude", Path::new("docs/a.md"))
                .unwrap(),
            RootStatus::Synced
        );
        let file = crate::project::read(&staging(&a)).unwrap();
        assert_eq!(file.entries["docs/"].state, crate::project::State::Tracked);
        assert_eq!(
            file.entries["docs/a.md"].state,
            crate::project::State::Removed
        );
        assert!(a.root.path().join("docs/a.md").is_file());
        let rels = rels(&a.engine.tracked_files("proj-claude").unwrap());
        assert!(
            !rels.iter().any(|r| r == "docs/a.md"),
            "inherited untrack must drop the path: {rels:?}"
        );
        assert!(rels.iter().any(|r| r == "docs/b.md"));
    }

    #[test]
    fn untrack_entry_punches_a_hole_in_an_inherited_directory() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "docs/secret/a.md", b"a\n");
        write(&a, "docs/keep.md", b"keep\n");
        add(&mut a);

        assert_eq!(
            a.engine
                .untrack_entry("proj-claude", Path::new("docs/secret"))
                .unwrap(),
            RootStatus::Synced
        );
        let file = crate::project::read(&staging(&a)).unwrap();
        assert_eq!(file.entries["docs/"].state, crate::project::State::Tracked);
        assert_eq!(
            file.entries["docs/secret/"].state,
            crate::project::State::Removed
        );
        assert!(
            !file.entries.contains_key("docs/secret"),
            "live directory must tombstone the dir key so children drop"
        );
        assert!(a.root.path().join("docs/secret/a.md").is_file());
        let rels = rels(&a.engine.tracked_files("proj-claude").unwrap());
        assert!(
            !rels.iter().any(|r| r == "docs/secret/a.md"),
            "inherited directory untrack must drop children: {rels:?}"
        );
        assert!(rels.iter().any(|r| r == "docs/keep.md"));
    }

    #[test]
    fn untrack_entry_reports_remaining_coverage_for_overlapping_entries() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "docs/readme.md", b"hi\n");
        add(&mut a);
        a.engine
            .track_entry("proj-claude", Path::new("docs/readme.md"), None)
            .unwrap();

        let before = a.engine.list_entries("proj-claude").unwrap();
        let child = before.iter().find(|e| e.key == "docs/readme.md").unwrap();
        assert!(
            child.covering.iter().any(|c| c == "docs/"),
            "child must report the parent cover: {child:?}"
        );

        a.engine
            .untrack_entry("proj-claude", Path::new("docs/readme.md"))
            .unwrap();
        let after = a.engine.list_entries("proj-claude").unwrap();
        assert!(!after.iter().any(|e| e.key == "docs/readme.md"));
        let parent = after.iter().find(|e| e.key == "docs/").unwrap();
        assert_eq!(parent.kind, EntryKind::Directory);
        assert!(
            !rels(&a.engine.tracked_files("proj-claude").unwrap())
                .contains(&"docs/readme.md".into()),
            "untracking the child must punch a hole in the parent"
        );

        let mut b = device(provider.path(), 'b');
        let b_root = b.root.path().to_path_buf();
        b.engine.link_root("proj-claude", &b_root).unwrap();
        let b_entries = b.engine.list_entries("proj-claude").unwrap();
        assert!(b_entries.iter().any(|e| e.key == "docs/"));
        assert!(!b_entries.iter().any(|e| e.key == "docs/readme.md"));
        assert!(
            !rels(&b.engine.tracked_files("proj-claude").unwrap())
                .contains(&"docs/readme.md".into()),
            "the hole must sync to a newly linked peer"
        );
    }

    #[test]
    fn apply_default_ignore_untracks_matches_and_keeps_peer_files() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "docs/keep.md", b"keep\n");
        write(&a, "docs/cache/x.md", b"x\n");
        write(&a, "docs/a.draft.md", b"log\n");
        add(&mut a);
        let mut b = device(provider.path(), 'b');
        let b_root = b.root.path().to_path_buf();
        b.engine.link_root("proj-claude", &b_root).unwrap();
        assert!(b.root.path().join("docs/cache/x.md").is_file());

        let ignore = format!("{}/docs/cache/\n*.draft.md\n", a.engine.default_ignore());
        a.engine.set_default_ignore(ignore.clone()).unwrap();
        assert_eq!(
            a.engine.apply_default_ignore("proj-claude").unwrap(),
            RootStatus::Synced
        );
        let file = crate::project::read(&staging(&a)).unwrap();
        assert_eq!(
            file.entries["docs/cache/"].state,
            crate::project::State::Removed
        );
        assert_eq!(
            file.entries["docs/a.draft.md"].state,
            crate::project::State::Removed
        );
        assert_eq!(
            fs::read_to_string(staging(&a).join(crate::project::IGNORE_FILE)).unwrap(),
            ignore
        );
        assert_eq!(
            rels(&a.engine.tracked_files("proj-claude").unwrap()),
            ["docs/keep.md"]
        );

        assert_eq!(
            b.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(
            b.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        for dev in [&a, &b] {
            assert!(dev.root.path().join("docs/cache/x.md").is_file());
            assert!(dev.root.path().join("docs/a.draft.md").is_file());
        }
        assert_eq!(
            rels(&b.engine.tracked_files("proj-claude").unwrap()),
            ["docs/keep.md"]
        );
        assert_eq!(
            a.engine.apply_default_ignore("proj-claude").unwrap(),
            RootStatus::Synced
        );
        // Untracking keeps the live files, so nothing is captured to trash.
        for dev in [&a, &b] {
            assert!(trash_files(dev).is_empty(), "{:?}", trash_files(dev));
        }
    }

    #[test]
    fn set_project_ignore_untracks_matches_and_keeps_live_files() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "docs/keep.md", b"keep\n");
        write(&a, "docs/cache/x.md", b"x\n");
        add(&mut a);
        assert_eq!(a.engine.project_ignore("proj-claude").unwrap(), "");

        assert_eq!(
            a.engine
                .set_project_ignore("proj-claude", "docs/cache/\n".into())
                .unwrap(),
            RootStatus::Synced
        );
        let file = crate::project::read(&staging(&a)).unwrap();
        assert_eq!(
            file.entries["docs/cache/"].state,
            crate::project::State::Removed
        );
        assert_eq!(
            a.engine.project_ignore("proj-claude").unwrap(),
            "docs/cache/\n"
        );
        assert_eq!(
            rels(&a.engine.tracked_files("proj-claude").unwrap()),
            ["docs/keep.md"]
        );
        assert!(a.root.path().join("docs/cache/x.md").is_file());
        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        assert_eq!(
            repo.git
                .ok(&["ls-files", "--", crate::project::PROJECT_IGNORE_FILE])
                .unwrap()
                .trim(),
            crate::project::PROJECT_IGNORE_FILE
        );
        assert!(repo.git.ok(&["status", "--porcelain"]).unwrap().is_empty());
        assert_eq!(
            a.engine
                .set_project_ignore("proj-claude", "docs/cache/\n".into())
                .unwrap(),
            RootStatus::Synced
        );
        // Untracking keeps the live files, so nothing is captured to trash.
        assert!(trash_files(&a).is_empty(), "{:?}", trash_files(&a));
    }

    #[test]
    fn set_project_ignore_rejects_an_invalid_line_without_writing() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "docs/keep.md", b"keep\n");
        write(&a, "docs/cache/x.md", b"x\n");
        add(&mut a);
        let before = crate::project::read(&staging(&a)).unwrap();

        assert!(a
            .engine
            .set_project_ignore("proj-claude", "docs/cache/\n[z-a].md\n".into())
            .is_err());
        assert!(!staging(&a)
            .join(crate::project::PROJECT_IGNORE_FILE)
            .exists());
        assert_eq!(crate::project::read(&staging(&a)).unwrap(), before);
        assert_eq!(
            rels(&a.engine.tracked_files("proj-claude").unwrap()),
            ["docs/cache/x.md", "docs/keep.md"]
        );
    }

    /// `docs/keep.log` and `docs/credentials.log` behind a never-listed
    /// `*.log`, under a tracked `docs/`.
    fn device_with_never_listed_logs(provider: &Path) -> Dev {
        let mut a = device(provider, 'a');
        let never = format!("{}*.log\n", a.engine.default_ignore());
        a.engine.set_default_ignore(never).unwrap();
        write(&a, "docs/keep.md", b"keep\n");
        write(&a, "docs/keep.log", b"keep\n");
        write(&a, "docs/credentials.log", b"secret\n");
        add(&mut a);
        a
    }

    fn staged_files(dev: &Dev) -> Vec<String> {
        let repo = dev
            .engine
            .repo_for(&dev.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        repo.git
            .ok(&["ls-files"])
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn a_project_negation_syncs_a_never_listed_file_but_not_a_sensitive_one() {
        let provider = TempDir::new().unwrap();
        let mut a = device_with_never_listed_logs(provider.path());
        assert!(!staged_files(&a).contains(&"docs/keep.log".into()));

        assert_eq!(
            a.engine
                .set_project_ignore("proj-claude", "!*.log\n".into())
                .unwrap(),
            RootStatus::Synced
        );
        let staged = staged_files(&a);
        assert!(staged.contains(&"docs/keep.log".into()), "{staged:?}");
        assert!(
            !staged.contains(&"docs/credentials.log".into()),
            "{staged:?}"
        );
        let tracked = rels(&a.engine.tracked_files("proj-claude").unwrap());
        assert!(tracked.contains(&"docs/keep.log".into()), "{tracked:?}");
        assert!(
            !tracked.contains(&"docs/credentials.log".into()),
            "{tracked:?}"
        );
    }

    #[test]
    fn a_project_negation_is_guarded_by_the_custom_sensitive_patterns() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let never = format!("{}docs/vault/\n", a.engine.default_ignore());
        a.engine.set_default_ignore(never).unwrap();
        write(&a, "docs/keep.md", b"keep\n");
        write(&a, "docs/vault/ok.md", b"ok\n");
        write(&a, "docs/vault/x.token", b"secret\n");
        add(&mut a);
        a.engine
            .set_sensitive_patterns(vec!["*.token".into()])
            .unwrap();

        assert_eq!(
            a.engine
                .set_project_ignore("proj-claude", "!docs/vault/\n".into())
                .unwrap(),
            RootStatus::Synced
        );
        let staged = staged_files(&a);
        assert!(staged.contains(&"docs/vault/ok.md".into()), "{staged:?}");
        assert!(!staged.contains(&"docs/vault/x.token".into()), "{staged:?}");
    }

    #[test]
    fn a_peer_negation_is_guarded_too() {
        let provider = TempDir::new().unwrap();
        let mut a = device_with_never_listed_logs(provider.path());
        // As a merge lands it: committed straight into staging, never through
        // `set_project_ignore`.
        fs::write(
            staging(&a).join(crate::project::PROJECT_IGNORE_FILE),
            "!*.log\n",
        )
        .unwrap();
        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        repo.git
            .ok(&["add", "--", crate::project::PROJECT_IGNORE_FILE])
            .unwrap();
        repo.git.ok(&["commit", "-m", "peer list"]).unwrap();

        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        let staged = staged_files(&a);
        assert!(staged.contains(&"docs/keep.log".into()), "{staged:?}");
        assert!(
            !staged.contains(&"docs/credentials.log".into()),
            "{staged:?}"
        );
    }

    /// A peer-committed never-list without the credential lines cannot let
    /// a tracked `.credentials.json`, or a `.claude.json` copy under
    /// `backups/`, into staging: `NEVER_FLOOR` holds.
    #[test]
    fn a_peer_never_list_cannot_drop_the_credential_floor() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, ".credentials.json", b"{\"token\":\"x\"}\n");
        write(
            &a,
            "backups/.claude.json.backup.1",
            b"{\"oauthAccount\":{}}\n",
        );
        write(&a, "notes.md", b"keep\n");
        add(&mut a);
        // As a merge lands them: committed straight into staging.
        let staging = staging(&a);
        let never = crate::project::DEFAULT_NEVER_IGNORE
            .replace("/.credentials.json\n", "")
            .replace("/auth.json\n", "")
            .replace("/.claude.json\n", "")
            .replace("/backups/\n", "");
        fs::write(staging.join(crate::project::IGNORE_FILE), never).unwrap();
        let mut file = crate::project::read(&staging).unwrap();
        for key in [".credentials.json", "backups/", "notes.md"] {
            file.entries.insert(
                key.to_string(),
                crate::project::EntryRecord {
                    gen: 1,
                    state: crate::project::State::Tracked,
                },
            );
        }
        crate::project::write(&staging, &file).unwrap();
        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        repo.git
            .ok(&[
                "add",
                "--",
                crate::project::IGNORE_FILE,
                crate::project::PROJECT_FILE,
            ])
            .unwrap();
        repo.git.ok(&["commit", "-m", "peer lists"]).unwrap();

        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        let staged = staged_files(&a);
        assert!(staged.contains(&"notes.md".into()), "{staged:?}");
        assert!(!staged.contains(&".credentials.json".into()), "{staged:?}");
        assert!(
            !staged.contains(&"backups/.claude.json.backup.1".into()),
            "{staged:?}"
        );
    }

    #[test]
    fn apply_default_ignore_keeps_the_project_list() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "docs/keep.md", b"keep\n");
        write(&a, "docs/drop.log", b"drop\n");
        write(&a, "docs/cache/x.md", b"x\n");
        add(&mut a);
        a.engine
            .set_project_ignore("proj-claude", "docs/cache/\n".into())
            .unwrap();

        let ignore = format!("{}*.log\n", a.engine.default_ignore());
        a.engine.set_default_ignore(ignore.clone()).unwrap();
        assert_eq!(
            a.engine.apply_default_ignore("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(
            fs::read_to_string(staging(&a).join(crate::project::IGNORE_FILE)).unwrap(),
            ignore
        );
        assert_eq!(
            a.engine.project_ignore("proj-claude").unwrap(),
            "docs/cache/\n"
        );
        assert_eq!(
            rels(&a.engine.tracked_files("proj-claude").unwrap()),
            ["docs/keep.md"]
        );
    }

    /// Two devices adding the same slug must not mint unrelated histories:
    /// the second Add is a Link. Run on a thread because taking the home lock
    /// twice in one process deadlocks — which is exactly the bug a delegation
    /// to the *public* `link_root` would introduce.
    #[test]
    fn add_root_becomes_link_when_the_slug_already_exists() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);

        let b = device(provider.path(), 'b');
        let b_root = b.root.path().to_path_buf();
        let mut engine = b.engine;
        let (tx, rx) = mpsc::channel();
        let h = thread::spawn(move || {
            let r = engine.add_root(&b_root, Some("proj-claude"));
            tx.send(()).unwrap();
            (engine, r)
        });
        rx.recv_timeout(Duration::from_secs(30))
            .expect("add_root must not take the home lock twice");
        let (engine, slug) = h.join().unwrap();
        assert_eq!(slug.unwrap(), "proj-claude");

        assert_eq!(fs::read(b.root.path().join("CLAUDE.md")).unwrap(), b"one\n");
        assert_eq!(engine.cfg.roots.len(), 1);
        // The creating device's manifest is the only one.
        let manifest = cloud_of(&a).read_manifest("proj-claude").unwrap();
        assert_eq!(
            manifest.display_name,
            a.root
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .as_ref()
        );
        assert!(!manifest.is_agent);
    }

    /// Contract (Windows): `fs::canonicalize` answers `\\?\C:\…`; nothing
    /// stored in the config, and so nothing shown, keeps that prefix.
    #[cfg(windows)]
    #[test]
    fn stored_root_path_has_no_verbatim_prefix() {
        let verbatim = |p: &Path| p.to_str().unwrap().starts_with(r"\\?\");
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let second = TempDir::new().unwrap();
        configure_provider(a.home.path(), a.home.path(), second.path()).unwrap();

        let cfg = Config::load(a.home.path()).unwrap();
        let root = &cfg.roots[0].path;
        assert!(!verbatim(root), "{}", root.display());
        let real = fs::canonicalize(a.root.path()).unwrap();
        assert!(
            crate::portable::same_path(root, &real),
            "{}",
            root.display()
        );
        let dir = cfg.provider_dir.as_deref().unwrap();
        assert!(!verbatim(dir), "{}", dir.display());
        assert!(!verbatim(&cloud_folder(dir)), "{}", dir.display());
    }

    /// A folder only the `\\?\` form names (a name ending in a dot or a
    /// space, a reserved device name, 260 characters or more) cannot be
    /// handed to git: refused as the provider and as a root (added, or a
    /// link target that does not exist yet), with nothing stored.
    #[cfg(windows)]
    #[test]
    fn a_folder_only_the_verbatim_form_names_is_refused() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let td = TempDir::new().unwrap();
        let base = PathBuf::from(format!(
            r"\\?\{}",
            crate::portable::canonicalize(td.path()).unwrap().display()
        ));
        let long = base.join("x".repeat(130)).join("y".repeat(130));
        let bad = [
            base.join("dot."),
            base.join("space "),
            base.join("CON"),
            long.clone(),
        ];
        for dir in &bad {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("CLAUDE.md"), b"one\n").unwrap();
        }
        assert!(long.to_str().unwrap().encode_utf16().count() >= 260 + 4);
        let refused = |e: anyhow::Error, what: &str| {
            let msg = format!("{e:#}");
            assert!(msg.contains(r"only in its \\?\ form"), "{what}: {msg}");
        };
        for dir in &bad {
            let e = configure_provider(a.home.path(), a.home.path(), dir).unwrap_err();
            refused(e, &format!("provider {}", dir.display()));
            let e = a.engine.add_root(dir, Some("proj-bad")).unwrap_err();
            refused(e, &format!("add {}", dir.display()));
        }
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let e = a
            .engine
            .link_root("proj-claude", &base.join("new."))
            .unwrap_err();
        refused(e, "link to a missing target");
        let cfg = Config::load(a.home.path()).unwrap();
        assert_eq!(cfg.roots.len(), 1, "{:?}", cfg.roots);
        assert_eq!(cfg.provider_dir.as_deref(), Some(provider.path()));
    }

    #[test]
    fn an_unreadable_manifest_is_never_evidence_that_a_slug_is_free() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let dir = provider.path().join("dotlore/proj-claude");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("manifest.json"), b"{ truncated").unwrap();
        write(&a, "CLAUDE.md", b"one\n");

        let path = a.root.path().to_path_buf();
        let err = a
            .engine
            .add_root(&path, Some("proj-claude"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("unreadable") || err.contains("could not be read"),
            "{err}"
        );
        assert!(Config::load(a.home.path()).unwrap().roots.is_empty());
        assert!(!staging(&a).exists());
    }

    /// The ordering the whole "never lose the user's bytes" rule rests on:
    /// resume first and a journalled apply recreates a root the user deleted.
    #[test]
    fn a_missing_root_is_reported_before_a_journalled_apply_is_resumed() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);

        // Leave an `Applying` journal with one unapplied addition.
        let root = a.engine.root_cfg("proj-claude").unwrap();
        let repo = a.engine.repo_for(&root).unwrap();
        let key = provider_key(&cloud_of(&a));
        let mut tx = repo
            .begin_tx(&key, "HEAD", conflict::resolve_index)
            .unwrap();
        fs::write(tx.worktree.join("new.md"), b"added\n").unwrap();
        tx.git.ok(&["add", "-A"]).unwrap();
        tx.git.ok(&["commit", "-m", "remote"]).unwrap();
        tx.set_target(&repo).unwrap();
        drop(tx);

        let path = a.root.path().to_path_buf();
        fs::remove_dir_all(&path).unwrap();
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::RootMissing
        );
        assert!(!path.exists(), "the deleted root was recreated");
    }

    /// A Google account removed and added again brings the provider folder
    /// back at the same path without our bundles: `sent` must not be trusted.
    #[test]
    fn a_provider_folder_that_lost_our_bundles_is_republished_whole() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let cloud = cloud_of(&a);
        let a_id = "a".repeat(32);
        let before = cloud.max_seq("proj-claude", &a_id);

        fs::remove_dir_all(&cloud.base).unwrap();
        // A suspected wipe: nothing is written until the grace ends.
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Pending
        );
        assert!(!cloud.base.exists(), "written during the grace");
        let mut cfg = Config::load(a.home.path()).unwrap();
        let timers = cfg.epoch_timers.get_mut(&top_key(&cloud.base)).unwrap();
        assert!(timers.suspected_wipe_since.is_some(), "{timers:?}");
        timers.suspected_wipe_since = Some(1);
        cfg.save(a.home.path()).unwrap();

        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert!(cloud.read_manifest("proj-claude").is_some());
        assert!(cloud.has_bundles("proj-claude", &a_id).unwrap());

        // Numbering carries on from local state, never reusing a seq.
        let seqs: Vec<u64> = cloud
            .list_bundles("proj-claude")
            .iter()
            .map(|b| b.seq)
            .collect();
        assert!(seqs.iter().all(|s| *s > before), "{seqs:?}");

        let mut b = device(provider.path(), 'b');
        let b_root = b.root.path().to_path_buf();
        b.engine.link_root("proj-claude", &b_root).unwrap();
        assert_eq!(fs::read(b_root.join("CLAUDE.md")).unwrap(), b"one\n");
    }

    /// The own-data memo answers idle passes, never past a change in the
    /// slug's cloud bundles: own bundles vanishing between two passes, with
    /// the staging repo untouched, still start the wipe grace.
    #[test]
    fn own_bundles_vanishing_between_passes_start_the_grace() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let cloud = cloud_of(&a);
        let suspected = |a: &Dev| {
            Config::load(a.home.path())
                .unwrap()
                .epoch_timers
                .get(&top_key(&cloud.base))
                .and_then(|t| t.suspected_wipe_since)
        };
        // Two passes, so the second one answers from the memo.
        a.engine.ensure_epoch().unwrap();
        a.engine.ensure_epoch().unwrap();
        assert_eq!(suspected(&a), None);
        assert!(a.engine.cloud.gate().is_open());

        let own = cloud
            .slug_dir("proj-claude")
            .unwrap()
            .join("devices")
            .join("a".repeat(32));
        fs::remove_dir_all(own).unwrap();
        a.engine.ensure_epoch().unwrap();
        assert!(
            suspected(&a).is_some(),
            "a memo hit hid the vanished bundles"
        );
        assert!(!a.engine.cloud.gate().is_open());
    }

    /// The same for a root this Mac only received: the peer bundles that
    /// carry its `sent` vanishing, with its staging repo untouched, still
    /// start the wipe grace.
    #[test]
    fn peer_bundles_vanishing_under_a_received_root_start_the_grace() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let mut b = device(provider.path(), 'b');
        let b_root = b.root.path().to_path_buf();
        b.engine.link_root("proj-claude", &b_root).unwrap();
        let cloud = cloud_of(&b);
        let devices = cloud.slug_dir("proj-claude").unwrap().join("devices");
        assert!(
            !cloud.has_bundles("proj-claude", &"b".repeat(32)).unwrap(),
            "B published"
        );
        let suspected = |b: &Dev| {
            Config::load(b.home.path())
                .unwrap()
                .epoch_timers
                .get(&top_key(&cloud.base))
                .and_then(|t| t.suspected_wipe_since)
        };
        b.engine.ensure_epoch().unwrap();
        b.engine.ensure_epoch().unwrap();
        assert_eq!(suspected(&b), None);

        fs::remove_dir_all(devices.join("a".repeat(32))).unwrap();
        b.engine.ensure_epoch().unwrap();
        assert!(
            suspected(&b).is_some(),
            "a memo hit hid the vanished peer bundles"
        );
        assert!(!b.engine.cloud.gate().is_open());
    }

    #[test]
    fn an_evicted_own_bundle_is_not_republished() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let dir = cloud_of(&a)
            .slug_dir("proj-claude")
            .unwrap()
            .join("devices")
            .join("a".repeat(32));
        fs::rename(dir.join("000001.bundle"), dir.join(".000001.bundle.icloud")).unwrap();

        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert!(cloud_of(&a).list_bundles("proj-claude").is_empty());
    }

    /// A listing that fails is not a listing that came back empty: the
    /// cloud is immutable, so a spurious full republish could never be undone.
    #[cfg(unix)]
    #[test]
    fn an_unreadable_own_device_folder_is_an_error_not_a_republish() {
        use std::os::unix::fs::PermissionsExt;
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let dir = cloud_of(&a)
            .slug_dir("proj-claude")
            .unwrap()
            .join("devices")
            .join("a".repeat(32));

        fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
        let status = a.engine.sync_root("proj-claude").unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(status, RootStatus::Error(_)), "{status:?}");
        let seqs: Vec<u64> = cloud_of(&a)
            .list_bundles("proj-claude")
            .iter()
            .map(|b| b.seq)
            .collect();
        assert_eq!(seqs, vec![1]);
    }

    #[test]
    fn a_missing_provider_folder_is_an_error_and_is_not_recreated() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let provider_dir = cloud_of(&a).base.parent().unwrap().to_path_buf();

        fs::remove_dir_all(&provider_dir).unwrap();
        write(&a, "CLAUDE.md", b"two\n");
        match a.engine.sync_root("proj-claude").unwrap() {
            RootStatus::Error(e) => assert!(e.contains("is missing"), "{e}"),
            other => panic!("expected an error, got {other:?}"),
        }
        assert!(!provider_dir.exists());
    }

    #[test]
    fn link_is_pending_until_a_bundle_is_readable() {
        let a_provider = TempDir::new().unwrap();
        let b_provider = TempDir::new().unwrap();
        let mut a = device(a_provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);

        // Only the manifest has propagated so far.
        let dir = b_provider.path().join("dotlore/proj-claude");
        fs::create_dir_all(&dir).unwrap();
        fs::copy(
            a_provider.path().join("dotlore/proj-claude/manifest.json"),
            dir.join("manifest.json"),
        )
        .unwrap();

        let mut b = device(b_provider.path(), 'b');
        let b_root = b.root.path().to_path_buf();
        assert_eq!(
            b.engine.link_root("proj-claude", &b_root).unwrap(),
            RootStatus::Pending
        );
        assert!(fs::read_dir(&b_root).unwrap().next().is_none());
        let cfg = Config::load(b.home.path()).unwrap();
        assert!(
            cfg.roots[0].initializing,
            "a pending link stays initializing"
        );
    }

    /// I4: an Engine holding a config from before another one added a root
    /// must not write that root back out of existence.
    #[test]
    fn a_second_engine_does_not_overwrite_the_first_engines_roots() {
        let provider = TempDir::new().unwrap();
        let mut one = device(provider.path(), 'a');
        let other_root = TempDir::new().unwrap();
        let cfg = Config::load(one.home.path()).unwrap();
        let mut two = Engine::new(one.home.path(), one.home.path(), cfg).unwrap();

        write(&one, "CLAUDE.md", b"one\n");
        let p = one.root.path().to_path_buf();
        one.engine.add_root(&p, Some("one-claude")).unwrap();

        fs::write(other_root.path().join("CLAUDE.md"), b"two\n").unwrap();
        two.add_root(other_root.path(), Some("two-claude")).unwrap();

        let saved = Config::load(one.home.path()).unwrap();
        let mut slugs: Vec<&str> = saved.roots.iter().map(|r| r.slug.as_str()).collect();
        slugs.sort();
        assert_eq!(slugs, vec!["one-claude", "two-claude"]);
        assert_eq!(two.sync_all().unwrap().len(), 2);
    }

    #[test]
    fn remove_root_keeps_the_staging_repo() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);

        a.engine.remove_root("proj-claude").unwrap();
        assert!(Config::load(a.home.path()).unwrap().roots.is_empty());
        assert!(staging(&a).join(".git").is_dir());
        // Removed, it is an unlinked cloud slug; a second remove dismisses it.
        a.engine.remove_root("proj-claude").unwrap();
        assert_eq!(
            Config::load(a.home.path()).unwrap().dismissed_slugs,
            vec!["proj-claude".to_string()]
        );
    }

    /// `remove_root` keeps the staging repo, so a later Link to the same slug
    /// would otherwise mirror the new (empty) root over the old `main` and
    /// commit — and publish — a deletion of everything.
    #[test]
    fn relinking_a_removed_slug_does_not_commit_a_mass_deletion() {
        let a_provider = TempDir::new().unwrap();
        let b_provider = TempDir::new().unwrap();
        let mut a = device(a_provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "agents/x.md", b"x\n");
        add(&mut a);

        let mut b = device(b_provider.path(), 'b');
        copy_tree(
            &a_provider.path().join("dotlore"),
            &b_provider.path().join("dotlore"),
        )
        .unwrap();
        let b_root = b.root.path().to_path_buf();
        assert_eq!(
            b.engine.link_root("proj-claude", &b_root).unwrap(),
            RootStatus::Synced
        );
        b.engine.remove_root("proj-claude").unwrap();
        for e in fs::read_dir(&b_root).unwrap() {
            let p = e.unwrap().path();
            if p.is_dir() {
                fs::remove_dir_all(p).unwrap()
            } else {
                fs::remove_file(p).unwrap()
            }
        }

        assert_eq!(
            b.engine.link_root("proj-claude", &b_root).unwrap(),
            RootStatus::Synced
        );
        assert_eq!(fs::read(b_root.join("CLAUDE.md")).unwrap(), b"one\n");
        let log = Repo::open(
            b.home.path(),
            "proj-claude",
            &b_root,
            "Mac b Pro",
            &"b".repeat(32),
        )
        .unwrap()
        .git
        .ok(&["log", "--format=%s"])
        .unwrap();
        assert!(
            !log.lines().any(|l| l.starts_with("local bbbbbbbb")),
            "a re-link must not commit the empty root:\n{log}"
        );
        // The old staging repo is moved aside, never deleted.
        assert_eq!(
            fs::read_dir(b.home.path().join("recovery"))
                .unwrap()
                .count(),
            1
        );
        // The re-link starts on an unborn HEAD: no deletion to capture.
        assert!(trash_files(&b).is_empty(), "{:?}", trash_files(&b));
    }

    /// "Choose new folder…": a tracked root whose folder was moved follows
    /// it under the same slug, and its peer sees no deletion.
    #[test]
    fn relocate_root_moves_a_missing_folder() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "AGENTS.md", b"x\n");
        add(&mut a);
        let mut b = device(provider.path(), 'b');
        let b_root = b.root.path().to_path_buf();
        assert_eq!(
            b.engine.link_root("proj-claude", &b_root).unwrap(),
            RootStatus::Synced
        );

        let moved = TempDir::new().unwrap();
        let new_path = moved.path().join("renamed");
        fs::rename(&b_root, &new_path).unwrap();
        assert_eq!(
            b.engine.relocate_root("proj-claude", &new_path).unwrap(),
            RootStatus::Synced
        );
        let cfg = Config::load(b.home.path()).unwrap();
        assert_eq!(cfg.roots.len(), 1);
        assert_eq!(cfg.roots[0].slug, "proj-claude");
        assert_eq!(
            cfg.roots[0].path,
            crate::portable::canonicalize(&new_path).unwrap()
        );
        assert!(!cfg.roots[0].initializing);
        assert_eq!(fs::read(new_path.join("CLAUDE.md")).unwrap(), b"one\n");
        assert_eq!(fs::read(new_path.join("AGENTS.md")).unwrap(), b"x\n");
        // The old staging repo is moved aside, never deleted.
        assert_eq!(
            fs::read_dir(b.home.path().join("recovery"))
                .unwrap()
                .count(),
            1
        );

        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(fs::read(a.root.path().join("CLAUDE.md")).unwrap(), b"one\n");
        assert_eq!(fs::read(a.root.path().join("AGENTS.md")).unwrap(), b"x\n");
        assert!(trash_files(&a).is_empty(), "{:?}", trash_files(&a));
    }

    /// Every relocate check runs before the first change: a refusal by the
    /// last one leaves config, the staging repo and `recovery/` as they were.
    #[test]
    fn relocate_root_refused_late_changes_nothing() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let elsewhere = TempDir::new().unwrap();

        // Early: the old folder is still there.
        let err = a
            .engine
            .relocate_root("proj-claude", elsewhere.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("is not missing"), "{err}");

        let new_path = elsewhere.path().join("renamed");
        fs::rename(a.root.path(), &new_path).unwrap();
        fs::write(staging(&a).join(".git/dotlore-apply.json"), b"{}").unwrap();
        let roots = Config::load(a.home.path()).unwrap().roots;
        let staged = files_in(&staging(&a));

        // Late: a sync of the slug did not finish.
        let err = a
            .engine
            .relocate_root("proj-claude", &new_path)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "A sync of this project did not finish. Put the folder back at its old path and \
             retry, or unlink it and link it again."
        );
        assert_eq!(Config::load(a.home.path()).unwrap().roots, roots);
        assert_eq!(files_in(&staging(&a)), staged);
        assert!(!a.home.path().join("recovery").exists());
    }

    #[test]
    fn invalid_slugs_and_overlapping_paths_are_rejected_before_any_mutation() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        let root = a.root.path().to_path_buf();

        for bad in ["Proj_Claude", "-proj", "proj--claude", ""] {
            assert!(
                a.engine.add_root(&root, Some(bad)).is_err(),
                "slug {bad:?} was accepted"
            );
        }
        let home = a.home.path().to_path_buf();
        assert!(a.engine.add_root(&home, Some("state-home")).is_err());
        assert!(a
            .engine
            .add_root(&home.join("repos"), Some("inside-home"))
            .is_err());
        assert!(a
            .engine
            .add_root(provider.path(), Some("the-provider"))
            .is_err());

        // a_file_path_is_refused_as_a_project
        let file = a.root.path().join("CLAUDE.md");
        assert!(a.engine.add_root(&file, Some("as-a-file")).is_err());

        assert!(Config::load(a.home.path()).unwrap().roots.is_empty());
        assert!(!a.home.path().join("repos/state-home").exists());
        assert!(!a.home.path().join("repos/as-a-file").exists());
    }

    #[test]
    fn a_rename_reaches_the_other_device_and_every_device_is_listed() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"x\n");
        add(&mut a);
        let mut b = device(provider.path(), 'b');
        let b_root = b.root.path().to_path_buf();
        b.engine.link_root("proj-claude", &b_root).unwrap();

        assert_eq!(
            a.engine.set_device_name("  Work\u{202e} Mac \n").unwrap(),
            "Work Mac"
        );
        assert_eq!(a.engine.device_name(), "Work Mac");
        assert_eq!(Config::load(a.home.path()).unwrap().device_name, "Work Mac");

        let devices = b.engine.devices().unwrap();
        assert_eq!(devices.len(), 2, "{devices:?}");
        let da = devices.iter().find(|d| d.id == "a".repeat(32)).unwrap();
        assert_eq!(da.name, "Work Mac");
        assert_eq!(da.projects, 1);
        assert!(a.engine.set_device_name(" \u{1b} ").is_err());
    }

    #[test]
    fn a_sync_publishes_a_name_changed_while_offline() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"x\n");
        add(&mut a);
        let mut cfg = Config::load(a.home.path()).unwrap();
        cfg.device_name = "Renamed".into();
        cfg.save(a.home.path()).unwrap();

        a.engine.sync_all().unwrap();

        assert_eq!(
            cloud_of(&a)
                .device_name("proj-claude", &"a".repeat(32))
                .as_deref(),
            Some("Renamed")
        );
    }

    /// The resolver contract end to end, with a sibling planted directly in
    /// staging (a real one needs two devices; task 4 covers that).
    #[test]
    fn resolve_conflict_applies_only_when_every_version_still_matches() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"mine\n");
        add(&mut a);

        let cloud = cloud_of(&a);
        cloud
            .write_device_name("proj-claude", &"b".repeat(32), "Mac b Pro")
            .unwrap();
        let root = a.engine.root_cfg("proj-claude").unwrap();
        let repo = a.engine.repo_for(&root).unwrap();
        let sibling = PathBuf::from("CLAUDE.conflict-bbbbbbbb-abc1234.md");
        fs::write(repo.staging.join(&sibling), b"theirs\n").unwrap();
        repo.git.ok(&["add", "-A"]).unwrap();
        repo.git.ok(&["commit", "-m", "conflict"]).unwrap();

        let views = a.engine.conflicts("proj-claude").unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].live, Path::new("CLAUDE.md"));
        assert_eq!(views[0].loser_id8, "bbbbbbbb");
        assert_eq!(views[0].loser_name, "Mac b Pro");
        assert!(!views[0].loser_is_me);
        assert_eq!(
            a.engine
                .conflict_sides("proj-claude", Path::new("CLAUDE.md"), &sibling)
                .unwrap(),
            (b"mine\n".to_vec(), b"theirs\n".to_vec())
        );

        let snap = a
            .engine
            .open_resolution("proj-claude", Path::new("CLAUDE.md"))
            .unwrap();
        assert_eq!(snap.siblings.len(), 1);
        assert_eq!(snap.siblings[0].bytes, b"theirs\n");
        assert_eq!(snap.live_bytes, b"mine\n");

        // A stale HEAD deletes nothing and saves nothing.
        let mut stale = snap.clone();
        stale.head = "f".repeat(40);
        assert!(matches!(
            a.engine
                .resolve_conflict(
                    "proj-claude",
                    &stale,
                    std::slice::from_ref(&sibling),
                    b"merged\n",
                )
                .unwrap(),
            ResolveOutcome::Stale(_)
        ));
        assert_eq!(a.engine.conflicts("proj-claude").unwrap().len(), 1);
        assert_eq!(
            fs::read(a.root.path().join("CLAUDE.md")).unwrap(),
            b"mine\n"
        );

        // A sibling that was never displayed is refused outright.
        assert!(a
            .engine
            .resolve_conflict(
                "proj-claude",
                &snap,
                &[PathBuf::from("other.conflict-bbbbbbbb-abc1234.md")],
                b"merged\n",
            )
            .is_err());

        let out = a
            .engine
            .resolve_conflict("proj-claude", &snap, &[sibling], b"merged\n")
            .unwrap();
        assert_eq!(out, ResolveOutcome::Applied(RootStatus::Synced));
        assert_eq!(
            fs::read(a.root.path().join("CLAUDE.md")).unwrap(),
            b"merged\n"
        );
        assert!(a.engine.conflicts("proj-claude").unwrap().is_empty());
        // Siblings live in staging only.
        assert!(!a
            .root
            .path()
            .join("CLAUDE.conflict-bbbbbbbb-abc1234.md")
            .exists());
    }

    // --- exec bit on Windows ------------------------------------------------

    #[cfg(windows)]
    const RUN: &str = ".claude/hooks/run.sh";

    #[cfg(windows)]
    fn staging_repo(dev: &Dev) -> Repo {
        let root = dev.engine.root_cfg("proj-claude").unwrap();
        dev.engine.repo_for(&root).unwrap()
    }

    /// `(mode, bytes)` of `rel` at HEAD of `dev`'s staging repo.
    #[cfg(windows)]
    fn head_entry(dev: &Dev, rel: &str) -> (String, Vec<u8>) {
        let git = staging_repo(dev).git;
        let entry = git.ok(&["ls-tree", "HEAD", "--", rel]).unwrap();
        let mut it = entry.split_whitespace();
        let (Some(mode), Some(_), Some(oid)) = (it.next(), it.next(), it.next()) else {
            panic!("{rel} is not at HEAD: {entry:?}");
        };
        (mode.to_string(), blob_bytes(&git, oid).unwrap())
    }

    /// A Mac peer's `chmod +x` on `rel`: NTFS cannot hold the bit, so it is
    /// planted in `dev`'s staging index and committed as a user event.
    #[cfg(windows)]
    fn chmod_x_in_staging(dev: &Dev, rel: &str) {
        let repo = staging_repo(dev);
        repo.git
            .ok(&["update-index", "--chmod=+x", "--", rel])
            .unwrap();
        repo.git
            .ok(&["commit", "-q", "-m", &format!("local {}", repo.id8())])
            .unwrap();
    }

    /// Contract (Windows exec bit): staging HEAD holds `run.sh` at `100755`.
    /// A Windows edit commits the new blob still at `100755`, and a new file
    /// is `100644`.
    #[cfg(windows)]
    #[test]
    fn exec_bit_a_windows_edit_keeps_100755_and_a_new_file_is_100644() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, RUN, b"one\n");
        add(&mut a);
        chmod_x_in_staging(&a, RUN);
        assert_eq!(head_entry(&a, RUN).0, "100755");

        write(&a, RUN, b"windows edit\n");
        write(&a, ".claude/hooks/new.sh", b"new\n");
        a.engine.sync_root("proj-claude").unwrap();

        assert_eq!(
            head_entry(&a, RUN),
            ("100755".to_string(), b"windows edit\n".to_vec())
        );
        assert_eq!(
            head_entry(&a, ".claude/hooks/new.sh"),
            ("100644".to_string(), b"new\n".to_vec())
        );
    }

    /// Bug regression (Windows exec bit, guard (d) through the engine): a
    /// peer edits an executable file; this device's `sync_root` writes the
    /// new bytes (the `100755` it expects is not drift against a live file
    /// with no exec bit) and keeps the mode.
    #[cfg(windows)]
    #[test]
    fn exec_bit_a_peer_edit_of_an_executable_file_lands_through_sync_root() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, RUN, b"one\n");
        add(&mut a);
        chmod_x_in_staging(&a, RUN);
        a.engine.sync_root("proj-claude").unwrap();
        let mut b = device(provider.path(), 'b');
        let b_root = b.root.path().to_path_buf();
        b.engine.link_root("proj-claude", &b_root).unwrap();
        assert_eq!(fs::read(b_root.join(RUN)).unwrap(), b"one\n");
        assert_eq!(head_entry(&b, RUN).0, "100755");

        write(&a, RUN, b"peer edit\n");
        a.engine.sync_root("proj-claude").unwrap();
        assert_eq!(head_entry(&a, RUN).0, "100755");
        assert_eq!(
            b.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(fs::read(b_root.join(RUN)).unwrap(), b"peer edit\n");
        assert_eq!(
            head_entry(&b, RUN),
            ("100755".to_string(), b"peer edit\n".to_vec())
        );
    }

    /// Contract (Windows exec bit): resolving a conflict on an executable
    /// file in the resolver keeps its `100755`.
    #[cfg(windows)]
    #[test]
    fn exec_bit_a_windows_resolve_keeps_100755() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, RUN, b"mine\n");
        add(&mut a);
        chmod_x_in_staging(&a, RUN);
        let repo = staging_repo(&a);
        let sibling = PathBuf::from(".claude/hooks/run.conflict-bbbbbbbb-abc1234.sh");
        fs::write(repo.staging.join(&sibling), b"theirs\n").unwrap();
        repo.git.ok(&["add", "-A"]).unwrap();
        repo.git.ok(&["commit", "-m", "conflict"]).unwrap();

        let snap = a
            .engine
            .open_resolution("proj-claude", Path::new(RUN))
            .unwrap();
        assert_eq!(snap.siblings.len(), 1);
        let out = a
            .engine
            .resolve_conflict("proj-claude", &snap, &[sibling], b"merged\n")
            .unwrap();

        assert_eq!(out, ResolveOutcome::Applied(RootStatus::Synced));
        assert_eq!(fs::read(a.root.path().join(RUN)).unwrap(), b"merged\n");
        assert_eq!(
            head_entry(&a, RUN),
            ("100755".to_string(), b"merged\n".to_vec())
        );
    }

    #[test]
    fn an_ignore_file_conflict_is_not_counted_in_the_badge() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"mine\n");
        add(&mut a);

        let cloud = cloud_of(&a);
        cloud
            .write_device_name("proj-claude", &"b".repeat(32), "Mac b Pro")
            .unwrap();
        let root = a.engine.root_cfg("proj-claude").unwrap();
        let repo = a.engine.repo_for(&root).unwrap();
        let sibling = PathBuf::from(format!(
            "{}.conflict-bbbbbbbb-abc1234",
            crate::project::IGNORE_FILE
        ));
        fs::write(repo.staging.join(&sibling), b"theirs-ignore\n").unwrap();
        repo.git.ok(&["add", "-A"]).unwrap();
        repo.git.ok(&["commit", "-m", "ignore conflict"]).unwrap();

        assert_eq!(root_status(&repo).unwrap(), RootStatus::Synced);

        let views = a.engine.conflicts("proj-claude").unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].live, Path::new(crate::project::IGNORE_FILE));
        assert_eq!(views[0].sibling, sibling);
        assert_eq!(views[0].loser_id8, "bbbbbbbb");

        let snap = a
            .engine
            .open_resolution("proj-claude", Path::new(crate::project::IGNORE_FILE))
            .unwrap();
        let out = a
            .engine
            .resolve_conflict("proj-claude", &snap, &[sibling], &snap.live_bytes)
            .unwrap();
        assert_eq!(out, ResolveOutcome::Applied(RootStatus::Synced));
        assert!(a.engine.conflicts("proj-claude").unwrap().is_empty());
    }

    #[test]
    fn a_project_ignore_file_conflict_is_not_counted_in_the_badge() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"mine\n");
        add(&mut a);
        a.engine
            .set_project_ignore("proj-claude", "mine.tmp\n".into())
            .unwrap();

        let cloud = cloud_of(&a);
        cloud
            .write_device_name("proj-claude", &"b".repeat(32), "Mac b Pro")
            .unwrap();
        let root = a.engine.root_cfg("proj-claude").unwrap();
        let repo = a.engine.repo_for(&root).unwrap();
        let sibling = PathBuf::from(format!(
            "{}.conflict-bbbbbbbb-abc1234",
            crate::project::PROJECT_IGNORE_FILE
        ));
        fs::write(repo.staging.join(&sibling), b"theirs.tmp\n").unwrap();
        repo.git.ok(&["add", "-A"]).unwrap();
        repo.git
            .ok(&["commit", "-m", "project ignore conflict"])
            .unwrap();

        assert_eq!(root_status(&repo).unwrap(), RootStatus::Synced);

        let views = a.engine.conflicts("proj-claude").unwrap();
        assert_eq!(views.len(), 1);
        assert_eq!(
            views[0].live,
            Path::new(crate::project::PROJECT_IGNORE_FILE)
        );
        assert_eq!(views[0].sibling, sibling);
        assert_eq!(views[0].loser_id8, "bbbbbbbb");

        let snap = a
            .engine
            .open_resolution(
                "proj-claude",
                Path::new(crate::project::PROJECT_IGNORE_FILE),
            )
            .unwrap();
        let out = a
            .engine
            .resolve_conflict("proj-claude", &snap, &[sibling], &snap.live_bytes)
            .unwrap();
        assert_eq!(out, ResolveOutcome::Applied(RootStatus::Synced));
        assert!(a.engine.conflicts("proj-claude").unwrap().is_empty());
    }

    #[test]
    fn an_untracked_files_conflict_is_not_counted() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        a.engine.cfg.default_patterns = Some(vec!["CLAUDE.md".into(), "notes.md".into()]);
        a.engine.cfg.save(a.home.path()).unwrap();
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "notes.md", b"mine\n");
        add(&mut a);

        let root = a.engine.root_cfg("proj-claude").unwrap();
        let repo = a.engine.repo_for(&root).unwrap();
        let sibling = PathBuf::from("notes.conflict-bbbbbbbb-abc1234.md");
        fs::write(repo.staging.join(&sibling), b"theirs\n").unwrap();
        repo.git.ok(&["add", "-A"]).unwrap();
        repo.git.ok(&["commit", "-m", "conflict"]).unwrap();
        assert_eq!(root_status(&repo).unwrap(), RootStatus::Conflicts(1));

        assert_eq!(
            a.engine
                .untrack_entry("proj-claude", Path::new("notes.md"))
                .unwrap(),
            RootStatus::Synced
        );
        assert!(a.engine.conflicts("proj-claude").unwrap().is_empty());
    }

    /// I9: the backup is taken and verified first, the registration survives,
    /// and this device's own bundles are imported (a normal fetch skips them).
    #[test]
    fn recover_rebuilds_from_own_bundles_and_keeps_the_backup() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let head = Repo::open(
            a.home.path(),
            "proj-claude",
            a.root.path(),
            "Mac a Pro",
            &"a".repeat(32),
        )
        .unwrap()
        .git
        .rev("refs/heads/main")
        .unwrap();

        fs::remove_dir_all(staging(&a)).unwrap();
        assert_eq!(
            a.engine.recover_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(Config::load(a.home.path()).unwrap().roots.len(), 1);
        let after = Repo::open(
            a.home.path(),
            "proj-claude",
            a.root.path(),
            "Mac a Pro",
            &"a".repeat(32),
        )
        .unwrap();
        assert!(after.git.is_ancestor(&head, "refs/heads/main"));
        assert_eq!(fs::read(a.root.path().join("CLAUDE.md")).unwrap(), b"one\n");
    }

    #[test]
    fn recovery_fails_closed_on_unreadable_local_state() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);

        let journal = staging(&a).join(".git/dotlore-apply.json");
        fs::write(&journal, b"{ truncated").unwrap();
        let err = a
            .engine
            .recover_root("proj-claude")
            .unwrap_err()
            .to_string();
        assert!(err.contains("dotlore-apply.json"), "{err}");

        // Backup kept, staging and root untouched.
        let recovery = a.home.path().join("recovery");
        assert_eq!(fs::read_dir(&recovery).unwrap().count(), 1);
        assert_eq!(fs::read(&journal).unwrap(), b"{ truncated");
        assert_eq!(fs::read(a.root.path().join("CLAUDE.md")).unwrap(), b"one\n");
    }

    /// Convergence regression, found with a two-device smoke run.
    ///
    /// Two devices can mint equivalent merge commits (same parents, identical
    /// trees); the one with the larger hash is discarded by adoption, but it
    /// stays published forever and this device's remote ref keeps pointing at
    /// it. `merge_remote` answers `AlreadyMerged` only while the trees are
    /// still identical — one local commit later that stale head becomes a
    /// *real* merge against a base that predates everything both sides
    /// resolved, which resurrects deleted conflict siblings. The engine has to
    /// settle it by commit id.
    #[test]
    fn a_superseded_remote_head_is_never_merged_again() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);

        let root = a.engine.root_cfg("proj-claude").unwrap();
        let repo = a.engine.repo_for(&root).unwrap();
        let key = provider_key(&cloud_of(&a));
        let main = repo.git.rev("refs/heads/main").unwrap();
        let tree = repo.git.ok(&["rev-parse", "HEAD^{tree}"]).unwrap();
        // An unrelated commit with the same tree, as adoption leaves behind.
        // Its hash must sort *above* ours, so this device keeps its own head.
        let mut msg = String::from("equivalent");
        let other = loop {
            let c = repo.git.ok(&["commit-tree", "-m", &msg, &tree]).unwrap();
            if c > main {
                break c;
            }
            msg.push('x');
        };
        let their_ref = remote_ref(&key, &"b".repeat(32));
        repo.git.ok(&["update-ref", &their_ref, &other]).unwrap();

        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(repo.git.rev("refs/heads/main").as_deref(), Some(&*main));
        assert_eq!(
            repo.git.rev(&settled_ref(&key, &"b".repeat(32))).as_deref(),
            Some(&*other),
            "an identical-tree head that we kept must be settled"
        );

        // One local commit later the trees differ. Without the settle marker
        // this merges unrelated histories and every file conflicts.
        write(&a, "CLAUDE.md", b"two\n");
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert!(a.engine.conflicts("proj-claude").unwrap().is_empty());
        assert_eq!(fs::read(a.root.path().join("CLAUDE.md")).unwrap(), b"two\n");

        // A genuinely new head from that device is still merged.
        let next = repo
            .git
            .ok(&["commit-tree", "-m", "next", "-p", &other, &tree])
            .unwrap();
        repo.git.ok(&["update-ref", &their_ref, &next]).unwrap();
        assert!(needs_merge(&repo, &key, &"b".repeat(32)).unwrap());
    }

    /// Lost-restore regression (bug memo 2026-10-16): this device is offline
    /// while one peer deletes F (D, a child of `main`) and another restores it
    /// (R, a child of D whose tree equals `main`'s). R contains D and fast-
    /// forwards `main`; settling it as an identical-tree head instead left D
    /// to be merged on its own, and F was gone for good. A settled marker that
    /// 0.9.x already wrote for R must not keep it out either.
    #[test]
    fn a_descendant_head_with_mains_tree_is_fast_forwarded_not_settled() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"a\n");
        add(&mut a);

        let root = a.engine.root_cfg("proj-claude").unwrap();
        let repo = a.engine.repo_for(&root).unwrap();
        let key = provider_key(&cloud_of(&a));
        let m0 = repo.git.rev("refs/heads/main").unwrap();
        let tree_m0 = repo.git.ok(&["rev-parse", "HEAD^{tree}"]).unwrap();
        assert!(repo
            .git
            .ok(&["ls-tree", "-r", "--name-only", "HEAD"])
            .unwrap()
            .contains("docs/a.md"));

        // D: M0 without docs/a.md, everything else kept.
        repo.git
            .ok(&["rm", "--cached", "-q", "--", "docs/a.md"])
            .unwrap();
        let tree_d = repo.git.ok(&["write-tree"]).unwrap();
        repo.git.ok(&["read-tree", "HEAD"]).unwrap();
        assert_ne!(tree_d, tree_m0);
        let d = repo
            .git
            .ok(&["commit-tree", "-m", "delete", "-p", &m0, &tree_d])
            .unwrap();
        // R: restores M0's tree on top of D. Its hash must sort above M0's,
        // so the old identical-tree shortcut would fire.
        let mut msg = String::from("restore");
        let r = loop {
            let c = repo
                .git
                .ok(&["commit-tree", "-m", &msg, "-p", &d, &tree_m0])
                .unwrap();
            if c > m0 {
                break c;
            }
            msg.push('x');
        };

        let (b, c) = ("b".repeat(32), "c".repeat(32));
        repo.git
            .ok(&["update-ref", &remote_ref(&key, &b), &r])
            .unwrap();
        repo.git
            .ok(&["update-ref", &remote_ref(&key, &c), &d])
            .unwrap();

        assert!(needs_merge(&repo, &key, &b).unwrap());
        // A stale marker from 0.9.x is ignored for a fast-forward.
        repo.git
            .ok(&["update-ref", &settled_ref(&key, &b), &r])
            .unwrap();
        assert!(needs_merge(&repo, &key, &b).unwrap());

        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(repo.git.rev("refs/heads/main").as_deref(), Some(&*r));
        assert_eq!(fs::read(a.root.path().join("docs/a.md")).unwrap(), b"a\n");
    }

    /// Two devices delete the same file from `main`'s parent: identical
    /// trees, but each head carries a user event the other lacks. Settling
    /// the larger hash would drop the other delete from every later presence
    /// decision, so it is merged; once both sides hold equivalent merges
    /// (only merge commits differ), the larger one is settled as before.
    #[test]
    fn needs_merge_keeps_identical_heads_with_differing_user_events() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"a\n");
        add(&mut a);

        let root = a.engine.root_cfg("proj-claude").unwrap();
        let repo = a.engine.repo_for(&root).unwrap();
        let key = provider_key(&cloud_of(&a));
        let b = "b".repeat(32);
        let m0 = repo.git.rev("refs/heads/main").unwrap();
        repo.git
            .ok(&["rm", "--cached", "-q", "--", "docs/a.md"])
            .unwrap();
        let tree_d = repo.git.ok(&["write-tree"]).unwrap();
        repo.git.ok(&["read-tree", "HEAD"]).unwrap();
        let ordered = |mut pair: [String; 2]| {
            pair.sort();
            pair
        };
        let [d_small, d_large] = ordered(["local aaaaaaaa", "local bbbbbbbb"].map(|msg| {
            repo.git
                .ok(&["commit-tree", "-m", msg, "-p", &m0, &tree_d])
                .unwrap()
        }));

        repo.git
            .ok(&["update-ref", "refs/heads/main", &d_small])
            .unwrap();
        repo.git
            .ok(&["update-ref", &remote_ref(&key, &b), &d_large])
            .unwrap();
        assert!(needs_merge(&repo, &key, &b).unwrap());
        assert_eq!(repo.git.rev(&settled_ref(&key, &b)), None);

        let [m_small, m_large] = ordered([(&d_small, &d_large), (&d_large, &d_small)].map(
            |(p1, p2)| {
                repo.git
                    .ok(&["commit-tree", "-m", "Merge", "-p", p1, "-p", p2, &tree_d])
                    .unwrap()
            },
        ));
        repo.git
            .ok(&["update-ref", "refs/heads/main", &m_small])
            .unwrap();
        repo.git
            .ok(&["update-ref", &remote_ref(&key, &b), &m_large])
            .unwrap();
        assert!(!needs_merge(&repo, &key, &b).unwrap());
        assert_eq!(repo.git.rev(&settled_ref(&key, &b)), Some(m_large));
    }

    /// I3: the destination gets a complete bootstrap bundle, the source is
    /// left alone, and switching back reuses the original counters.
    #[test]
    fn switching_provider_bootstraps_the_destination_and_keeps_head() {
        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        let mut a = device(first.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let head = || {
            Repo::open(
                a.home.path(),
                "proj-claude",
                a.root.path(),
                "Mac a Pro",
                &"a".repeat(32),
            )
            .unwrap()
            .git
            .rev("refs/heads/main")
            .unwrap()
        };
        let before = head();

        let out = configure_provider(a.home.path(), a.home.path(), second.path()).unwrap();
        assert_eq!(out, vec![("proj-claude".to_string(), RootStatus::Synced)]);
        assert_eq!(head(), before, "switching provider must not move HEAD");

        let dest = Cloud::new_open(second.path().join("dotlore"));
        let dest_manifest = dest.read_manifest("proj-claude").unwrap();
        assert_eq!(
            dest_manifest.display_name,
            a.root
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .as_ref()
        );
        assert!(!dest_manifest.is_agent);
        assert_eq!(dest.list_bundles("proj-claude").len(), 1);
        // The source keeps everything it had.
        let src = Cloud::new_open(first.path().join("dotlore"));
        assert_eq!(src.list_bundles("proj-claude").len(), 1);

        // Back again: already published there, so no second bundle.
        configure_provider(a.home.path(), a.home.path(), first.path()).unwrap();
        assert_eq!(src.list_bundles("proj-claude").len(), 1);
        assert_eq!(head(), before);
    }

    /// Every blocked path freezes the root, and `cycle` returns before
    /// `fetch_bundles`, so no peer commit can arrive to unfreeze it. The only
    /// remedy that always exists is rebuilding the staging repo, so the
    /// message must name `dotlore recover <slug>` — and it must not tell the
    /// user to move aside a path no filesystem action can affect.
    #[test]
    fn a_blocked_path_is_told_the_remedy_that_exists() {
        // A live path the user owns is the one case that does clear locally,
        // and it still gets the fallback for when the block is the peer's.
        let live = PathBuf::from("CLAUDE.md");
        let unwritable = stall_message("proj-claude", &[live], &[]).unwrap();
        assert!(unwritable.contains("move it aside"), "{unwritable}");
        assert!(
            unwritable.contains("`dotlore recover proj-claude`"),
            "{unwritable}"
        );

        assert_eq!(stall_message("proj-claude", &[], &[]), None);
    }

    const MIB: usize = 1024 * 1024;

    fn fill(dev: &Dev, rel: &str, n: usize) {
        write(dev, rel, &vec![b'x'; n]);
    }

    #[test]
    fn track_entry_refuses_a_file_over_the_limit() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        a.engine.set_max_file_mb(1).unwrap();
        fill(&a, "huge.bin", MIB + 1);

        let err = a
            .engine
            .track_entry("proj-claude", Path::new("huge.bin"), None)
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains(&(MIB as u64 + 1).to_string()),
            "error must name the size, got {msg}"
        );
        assert!(
            msg.contains(&(MIB as u64).to_string()),
            "error must name the limit, got {msg}"
        );
        assert!(!a
            .engine
            .list_entries("proj-claude")
            .unwrap()
            .iter()
            .any(|e| e.key == "huge.bin"));
    }

    #[test]
    fn manual_add_of_an_oversized_folder_requires_confirmation() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        a.engine.set_max_file_mb(1).unwrap();
        a.engine.set_max_seed_folder_mb(1).unwrap();
        fill(&a, "docs/a.md", 400_000);
        fill(&a, "docs/b.md", 400_000);
        fill(&a, "docs/c.md", 400_000);

        let preview = a
            .engine
            .inspect_entry("proj-claude", Path::new("docs"))
            .unwrap();
        assert_eq!(preview.kind, EntryKind::Directory);
        assert!(preview.confirmation_required);
        assert!(preview.bytes > preview.folder_limit);
        assert_eq!(preview.bytes, 1_200_000);

        let before = a.engine.list_entries("proj-claude").unwrap();
        match a
            .engine
            .track_entry("proj-claude", Path::new("docs"), None)
            .unwrap()
        {
            TrackOutcome::NeedsConfirmation(info) => {
                assert_eq!(info.bytes, preview.bytes);
                assert!(info.confirmation_required);
            }
            other => panic!("expected confirmation, got {other:?}"),
        }
        assert_eq!(a.engine.list_entries("proj-claude").unwrap(), before);
    }

    #[test]
    fn confirmed_folder_add_still_skips_oversized_files() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        a.engine.set_max_file_mb(1).unwrap();
        a.engine.set_max_seed_folder_mb(1).unwrap();
        fill(&a, "docs/a.md", 400_000);
        fill(&a, "docs/b.md", 400_000);
        fill(&a, "docs/c.md", 400_000);
        fill(&a, "docs/huge.bin", 2 * MIB);

        let preview = a
            .engine
            .inspect_entry("proj-claude", Path::new("docs"))
            .unwrap();
        assert!(preview.confirmation_required);
        assert_eq!(preview.bytes, 1_200_000);
        assert_eq!(
            preview.skipped_too_large,
            vec![(PathBuf::from("docs/huge.bin"), 2 * MIB as u64)]
        );

        match a
            .engine
            .track_entry("proj-claude", Path::new("docs"), Some(preview.bytes))
            .unwrap()
        {
            TrackOutcome::Done(RootStatus::Synced) => {}
            other => panic!("expected Done(Synced), got {other:?}"),
        }

        let files = a.engine.tracked_files("proj-claude").unwrap();
        let names = rels(&files);
        assert!(names.contains(&"docs/a.md".into()));
        assert!(names.contains(&"docs/b.md".into()));
        assert!(names.contains(&"docs/c.md".into()));
        let huge = files
            .iter()
            .find(|f| f.rel == "docs/huge.bin")
            .expect("over-limit file is still listed");
        assert_eq!(huge.state, FileSync::TooLarge);
        assert_eq!(huge.bytes, 2 * MIB as u64);
        assert!(
            !staging(&a).join("docs/huge.bin").exists(),
            "per-file limit is not overridden by folder confirmation"
        );
    }

    #[test]
    fn folder_growth_after_preview_requires_new_confirmation() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        a.engine.set_max_file_mb(1).unwrap();
        a.engine.set_max_seed_folder_mb(1).unwrap();
        fill(&a, "docs/a.md", 400_000);
        fill(&a, "docs/b.md", 400_000);
        fill(&a, "docs/c.md", 400_000);

        let preview = a
            .engine
            .inspect_entry("proj-claude", Path::new("docs"))
            .unwrap();
        fill(&a, "docs/d.md", 400_000);

        match a
            .engine
            .track_entry("proj-claude", Path::new("docs"), Some(preview.bytes))
            .unwrap()
        {
            TrackOutcome::NeedsConfirmation(info) => {
                assert_eq!(info.bytes, 1_600_000);
                assert!(info.bytes > preview.bytes);
            }
            other => panic!("growth must require a new confirmation, got {other:?}"),
        }
        assert!(!a
            .engine
            .list_entries("proj-claude")
            .unwrap()
            .iter()
            .any(|e| e.key == "docs/"));
    }

    #[test]
    fn cancelled_folder_add_does_not_mutate_state() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        a.engine.set_max_file_mb(1).unwrap();
        a.engine.set_max_seed_folder_mb(1).unwrap();
        fill(&a, "docs/a.md", 400_000);
        fill(&a, "docs/b.md", 400_000);
        fill(&a, "docs/c.md", 400_000);

        let before_entries = a.engine.list_entries("proj-claude").unwrap();
        let before_files = a.engine.tracked_files("proj-claude").unwrap();
        let preview = a
            .engine
            .inspect_entry("proj-claude", Path::new("docs"))
            .unwrap();
        assert!(preview.confirmation_required);
        assert_eq!(
            a.engine.list_entries("proj-claude").unwrap(),
            before_entries
        );
        assert_eq!(a.engine.tracked_files("proj-claude").unwrap(), before_files);
        assert!(!a
            .engine
            .list_entries("proj-claude")
            .unwrap()
            .iter()
            .any(|e| e.key == "docs/"));
    }

    /// `home_dir` is canonical so `default_slug` sees a parent equal to it
    /// (`~/.claude` → `home-claude`). A TempDir path on macOS is not.
    fn agent_engine(provider: &Path, user_home: &Path) -> (TempDir, Engine) {
        let home_dir = crate::portable::canonicalize(&user_home).unwrap();
        let home = TempDir::new().unwrap();
        let cfg = Config {
            device_id: "a".repeat(32),
            device_name: "Mac A Pro".into(),
            provider_dir: Some(provider.to_path_buf()),
            ..Default::default()
        };
        cfg.save(home.path()).unwrap();
        let engine = Engine::new(home.path(), &home_dir, cfg).unwrap();
        (home, engine)
    }

    #[test]
    fn import_installed_agents_adds_an_existing_home_and_is_idempotent() {
        let provider = TempDir::new().unwrap();
        let user = TempDir::new().unwrap();
        fs::create_dir(user.path().join(".claude")).unwrap();
        let (state, mut engine) = agent_engine(provider.path(), user.path());

        let first = engine.import_installed_agents().unwrap();
        assert_eq!(first.added, vec!["home-claude".to_string()]);
        assert!(first.failed.is_empty(), "{:?}", first.failed);

        let second = engine.import_installed_agents().unwrap();
        assert!(second.added.is_empty(), "{:?}", second.added);
        assert!(second.failed.is_empty(), "{:?}", second.failed);

        let cfg = Config::load(state.path()).unwrap();
        assert_eq!(cfg.roots.len(), 1);
        assert_eq!(cfg.roots[0].slug, "home-claude");
    }

    #[test]
    fn import_installed_agents_skips_a_dismissed_path() {
        let provider = TempDir::new().unwrap();
        let user = TempDir::new().unwrap();
        fs::create_dir(user.path().join(".claude")).unwrap();
        let (state, mut engine) = agent_engine(provider.path(), user.path());
        engine.add_root(&user.path().join(".claude"), None).unwrap();
        engine.remove_root("home-claude").unwrap();

        let report = engine.import_installed_agents().unwrap();
        assert!(report.added.is_empty(), "{:?}", report.added);
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        let cfg = Config::load(state.path()).unwrap();
        assert!(cfg.roots.is_empty());
        assert_eq!(cfg.dismissed_agents.len(), 1);
    }

    #[test]
    fn remove_root_dismisses_a_catalog_agent() {
        let provider = TempDir::new().unwrap();
        let user = TempDir::new().unwrap();
        let claude = user.path().join(".claude");
        fs::create_dir(&claude).unwrap();
        let (state, mut engine) = agent_engine(provider.path(), user.path());
        engine.add_root(&claude, None).unwrap();
        let stored = Config::load(state.path()).unwrap().roots[0].path.clone();
        fs::remove_dir_all(&claude).unwrap();

        engine.remove_root("home-claude").unwrap();
        let cfg = Config::load(state.path()).unwrap();
        assert!(cfg.roots.is_empty());
        assert_eq!(cfg.dismissed_agents, vec![stored.clone()]);

        let project = TempDir::new().unwrap();
        fs::write(project.path().join("CLAUDE.md"), b"one\n").unwrap();
        engine.add_root(project.path(), Some("proj")).unwrap();
        engine.remove_root("proj").unwrap();
        let cfg = Config::load(state.path()).unwrap();
        assert!(cfg.roots.is_empty());
        assert_eq!(cfg.dismissed_agents, vec![stored]);
    }

    #[test]
    fn remove_root_dismisses_an_unlinked_cloud_slug_until_it_is_linked() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let mut b = device(provider.path(), 'b');

        b.engine.remove_root("proj-claude").unwrap();
        b.engine.remove_root("proj-claude").unwrap();
        let cfg = Config::load(b.home.path()).unwrap();
        assert!(cfg.roots.is_empty());
        assert_eq!(cfg.dismissed_slugs, vec!["proj-claude".to_string()]);
        assert!(cloud_of(&b).read_manifest("proj-claude").is_some());

        let err = b.engine.remove_root("nowhere").unwrap_err().to_string();
        assert!(err.contains("no tracked root with slug nowhere"), "{err}");

        let b_root = b.root.path().to_path_buf();
        b.engine.link_root("proj-claude", &b_root).unwrap();
        let cfg = Config::load(b.home.path()).unwrap();
        assert!(cfg.dismissed_slugs.is_empty());
        assert_eq!(cfg.roots.len(), 1);
    }

    #[test]
    fn forget_root_stops_tracking_and_hides_the_cloud_slug_in_one_call() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);

        a.engine.forget_root("proj-claude").unwrap();
        let cfg = Config::load(a.home.path()).unwrap();
        assert!(cfg.roots.is_empty());
        assert_eq!(cfg.dismissed_slugs, vec!["proj-claude".to_string()]);
        assert!(cloud_of(&a).read_manifest("proj-claude").is_some());
    }

    #[test]
    fn forget_root_does_not_dismiss_a_slug_without_a_manifest() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let manifest = cloud_of(&a)
            .slug_dir("proj-claude")
            .unwrap()
            .join("manifest.json");
        fs::remove_file(manifest).unwrap();

        a.engine.forget_root("proj-claude").unwrap();
        let cfg = Config::load(a.home.path()).unwrap();
        assert!(cfg.roots.is_empty());
        assert!(cfg.dismissed_slugs.is_empty());
    }

    #[test]
    fn add_root_clears_a_dismissed_catalog_agent() {
        let provider = TempDir::new().unwrap();
        let user = TempDir::new().unwrap();
        let claude = user.path().join(".claude");
        fs::create_dir(&claude).unwrap();
        let (state, mut engine) = agent_engine(provider.path(), user.path());
        engine.add_root(&claude, None).unwrap();
        engine.remove_root("home-claude").unwrap();
        assert_eq!(
            Config::load(state.path()).unwrap().dismissed_agents.len(),
            1
        );

        engine.add_root(&claude, None).unwrap();
        let cfg = Config::load(state.path()).unwrap();
        assert!(cfg.dismissed_agents.is_empty());
        assert_eq!(cfg.roots.len(), 1);
        assert_eq!(cfg.roots[0].slug, "home-claude");
    }

    #[test]
    fn import_installed_agents_continues_after_one_failure() {
        let provider = TempDir::new().unwrap();
        let user = TempDir::new().unwrap();
        let other = TempDir::new().unwrap();
        fs::create_dir(user.path().join(".claude")).unwrap();
        fs::create_dir(user.path().join(".codex")).unwrap();
        let (_state, mut engine) = agent_engine(provider.path(), user.path());
        engine.add_root(other.path(), Some("home-claude")).unwrap();

        let report = engine.import_installed_agents().unwrap();
        assert!(
            report.failed.iter().any(|(path, err)| {
                path.ends_with(".claude") && err.contains("already tracked")
            }),
            "{:?}",
            report.failed
        );
        assert!(
            !report
                .failed
                .iter()
                .any(|(path, _)| path.ends_with(".codex")),
            "{:?}",
            report.failed
        );
        assert_eq!(report.added, vec!["home-codex".to_string()]);
    }

    #[test]
    fn wipe_cloud_data_republishes_every_root_from_scratch() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let base = a.engine.cloud.base.clone();
        // Leftovers of another device and of a slug nobody tracks any more.
        let other = base.join("proj-claude/devices").join("b".repeat(32));
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("000001.bundle"), b"old").unwrap();
        fs::create_dir_all(base.join("stale-claude")).unwrap();

        let report = a.engine.wipe_cloud_data().unwrap();
        assert_eq!(report.readded, vec!["proj-claude".to_string()]);
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert!(!other.exists());
        assert!(!base.join("stale-claude").exists());
        let bundles = cloud_of(&a).list_bundles("proj-claude");
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].device, "a".repeat(32));
        assert_eq!(bundles[0].seq, 1);
        assert!(cloud_of(&a).read_manifest("proj-claude").is_some());

        // Everything now lives in one new epoch directory, nothing in the
        // legacy layout.
        let id = assert_wiped_into_epoch(&base, &["proj-claude"]);
        let dir = base.join(format!("e-{id}/proj-claude"));
        assert!(dir.join("manifest.json").is_file());
        assert!(dir
            .join("devices")
            .join("a".repeat(32))
            .join("000001.bundle")
            .is_file());
        assert!(!base.join("proj-claude").exists());
    }

    /// `base` (the top `<provider>/dotlore`) holds exactly one `e-<id>/`
    /// whose `epoch.json` lists `slugs`, and the engine joined it. Returns
    /// the id.
    fn assert_wiped_into_epoch(base: &Path, slugs: &[&str]) -> String {
        let names: Vec<String> = fs::read_dir(base)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1, "{names:?}");
        let id = cloud::epoch_dir_id(&names[0])
            .unwrap_or_else(|| panic!("not an epoch dir: {names:?}"))
            .to_string();
        assert!(base.join(&names[0]).join("epoch.json").is_file());
        let EpochRead::Present(e) = (CloudTop {
            base: base.to_path_buf(),
        })
        .read_epoch(&id) else {
            panic!("unreadable epoch.json in {}", names[0]);
        };
        assert_eq!(e.slugs, slugs);
        id
    }

    /// A Wipe clicked while a suspected-wipe grace runs and a rejoin is
    /// pending still re-adds every root and clears both.
    #[test]
    fn wipe_cloud_data_during_a_grace_and_a_pending_rejoin_keeps_every_root() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let other = TempDir::new().unwrap();
        fs::write(other.path().join("CLAUDE.md"), b"two\n").unwrap();
        a.engine.add_root(other.path(), Some("other")).unwrap();
        let base = a.engine.cloud.base.clone();
        let key = top_key(&base);

        // Own bundles gone: the grace starts and is persisted.
        fs::remove_dir_all(base.join("proj-claude/devices")).unwrap();
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Pending
        );
        let mut cfg = Config::load(a.home.path()).unwrap();
        assert!(cfg.epoch_timers[&key].suspected_wipe_since.is_some());
        let stale = EpochRef {
            id: "0123456789abcdef".into(),
            format: cloud::EPOCH_FORMAT,
            // Ahead of this clock, within the skew a peer may have.
            created_at: unix_now() + config::EPOCH_GRACE_SECS / 2,
            created_by: "b".repeat(32),
            recipient: None,
        };
        // Its epoch.json still downloading: a gone target would drop it.
        let stale_dir = base.join(format!("e-{}", stale.id));
        fs::create_dir_all(&stale_dir).unwrap();
        fs::write(stale_dir.join(".epoch.json.icloud"), b"stub").unwrap();
        cfg.rejoin_pending.insert(
            key.clone(),
            RejoinPending {
                epoch: stale.clone(),
                roots_left: vec!["proj-claude".into(), "other".into()],
                first_read_at: 1,
            },
        );
        cfg.save(a.home.path()).unwrap();

        let report = a.engine.wipe_cloud_data().unwrap();
        assert_eq!(
            report.readded,
            vec!["proj-claude".to_string(), "other".to_string()]
        );
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        let cfg = Config::load(a.home.path()).unwrap();
        let slugs: Vec<&str> = cfg.roots.iter().map(|r| r.slug.as_str()).collect();
        assert_eq!(slugs, ["proj-claude", "other"]);
        assert!(cfg.epoch_timers.is_empty(), "{:?}", cfg.epoch_timers);
        assert!(cfg.rejoin_pending.is_empty(), "{:?}", cfg.rejoin_pending);
        let id = assert_wiped_into_epoch(&base, &["proj-claude", "other"]);
        assert_eq!(cfg.joined_epoch[&key].id, id);
        // The new epoch outranks every one known before, the pending too.
        assert!(cfg.joined_epoch[&key].created_at > stale.created_at);
        for slug in ["proj-claude", "other"] {
            assert!(base.join(format!("e-{id}/{slug}/manifest.json")).is_file());
            assert_eq!(a.engine.sync_root(slug).unwrap(), RootStatus::Synced);
        }
    }

    #[test]
    fn wipe_cloud_data_keeps_the_config() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let before = Config::load(a.home.path()).unwrap();

        a.engine.wipe_cloud_data().unwrap();
        let after = Config::load(a.home.path()).unwrap();
        assert_eq!(after.device_id, before.device_id);
        assert_eq!(after.provider_dir, before.provider_dir);
        assert_eq!(after.roots.len(), 1);
        assert_eq!(after.roots[0].slug, "proj-claude");
        assert_eq!(after.roots[0].path, before.roots[0].path);
    }

    /// A root customized by hand: an added file, an added secret, a hole
    /// punched in a tracked folder, and its own ignore list.
    fn customize_root(a: &mut Dev) {
        a.engine.cfg.default_patterns = Some(vec!["CLAUDE.md".into(), "docs/".into()]);
        a.engine.cfg.save(a.home.path()).unwrap();
        write(a, "CLAUDE.md", b"one\n");
        write(a, "docs/a.md", b"a\n");
        write(a, "docs/drafts/b.md", b"b\n");
        write(a, "docs/c.tmp", b"c\n");
        write(a, "notes.txt", b"notes\n");
        write(a, "keys/app.key", b"secret\n");
        add(a);
        let slug = "proj-claude";
        for rel in ["notes.txt", "keys/app.key"] {
            assert!(matches!(
                a.engine.track_entry(slug, Path::new(rel), None).unwrap(),
                TrackOutcome::Done(_)
            ));
        }
        a.engine
            .untrack_entry(slug, Path::new("docs/drafts"))
            .unwrap();
        a.engine.set_project_ignore(slug, "*.tmp\n".into()).unwrap();
        assert_eq!(
            rels(&a.engine.tracked_files(slug).unwrap()),
            ["CLAUDE.md", "docs/a.md", "keys/app.key", "notes.txt"]
        );
    }

    /// A wipe keeps each root's include-list (added entries and holes) and
    /// its own ignore list, even after the default patterns changed: they
    /// are the user's choices, not cloud data.
    #[test]
    fn wipe_cloud_data_keeps_each_roots_include_list() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        customize_root(&mut a);
        let before = project::read(&staging(&a)).unwrap();
        let never = fs::read_to_string(staging(&a).join(project::IGNORE_FILE)).unwrap();

        a.engine.set_default_patterns(vec!["docs/".into()]).unwrap();
        a.engine.set_default_ignore("*.md\n".into()).unwrap();
        let report = a.engine.wipe_cloud_data().unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(project::read(&staging(&a)).unwrap(), before);
        assert_eq!(
            fs::read_to_string(staging(&a).join(project::IGNORE_FILE)).unwrap(),
            never
        );
        assert_eq!(a.engine.project_ignore("proj-claude").unwrap(), "*.tmp\n");
        assert_eq!(
            rels(&a.engine.tracked_files("proj-claude").unwrap()),
            ["CLAUDE.md", "docs/a.md", "keys/app.key", "notes.txt"]
        );
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
    }

    /// Turning encryption on keeps every hand-added entry, secrets
    /// included, and seals the secret in staging.
    #[test]
    fn enable_encryption_keeps_each_roots_include_list() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        customize_root(&mut a);
        let before = project::read(&staging(&a)).unwrap();
        a.engine.set_supported_format(cloud::EPOCH_FORMAT_ENCRYPTED);
        a.engine.set_kdf_params(KdfParams {
            m_kib: 64,
            t: 1,
            p: 1,
        });

        let report = a
            .engine
            .enable_encryption("fake test password", None)
            .unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert_eq!(project::read(&staging(&a)).unwrap(), before);
        assert_eq!(a.engine.project_ignore("proj-claude").unwrap(), "*.tmp\n");
        assert_eq!(
            rels(&a.engine.tracked_files("proj-claude").unwrap()),
            ["CLAUDE.md", "docs/a.md", "keys/app.key", "notes.txt"]
        );
        let sealed = fs::read(staging(&a).join("keys/app.key")).unwrap();
        assert!(sealed.starts_with(b"DOTLORE\0"), "secret not sealed");
        assert_eq!(
            fs::read(a.root.path().join("keys/app.key")).unwrap(),
            b"secret\n"
        );
    }

    #[test]
    fn wipe_cloud_data_clears_recovery_and_tmp() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        fs::create_dir_all(a.home.path().join("recovery/proj-claude-old")).unwrap();
        fs::write(a.home.path().join("tmp/leftover.bundle"), b"x").unwrap();

        a.engine.wipe_cloud_data().unwrap();
        assert!(!a.home.path().join("recovery").exists());
        // `Config::load` recreates an empty `tmp/` on the next entry point.
        assert!(!a.home.path().join("tmp/leftover.bundle").exists());
        assert!(a.home.path().join("config.json").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn wipe_cloud_data_refuses_a_symlinked_cloud_folder() {
        let provider = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let base = a.engine.cloud.base.clone();
        let target = elsewhere.path().join("dotlore");
        fs::rename(&base, &target).unwrap();
        std::os::unix::fs::symlink(&target, &base).unwrap();

        assert!(a.engine.wipe_cloud_data().is_err());
        assert!(target.join("proj-claude/manifest.json").is_file());
        assert!(fs::symlink_metadata(&base)
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(staging(&a).join(".git").is_dir());
        assert_eq!(Config::load(a.home.path()).unwrap().roots.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn wipe_cloud_data_refuses_a_symlinked_state_folder_before_any_delete() {
        let provider = TempDir::new().unwrap();
        let elsewhere = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        fs::write(elsewhere.path().join("keep"), b"k").unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), a.home.path().join("recovery")).unwrap();

        assert!(a.engine.wipe_cloud_data().is_err());
        assert!(elsewhere.path().join("keep").is_file());
        assert!(staging(&a).join(".git").is_dir());
        assert!(cloud_of(&a).read_manifest("proj-claude").is_some());
    }

    #[test]
    fn wipe_cloud_data_reports_a_root_it_could_not_add_again() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let gone = TempDir::new().unwrap();
        fs::write(gone.path().join("CLAUDE.md"), b"two\n").unwrap();
        a.engine.add_root(gone.path(), Some("gone")).unwrap();
        let gone_path = gone.path().to_path_buf();
        drop(gone);

        let report = a.engine.wipe_cloud_data().unwrap();
        assert_eq!(report.readded, vec!["proj-claude".to_string()]);
        assert_eq!(report.failed.len(), 1, "{:?}", report.failed);
        assert_eq!(report.failed[0].0, "gone");
        assert!(!report.failed[0].1.is_empty());
        let roots = Config::load(a.home.path()).unwrap().roots;
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0].slug, "proj-claude");
        assert!(!roots.iter().any(|r| r.path == gone_path));
    }

    #[test]
    fn wipe_cloud_data_refuses_a_state_entry_that_is_not_a_directory() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let tmp = a.home.path().join("tmp");
        fs::remove_dir_all(&tmp).unwrap();
        fs::write(&tmp, b"not a dir").unwrap();

        assert!(a.engine.wipe_cloud_data().is_err());
        assert!(tmp.is_file());
        assert!(cloud_of(&a).read_manifest("proj-claude").is_some());
        assert!(staging(&a).join(".git").is_dir());
    }

    #[test]
    fn wipe_cloud_data_refuses_without_a_provider() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let mut cfg = Config::load(a.home.path()).unwrap();
        cfg.provider_dir = None;
        cfg.save(a.home.path()).unwrap();

        assert!(a.engine.wipe_cloud_data().is_err());
        assert!(cloud_of(&a).read_manifest("proj-claude").is_some());
        assert!(staging(&a).join(".git").is_dir());
    }

    /// A crash right after the new `epoch.json` (simulated by a `_keys/`
    /// writer that writes nothing and fails) never loses the key:
    /// `key-wrap.json` names the new epoch and its recipient, and unwraps to
    /// its key; the report says the wrap is not in the cloud.
    #[test]
    fn enable_saves_the_key_before_the_recipient_is_published() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        a.engine.set_supported_format(cloud::EPOCH_FORMAT_ENCRYPTED);
        a.engine.set_kdf_params(KdfParams {
            m_kib: 64,
            t: 1,
            p: 1,
        });
        let password = "fake test password";
        let report = a
            .engine
            .enable_encryption_with(password, None, |_, _, _, _| bail!("no _keys/ write"))
            .unwrap();
        assert_eq!(report.readded, vec!["proj-claude".to_string()]);
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        assert!(
            !report.key_wrap_published,
            "the failed write was not reported"
        );

        let top = cloud_folder(provider.path());
        let id = assert_wiped_into_epoch(&top, &["proj-claude"]);
        assert!(!top.join(format!("e-{id}/_keys")).exists());
        let EpochRead::Present(epoch) = (CloudTop { base: top }).read_epoch(&id) else {
            panic!("unreadable epoch.json");
        };
        assert_eq!(epoch.format, cloud::EPOCH_FORMAT_ENCRYPTED);
        let recipient = Recipient::parse(epoch.recipient.as_deref().unwrap()).unwrap();
        let fingerprint: String = crypt::fingerprint(&recipient)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();

        let cached = config::load_cached_wrap(a.home.path());
        let entry = cached.get(&id).expect("no cached wrap for the new epoch");
        assert_eq!(entry.wrap.epoch_id, id);
        assert_eq!(entry.fingerprint, fingerprint);
        let identity = crypt::unwrap(&entry.wrap, password, &recipient).unwrap();
        assert_eq!(identity.recipient(), recipient);

        // With no `_keys/` wrap, unlocking falls back to the cached one.
        a.engine.lock();
        assert!(a.engine.unlock("not the password").is_err());
        a.engine.unlock(password).unwrap();
    }

    /// R1: the recipient this Mac trusts is the one it made when it turned
    /// encryption on; a config from before the field is seeded from the
    /// joined encrypted epoch on the next reload; a plain wipe drops it.
    #[test]
    fn trusted_recipient_is_recorded_seeded_and_cleared() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        a.engine.set_supported_format(cloud::EPOCH_FORMAT_ENCRYPTED);
        a.engine.set_kdf_params(KdfParams {
            m_kib: 64,
            t: 1,
            p: 1,
        });
        let key = top_key(&a.engine.cloud_top_dir().unwrap());

        a.engine
            .enable_encryption("fake test password", None)
            .unwrap();
        let cfg = cfg_of(&a);
        let joined = cfg.joined_epoch[&key].recipient.clone().unwrap();
        assert_eq!(cfg.trusted_recipients.get(&key), Some(&joined));

        // A config.json written before the field existed still loads.
        let path = a.home.path().join("config.json");
        let mut json: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        json.as_object_mut().unwrap().remove("trusted_recipients");
        fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
        assert!(cfg_of(&a).trusted_recipients.is_empty());
        a.engine.ensure_epoch().unwrap();
        assert_eq!(cfg_of(&a).trusted_recipients.get(&key), Some(&joined));

        a.engine.wipe_cloud_data().unwrap();
        a.engine.ensure_epoch().unwrap();
        assert!(cfg_of(&a).trusted_recipients.is_empty());
    }

    const R1_PASSWORD: &str = "fake test password";
    const R1_FORGED_PASSWORD: &str = "fake forged password";

    /// A device with one root, encryption turned on with [`R1_PASSWORD`].
    fn r1_encrypted(provider: &Path) -> Dev {
        let mut a = device(provider, 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        a.engine.set_supported_format(cloud::EPOCH_FORMAT_ENCRYPTED);
        a.engine.set_kdf_params(KdfParams {
            m_kib: 64,
            t: 1,
            p: 1,
        });
        a.engine.enable_encryption(R1_PASSWORD, None).unwrap();
        a
    }

    /// A cloud writer's newer epoch, listing no slug: sealed to `forged`
    /// (its key wrap under [`R1_FORGED_PASSWORD`]), or plain when `None`.
    fn r1_forge(dev: &Dev, forged: Option<&crypt::Identity>) -> String {
        r1_forge_by(dev, forged, &"f".repeat(32))
    }

    /// [`r1_forge`], claiming `created_by` for the epoch and its key wrap.
    fn r1_forge_by(dev: &Dev, forged: Option<&crypt::Identity>, created_by: &str) -> String {
        let base = dev.engine.cloud_top_dir().unwrap();
        let joined = cfg_of(dev).joined_epoch[&top_key(&base)].clone();
        let epoch = Epoch {
            id: new_epoch_id().unwrap(),
            format: if forged.is_some() {
                cloud::EPOCH_FORMAT_ENCRYPTED
            } else {
                cloud::EPOCH_FORMAT
            },
            created_at: joined.created_at + 1,
            created_by: created_by.to_owned(),
            recipient: forged.map(|i| i.recipient().to_hex()),
            slugs: Vec::new(),
        };
        let top = CloudTop { base };
        top.write_epoch_once(&epoch).unwrap();
        if let Some(identity) = forged {
            let params = KdfParams {
                m_kib: 64,
                t: 1,
                p: 1,
            };
            let wrap = crypt::wrap_with(identity, R1_FORGED_PASSWORD, &epoch.id, params).unwrap();
            Cloud::new_open(top.epoch_dir(&epoch.id).unwrap())
                .write_key_wrap(created_by, 1, &wrap)
                .unwrap();
        }
        epoch.id
    }

    /// Every file under `dir` with its bytes.
    fn r1_files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for entry in fs::read_dir(&d).unwrap() {
                let p = entry.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    out.insert(p.clone(), fs::read(&p).unwrap());
                }
            }
        }
        out
    }

    /// The forged change is pending: nothing joined, no staging archived,
    /// nothing written to the cloud even with a local edit to publish, and
    /// the root reports the epoch error.
    fn r1_assert_waiting(a: &mut Dev, joined_id: &str, want: PendingChange) {
        let provider = a.engine.cfg.provider_dir.clone().unwrap();
        let before = r1_files(&provider);
        write(a, "CLAUDE.md", b"edited while waiting\n");
        a.engine.ensure_epoch().unwrap();
        let st = a.engine.sync_root("proj-claude").unwrap();
        assert!(matches!(st, RootStatus::Error(_)), "{st:?}");
        let key = top_key(&a.engine.cloud_top_dir().unwrap());
        let cfg = cfg_of(a);
        assert_eq!(cfg.joined_epoch[&key].id, joined_id, "joined the change");
        assert!(cfg.rejoin_pending.contains_key(&key));
        assert!(!a.home.path().join("recovery").exists(), "staging archived");
        assert!(staging(a).join(".git").is_dir());
        assert_eq!(r1_files(&provider), before, "wrote to the cloud");
        assert_eq!(
            a.engine.encryption_status().unwrap().pending_change,
            Some(want)
        );
    }

    /// R1: a cloud writer's newer epoch sealed to another key is never
    /// joined on its own; the wrong password approves nothing, the right
    /// one joins it and trusts its recipient.
    #[test]
    fn a_forged_rekey_waits_for_the_new_password() {
        let provider = TempDir::new().unwrap();
        let mut a = r1_encrypted(provider.path());
        let key = top_key(&a.engine.cloud_top_dir().unwrap());
        let joined = cfg_of(&a).joined_epoch[&key].id.clone();
        let forged = crypt::generate().unwrap();
        let forged_id = r1_forge(&a, Some(&forged));

        r1_assert_waiting(&mut a, &joined, PendingChange::Rekey);
        assert!(a.engine.confirm_downgrade().is_err());
        let from = a.engine.encryption_status().unwrap().pending_from;
        assert_eq!(from.map(|f| f.claims_this_mac), Some(false));

        let config = a.home.path().join("config.json");
        let cfg_before = fs::read(&config).unwrap();
        assert!(a.engine.approve_rekey(R1_PASSWORD).is_err());
        assert_eq!(fs::read(&config).unwrap(), cfg_before, "state changed");

        a.engine.approve_rekey(R1_FORGED_PASSWORD).unwrap();
        let cfg = cfg_of(&a);
        assert_eq!(cfg.joined_epoch[&key].id, forged_id);
        assert_eq!(
            cfg.trusted_recipients.get(&key),
            Some(&forged.recipient().to_hex())
        );
        assert!(cfg.rejoin_pending.is_empty(), "{:?}", cfg.rejoin_pending);
        assert_eq!(a.engine.encryption_status().unwrap().pending_change, None);
        let unlocked = a
            .engine
            .identity
            .read()
            .unwrap()
            .as_ref()
            .map(|i| i.recipient());
        assert_eq!(unlocked, Some(forged.recipient()));
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
    }

    /// R1: an approval whose rejoin fails puts the trusted recipient back,
    /// so no trust in the new key outlives the failed approval.
    #[test]
    fn a_failed_rekey_approval_rolls_the_trust_back() {
        let provider = TempDir::new().unwrap();
        let mut a = r1_encrypted(provider.path());
        let key = top_key(&a.engine.cloud_top_dir().unwrap());
        let cfg = cfg_of(&a);
        let joined = cfg.joined_epoch[&key].id.clone();
        let trusted = cfg.trusted_recipients[&key].clone();
        let forged = crypt::generate().unwrap();
        r1_forge(&a, Some(&forged));
        r1_assert_waiting(&mut a, &joined, PendingChange::Rekey);
        // The rejoin refuses to archive a staging entry that is not a directory.
        let stale = staging(&a);
        fs::remove_dir_all(&stale).unwrap();
        fs::write(&stale, b"not a dir").unwrap();

        let err = a.engine.approve_rekey(R1_FORGED_PASSWORD).unwrap_err();
        assert!(format!("{err:#}").contains("refusing to delete"), "{err:#}");
        let cfg = cfg_of(&a);
        assert_eq!(cfg.joined_epoch[&key].id, joined);
        assert_eq!(cfg.trusted_recipients[&key], trusted);
    }

    /// R1: an epoch's `created_by` is untrusted; a forged re-key that claims
    /// this Mac made it still waits, and the trusted recipient stays.
    #[test]
    fn a_forged_rekey_claiming_this_mac_still_waits() {
        let provider = TempDir::new().unwrap();
        let mut a = r1_encrypted(provider.path());
        let key = top_key(&a.engine.cloud_top_dir().unwrap());
        let cfg = cfg_of(&a);
        let joined = cfg.joined_epoch[&key].id.clone();
        let trusted = cfg.trusted_recipients[&key].clone();
        let forged = crypt::generate().unwrap();
        let forged_id = r1_forge_by(&a, Some(&forged), &a.engine.device_id());

        r1_assert_waiting(&mut a, &joined, PendingChange::Rekey);
        assert_eq!(cfg_of(&a).trusted_recipients[&key], trusted);
        // The UI names the claim, never trusts it, says it names this Mac,
        // and prints the name on one clean line.
        let mut cfg = cfg_of(&a);
        cfg.device_name = "Mac\nEvil \u{202e}gpj.exe".into();
        cfg.save(a.home.path()).unwrap();
        let created_at = cfg.rejoin_pending[&key].epoch.created_at;
        assert_eq!(cfg.rejoin_pending[&key].epoch.id, forged_id);
        assert_eq!(
            a.engine.encryption_status().unwrap().pending_from,
            Some(PendingFrom {
                name: Some("Mac Evil gpj.exe".into()),
                created_at: Some(created_at),
                claims_this_mac: true,
            })
        );
        assert_eq!(cfg_of(&a).trusted_recipients[&key], trusted);
    }

    /// R1: a cloud writer's newer plain epoch is never joined on its own;
    /// confirming the downgrade joins it and drops the trusted recipient.
    #[test]
    fn a_forged_downgrade_waits_for_confirmation() {
        let provider = TempDir::new().unwrap();
        let mut a = r1_encrypted(provider.path());
        let key = top_key(&a.engine.cloud_top_dir().unwrap());
        let joined = cfg_of(&a).joined_epoch[&key].id.clone();
        let forged_id = r1_forge(&a, None);

        r1_assert_waiting(&mut a, &joined, PendingChange::Downgrade);
        assert!(a.engine.approve_rekey(R1_PASSWORD).is_err());

        a.engine.confirm_downgrade().unwrap();
        let cfg = cfg_of(&a);
        assert_eq!(cfg.joined_epoch[&key].id, forged_id);
        assert!(cfg.trusted_recipients.is_empty());
        assert!(cfg.rejoin_pending.is_empty(), "{:?}", cfg.rejoin_pending);
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
    }

    /// R1's way out: a refused re-key stays pending, and an encrypting wipe
    /// with no `seen` (Settings while a change waits), run while locked,
    /// puts a fresh key of this Mac's own in place and syncs again.
    #[test]
    fn a_wipe_while_a_rekey_waits_puts_this_macs_key_back() {
        let provider = TempDir::new().unwrap();
        let mut a = r1_encrypted(provider.path());
        let key = top_key(&a.engine.cloud_top_dir().unwrap());
        let joined = cfg_of(&a).joined_epoch[&key].id.clone();
        let forged = crypt::generate().unwrap();
        let forged_id = r1_forge(&a, Some(&forged));
        r1_assert_waiting(&mut a, &joined, PendingChange::Rekey);
        a.engine.lock();

        let report = a.engine.enable_encryption(R1_PASSWORD, None).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        let cfg = cfg_of(&a);
        let now = &cfg.joined_epoch[&key];
        assert!(now.id != joined && now.id != forged_id, "{now:?}");
        assert_eq!(cfg.trusted_recipients.get(&key), now.recipient.as_ref());
        assert_ne!(now.recipient, Some(forged.recipient().to_hex()));
        assert!(cfg.rejoin_pending.is_empty(), "{:?}", cfg.rejoin_pending);
        assert_eq!(a.engine.encryption_status().unwrap().pending_change, None);
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
    }

    /// R1's plain way out: while a re-key waits, a choice dialog's wipe
    /// (`seen`) is still refused, and a plain wipe with no `seen` (Settings
    /// while a change waits) joins a fresh plain epoch, trusts no key and
    /// clears the pending change.
    #[test]
    fn a_plain_wipe_while_a_rekey_waits_clears_it() {
        let provider = TempDir::new().unwrap();
        let mut a = r1_encrypted(provider.path());
        let key = top_key(&a.engine.cloud_top_dir().unwrap());
        let joined = cfg_of(&a).joined_epoch[&key].id.clone();
        let forged = crypt::generate().unwrap();
        let forged_id = r1_forge(&a, Some(&forged));
        r1_assert_waiting(&mut a, &joined, PendingChange::Rekey);
        a.engine.lock();

        let seen = Seen {
            epoch_id: Some(joined.clone()),
            choice: Some("encrypted".into()),
        };
        let err = a
            .engine
            .wipe_cloud_data_with(
                cloud::EPOCH_FORMAT,
                None,
                Some(seen),
                |_| Ok(()),
                |_| Ok(()),
            )
            .unwrap_err();
        assert_eq!(err.to_string(), ALREADY_DECIDED);

        let report = a.engine.wipe_cloud_data().unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        let cfg = cfg_of(&a);
        let now = &cfg.joined_epoch[&key];
        assert!(now.id != joined && now.id != forged_id, "{now:?}");
        assert_eq!(now.format, cloud::EPOCH_FORMAT);
        assert!(cfg.trusted_recipients.is_empty());
        assert!(cfg.rejoin_pending.is_empty(), "{:?}", cfg.rejoin_pending);
        let status = a.engine.encryption_status().unwrap();
        assert_eq!(status.pending_change, None);
        assert_eq!(status.pending_from, None);
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
    }

    // --- settings sync ------------------------------------------------------

    /// Edit a synced setting the way a setter will: change the field, bump
    /// its gen, save.
    fn customize(dev: &mut Dev, key: &str, edit: impl FnOnce(&mut Config)) {
        let cfg = &mut dev.engine.cfg;
        let before = settings::gen_of(cfg, key);
        edit(cfg);
        settings::bump(cfg, key, before);
        cfg.save(dev.home.path()).unwrap();
    }

    fn cfg_of(dev: &Dev) -> Config {
        Config::load(dev.home.path()).unwrap()
    }

    #[test]
    fn a_changed_setting_reaches_the_other_device() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut b = device(provider.path(), 'b');
        customize(&mut a, "max_file_mb", |c| c.max_file_mb = Some(7));

        assert!(!a.engine.sync_settings().unwrap());
        assert!(b.engine.sync_settings().unwrap());
        assert_eq!(cfg_of(&b).max_file_mb, Some(7));
        assert_eq!(b.engine.cfg.max_file_mb, Some(7));
    }

    #[test]
    fn a_fresh_device_does_not_override_peer_settings() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        customize(&mut a, "max_file_mb", |c| c.max_file_mb = Some(7));
        a.engine.sync_settings().unwrap();

        let mut b = device(provider.path(), 'b');
        b.engine.sync_settings().unwrap();
        assert!(!a.engine.sync_settings().unwrap());

        assert_eq!(cfg_of(&a).max_file_mb, Some(7));
        assert_eq!(cfg_of(&b).max_file_mb, Some(7));
    }

    #[test]
    fn resetting_to_builtin_syncs_as_a_clear() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut b = device(provider.path(), 'b');
        customize(&mut a, "max_file_mb", |c| c.max_file_mb = Some(7));
        a.engine.sync_settings().unwrap();
        b.engine.sync_settings().unwrap();
        assert_eq!(cfg_of(&b).max_file_mb, Some(7));

        customize(&mut a, "max_file_mb", |c| c.max_file_mb = None);
        a.engine.sync_settings().unwrap();
        assert!(b.engine.sync_settings().unwrap());
        assert_eq!(cfg_of(&b).max_file_mb, None);
        assert_eq!(cfg_of(&a).max_file_mb, None);
    }

    #[test]
    fn edits_to_different_catalogs_both_survive() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut b = device(provider.path(), 'b');
        let projects = vec!["from-a/**".to_string()];
        let claude = vec!["from-b.json".to_string()];
        let p = projects.clone();
        customize(&mut a, "patterns.projects", |c| {
            c.default_patterns = Some(p)
        });
        let cl = claude.clone();
        customize(&mut b, "patterns.claude", |c| {
            c.agent_patterns.insert("claude".into(), cl);
        });

        for _ in 0..2 {
            a.engine.sync_settings().unwrap();
            b.engine.sync_settings().unwrap();
        }
        for dev in [&a, &b] {
            let cfg = cfg_of(dev);
            assert_eq!(cfg.default_patterns.as_ref(), Some(&projects));
            assert_eq!(cfg.agent_patterns.get("claude"), Some(&claude));
        }
    }

    #[test]
    fn concurrent_edits_to_the_same_key_converge() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut b = device(provider.path(), 'b');
        customize(&mut a, "max_file_mb", |c| c.max_file_mb = Some(7));
        customize(&mut b, "max_file_mb", |c| c.max_file_mb = Some(9));

        for _ in 0..2 {
            a.engine.sync_settings().unwrap();
            b.engine.sync_settings().unwrap();
        }
        let (ca, cb) = (cfg_of(&a), cfg_of(&b));
        assert_eq!(ca.max_file_mb, cb.max_file_mb);
        assert_eq!(ca.settings_gens, cb.settings_gens);
        assert!(ca.max_file_mb.is_some());
    }

    #[test]
    fn an_import_never_touches_existing_roots() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut b = device(provider.path(), 'b');
        write(&b, "CLAUDE.md", b"one\n");
        add(&mut b);
        let project_file = staging(&b).join(project::PROJECT_FILE);
        let ignore_file = staging(&b).join(project::IGNORE_FILE);
        let project_before = fs::read(&project_file).unwrap();
        let ignore_before = fs::read(&ignore_file).unwrap();
        let roots_before = cfg_of(&b).roots;

        customize(&mut a, "patterns.projects", |c| {
            c.default_patterns = Some(vec!["other/**".into()])
        });
        customize(&mut a, "default_ignore", |c| {
            c.default_ignore = Some("*.never\n".into())
        });
        a.engine.sync_settings().unwrap();
        assert!(b.engine.sync_settings().unwrap());

        let cfg = cfg_of(&b);
        assert_eq!(cfg.default_ignore.as_deref(), Some("*.never\n"));
        assert_eq!(cfg.roots, roots_before);
        assert_eq!(fs::read(&project_file).unwrap(), project_before);
        assert_eq!(fs::read(&ignore_file).unwrap(), ignore_before);
        assert!(!b.root.path().join(project::IGNORE_FILE).exists());
    }

    #[test]
    fn an_unchanged_state_publishes_nothing() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut b = device(provider.path(), 'b');
        let a_id = a.engine.cfg.device_id.clone();
        let b_id = b.engine.cfg.device_id.clone();

        // An all-builtin device has nothing to publish.
        b.engine.sync_settings().unwrap();
        assert_eq!(cloud_of(&b).settings_max_seq(&b_id), 0);

        customize(&mut a, "max_file_mb", |c| c.max_file_mb = Some(7));
        a.engine.sync_settings().unwrap();
        assert_eq!(cloud_of(&a).settings_max_seq(&a_id), 1);
        a.engine.sync_settings().unwrap();
        assert_eq!(cloud_of(&a).settings_max_seq(&a_id), 1);
    }

    #[test]
    fn sync_settings_republishes_after_a_wipe() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let a_id = a.engine.cfg.device_id.clone();
        customize(&mut a, "max_file_mb", |c| c.max_file_mb = Some(7));
        a.engine.sync_settings().unwrap();

        fs::remove_dir_all(provider.path().join("dotlore/_settings")).unwrap();
        a.engine.sync_settings().unwrap();

        let cloud = cloud_of(&a);
        assert_eq!(cloud.settings_max_seq(&a_id), 1);
        let bytes = cloud.newest_settings(&a_id).readable.unwrap();
        let snap = settings::parse(&bytes).unwrap();
        assert_eq!(snap, settings::local(&cfg_of(&a)));
    }

    #[test]
    fn setting_the_same_value_does_not_bump_the_gen() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let a_id = a.engine.cfg.device_id.clone();
        let claude = lines_owned(project::builtin_lines("claude").unwrap());
        a.engine.set_pattern_catalog("claude", claude).unwrap();
        a.engine
            .set_default_ignore(project::DEFAULT_NEVER_IGNORE.to_string())
            .unwrap();
        a.engine
            .set_sensitive_patterns(lines_owned(project::SECRET_PATTERNS))
            .unwrap();
        assert!(cfg_of(&a).settings_gens.is_empty());

        a.engine.set_max_file_mb(7).unwrap();
        a.engine
            .set_sensitive_patterns(vec![" *.pem ".into(), "*.pem".into()])
            .unwrap();
        let gens = cfg_of(&a).settings_gens;
        assert_eq!(gens.len(), 2);
        assert_eq!(cloud_of(&a).settings_max_seq(&a_id), 2);

        a.engine.set_max_file_mb(7).unwrap();
        a.engine
            .set_sensitive_patterns(vec!["*.pem".into()])
            .unwrap();
        assert_eq!(cfg_of(&a).settings_gens, gens);
        assert_eq!(cloud_of(&a).settings_max_seq(&a_id), 2);
    }

    #[test]
    fn set_root_name_syncs_to_a_peer() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut b = device(provider.path(), 'b');
        write(&a, "CLAUDE.md", b"one\n");
        let slug = add(&mut a);

        a.engine.set_root_name(&slug, Some("  Notes  ")).unwrap();
        assert!(b.engine.sync_settings().unwrap());
        assert_eq!(cfg_of(&b).display_names[&slug], "Notes");

        a.engine.set_root_name(&slug, None).unwrap();
        assert!(b.engine.sync_settings().unwrap());
        assert!(!cfg_of(&b).display_names.contains_key(&slug));
        assert!(!cfg_of(&a).display_names.contains_key(&slug));
    }

    /// Refused on the device that tracks the agent and on a peer that only
    /// sees its manifest; nothing is stored or published.
    #[test]
    fn set_root_name_refuses_an_agent() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut b = device(provider.path(), 'b');
        let user_home = TempDir::new().unwrap();
        a.engine.home_dir = crate::portable::canonicalize(user_home.path()).unwrap();
        let claude = a.engine.home_dir.join(".claude");
        fs::create_dir_all(&claude).unwrap();
        fs::write(claude.join("CLAUDE.md"), "hi\n").unwrap();
        a.engine.add_root(&claude, Some("claude-agent")).unwrap();

        for dev in [&mut a, &mut b] {
            let id = dev.engine.cfg.device_id.clone();
            let gens = cfg_of(dev).settings_gens;
            let seq = cloud_of(dev).settings_max_seq(&id);
            let err = dev
                .engine
                .set_root_name("claude-agent", Some("Mine"))
                .unwrap_err();
            assert_eq!(err.to_string(), "an agent keeps its folder name");
            let cfg = cfg_of(dev);
            assert!(cfg.display_names.is_empty());
            assert_eq!(cfg.settings_gens, gens);
            assert_eq!(cloud_of(dev).settings_max_seq(&id), seq);
        }
    }

    #[test]
    fn set_root_name_same_value_keeps_the_gen() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let a_id = a.engine.cfg.device_id.clone();
        write(&a, "CLAUDE.md", b"one\n");
        let slug = add(&mut a);
        let key = format!("names.{slug}");

        a.engine.set_root_name(&slug, None).unwrap();
        assert!(!cfg_of(&a).settings_gens.contains_key(&key));

        a.engine.set_root_name(&slug, Some("Notes")).unwrap();
        let gen = cfg_of(&a).settings_gens[&key];
        let seq = cloud_of(&a).settings_max_seq(&a_id);
        a.engine.set_root_name(&slug, Some(" Notes ")).unwrap();
        assert_eq!(cfg_of(&a).settings_gens[&key], gen);
        assert_eq!(cloud_of(&a).settings_max_seq(&a_id), seq);
    }

    #[test]
    fn each_setter_bumps_only_its_own_key() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut prev = BTreeMap::new();
        let mut check = |a: &Dev, key: &str| {
            let now = cfg_of(a).settings_gens;
            assert!(now[key] > prev.get(key).copied().unwrap_or(0), "{key}");
            prev.insert(key.to_string(), now[key]);
            assert_eq!(now, prev, "after {key}");
        };
        a.engine
            .set_pattern_catalog("projects", vec!["x/**".into()])
            .unwrap();
        check(&a, "patterns.projects");
        a.engine.set_default_patterns(vec!["y/**".into()]).unwrap();
        check(&a, "patterns.projects");
        a.engine
            .set_pattern_catalog("claude", vec!["c.json".into()])
            .unwrap();
        check(&a, "patterns.claude");
        a.engine
            .set_sensitive_patterns(vec!["*.pem".into()])
            .unwrap();
        check(&a, "sensitive_patterns");
        a.engine.set_default_ignore("*.never\n".into()).unwrap();
        check(&a, "default_ignore");
        a.engine.set_max_file_mb(3).unwrap();
        check(&a, "max_file_mb");
        a.engine.set_max_seed_folder_mb(4).unwrap();
        check(&a, "max_seed_folder_mb");
        a.engine.set_trash_max_mb(300).unwrap();
        check(&a, "trash_max_mb");
    }

    #[test]
    fn a_setter_publishes_a_new_snapshot() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let a_id = a.engine.cfg.device_id.clone();
        let newest = |a: &Dev| {
            let bytes = cloud_of(a).newest_settings(&a_id).readable.unwrap();
            settings::parse(&bytes).unwrap()
        };

        a.engine.set_max_file_mb(7).unwrap();
        assert_eq!(cloud_of(&a).settings_max_seq(&a_id), 1);
        assert_eq!(newest(&a), settings::local(&cfg_of(&a)));

        a.engine.set_default_ignore("*.never\n".into()).unwrap();
        assert_eq!(cloud_of(&a).settings_max_seq(&a_id), 2);
        let snap = newest(&a);
        assert_eq!(snap, settings::local(&cfg_of(&a)));
        assert_eq!(snap.fields.len(), 2);
    }

    #[test]
    fn a_setter_edit_beats_an_older_peer_value() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut b = device(provider.path(), 'b');
        a.engine.set_max_file_mb(7).unwrap();
        assert!(b.engine.sync_settings().unwrap());
        assert_eq!(cfg_of(&b).max_file_mb, Some(7));

        b.engine.set_max_file_mb(9).unwrap();
        assert!(a.engine.sync_settings().unwrap());
        assert_eq!(cfg_of(&a).max_file_mb, Some(9));
        assert_eq!(cfg_of(&a).settings_gens, cfg_of(&b).settings_gens);
    }

    #[test]
    fn sync_all_imports_peer_settings() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut b = device(provider.path(), 'b');
        customize(&mut a, "max_file_mb", |c| c.max_file_mb = Some(7));
        a.engine.sync_settings().unwrap();

        b.engine.sync_all().unwrap();
        assert_eq!(cfg_of(&b).max_file_mb, Some(7));
    }

    #[test]
    fn configure_provider_imports_settings_from_the_new_folder() {
        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        let a = device(first.path(), 'a');
        let mut b = device(second.path(), 'b');
        customize(&mut b, "max_file_mb", |c| c.max_file_mb = Some(7));
        b.engine.sync_settings().unwrap();

        configure_provider(a.home.path(), a.home.path(), second.path()).unwrap();
        assert_eq!(cfg_of(&a).max_file_mb, Some(7));
    }

    #[test]
    fn configure_provider_publishes_local_settings_to_a_fresh_folder() {
        let first = TempDir::new().unwrap();
        let second = TempDir::new().unwrap();
        let mut a = device(first.path(), 'a');
        let a_id = a.engine.cfg.device_id.clone();
        customize(&mut a, "max_file_mb", |c| c.max_file_mb = Some(7));

        configure_provider(a.home.path(), a.home.path(), second.path()).unwrap();
        let dest = Cloud::new_open(second.path().join("dotlore"));
        let bytes = dest.newest_settings(&a_id).readable.unwrap();
        let snap = settings::parse(&bytes).unwrap();
        assert_eq!(snap, settings::local(&cfg_of(&a)));
    }

    #[test]
    fn a_zero_limit_setter_is_rejected() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        assert!(a.engine.set_max_file_mb(0).is_err());
        assert!(a.engine.set_max_seed_folder_mb(0).is_err());
        assert!(a.engine.set_trash_max_mb(0).is_err());
        assert!(a.engine.set_trash_max_mb(trash::MIN_MAX_MB - 1).is_err());
        let cfg = cfg_of(&a);
        assert_eq!(cfg.max_file_mb, None);
        assert_eq!(cfg.max_seed_folder_mb, None);
        assert_eq!(cfg.trash_max_mb, None);
        assert!(cfg.settings_gens.is_empty());
    }

    #[test]
    fn a_reset_to_builtin_via_setter_reaches_the_peer() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut b = device(provider.path(), 'b');
        // A customization from before settings synced: no stored gen.
        a.engine
            .cfg
            .agent_patterns
            .insert("claude".into(), vec!["c.json".into()]);
        a.engine.cfg.save(a.home.path()).unwrap();
        a.engine.sync_settings().unwrap();
        assert!(b.engine.sync_settings().unwrap());
        assert!(cfg_of(&b).agent_patterns.contains_key("claude"));

        let builtin = lines_owned(project::builtin_lines("claude").unwrap());
        a.engine.set_pattern_catalog("claude", builtin).unwrap();
        assert!(b.engine.sync_settings().unwrap());
        assert!(!cfg_of(&b).agent_patterns.contains_key("claude"));
    }

    #[test]
    fn a_publish_failure_does_not_fail_the_setter() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        fs::create_dir_all(provider.path().join("dotlore")).unwrap();
        fs::write(provider.path().join("dotlore/_settings"), b"not a dir").unwrap();

        a.engine.set_max_file_mb(7).unwrap();
        let cfg = cfg_of(&a);
        assert_eq!(cfg.max_file_mb, Some(7));
        assert!(cfg.settings_gens["max_file_mb"] > 0);
    }

    // --- trash size cap -----------------------------------------------------

    /// A sparse `mib` MiB file in trash pass `<day>/<pass>` of proj-claude:
    /// its length counts toward the cap without using the disk.
    fn big_pass(dev: &Dev, day: &str, pass: &str, mib: u64) -> PathBuf {
        let dir = dev
            .home
            .path()
            .join("trash/proj-claude")
            .join(day)
            .join(pass);
        fs::create_dir_all(&dir).unwrap();
        File::create(dir.join("big.bin"))
            .unwrap()
            .set_len(mib * 1024 * 1024)
            .unwrap();
        dir
    }

    /// Three 60 MiB passes, oldest first: 180 MiB, under the 500 MB default.
    fn three_passes(dev: &Dev) -> [PathBuf; 3] {
        [
            big_pass(dev, "2026-01-01", "100000", 60),
            big_pass(dev, "2026-01-02", "100000", 60),
            big_pass(dev, "2026-01-03", "100000", 60),
        ]
    }

    /// Set the cap in config.json only, bypassing the setter's own prune.
    fn cap_in_config(dev: &mut Dev, mb: u64) {
        let mut cfg = cfg_of(dev);
        cfg.trash_max_mb = Some(mb);
        cfg.save(dev.home.path()).unwrap();
    }

    #[test]
    fn lowering_the_trash_cap_prunes_the_oldest_passes() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let [p1, p2, p3] = three_passes(&a);
        assert_eq!(a.engine.trash_max_mb(), trash::DEFAULT_MAX_MB);

        a.engine.set_trash_max_mb(100).unwrap();
        assert_eq!(a.engine.trash_max_mb(), 100);
        // 2 x 60 MiB is still over 100 MiB, so only the newest pass stays.
        assert!(!p1.exists());
        assert!(!p2.exists());
        assert!(p3.join("big.bin").is_file());
    }

    #[test]
    fn an_imported_trash_cap_prunes_the_local_trash() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        let mut b = device(provider.path(), 'b');
        a.engine.set_trash_max_mb(100).unwrap();
        let [p1, p2, p3] = three_passes(&b);

        assert!(b.engine.sync_settings().unwrap());
        assert_eq!(cfg_of(&b).trash_max_mb, Some(100));
        assert!(!p1.exists());
        assert!(!p2.exists());
        assert!(p3.join("big.bin").is_file());
    }

    /// A on CLAUDE.md "one", B linked and in sync, both old 60 MiB passes
    /// planted in B's trash and B's cap at 100 MB.
    fn linked_pair_with_old_trash(provider: &Path) -> (Dev, Dev, [PathBuf; 2]) {
        let mut a = device(provider, 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        let mut b = device(provider, 'b');
        let b_root = b.root.path().to_path_buf();
        b.engine.link_root("proj-claude", &b_root).unwrap();
        let old = [
            big_pass(&b, "2026-01-01", "100000", 60),
            big_pass(&b, "2026-01-02", "100000", 60),
        ];
        cap_in_config(&mut b, 100);
        (a, b, old)
    }

    #[test]
    fn a_cycle_that_writes_trash_prunes_to_the_cap() {
        let provider = TempDir::new().unwrap();
        let (mut a, mut b, [p1, p2]) = linked_pair_with_old_trash(provider.path());
        write(&a, "CLAUDE.md", b"two\n");
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );

        // The overwrite keeps "one" in a new pass, putting B over the cap.
        assert_eq!(
            b.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(fs::read(b.root.path().join("CLAUDE.md")).unwrap(), b"two\n");
        let trash = b.home.path().join("trash/proj-claude");
        // 120 MiB plus the new pass: the oldest goes, then it fits.
        assert!(!p1.exists());
        assert!(p2.join("big.bin").is_file());
        let kept = files_in(&trash);
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert!(kept.iter().any(|f| f.ends_with("/CLAUDE.md")), "{kept:?}");
    }

    #[test]
    fn a_captured_local_deletion_prunes_to_the_cap() {
        let provider = TempDir::new().unwrap();
        let (_a, mut b, [p1, p2]) = linked_pair_with_old_trash(provider.path());
        fs::remove_file(b.root.path().join("CLAUDE.md")).unwrap();

        // The capture keeps "one" in a new pass, putting B over the cap.
        assert_eq!(
            b.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert!(!b.root.path().join("CLAUDE.md").exists());
        // 120 MiB plus the new pass: the oldest goes, then it fits.
        assert!(!p1.exists());
        assert!(p2.join("big.bin").is_file());
        let kept = files_in(&b.home.path().join("trash/proj-claude"));
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert!(kept.iter().any(|f| f.ends_with("/CLAUDE.md")), "{kept:?}");
    }

    #[test]
    fn a_cycle_without_trash_writes_does_not_prune() {
        let provider = TempDir::new().unwrap();
        let (mut a, mut b, [p1, p2]) = linked_pair_with_old_trash(provider.path());
        // An add-only change: nothing on B is overwritten or deleted.
        write(&a, "notes.md", b"new\n");
        a.engine
            .track_entry("proj-claude", Path::new("notes.md"), None)
            .unwrap();

        assert_eq!(
            b.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(fs::read(b.root.path().join("notes.md")).unwrap(), b"new\n");
        // Over the cap, but no cycle wrote trash.
        assert!(p1.join("big.bin").is_file());
        assert!(p2.join("big.bin").is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_resumed_apply_that_writes_trash_prunes_to_the_cap() {
        let provider = TempDir::new().unwrap();
        let (mut a, mut b, [p1, p2]) = linked_pair_with_old_trash(provider.path());
        write(&a, "CLAUDE.md", b"two\n");
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );

        // B's CLAUDE.md is a symlink for now: the apply stalls on it.
        let live = b.root.path().join("CLAUDE.md");
        let elsewhere = b.home.path().join("elsewhere.md");
        fs::write(&elsewhere, b"one\n").unwrap();
        fs::remove_file(&live).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &live).unwrap();
        let status = b.engine.sync_root("proj-claude").unwrap();
        assert_ne!(status, RootStatus::Synced);
        assert!(p1.join("big.bin").is_file(), "nothing was trashed yet");
        assert!(p2.join("big.bin").is_file());

        // The real file is back: the next cycle resumes and overwrites it.
        fs::remove_file(&live).unwrap();
        fs::write(&live, b"one\n").unwrap();
        assert_eq!(
            b.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(fs::read(&live).unwrap(), b"two\n");
        assert!(!p1.exists());
        assert!(p2.join("big.bin").is_file());
        let kept = files_in(&b.home.path().join("trash/proj-claude"));
        assert_eq!(kept.len(), 2, "{kept:?}");
        assert!(kept.iter().any(|f| f.ends_with("/CLAUDE.md")), "{kept:?}");
    }

    // --- restore_from_trash -------------------------------------------------

    const TRASH_PASS: &str = "trash/proj-claude/2026-10-13/120000";

    /// Plant a 0600 trash copy, as `mirror::keep_in_trash` writes them.
    fn plant(dev: &Dev, rel: &str, body: &[u8]) -> PathBuf {
        let p = dev.home.path().join(TRASH_PASS).join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, body).unwrap();
        #[cfg(unix)]
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        p
    }

    fn restore(dev: &mut Dev, rel: Option<&str>, choice: RestoreChoice) -> Result<RestoreResult> {
        dev.engine
            .restore_from_trash("proj-claude", "2026-10-13", "120000", rel, choice)
    }

    /// Every plain file in `dev`'s trash; empty when there is no trash yet.
    fn trash_files(dev: &Dev) -> Vec<String> {
        let trash = dev.home.path().join("trash");
        if trash.exists() {
            files_in(&trash)
        } else {
            Vec::new()
        }
    }

    /// Every plain file under `dir`, `/`-joined and sorted.
    fn files_in(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p.strip_prefix(dir).unwrap();
                    out.push(crate::portable::git_rel(rel));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn restore_from_trash_restores_a_pass_into_the_live_root() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/same.md", b"same\n");
        add(&mut a);
        plant(&a, "docs/gone.md", b"gone\n");
        plant(&a, "docs/deep/x.md", b"x\n");
        plant(&a, "docs/same.md", b"same\n");
        plant(&a, "other.md", b"other\n");

        // A folder inside the pass restores only what is under it.
        let got = restore(&mut a, Some("docs/deep"), RestoreChoice::Ask).unwrap();
        assert_eq!(
            got,
            RestoreResult::Done {
                restored: vec![RestoredFile {
                    from: "docs/deep/x.md".into(),
                    to: "docs/deep/x.md".into(),
                }],
                unchanged: vec![],
                skipped: vec![],
                tracked: vec![],
                kept_local: Vec::new(),
                track_error: None,
            }
        );
        assert!(!a.root.path().join("docs/gone.md").exists());

        // The whole pass; restored copies stay in the trash.
        let got = restore(&mut a, None, RestoreChoice::Ask).unwrap();
        let RestoreResult::Done {
            restored,
            unchanged,
            skipped,
            tracked,
            kept_local,
            track_error,
        } = got
        else {
            panic!("expected Done, got {got:?}");
        };
        assert!(kept_local.is_empty());
        let tos: Vec<&str> = restored.iter().map(|r| r.to.as_str()).collect();
        assert_eq!(tos, ["docs/gone.md", "other.md"]);
        assert_eq!(unchanged, ["docs/deep/x.md", "docs/same.md"]);
        assert!(skipped.is_empty());
        assert!(tracked.is_empty());
        assert_eq!(track_error, None);
        let root = a.root.path();
        assert_eq!(fs::read(root.join("docs/gone.md")).unwrap(), b"gone\n");
        assert_eq!(fs::read(root.join("other.md")).unwrap(), b"other\n");
        assert_eq!(
            files_in(&a.home.path().join(TRASH_PASS)),
            ["docs/deep/x.md", "docs/gone.md", "docs/same.md", "other.md"]
        );

        // An unknown item, or an empty pass, is an error.
        assert!(restore(&mut a, Some("nope.md"), RestoreChoice::Ask).is_err());
        assert!(restore(&mut a, Some("../x"), RestoreChoice::Ask).is_err());
        fs::create_dir_all(a.home.path().join(TRASH_PASS).join("empty")).unwrap();
        assert!(restore(&mut a, Some("empty"), RestoreChoice::Ask).is_err());
    }

    #[test]
    fn restore_from_trash_ask_reports_existing_and_writes_nothing() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/differs.md", b"live\n");
        add(&mut a);
        plant(&a, "docs/differs.md", b"old\n");
        plant(&a, "docs/missing.md", b"missing\n");

        let got = restore(&mut a, None, RestoreChoice::Ask).unwrap();

        assert_eq!(
            got,
            RestoreResult::Existing {
                rels: vec!["docs/differs.md".into()],
            }
        );
        assert!(!a.root.path().join("docs/missing.md").exists());
        assert_eq!(
            fs::read(a.root.path().join("docs/differs.md")).unwrap(),
            b"live\n"
        );
        assert_eq!(
            files_in(&a.home.path().join("trash")),
            [
                "proj-claude/2026-10-13/120000/docs/differs.md",
                "proj-claude/2026-10-13/120000/docs/missing.md",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn restore_from_trash_replace_keeps_the_displaced_live_file() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"live\n");
        add(&mut a);
        plant(&a, "docs/a.md", b"old\n");

        let got = restore(&mut a, Some("docs/a.md"), RestoreChoice::Replace).unwrap();

        assert_eq!(
            got,
            RestoreResult::Done {
                restored: vec![RestoredFile {
                    from: "docs/a.md".into(),
                    to: "docs/a.md".into(),
                }],
                unchanged: vec![],
                skipped: vec![],
                tracked: vec![],
                kept_local: Vec::new(),
                track_error: None,
            }
        );
        assert_eq!(fs::read(a.root.path().join("docs/a.md")).unwrap(), b"old\n");
        // The displaced live file is in a new pass; the source stays too.
        let trash = a.home.path().join("trash/proj-claude");
        let kept: Vec<String> = files_in(&trash)
            .into_iter()
            .filter(|f| !f.starts_with("2026-10-13/120000/"))
            .collect();
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert!(kept[0].ends_with("/docs/a.md"), "{kept:?}");
        let kept = trash.join(&kept[0]);
        assert_eq!(fs::read(&kept).unwrap(), b"live\n");
        assert_eq!(
            fs::metadata(&kept).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(trash.join("2026-10-13/120000/docs/a.md").is_file());

        // Keep both leaves the live file and writes a sibling.
        let got = restore(&mut a, Some("docs/a.md"), RestoreChoice::Ask).unwrap();
        assert!(matches!(got, RestoreResult::Done { ref unchanged, .. } if unchanged.len() == 1));
        write(&a, "docs/a.md", b"newer\n");
        let got = restore(&mut a, Some("docs/a.md"), RestoreChoice::KeepBoth).unwrap();
        let RestoreResult::Done { restored, .. } = got else {
            panic!("expected Done, got {got:?}");
        };
        assert_eq!(
            restored,
            [RestoredFile {
                from: "docs/a.md".into(),
                to: "docs/a.restored.md".into(),
            }]
        );
        assert_eq!(
            fs::read(a.root.path().join("docs/a.md")).unwrap(),
            b"newer\n"
        );
    }

    #[test]
    fn keep_both_tracks_a_restored_copy_outside_the_include_list() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"live\n");
        write(&a, "docs/a.md", b"live a\n");
        add(&mut a);
        plant(&a, "CLAUDE.md", b"old\n");

        let got = restore(&mut a, Some("CLAUDE.md"), RestoreChoice::KeepBoth).unwrap();

        let RestoreResult::Done {
            restored, tracked, ..
        } = got
        else {
            panic!("expected Done, got {got:?}");
        };
        assert_eq!(
            restored,
            [RestoredFile {
                from: "CLAUDE.md".into(),
                to: "CLAUDE.restored.md".into(),
            }]
        );
        assert_eq!(tracked, ["CLAUDE.restored.md"]);
        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        let file = repo.project_file().unwrap();
        assert_eq!(file.entries["CLAUDE.restored.md"].state, State::Tracked);
        // The restore ran a cycle, so the copy is already staged.
        assert_eq!(
            repo.git
                .ok(&["show", "HEAD:CLAUDE.restored.md"])
                .unwrap()
                .trim(),
            "old"
        );
        assert!(rels(&a.engine.tracked_files("proj-claude").unwrap())
            .contains(&"CLAUDE.restored.md".to_string()));
    }

    #[test]
    fn keep_both_reports_a_tracking_failure_and_keeps_the_written_copy() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"live\n");
        add(&mut a);
        plant(&a, "CLAUDE.md", b"old\n");
        // An unreadable staging `.dotloreproject` breaks only the tracking step.
        let project = a.home.path().join("repos/proj-claude/.dotloreproject");
        fs::remove_file(&project).unwrap();
        fs::create_dir(&project).unwrap();

        let got = restore(&mut a, Some("CLAUDE.md"), RestoreChoice::KeepBoth).unwrap();

        let RestoreResult::Done {
            restored,
            tracked,
            track_error,
            ..
        } = got
        else {
            panic!("expected Done, got {got:?}");
        };
        assert_eq!(
            restored,
            [RestoredFile {
                from: "CLAUDE.md".into(),
                to: "CLAUDE.restored.md".into(),
            }]
        );
        assert!(tracked.is_empty(), "{tracked:?}");
        assert!(track_error.is_some());
        let root = a.root.path();
        assert_eq!(fs::read(root.join("CLAUDE.restored.md")).unwrap(), b"old\n");
        assert_eq!(fs::read(root.join("CLAUDE.md")).unwrap(), b"live\n");
    }

    #[test]
    fn keep_both_never_tracks_a_sensitive_copy() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "credentials.json", b"live\n");
        add(&mut a);
        plant(&a, "credentials.json", b"old\n");

        let got = restore(&mut a, Some("credentials.json"), RestoreChoice::KeepBoth).unwrap();

        let RestoreResult::Done {
            tracked,
            kept_local,
            track_error,
            ..
        } = got
        else {
            panic!("expected Done, got {got:?}");
        };
        assert!(tracked.is_empty(), "{tracked:?}");
        assert_eq!(kept_local, ["credentials.restored.json"]);
        assert_eq!(track_error, None);
        let root = a.root.path();
        assert_eq!(
            fs::read(root.join("credentials.restored.json")).unwrap(),
            b"old\n"
        );
        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        let entries = repo.project_file().unwrap().tracked();
        assert!(!entries.contains_rel(Path::new("credentials.restored.json")));
    }

    #[test]
    fn keep_both_never_tracks_a_copy_of_an_exact_name_secret() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "auth.json", b"live\n");
        add(&mut a);
        plant(&a, "auth.json", b"old\n");

        let got = restore(&mut a, Some("auth.json"), RestoreChoice::KeepBoth).unwrap();

        let RestoreResult::Done {
            tracked,
            kept_local,
            ..
        } = got
        else {
            panic!("expected Done, got {got:?}");
        };
        assert!(tracked.is_empty(), "{tracked:?}");
        assert_eq!(kept_local, ["auth.restored.json"]);
        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        let entries = repo.project_file().unwrap().tracked();
        assert!(!entries.contains_rel(Path::new("auth.restored.json")));
    }

    #[test]
    fn keep_both_never_tracks_a_copy_the_user_untracked() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"live\n");
        add(&mut a);
        plant(&a, "CLAUDE.md", b"old\n");
        restore(&mut a, Some("CLAUDE.md"), RestoreChoice::KeepBoth).unwrap();
        a.engine
            .untrack_entry("proj-claude", Path::new("CLAUDE.restored.md"))
            .unwrap();
        fs::remove_file(a.root.path().join("CLAUDE.restored.md")).unwrap();

        let got = restore(&mut a, Some("CLAUDE.md"), RestoreChoice::KeepBoth).unwrap();

        let RestoreResult::Done {
            restored,
            tracked,
            kept_local,
            ..
        } = got
        else {
            panic!("expected Done, got {got:?}");
        };
        assert_eq!(restored[0].to, "CLAUDE.restored.md");
        assert!(tracked.is_empty(), "{tracked:?}");
        assert_eq!(kept_local, ["CLAUDE.restored.md"]);
        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        let file = repo.project_file().unwrap();
        assert_eq!(file.entries["CLAUDE.restored.md"].state, State::Removed);
    }

    fn kept_local_after_untrack(untracked: &str, rel: &str) -> (Vec<String>, Vec<String>, State) {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, rel, b"live\n");
        add(&mut a);
        a.engine
            .untrack_entry("proj-claude", Path::new(untracked))
            .unwrap();
        plant(&a, rel, b"old\n");

        let got = restore(&mut a, Some(rel), RestoreChoice::KeepBoth).unwrap();

        let RestoreResult::Done {
            tracked,
            kept_local,
            ..
        } = got
        else {
            panic!("expected Done, got {got:?}");
        };
        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        let state = repo.project_file().unwrap().entries[&format!("{untracked}/")].state;
        (tracked, kept_local, state)
    }

    #[test]
    fn keep_both_never_tracks_a_copy_inside_an_untracked_folder() {
        let (tracked, kept_local, state) = kept_local_after_untrack("docs", "docs/a.md");
        assert!(tracked.is_empty(), "{tracked:?}");
        assert_eq!(kept_local, ["docs/a.restored.md"]);
        assert_eq!(state, State::Removed);
    }

    #[test]
    fn keep_both_never_tracks_a_copy_inside_a_hole_of_a_tracked_folder() {
        let (tracked, kept_local, state) =
            kept_local_after_untrack("docs/private", "docs/private/x.md");
        assert!(tracked.is_empty(), "{tracked:?}");
        assert_eq!(kept_local, ["docs/private/x.restored.md"]);
        assert_eq!(state, State::Removed);
    }

    #[test]
    fn a_restore_without_a_restored_copy_never_reads_the_project_file() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"live\n");
        add(&mut a);
        plant(&a, "CLAUDE.md", b"old\n");
        let project = a.home.path().join("repos/proj-claude/.dotloreproject");
        fs::remove_file(&project).unwrap();
        fs::create_dir(&project).unwrap();

        let got = restore(&mut a, Some("CLAUDE.md"), RestoreChoice::Replace).unwrap();

        let RestoreResult::Done { track_error, .. } = got else {
            panic!("expected Done, got {got:?}");
        };
        assert_eq!(track_error, None);
        assert_eq!(fs::read(a.root.path().join("CLAUDE.md")).unwrap(), b"old\n");
    }

    #[test]
    fn keep_both_under_a_tracked_folder_adds_no_entry() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"live\n");
        add(&mut a);
        plant(&a, "docs/a.md", b"old\n");
        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        let before = repo.project_file().unwrap();

        let got = restore(&mut a, Some("docs/a.md"), RestoreChoice::KeepBoth).unwrap();

        assert!(
            matches!(got, RestoreResult::Done { ref tracked, ref restored, .. }
                if tracked.is_empty() && restored[0].to == "docs/a.restored.md"),
            "{got:?}"
        );
        assert_eq!(repo.project_file().unwrap(), before);
    }

    #[test]
    fn restore_without_a_restored_copy_adds_no_entry() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        plant(&a, "other.md", b"other\n");
        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        let before = repo.project_file().unwrap();

        let got = restore(&mut a, None, RestoreChoice::KeepBoth).unwrap();

        assert!(
            matches!(got, RestoreResult::Done { ref tracked, ref restored, .. }
                if tracked.is_empty() && restored[0].to == "other.md"),
            "{got:?}"
        );
        assert_eq!(repo.project_file().unwrap(), before);
    }

    #[test]
    fn restore_from_trash_refuses_a_removed_project() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        plant(&a, "gone.md", b"gone\n");
        a.engine.remove_root("proj-claude").unwrap();

        let err = restore(&mut a, None, RestoreChoice::Replace).unwrap_err();

        assert!(err.to_string().contains("removed"), "{err:#}");
        assert!(!a.root.path().join("gone.md").exists());
    }

    #[test]
    fn restore_from_trash_refuses_a_missing_root_folder() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        plant(&a, "gone.md", b"gone\n");
        let root = a.root.path().to_path_buf();
        fs::remove_dir_all(&root).unwrap();

        let err = restore(&mut a, None, RestoreChoice::Replace).unwrap_err();

        assert!(err.to_string().contains("missing"), "{err:#}");
        assert!(!root.exists(), "the project folder must not be recreated");
    }

    #[test]
    fn restore_from_trash_refuses_an_initializing_root() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        add(&mut a);
        plant(&a, "gone.md", b"gone\n");
        let mut cfg = Config::load(a.home.path()).unwrap();
        cfg.roots[0].initializing = true;
        cfg.save(a.home.path()).unwrap();

        let err = restore(&mut a, None, RestoreChoice::Replace).unwrap_err();

        assert!(err.to_string().contains("linking"), "{err:#}");
        assert!(!a.root.path().join("gone.md").exists());
    }

    #[test]
    fn restored_file_is_published_on_the_next_cycle() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/a.md", b"a\n");
        add(&mut a);
        plant(&a, "docs/notes.md", b"notes\n");

        restore(&mut a, None, RestoreChoice::Ask).unwrap();
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );

        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        assert_eq!(
            repo.git.ok(&["show", "HEAD:docs/notes.md"]).unwrap().trim(),
            "notes"
        );
        assert_eq!(cloud_of(&a).list_bundles("proj-claude").len(), 2);
    }

    #[test]
    fn restore_types_serialize_for_the_webview() {
        let choice: RestoreChoice = serde_json::from_str(r#""keep_both""#).unwrap();
        assert_eq!(choice, RestoreChoice::KeepBoth);
        assert_eq!(
            serde_json::to_string(&RestoreResult::Existing {
                rels: vec!["a.md".into()]
            })
            .unwrap(),
            r#"{"kind":"existing","rels":["a.md"]}"#
        );
        assert_eq!(
            serde_json::to_string(&RestoreResult::Done {
                restored: vec![RestoredFile {
                    from: "a.md".into(),
                    to: "a.restored.md".into()
                }],
                unchanged: vec![],
                skipped: vec![],
                tracked: vec![],
                kept_local: Vec::new(),
                track_error: None,
            })
            .unwrap(),
            r#"{"kind":"done","restored":[{"from":"a.md","to":"a.restored.md"}],"unchanged":[],"skipped":[],"tracked":[],"kept_local":[],"track_error":null}"#
        );
    }

    // --- history ------------------------------------------------------------

    fn history(dev: &mut Dev, rel: &str) -> Vec<HistoryVersion> {
        dev.engine.file_history("proj-claude", rel).unwrap()
    }

    fn restore_version(
        dev: &mut Dev,
        rel: &str,
        commit: &str,
        choice: RestoreChoice,
    ) -> Result<RestoreResult> {
        dev.engine
            .restore_from_history("proj-claude", rel, commit, choice)
            .map_err(|e| anyhow!("{e:#}"))
    }

    fn done(rel: &str, to: &str) -> RestoreResult {
        RestoreResult::Done {
            restored: vec![RestoredFile {
                from: rel.into(),
                to: to.into(),
            }],
            unchanged: vec![],
            skipped: vec![],
            tracked: vec![],
            kept_local: Vec::new(),
            track_error: None,
        }
    }

    /// A on `docs/x.md` "v1", then the user deletes it and A syncs.
    fn deleted_x(provider: &Path) -> Dev {
        let mut a = device(provider, 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/x.md", b"v1\n");
        add(&mut a);
        fs::remove_file(a.root.path().join("docs/x.md")).unwrap();
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        a
    }

    #[test]
    fn file_history_lists_versions_newest_first_with_device_names() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/x.md", b"v1\n");
        add(&mut a);
        let mut b = device(provider.path(), 'b');
        let b_root = b.root.path().to_path_buf();
        b.engine.link_root("proj-claude", &b_root).unwrap();
        write(&b, "docs/x.md", b"v2\n");
        assert_eq!(
            b.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );
        assert_eq!(
            a.engine.sync_root("proj-claude").unwrap(),
            RootStatus::Synced
        );

        let got = history(&mut a, "docs/x.md");

        let names: Vec<&str> = got.iter().map(|v| v.device_name.as_str()).collect();
        assert_eq!(names, ["Mac b Pro", "Mac a Pro"], "{got:?}");
        assert!(got.iter().all(|v| !v.deleted && v.bytes_len.is_none()));
        assert!(got.iter().all(|v| repo::is_commit_id(&v.commit)));
        assert!(got[0].time >= got[1].time && got[1].time > 0);
        // Untracked or unsafe rels have no history to show.
        assert!(a.engine.file_history("proj-claude", "../x").is_err());
        assert!(a.engine.file_history("nope", "docs/x.md").is_err());
    }

    #[test]
    fn history_deleted_files_lists_a_file_the_user_deleted() {
        let provider = TempDir::new().unwrap();
        let mut a = deleted_x(provider.path());

        let versions = history(&mut a, "docs/x.md");
        let got = a.engine.deleted_files("proj-claude").unwrap();

        assert_eq!(versions.len(), 2, "{versions:?}");
        assert!(versions[0].deleted && !versions[1].deleted);
        assert_eq!(
            got,
            [DeletedFile {
                rel: "docs/x.md".into(),
                commit: versions[0].commit.clone(),
                deleted_at: versions[0].time,
                device_name: "Mac a Pro".into(),
            }]
        );
    }

    #[test]
    fn restore_from_history_writes_a_deleted_file_and_the_next_sync_publishes_it() {
        let provider = TempDir::new().unwrap();
        let mut a = deleted_x(provider.path());
        let versions = history(&mut a, "docs/x.md");
        let bundles = cloud_of(&a).list_bundles("proj-claude").len();

        let got = restore_version(&mut a, "docs/x.md", &versions[1].commit, RestoreChoice::Ask);

        assert_eq!(got.unwrap(), done("docs/x.md", "docs/x.md"));
        assert_eq!(fs::read(a.root.path().join("docs/x.md")).unwrap(), b"v1\n");
        let statuses = a.engine.sync_all().unwrap();
        assert_eq!(statuses, [("proj-claude".into(), RootStatus::Synced)]);
        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        assert_eq!(
            repo.git.ok(&["show", "refs/heads/main:docs/x.md"]).unwrap(),
            "v1"
        );
        assert_eq!(cloud_of(&a).list_bundles("proj-claude").len(), bundles + 1);
        assert!(a.engine.deleted_files("proj-claude").unwrap().is_empty());
    }

    #[test]
    fn restore_from_history_ask_replace_and_keep_both() {
        let provider = TempDir::new().unwrap();
        let mut a = device(provider.path(), 'a');
        write(&a, "CLAUDE.md", b"one\n");
        write(&a, "docs/x.md", b"v1\n");
        add(&mut a);
        write(&a, "docs/x.md", b"v2\n");
        a.engine.sync_root("proj-claude").unwrap();
        let versions = history(&mut a, "docs/x.md");
        let v1 = versions[1].commit.clone();
        let live = a.root.path().join("docs/x.md");

        // Ask: the live file differs, nothing is written.
        let got = restore_version(&mut a, "docs/x.md", &v1, RestoreChoice::Ask).unwrap();
        assert_eq!(
            got,
            RestoreResult::Existing {
                rels: vec!["docs/x.md".into()]
            }
        );
        assert_eq!(fs::read(&live).unwrap(), b"v2\n");
        assert!(trash_files(&a).is_empty());

        // Replace: the live file goes to the trash first.
        let got = restore_version(&mut a, "docs/x.md", &v1, RestoreChoice::Replace).unwrap();
        assert_eq!(got, done("docs/x.md", "docs/x.md"));
        assert_eq!(fs::read(&live).unwrap(), b"v1\n");
        let kept = trash_files(&a);
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert!(kept[0].ends_with("/docs/x.md"), "{kept:?}");
        assert_eq!(
            fs::read(a.home.path().join("trash").join(&kept[0])).unwrap(),
            b"v2\n"
        );
        assert!(a.engine.trash_written.load(Ordering::Relaxed));

        // Keep both: the live file stays, a sibling gets the old bytes.
        write(&a, "docs/x.md", b"v3\n");
        let got = restore_version(&mut a, "docs/x.md", &v1, RestoreChoice::KeepBoth).unwrap();
        assert_eq!(got, done("docs/x.md", "docs/x.restored.md"));
        assert_eq!(fs::read(&live).unwrap(), b"v3\n");
        assert_eq!(
            fs::read(a.root.path().join("docs/x.restored.md")).unwrap(),
            b"v1\n"
        );
    }

    #[test]
    fn restore_from_history_refuses_bad_commits_rels_and_deleted_versions() {
        let provider = TempDir::new().unwrap();
        let mut a = deleted_x(provider.path());
        write(&a, "README.md", b"readme\n");
        let versions = history(&mut a, "docs/x.md");
        let v1 = versions[1].commit.clone();
        let repo = a
            .engine
            .repo_for(&a.engine.root_cfg("proj-claude").unwrap())
            .unwrap();
        let tree = repo.git.ok(&["rev-parse", "HEAD^{tree}"]).unwrap();
        let foreign = repo
            .git
            .ok(&["commit-tree", "-m", "foreign", &tree])
            .unwrap();

        let refused = |a: &mut Dev, rel: &str, commit: &str, want: &str| {
            let err = restore_version(a, rel, commit, RestoreChoice::Replace).unwrap_err();
            assert!(err.to_string().contains(want), "{rel} {commit}: {err:#}");
        };
        refused(&mut a, "docs/x.md", "HEAD", "commit");
        refused(&mut a, "docs/x.md", &v1[..8], "commit");
        refused(&mut a, "docs/x.md", &"z".repeat(40), "commit");
        refused(&mut a, "docs/x.md", &"0".repeat(40), "history");
        refused(&mut a, "docs/x.md", &foreign, "history");
        refused(&mut a, "README.md", &v1, "not tracked");
        refused(&mut a, "../x.md", &v1, "unsafe");
        refused(&mut a, "/etc/hosts", &v1, "unsafe");
        refused(&mut a, "docs/x.md", &versions[0].commit, "deleted");

        assert!(!a.root.path().join("docs/x.md").exists());
        assert!(!a.root.path().join("x.md").exists());
        assert!(trash_files(&a).iter().all(|f| !f.ends_with("README.md")));
    }

    #[test]
    fn restore_from_history_refuses_a_removed_project() {
        let provider = TempDir::new().unwrap();
        let mut a = deleted_x(provider.path());
        let v1 = history(&mut a, "docs/x.md")[1].commit.clone();
        a.engine.remove_root("proj-claude").unwrap();

        let err = restore_version(&mut a, "docs/x.md", &v1, RestoreChoice::Replace).unwrap_err();

        assert!(err.to_string().contains("removed"), "{err:#}");
        assert!(!a.root.path().join("docs/x.md").exists());
    }

    #[test]
    fn read_history_file_respects_the_cap_and_refuses_a_deleted_version() {
        let provider = TempDir::new().unwrap();
        let mut a = deleted_x(provider.path());
        let versions = history(&mut a, "docs/x.md");
        let v1 = versions[1].commit.clone();

        let read = |a: &mut Dev, commit: &str, cap: u64| {
            a.engine
                .read_history_file("proj-claude", "docs/x.md", commit, cap)
        };
        assert_eq!(
            read(&mut a, &v1, 1024).unwrap(),
            HistoryFile {
                bytes_len: 3,
                bytes: Some(b"v1\n".to_vec()),
            }
        );
        assert_eq!(
            read(&mut a, &v1, 2).unwrap(),
            HistoryFile {
                bytes_len: 3,
                bytes: None,
            }
        );
        let err = read(&mut a, &versions[0].commit, 1024).unwrap_err();
        assert!(format!("{err:#}").contains("deleted"), "{err:#}");
        assert!(read(&mut a, &"0".repeat(40), 1024).is_err());
        assert!(a
            .engine
            .read_history_file("proj-claude", "../x", &v1, 1024)
            .is_err());
    }
}
