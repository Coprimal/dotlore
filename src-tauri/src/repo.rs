//! The per-slug staging git repository.
//!
//! One [`Repo`] owns `<home>/repos/<slug>`: a private git repo whose worktree
//! is a filtered copy of the tracked root. It mirrors and commits the root,
//! fetches other devices' bundles out of the provider folder, merges them, and
//! publishes its own bundle back.
//!
//! Nothing here writes to the live root directly. Every change that reaches a
//! real file goes through a [`Transaction`]: a detached worktree under
//! `<home>/tmp/` plus a fsynced journal at `.git/dotlore-apply.json`, so a
//! crash at any point resumes instead of re-mirroring a half-applied root onto
//! a merged head.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::cloud::{self, valid_device, Cloud, Listing, StubRequest};
use crate::crypt;
use crate::git::Git;
use crate::mirror::{self, FileState, Snapshot, Status};
use crate::portable::Excluded;
use crate::project::{self, EntryList, Limits, ProjectFile, SensitiveMatcher};

/// Journal format; a file written by a newer build is refused, not guessed at.
const JOURNAL_VERSION: u32 = 1;

/// How often a concurrent root edit may restart guarded apply before the cycle
/// gives up and returns the unapplied paths (the journal survives, so the next
/// cycle picks the work up again).
const MAX_RECONCILE: u32 = 3;

/// The empty folder, inside the staging `.git`, that `core.hooksPath` names
/// on Windows: no hook ever runs, not even one an NTFS alias of `.git` in a
/// peer's tree could plant in `.git/hooks`.
#[cfg(windows)]
const NO_HOOKS_DIR: &str = "dotlore-no-hooks";

/// Pathspecs per `git add` invocation, to stay well inside the argv limit.
const ADD_CHUNK: usize = 256;

/// `crate::conflict::resolve_index`, passed in rather than called directly.
///
/// A merge that leaves an unmerged index has to be resolved by the conflict
/// policy. Passing the function keeps that dependency visible in the signature
/// of [`Repo::begin_tx`] / [`Repo::pending_tx`] instead of hidden in a default
/// a caller can silently forget, and it is the seam the unit tests below hang
/// `no_resolver` on to assert that nothing they exercise ever reaches an
/// unmerged index.
pub type IndexResolver = fn(&Git, &str, &str, &str, Winner) -> Result<Vec<PathBuf>>;

/// [`Repo::publish`] refused: encryption is on, yet `main`'s tip holds a
/// tracked Secret path whose blob is not an envelope. Find it with
/// `downcast_ref::<PlaintextRefused>()`. Not [`cloud::CloudRefused`], which
/// callers treat as a silent wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaintextRefused {
    pub paths: Vec<PathBuf>,
}

impl std::fmt::Display for PlaintextRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<_> = self
            .paths
            .iter()
            .map(|p| crate::portable::git_rel(p))
            .collect();
        write!(
            f,
            "refusing to publish unencrypted sensitive files: {}",
            names.join(", ")
        )
    }
}

impl std::error::Error for PlaintextRefused {}

/// Windows and macOS: [`Repo::merge_remote`] could not merge `device`'s head here at
/// all: git stopped before recording a merge (no `MERGE_HEAD`) and left the
/// index at `HEAD`, e.g. on a conflicted name it cannot write on NTFS
/// (`docs/a:b\c.md`). Nothing of that head was merged; the engine holds
/// that peer's bundle and tries it again in the next cycle. Find it with
/// `downcast_ref::<MergeAborted>()`.
#[cfg(any(windows, target_os = "macos"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeAborted {
    pub device: String,
    /// git's first stderr line, without its `error: ` prefix.
    pub detail: String,
}

#[cfg(any(windows, target_os = "macos"))]
impl std::fmt::Display for MergeAborted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "git cannot merge the head of {} here: {}",
            self.device, self.detail
        )
    }
}

#[cfg(any(windows, target_os = "macos"))]
impl std::error::Error for MergeAborted {}

/// The held ledger, `<staging>/.git/dotlore-held.json`: local, never in a
/// git tree or the cloud, dropped with the staging repo by a wipe and
/// archived with it on a rejoin.
const HELD_FILE: &str = "dotlore-held.json";

/// The per-provider delivery state, `<staging>/.git/dotlore-state.json`.
const STATE_FILE: &str = "dotlore-state.json";

/// Held-ledger format; a file written by a newer build is refused.
const HELD_VERSION: u32 = 1;

/// Sibling id8 when the device behind an incoming held change is unknown.
const UNKNOWN_ID8: &str = "00000000";

/// One held path: an incoming change this Mac could not apply because an
/// envelope on either side of it cannot be opened (no identity loaded, or
/// sealed to another key). The live file is left alone until
/// [`Repo::apply_held`] settles the entry.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct HeldEntry {
    /// The git blob id the merged target holds at the path; `None` when the
    /// incoming change deletes it. The only field a re-hold updates.
    pub incoming: Option<String>,
    /// The blob id the pre-merge head held when the path was first held;
    /// `None` when it had none.
    pub previous: Option<String>,
    /// `mirror::sha_hex` of the live file when the path was first held;
    /// `None` when the live file was absent. A live file macOS had evicted
    /// to iCloud then reads as its `previous` plaintext's hash when the
    /// codec can tell it (it comes back with those bytes), else `None` with
    /// [`HeldEntry::evicted`] set.
    pub live: Option<String>,
    /// The live file was evicted to iCloud when the path was held and its
    /// plaintext hash could not be told. Once it comes back it is left
    /// alone, never captured as an edit, until [`Repo::apply_held`] compares
    /// it with the `previous` plaintext.
    #[serde(default)]
    pub evicted: bool,
    /// The user's edit of the held file was captured, and the incoming
    /// envelope committed beside it as a conflict sibling. Nothing is left
    /// to apply; [`Repo::apply_held`] just drops the entry.
    #[serde(default)]
    pub superseded: bool,
    /// The id8 of the device whose commit last changed the path in the
    /// target, for the sibling's name.
    #[serde(default)]
    pub from: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct HeldFile {
    version: u32,
    #[serde(default)]
    entries: BTreeMap<String, HeldEntry>,
}

/// What [`Repo::apply_held`] did with the ledger.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HeldOutcome {
    /// Held paths whose incoming version is now live: written (the old live
    /// file kept in the trash) or found already there.
    pub applied: Vec<PathBuf>,
    /// Held paths whose live file changed since the hold: kept, captured,
    /// and the incoming envelope committed beside it as a sibling.
    pub kept: Vec<PathBuf>,
    /// Paths still held, each with the reason (locked, another key, ...).
    pub waiting: Vec<(PathBuf, String)>,
    /// Whether a `local <id8>` commit was made.
    pub committed: bool,
}

/// What [`Repo::expected_bytes`] found.
#[derive(Debug, Default)]
pub struct Expected {
    /// The plaintext each path is expected to hold live; `None` = absent.
    pub snap: Snapshot,
    /// Paths whose pinned blob is an envelope this Mac cannot open (locked,
    /// or another key). They are held, never an error, and not in `snap`.
    pub held: Vec<PathBuf>,
}

/// Which side of a conflicted merge keeps the live file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Winner {
    /// The newer commit, tie broken by hash: the cross-device policy, which
    /// both devices must compute identically over the same two commits.
    Newer,
    /// Always the merged-in side. Only for a merge one device makes alone.
    Theirs,
}

/// Whether a fetch pass includes this device's own bundles. Recovery does;
/// a normal cycle has no use for its own history.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FetchMode {
    Normal,
    Recovery,
}

/// What merging one remote head did to the transaction worktree.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum MergeOutcome {
    AlreadyMerged,
    FastForward,
    /// Two diverged heads with identical trees and no differing user events
    /// ([`histories_differ`]); this device took theirs because their commit
    /// hash sorts first. No merge commit is minted and no bundle is needed —
    /// the adopted commit is already in the cloud.
    Adopted,
    Clean,
    /// Merged after the conflict policy resolved the index; the paths are the
    /// live files that gained a `.conflict-` sibling.
    Resolved(Vec<PathBuf>),
}

/// Where a journalled transaction had got to.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// Worktree created, target not computed yet. `main` is untouched, so the
    /// merges can simply be redone.
    Preparing,
    /// Target pinned; paths are being written to the live root one at a time.
    Applying,
    /// A root file changed under us; the merge is being rebuilt from a
    /// baseline that preserves the original branch relationship.
    Reconciling,
    /// Every path is applied and acknowledged; `main` may advance.
    Finalizing,
}

/// What [`Transaction::resume`] did with a journal found at startup.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ResumeOutcome {
    /// Phase `Preparing`: nothing was ever applied and `main` never moved. The
    /// worktree is back at its start commit; redo the merges on this same
    /// transaction and carry on as usual.
    Restart,
    /// Apply and finalization completed; `main` is at the target and the
    /// journal is gone. The caller should publish.
    Finished,
    /// Some paths could not be applied yet (drift, a symlink, an unreadable
    /// source). The journal is intact for the next cycle.
    Pending(Vec<PathBuf>),
}

/// One capture of a path in the staging history: a commit made by a user's
/// edit (`local <id8>`) or a conflict resolution (`resolve <path>`).
///
/// Every string comes from a commit some device wrote, so it is display data
/// only and never interpreted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathEvent {
    pub commit: String,
    /// Committer time, seconds since the epoch.
    pub time: i64,
    /// The full device id from a `<id>@dotlore` author email.
    pub device_id: Option<String>,
    pub author: String,
    pub subject: String,
    /// `(blob id, executable)` the commit left at the path; `None` when it
    /// deleted the path.
    pub blob: Option<(String, bool)>,
}

/// Subjects of the commits that record a user's action. Synthetic commits
/// (`reconcile baseline`, `empty baseline`, merges) only record a device
/// catching up.
const EVENT_SUBJECTS: [&str; 2] = ["local ", "resolve "];

/// `git log` header per commit, after a record marker no format field
/// produces on its own: `%x1e` then fields split by `%x1f`.
const EVENT_FORMAT: &str = "--format=%x1e%H%x1f%ct%x1f%ae%x1f%an%x1f%s";

/// A staging repo for one tracked root.
///
/// `home` and `device_name` are private: they are needed to place temporary
/// files and to build the transaction worktree's [`Git`], and keeping them
/// private forces construction through [`Repo::init`] / [`Repo::open`].
pub struct Repo {
    pub slug: String,
    pub root: PathBuf,
    pub staging: PathBuf,
    pub git: Git,
    pub my_id: String,
    home: PathBuf,
    device_name: String,
    /// Per-sync file/folder ceilings. Engine overwrites from config.
    pub limits: Limits,
    /// Sensitive patterns for the [`mirror::ReincludeGuard`]. Engine
    /// overwrites from config.
    pub sensitive: Arc<SensitiveMatcher>,
    /// Set when [`Repo::commit_local`] on this handle kept a copy of a
    /// deleted file in the trash. See [`Repo::wrote_trash`].
    wrote_trash: AtomicBool,
    /// Seals Secret files into staging and opens envelopes on their way
    /// out; every [`Transaction`] gets a clone (see [`Repo::set_codec`]).
    /// `None` is the plain behaviour.
    codec: Option<mirror::Codec>,
}

impl Repo {
    /// Create `<home>/repos/<slug>` as a git repo on `main`.
    ///
    /// Does not write `.dotloreignore`; the engine owns that file.
    pub fn init(
        home: &Path,
        slug: &str,
        root: &Path,
        device_name: &str,
        device_id: &str,
    ) -> Result<Repo> {
        let r = Repo::at(home, slug, root, device_name, device_id)?;
        fs::create_dir_all(&r.staging)?;
        if !r.staging.join(".git").exists() {
            r.git.ok(&["init", "-b", "main"])?;
        }
        // Everything a user's global config could otherwise decide for us.
        // `Git::command` already keeps that config out; these are the repo's
        // own answers, so a future reader of the repo sees them too.
        for (k, v) in [
            ("core.autocrlf", "false"),
            ("merge.conflictstyle", "merge"),
            ("gc.auto", "0"),
            ("commit.gpgsign", "false"),
            // A peer's mode-120000 blob checks out as a plain file, never a
            // symlink a capture could write or delete through.
            ("core.symlinks", "false"),
        ] {
            r.git.ok(&["config", k, v])?;
        }
        #[cfg(windows)]
        r.windows_setup()?;
        r.ensure_attributes()?;
        Ok(r)
    }

    /// Windows: the repo-level settings every worktree of this staging repo
    /// runs under, each written only where it differs (so the config bytes
    /// stay put), and the main worktree's sparse-checkout file when it is
    /// missing. [`Repo::init`] and [`Repo::open`] both call it.
    ///
    /// NTFS has no exec bit and symlinks need a privilege; deep project paths
    /// pass `MAX_PATH`. `core.protectNTFS=false` lets the index hold peer
    /// names NTFS cannot (`docs\x.md`, `a*b.md`, `GIT~1/…`); it is only ever
    /// on together with the sparse exclusion ([`refresh_sparse`]) that keeps
    /// them out of every worktree, and it is written last. Verified against
    /// git 2.54: by default git takes an excluded name back as soon as a file
    /// answers to it, and on NTFS one does (`docs\x.md` opens `docs/x.md`,
    /// `.git./config` opens `.git/config`), so the next `reset --hard` would
    /// write the peer's bytes over that file;
    /// `sparse.expectFilesOutsideOfPatterns` stops that. An empty private
    /// `core.hooksPath` and `core.fsmonitor=false` are defence in depth: no
    /// hook or monitor runs even if something did reach `.git`.
    #[cfg(windows)]
    fn windows_setup(&self) -> Result<()> {
        let dot_git = self.staging.join(".git");
        // Absolute: a relative hooks path resolves inside each worktree,
        // where a tree could provide it.
        let hooks = dot_git.join(NO_HOOKS_DIR);
        fs::create_dir_all(&hooks)?;
        let hooks = hooks
            .to_str()
            .ok_or_else(|| anyhow!("non-utf8 staging path {}", hooks.display()))?;
        if !dot_git.join("info").join("sparse-checkout").is_file() {
            refresh_sparse(&self.git, &["HEAD"])?;
        }
        let listed = self.git.run(&["config", "--local", "-z", "--list"])?;
        // `key\nvalue\0`, keys lower-cased; the last value is the one git uses.
        let mut have = std::collections::HashMap::new();
        if listed.status.success() {
            for rec in listed.stdout.split(|b| *b == 0) {
                let rec = String::from_utf8_lossy(rec);
                if let Some((k, v)) = rec.split_once('\n') {
                    have.insert(k.to_string(), v.to_string());
                }
            }
        }
        for (k, v) in [
            ("core.filemode", "false"),
            ("core.symlinks", "false"),
            ("core.longpaths", "true"),
            ("core.sparseCheckout", "true"),
            ("core.sparseCheckoutCone", "false"),
            ("sparse.expectFilesOutsideOfPatterns", "true"),
            ("core.fsmonitor", "false"),
            ("core.hooksPath", hooks),
            ("core.protectNTFS", "false"),
        ] {
            if have.get(&k.to_ascii_lowercase()).map(String::as_str) != Some(v) {
                self.git.ok(&["config", k, v])?;
            }
        }
        Ok(())
    }

    /// Write `.git/info/attributes` unless it is already there.
    ///
    /// A `.gitattributes` mirrored in from the tracked root is a *user* file:
    /// it governs their project, never our staging copy. Left to act,
    /// `* text=auto` makes `git add` normalise CRLF on check-in, so the
    /// publishing device keeps its CRLF bytes (its next mirror re-normalises
    /// to the same blob, so no diff and no commit) while every linking device
    /// writes LF into its live root — a permanent byte divergence between two
    /// roots, and a silent rewrite of line endings in a live file.
    /// `info/attributes` outranks every in-tree `.gitattributes` and lives in
    /// the common dir, so the transaction worktrees are covered too.
    /// Deliberately not `* binary`: that implies `-merge`, which turns every
    /// non-overlapping concurrent edit into a `UU` conflict.
    ///
    /// [`Repo::open`] calls it too — that is the path every ordinary cycle
    /// takes — so a staging repo created by an older build, or one whose
    /// `.git/info` an external `git gc` or a manual cleanup removed, is
    /// repaired instead of carrying the hazard forever.
    fn ensure_attributes(&self) -> Result<()> {
        let info = self.staging.join(".git").join("info");
        let attrs = info.join("attributes");
        if attrs.is_file() {
            return Ok(());
        }
        fs::create_dir_all(&info)?;
        fs::write(attrs, "* -text -ident -filter -working-tree-encoding\n")?;
        Ok(())
    }

    /// Open an existing staging repo; an error when it has no `.git`.
    pub fn open(
        home: &Path,
        slug: &str,
        root: &Path,
        device_name: &str,
        device_id: &str,
    ) -> Result<Repo> {
        let r = Repo::at(home, slug, root, device_name, device_id)?;
        if !r.staging.join(".git").exists() {
            bail!("no staging repo at {}", r.staging.display());
        }
        #[cfg(windows)]
        r.windows_setup()?;
        r.ensure_attributes()?;
        Ok(r)
    }

    fn at(
        home: &Path,
        slug: &str,
        root: &Path,
        device_name: &str,
        device_id: &str,
    ) -> Result<Repo> {
        if !valid_slug(slug) {
            bail!("invalid slug {slug:?}");
        }
        if !valid_device(device_id) {
            bail!("invalid device id {device_id:?}");
        }
        let staging = home.join("repos").join(slug);
        Ok(Repo {
            slug: slug.to_string(),
            root: root.to_path_buf(),
            staging: staging.clone(),
            git: Git::new(staging, device_name, device_id),
            my_id: device_id.to_string(),
            home: home.to_path_buf(),
            device_name: device_name.to_string(),
            limits: Limits::default(),
            sensitive: Arc::new(SensitiveMatcher::default_secret()),
            wrote_trash: AtomicBool::new(false),
            codec: None,
        })
    }

    /// The codec this repo and every transaction begun or resumed from it
    /// seal and open through. Build it over this repo's `staging` (never a
    /// transaction worktree) once and clone it: clones share its cache.
    pub fn set_codec(&mut self, codec: mirror::Codec) {
        self.codec = Some(codec);
    }

    /// The codec set by [`Repo::set_codec`], if any.
    pub(crate) fn codec(&self) -> Option<&mirror::Codec> {
        self.codec.as_ref()
    }

    /// Whether a [`Repo::commit_local`] on this handle kept a copy of a
    /// deleted file in the trash, including one whose commit then failed.
    pub fn wrote_trash(&self) -> bool {
        self.wrote_trash.load(Ordering::Relaxed)
    }

    pub fn has_main(&self) -> bool {
        self.git.rev("refs/heads/main").is_some()
    }

    /// Short device id — the only device token that appears in file names.
    pub fn id8(&self) -> &str {
        short8(&self.my_id)
    }

    /// The committed `.dotloreproject`, or an empty include-list when absent.
    pub fn project_file(&self) -> Result<ProjectFile> {
        project::read(&self.staging)
    }

    /// The committed never-list followed by the committed per-project list.
    pub fn ignore_text(&self, _home_dir: &Path) -> String {
        join_ignore(&self.never_ignore_text(), &self.project_ignore_text())
    }

    /// The committed `.dotloreignore`, or the default never-list when absent
    /// (a linked root whose history has not arrived yet).
    pub fn never_ignore_text(&self) -> String {
        fs::read_to_string(self.staging.join(crate::project::IGNORE_FILE))
            .unwrap_or_else(|_| project::DEFAULT_NEVER_IGNORE.to_string())
    }

    /// The committed `.dotloreignore-project`, or empty when absent.
    pub fn project_ignore_text(&self) -> String {
        fs::read_to_string(self.staging.join(project::PROJECT_IGNORE_FILE)).unwrap_or_default()
    }

    /// The capture guard for this root: `NEVER_FLOOR` whatever the committed
    /// never-list says, plus the project list's `!` re-includes. Always
    /// `Some`, since the floor applies to every root.
    pub fn reinclude_guard(&self) -> Result<Option<mirror::ReincludeGuard>> {
        Ok(Some(mirror::ReincludeGuard::new(
            &self.root,
            &self.never_ignore_text(),
            Arc::clone(&self.sensitive),
        )?))
    }

    /// Mirror the root into staging and commit whatever changed.
    ///
    /// Returns whether a commit was made. `allow_empty_first` mints an empty
    /// commit when `main` does not exist yet, so an Add on an empty root still
    /// has a head to publish.
    pub fn commit_local(
        &self,
        allow_empty_first: bool,
        home_dir: &Path,
    ) -> Result<(bool, mirror::MirrorReport)> {
        let report = self.mirror_pass(home_dir)?;
        let committed = self.stage_and_commit(allow_empty_first, &report)?;
        Ok((committed, report))
    }

    /// The live → staging copy of [`Repo::commit_local`], alone. Runs no
    /// git, so an idle poll can call it before deciding to skip.
    pub fn mirror_pass(&self, home_dir: &Path) -> Result<mirror::MirrorReport> {
        self.mirror_pass_with(home_dir, None)
    }

    /// [`Repo::mirror_pass`] that skips reading files `cache` saw unchanged
    /// (see [`mirror::root_to_staging_cached`]). Writes the same.
    pub fn mirror_pass_cached(
        &self,
        home_dir: &Path,
        cache: &mut mirror::StatCache,
    ) -> Result<mirror::MirrorReport> {
        self.mirror_pass_with(home_dir, Some(cache))
    }

    fn mirror_pass_with(
        &self,
        home_dir: &Path,
        cache: Option<&mut mirror::StatCache>,
    ) -> Result<mirror::MirrorReport> {
        let entries = project::read(&self.staging)?.tracked();
        let ignore = self.ignore_text(home_dir);
        let guard = self.reinclude_guard()?;
        // Held paths keep their staged incoming blob (see `Repo::held`).
        let held = self.held()?;
        match cache {
            Some(cache) => mirror::root_to_staging_codec_cached(
                &self.root,
                &self.staging,
                &entries,
                &ignore,
                self.limits,
                guard.as_ref(),
                cache,
                self.codec.as_ref(),
                &held,
            ),
            None => mirror::root_to_staging_codec(
                &self.root,
                &self.staging,
                &entries,
                &ignore,
                self.limits,
                guard.as_ref(),
                self.codec.as_ref(),
                &held,
            ),
        }
    }

    /// Ask iCloud to bring back the evicted live file `rel`. Best effort; an
    /// unsafe `rel` maps to no live path and is not asked for.
    pub fn request_download(&self, rel: &Path) {
        if let Ok(live) = self.live_path(rel) {
            cloud::download_stub(&live);
        }
    }

    /// The rest of [`Repo::commit_local`] after `_report`'s mirror pass:
    /// stage the worktree, keep local deletions in the trash, and commit.
    /// Returns whether a commit was made.
    pub fn stage_and_commit(
        &self,
        allow_empty_first: bool,
        _report: &mirror::MirrorReport,
    ) -> Result<bool> {
        // Windows and macOS: a live file at a name this computer cannot hold is never
        // staged ([`Repo::cannot_exist`] reports it).
        let unheld = excluded_here(&self.git, &[])?;
        #[cfg(target_os = "macos")]
        skip_unheld(&self.git, &unheld)?;
        unstage_overwritten_links(&self.git, &self.staging, &[])?;
        stage_worktree(&self.git, &self.staging, &unheld)?;
        // A held file the user edited is committed with the incoming
        // envelope beside it, in this same commit (see `supersede_held`).
        let superseded = self.supersede_held()?;
        // Before the commit, and an error stops it (see
        // `trash_local_deletions`). On an unborn HEAD nothing was captured
        // yet, so nothing can have been deleted.
        if self.git.rev("HEAD").is_some() {
            let kept = self.trash_local_deletions(&self.git, "HEAD");
            // Before `?`: a pass that fails part-way may have kept copies.
            if !matches!(kept, Ok(false)) {
                self.wrote_trash.store(true, Ordering::Relaxed);
            }
            kept?;
        }

        let msg = format!("local {}", self.id8());
        // `--quiet` exits 1 when the index differs from HEAD; on an unborn
        // HEAD it compares against the empty tree, which is what we want.
        let staged = !self
            .git
            .run(&["diff", "--cached", "--quiet"])?
            .status
            .success();
        let committed = if staged {
            self.git.ok(&["commit", "-m", &msg])?;
            true
        } else if allow_empty_first && !self.has_main() {
            self.git.ok(&["commit", "--allow-empty", "-m", &msg])?;
            true
        } else {
            false
        };
        // After the commit, and whether or not this pass committed: a crash
        // before this save redoes the same sibling (same name, same bytes)
        // next time, which stages nothing new and must still be recorded.
        if let Some(ledger) = superseded {
            self.save_held(&ledger)?;
        }
        Ok(committed)
    }

    /// Keep the `against` bytes of every file the user deleted from the live
    /// root in the trash, before that deletion is committed.
    ///
    /// The deletions are the ones staged in `git`'s index against `against`
    /// (staging for [`Repo::commit_local`], the transaction worktree for a
    /// reconcile capture). Staging-private names and conflict siblings are
    /// skipped, and so is every path whose live file is not really gone: a
    /// staged deletion from an ignore pattern, the reinclude guard, a
    /// sensitive pattern or a size limit leaves the live file in place, and a
    /// symlink anywhere on the live path means the root is not ours to judge
    /// there. That check is metadata only; no live byte is read.
    ///
    /// One pass folder per call. Must run before the commit, so a crash
    /// leaves a duplicate copy, never a loss. Fails closed: a copy that cannot
    /// be written is an error, the caller does not commit, and the deletion
    /// is retried on the next cycle.
    ///
    /// An envelope is kept as its plaintext when the codec opens it, and as
    /// is otherwise (locked, another key, damaged): the copy never blocks.
    ///
    /// Returns whether any copy was written.
    pub fn trash_local_deletions(&self, git: &Git, against: &str) -> Result<bool> {
        let o = git.run(&[
            "diff",
            "--cached",
            "--name-only",
            "-z",
            "--no-renames",
            "--diff-filter=D",
            "--end-of-options",
            against,
        ])?;
        if !o.status.success() {
            bail!(
                "git diff --cached {against} failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
        let mut gone = Vec::new();
        for path in o.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()) {
            let Some(rel) = usable_entry(path) else {
                continue;
            };
            let Ok(live) = self.live_path(&rel) else {
                continue;
            };
            if live_absent(&self.root, &live) {
                gone.push(rel);
            }
        }
        if gone.is_empty() {
            return Ok(false);
        }
        let trash = trash_dir(&self.home, &self.slug, SystemTime::now());
        let mut wrote = false;
        for (rel, old) in self.staged_bytes(Some(against), &gone)? {
            if let Some(mut old) = old {
                if let Some(codec) = self
                    .codec
                    .as_ref()
                    .filter(|_| crypt::is_envelope(&old.bytes))
                {
                    if let Ok(Some(plain)) = codec.open(&rel, &old.bytes) {
                        old.bytes = plain;
                    }
                }
                mirror::keep_in_trash(&trash, &rel, &old)?;
                wrote = true;
            }
        }
        Ok(wrote)
    }

    // --- bundle delivery --------------------------------------------------

    /// Fetch every not-yet-consumed bundle into
    /// `refs/remotes/<provider-key>/<device-id>/main`.
    ///
    /// Passes repeat until one fetches nothing: a device's bundle can need a
    /// prerequisite that only another device's later bundle carries. Within a
    /// pass a device's chain stops at its first unreadable bundle, leaving
    /// `consumed` where it was so the next cycle retries from there (an iCloud
    /// stub that materialises later must not be skipped over).
    ///
    /// Returns the device ids that have a remote ref afterwards.
    pub fn fetch_bundles(&self, cloud: &Cloud, mode: FetchMode) -> Result<Vec<String>> {
        let key = provider_key(cloud);
        let mut state = self.load_state()?;
        // Read without `provider_slot`, as `consumed_covers` does: a slot of
        // another path only fails once a bundle is there to fetch.
        let no_consumed = BTreeMap::new();
        let consumed = match state.providers.get(&key) {
            Some(slot) if slot.path == cloud.base => &slot.consumed,
            _ => &no_consumed,
        };
        // Only the stubs this fetch would take once they materialise.
        let request = StubRequest::Unconsumed {
            skip: (mode == FetchMode::Normal).then_some(self.my_id.as_str()),
            consumed,
        };
        let mut by_device: BTreeMap<String, Vec<(u64, PathBuf)>> = BTreeMap::new();
        for b in cloud.list_bundles_requesting(&self.slug, request) {
            if !valid_device(&b.device) {
                continue;
            }
            if mode == FetchMode::Normal && b.device == self.my_id {
                continue;
            }
            by_device.entry(b.device).or_default().push((b.seq, b.path));
        }
        for list in by_device.values_mut() {
            list.sort_by_key(|(seq, _)| *seq);
        }

        let regular_file = |p: &str| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file());
        loop {
            let mut fetched_any = false;
            for (device, list) in &by_device {
                let refspec = format!("+main:{}", remote_ref(&key, device));
                for (seq, path) in list {
                    let consumed = provider_slot(&mut state, &key, &cloud.base)?
                        .consumed
                        .get(device)
                        .copied()
                        .unwrap_or(0);
                    if *seq <= consumed {
                        continue;
                    }
                    // Git takes no `\\?\` path argument (it reads one as
                    // an ssh host), whatever form the cloud base came in.
                    let path = crate::portable::plain(path);
                    let Some(path) = path.to_str() else { break };
                    // Listed as a regular file, but the cloud folder can swap
                    // it since: still one (no symlink, no FIFO) right before
                    // git opens it, or the chain stops here as for a stub.
                    if !regular_file(path)
                        || !self.git.run(&["bundle", "verify", path])?.status.success()
                    {
                        break;
                    }
                    if !regular_file(path)
                        || !self.git.run(&["fetch", path, &refspec])?.status.success()
                    {
                        break;
                    }
                    provider_slot(&mut state, &key, &cloud.base)?
                        .consumed
                        .insert(device.clone(), *seq);
                    self.save_state(&state)?;
                    fetched_any = true;
                }
            }
            if !fetched_any {
                break;
            }
        }

        // Every device with a remote ref, not just the ones seen in this
        // listing: a device whose bundles are all dataless stubs right now
        // still has a head this cycle may need to merge.
        let prefix = format!("refs/remotes/{key}/");
        let refs = self
            .git
            .ok(&["for-each-ref", "--format=%(refname)", &prefix])?;
        let mut devices: Vec<String> = refs
            .lines()
            .filter_map(|r| r.strip_prefix(&prefix)?.strip_suffix("/main"))
            .filter(|d| valid_device(d) && (mode == FetchMode::Recovery || *d != self.my_id))
            .map(str::to_string)
            .collect();
        devices.sort();
        devices.dedup();
        Ok(devices)
    }

    /// Whether a bundle still in the cloud carries `commit`: one of ours, or
    /// one from a device whose fetched head contains it.
    fn cloud_carries(&self, cloud: &Cloud, key: &str, commit: &str) -> Result<bool> {
        #[cfg(feature = "bench-counters")]
        eprintln!("dotlore-bench: has_bundles {}", self.slug);
        if cloud.has_bundles(&self.slug, &self.my_id)? {
            return Ok(true);
        }
        let prefix = format!("refs/remotes/{key}/");
        let refs = self
            .git
            .ok(&["for-each-ref", "--format=%(refname) %(objectname)", &prefix])?;
        for (r, head) in refs.lines().filter_map(|l| l.split_once(' ')) {
            let Some(d) = r
                .strip_prefix(&prefix)
                .and_then(|d| d.strip_suffix("/main"))
            else {
                continue;
            };
            if !self.git.is_ancestor(commit, head) {
                continue;
            }
            #[cfg(feature = "bench-counters")]
            eprintln!("dotlore-bench: has_bundles {}", self.slug);
            if cloud.has_bundles(&self.slug, d)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether this device sent to `cloud` but nothing there carries what it
    /// sent any more: a suspected wipe. iCloud placeholders count as present.
    pub fn own_data_lost(&self, cloud: &Cloud) -> Result<bool> {
        #[cfg(feature = "bench-counters")]
        eprintln!("dotlore-bench: own_data_lost {}", self.slug);
        let key = provider_key(cloud);
        match self.git.rev(&format!("refs/dotlore/sent/{key}")) {
            Some(s) => Ok(!self.cloud_carries(cloud, &key, &s)?),
            None => Ok(false),
        }
    }

    /// Whether this device ever reserved a bundle number in `cloud`: it
    /// published there (or crashed mid-publish). A `sent` ref alone is not
    /// that: adopting a peer's head sets it with no bundle of our own.
    pub fn published_to(&self, cloud: &Cloud) -> Result<bool> {
        Ok(self
            .load_state()?
            .providers
            .get(&provider_key(cloud))
            .is_some_and(|p| p.own_next_seq > 0))
    }

    /// Bundle `main` into the provider folder, unless it is already there.
    ///
    /// The sequence number is reserved durably *before* the cloud is touched,
    /// so a crash mid-publish burns a number rather than risking a second,
    /// different bundle at one that is already taken.
    ///
    /// A closed cloud gate returns the typed [`cloud::CloudRefused`] error
    /// (tell it apart with `downcast_ref`) before a number is reserved or a
    /// bundle built; `sent` is left as it was.
    pub fn publish(&self, cloud: &Cloud) -> Result<Option<u64>> {
        let Some(main) = self.git.rev("refs/heads/main") else {
            return Ok(None);
        };
        let key = provider_key(cloud);
        let sent_ref = format!("refs/dotlore/sent/{key}");
        // A provider folder that lost our bundles (a Google account removed
        // and added again comes back at the same path) must get the whole
        // history again, not an increment on bundles nobody can read.
        let sent = match self.git.rev(&sent_ref) {
            Some(s) if self.cloud_carries(cloud, &key, &s)? => Some(s),
            _ => None,
        };
        if sent.as_deref() == Some(main.as_str()) {
            return Ok(None);
        }
        // Adoption can move `main` to an ancestor of what we last sent; the
        // cloud already has it and `<sent>..main` would be an empty range.
        if let Some(s) = &sent {
            if self.git.is_ancestor(&main, s) {
                self.git.ok(&["update-ref", &sent_ref, &main])?;
                return Ok(None);
            }
        }
        if !cloud.gate().is_open() {
            return Err(anyhow::Error::new(cloud::CloudRefused));
        }
        // Before a number is reserved, so a refusal burns none.
        self.refuse_plaintext(&main)?;

        let mut state = self.load_state()?;
        let seq = {
            let slot = provider_slot(&mut state, &key, &cloud.base)?;
            // The cloud listing is only a floor: an evicted own bundle must
            // never hand its number back out.
            let seq = slot
                .own_next_seq
                .max(cloud.max_seq(&self.slug, &self.my_id) + 1);
            slot.own_next_seq = seq + 1;
            seq
        };
        self.save_state(&state)?;

        let tmp_dir = home_tmp_dir(&self.home)?;
        // Unpredictable, not just unused. `git bundle create` makes the file
        // itself: verified against git 2.50.1, it unlinks and recreates the
        // path (the inode changes and a pre-created 0600 file comes back
        // umask-derived 0644), and it follows a symlink planted there. So a
        // pre-opened descriptor is not an option and a fixed name lets any
        // same-user process that can write into `<home>/tmp` redirect every
        // tracked byte — secrets included — somewhere of its choosing. Two
        // threats, two guards: `unique_id` is 16 bytes from the OS CSPRNG, so
        // no same-uid process can guess the name to plant a symlink at, and
        // `home_tmp_dir` keeps the directory 0700, so the window between
        // git's umask-derived creation mode and the `set_permissions` below
        // is not visible to any other local account.
        let tmp = tmp_dir.join(format!("{}-{seq}-{}.bundle", self.slug, unique_id()));
        let tmp_str = tmp
            .to_str()
            .ok_or_else(|| anyhow!("non-utf8 temp path {}", tmp.display()))?
            .to_string();

        let range = match &sent {
            Some(s) => match self.git.ok(&["merge-base", s, &main]) {
                Ok(base) if !base.is_empty() => format!("{base}..main"),
                // No merge base (unrelated histories after a recovery or an
                // Add race): the full history is the only correct bundle.
                _ => "main".to_string(),
            },
            None => "main".to_string(),
        };

        let res = (|| -> Result<()> {
            self.git.ok(&["bundle", "create", "-q", &tmp_str, &range])?;
            // The bundle carries every tracked byte; it is 0600 in the cloud
            // and has no business being looser while it waits in tmp.
            // Elsewhere the default per-user ACLs of the state dir apply.
            #[cfg(unix)]
            fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
            self.git.ok(&["bundle", "verify", &tmp_str])?;
            cloud.publish_bundle(&self.slug, &self.my_id, seq, &tmp)?;
            self.git.ok(&["update-ref", &sent_ref, &main])?;
            Ok(())
        })();
        let _ = fs::remove_file(&tmp);
        res?;
        Ok(Some(seq))
    }

    /// Defense in depth for [`Repo::publish`]: with a codec that seals, a
    /// Secret path in `main`'s tree (`rev`) that `rev`'s include-list tracks
    /// and whose blob is not an envelope is a [`PlaintextRefused`]. Conflict
    /// siblings are skipped: their blobs are copies of blobs already in
    /// history. Untracked blobs and older history never count.
    fn refuse_plaintext(&self, rev: &str) -> Result<()> {
        let Some(codec) = self.codec.as_ref().filter(|c| c.recipient.is_some()) else {
            return Ok(());
        };
        let o = self
            .git
            .run(&["ls-tree", "-r", "-z", "--end-of-options", rev])?;
        if !o.status.success() {
            bail!(
                "git ls-tree {rev} failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
        let mut candidates = Vec::new();
        let mut list_oid = None;
        for entry in o.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            // "<mode> SP <type> SP <oid> TAB <path>"
            let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let meta = String::from_utf8_lossy(&entry[..tab]);
            let mut fields = meta.split(' ');
            let (Some(_), Some("blob"), Some(oid)) = (fields.next(), fields.next(), fields.next())
            else {
                continue;
            };
            // Fail closed: a name this computer cannot turn into a path (a
            // peer's `keys/a:b.pem` on Windows) is still classified, as git
            // spells it, never skipped. Exact on unix.
            let raw = &entry[tab + 1..];
            let rel = crate::portable::rel_path_bytes(raw)
                .unwrap_or_else(|_| PathBuf::from(String::from_utf8_lossy(raw).into_owned()));
            if rel.as_os_str() == project::PROJECT_FILE {
                list_oid = Some(oid.to_string());
            } else if codec.is_secret(&rel) {
                candidates.push((rel, oid.to_string()));
            }
        }
        if candidates.is_empty() {
            return Ok(());
        }
        // Only paths in `rev`'s own include-list, the scope the reseal
        // reaches: an untracked blob stays in the tree on purpose, was
        // published while it was tracked, and could never be resealed, so
        // refusing it would stop publishing for good.
        let tracked = match list_oid {
            Some(oid) => {
                let out = self.git.run(&["cat-file", "blob", &oid])?;
                if !out.status.success() {
                    bail!(
                        "git cat-file {oid} failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    );
                }
                project::parse(&out.stdout)?.tracked()
            }
            None => return Ok(()),
        };
        candidates.retain(|(rel, _)| tracked.contains_rel(rel));
        let siblings: HashSet<PathBuf> = crate::conflict::list(&self.git)?
            .into_iter()
            .map(|c| c.sibling)
            .collect();
        let mut plain = Vec::new();
        for (rel, oid) in candidates {
            if siblings.contains(&rel) {
                continue;
            }
            let out = self.git.run(&["cat-file", "blob", &oid])?;
            if !out.status.success() {
                bail!(
                    "git cat-file {oid} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            if !crypt::is_envelope(&out.stdout) {
                plain.push(rel);
            }
        }
        if plain.is_empty() {
            Ok(())
        } else {
            Err(PlaintextRefused { paths: plain }.into())
        }
    }

    // --- merging ----------------------------------------------------------

    /// Merge one device's remote head into the transaction worktree.
    ///
    /// Every git call below runs in `tx`, never in the main staging worktree:
    /// `main` stays exactly where it was until the apply completes.
    pub fn merge_remote(&self, tx: &Transaction, their_id: &str) -> Result<MergeOutcome> {
        if !valid_device(their_id) {
            bail!("invalid device id {their_id:?}");
        }
        let r = remote_ref(&tx.provider_key, their_id);
        let g = &tx.git;
        if g.rev(&r).is_none() {
            bail!("no remote ref {r}");
        }
        if g.is_ancestor(&r, "HEAD") {
            return Ok(MergeOutcome::AlreadyMerged);
        }
        // Every write below — fast-forward, adoption, merge, and the
        // resolver's and presence rule's checkouts of `HEAD` or `r` — writes
        // names from the index or `r`.
        let unheld = refresh_sparse(g, &[&r])?;
        if g.is_ancestor("HEAD", &r) {
            keeping_gitfile(g, || g.ok(&["merge", "--ff-only", &r]))?;
            return Ok(MergeOutcome::FastForward);
        }
        // Diverged heads that happen to hold the same tree: minting a merge
        // commit here is what makes two devices trade bundles forever. Both
        // sides pick the smaller hash, so both reach the same commit. Unless
        // each side holds user events the other lacks: adopting one would
        // drop the other's events from every later presence decision, so a
        // real merge with the same tree is minted below. Two such merges
        // differ only in merge commits, so they take this shortcut next.
        if g.run(&["diff", "--quiet", "HEAD", &r])?.status.success()
            && !histories_differ(g, "HEAD", &r)?
        {
            let theirs = g.rev(&r).unwrap_or_default();
            let ours = g.rev("HEAD").unwrap_or_default();
            return if theirs < ours {
                keeping_gitfile(g, || g.ok(&["reset", "--hard", &r]))?;
                Ok(MergeOutcome::Adopted)
            } else {
                Ok(MergeOutcome::AlreadyMerged)
            };
        }

        // No commit yet: the presence rule must see the merged index first.
        // git refuses unrelated histories before touching the index, so the
        // retry starts from a clean worktree.
        let merge = ["merge", "--no-commit", "--no-ff"];
        let scratch = tx.scratch();
        let mut out = merge_into(
            g,
            &scratch,
            &[&merge[..], &["--end-of-options", &r]].concat(),
            &unheld,
            &r,
        )?;
        if !out.status.success()
            && String::from_utf8_lossy(&out.stderr).contains("unrelated histories")
        {
            let retry = ["--allow-unrelated-histories", "--end-of-options", &r];
            out = merge_into(g, &scratch, &[&merge[..], &retry].concat(), &unheld, &r)?;
        }
        // Windows and macOS: the merge beside the worktree stopped before recording
        // anything (a conflicted name NTFS cannot take, such as
        // `docs/a:b\c.md`: "unable to create file", verified against git
        // 2.56.1) and git put the index back at `HEAD`. Nothing is left to
        // resolve: that head is held, not an error in every cycle.
        #[cfg(any(windows, target_os = "macos"))]
        if !out.status.success()
            && !unheld.is_empty()
            && g.rev("MERGE_HEAD").is_none()
            && g.run(&["diff-index", "--cached", "--quiet", "HEAD", "--"])?
                .status
                .success()
        {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let detail = stderr
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("git merge failed");
            return Err(MergeAborted {
                device: their_id.to_string(),
                detail: detail.trim_start_matches("error: ").to_string(),
            }
            .into());
        }
        let resolved = if out.status.success() {
            None
        } else {
            let before = new_siblings_base(tx)?;
            let mut paths = (tx.resolve_index)(g, &r, &self.my_id, their_id, Winner::Newer)?;
            let dropped = drop_same_plaintext_siblings(tx, &before, &r)?;
            paths.retain(|p| !dropped.contains(p));
            Some(paths)
        };
        // The merged include-list: `.dotloreproject` may have just merged.
        let entries = project::read(&tx.worktree)?.tracked();
        crate::conflict::settle_presence(g, "HEAD", &r, &entries)?;
        // Windows and macOS: the resolution may have added names (siblings) this
        // computer cannot hold; the patterns keep them out from here on.
        if !unheld.is_empty() {
            refresh_sparse(g, &[&r])?;
        }
        match resolved {
            // git's own merge message, as a committed clean merge had.
            None => {
                g.ok(&["commit", "--no-edit"])?;
                Ok(MergeOutcome::Clean)
            }
            Some(paths) => {
                g.ok(&[
                    "commit",
                    "--no-edit",
                    "-m",
                    &format!("merge {}", short8(their_id)),
                ])?;
                Ok(MergeOutcome::Resolved(paths))
            }
        }
    }

    // --- reading trees ----------------------------------------------------

    /// The logical entries that differ between two pinned commits.
    ///
    /// `pre == None` means there was no local history: every regular file in
    /// `target` is an addition. Staging-private entries are excluded from both
    /// forms — they must never reach a live root. Paths outside `entries` are
    /// dropped after that, so an untracked blob never enters a change set.
    pub fn changes_since(
        &self,
        pre: Option<&str>,
        target: &str,
        entries: &EntryList,
    ) -> Result<Vec<(Status, PathBuf)>> {
        let mut out = Vec::new();
        match pre {
            Some(pre) => {
                let o = self.git.run(&[
                    "diff",
                    "--name-status",
                    "-z",
                    "--no-renames",
                    "--end-of-options",
                    pre,
                    target,
                ])?;
                if !o.status.success() {
                    bail!(
                        "git diff {pre}..{target} failed: {}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    );
                }
                let fields: Vec<&[u8]> = o.stdout.split(|b| *b == 0).collect();
                let mut i = 0;
                while i + 1 < fields.len() {
                    let (code, path) = (fields[i], fields[i + 1]);
                    i += 2;
                    let status = match code.first() {
                        Some(b'A') => Status::Added,
                        Some(b'M') | Some(b'T') => Status::Modified,
                        Some(b'D') => Status::Deleted,
                        _ => bail!(
                            "unhandled diff status {:?} for {:?}",
                            String::from_utf8_lossy(code),
                            String::from_utf8_lossy(path)
                        ),
                    };
                    if let Some(p) = usable_entry(path) {
                        if entries.contains_rel(&p) {
                            out.push((status, p));
                        }
                    }
                }
            }
            None => {
                for (mode, path) in self.ls_tree(target)? {
                    // Regular blobs only: a mode-120000 symlink or a 160000
                    // gitlink is not something we write into a live root.
                    if mode.starts_with("100") {
                        let bytes = crate::nofollow::path_as_bytes(&path).ok();
                        if let Some(p) = bytes.and_then(usable_entry) {
                            if entries.contains_rel(&p) {
                                out.push((Status::Added, p));
                            }
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// [`Repo::changes_since`] as a transaction applies it.
    ///
    /// Windows and macOS: each commit stands for what this computer holds of it, its
    /// tree minus the names that tree alone cannot hold ([`tree_excluded`]).
    /// So a change at a name the target cannot hold is left out (it stays in
    /// the trees, skip-worktree, and publishes as is), a deletion at a name
    /// `pre` could not hold is not this computer's to follow (the live file
    /// there may be its twin's, and stays), and a name only the target can
    /// hold is an addition even when its blob did not change (its collider is
    /// gone). Deletions come first: on a case-insensitive volume the two
    /// spellings of a case-only rename are one file, and the addition must
    /// not find (and acknowledge) the file the deletion then removes.
    fn tx_changes(
        &self,
        pre: Option<&str>,
        target: &str,
        entries: &EntryList,
    ) -> Result<Vec<(Status, PathBuf)>> {
        let changes = self.changes_since(pre, target, entries)?;
        #[cfg(any(windows, target_os = "macos"))]
        return self.fit_changes(changes, pre, target, entries);
        #[cfg(not(any(windows, target_os = "macos")))]
        Ok(changes)
    }

    /// The Windows and macOS part of [`Repo::tx_changes`].
    #[cfg(any(windows, target_os = "macos"))]
    fn fit_changes(
        &self,
        mut changes: Vec<(Status, PathBuf)>,
        pre: Option<&str>,
        target: &str,
        entries: &EntryList,
    ) -> Result<Vec<(Status, PathBuf)>> {
        let before = tree_excluded(&self.git, pre)?;
        let after = tree_excluded(&self.git, Some(target))?;
        changes.retain(|(status, rel)| match status {
            Status::Deleted => !is_unheld(&before, rel),
            _ => !is_unheld(&after, rel),
        });
        for (status, rel) in changes.iter_mut() {
            if is_unheld(&before, rel) {
                *status = Status::Added;
            }
        }
        if !before.is_empty() {
            let listed: HashSet<PathBuf> = changes.iter().map(|(_, p)| p.clone()).collect();
            for (mode, path) in self.ls_tree(target)? {
                if !mode.starts_with("100") {
                    continue;
                }
                let bytes = crate::nofollow::path_as_bytes(&path).ok();
                let Some(rel) = bytes.and_then(usable_entry) else {
                    continue;
                };
                if is_unheld(&before, &rel)
                    && !is_unheld(&after, &rel)
                    && entries.contains_rel(&rel)
                    && !listed.contains(&rel)
                {
                    changes.push((Status::Added, rel));
                }
            }
        }
        // Stable: byte order within each group.
        changes.sort_by_key(|(status, _)| *status != Status::Deleted);
        Ok(changes)
    }

    /// Windows and macOS: why the newest head of peer `device` (under
    /// `provider_key`) cannot be merged here at all, as (git rel, why)
    /// pairs sorted by rel; empty when it can. Read from that head's tree
    /// alone (`ls-tree`, raw names), before any transaction or journal is
    /// started, so a held head writes nothing:
    /// - every name git refuses to put in an index on this computer
    ///   ([`crate::portable::git_refuses`]): the merge itself would fail;
    /// - every name of that tree that would keep the include-list
    ///   ([`project::PROJECT_FILE`]) out of a worktree next to `main`'s
    ///   names (a letter-case twin): the merge reads that file from the
    ///   worktree, and a conflict on it cannot be settled in the index.
    ///
    /// Nothing is stored: the caller asks again for each new head.
    #[cfg(any(windows, target_os = "macos"))]
    pub fn held_bundle(
        &self,
        provider_key: &str,
        device: &str,
    ) -> Result<Vec<(String, crate::portable::NameIssue)>> {
        if !valid_device(device) {
            bail!("invalid device id {device:?}");
        }
        let Some(head) = self.git.rev(&remote_ref(provider_key, device)) else {
            return Ok(Vec::new());
        };
        let listing = listing(&self.git, &["ls-tree", "-r", "-z", "--full-tree", &head])?;
        let mut out = BTreeMap::new();
        let mut names = Vec::new();
        for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            // "<mode> <type> <object>\t<name>"
            let Some(tab) = record.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let name = &record[tab + 1..];
            #[cfg(windows)]
            {
                let symlink = record.starts_with(b"120000 ");
                if let Some(issue) = crate::portable::git_refuses(name, symlink) {
                    out.insert(String::from_utf8_lossy(name).into_owned(), issue);
                }
            }
            names.push(name);
        }
        let main = tree_names(&self.git, "refs/heads/main")?;
        let all = Excluded::here(
            &self.git.repo,
            names.iter().copied().chain(main.iter().map(Vec::as_slice)),
        );
        if let Some(issue) = all.issue(project::PROJECT_FILE.as_bytes()) {
            let twin = |n: &&[u8]| {
                let first = n.split(|b| *b == b'/').next().unwrap_or_default();
                first.eq_ignore_ascii_case(project::PROJECT_FILE.as_bytes())
                    && *n != project::PROJECT_FILE.as_bytes()
            };
            let twins: Vec<&[u8]> = names.iter().copied().filter(twin).collect();
            if twins.is_empty() {
                out.insert(project::PROJECT_FILE.to_string(), issue);
            }
            for n in twins {
                out.insert(String::from_utf8_lossy(n).into_owned(), issue);
            }
        }
        Ok(out.into_iter().collect())
    }

    /// Windows and macOS: what this computer cannot hold of `main` and of the live
    /// root, as (git rel, why) pairs sorted by rel: every name in `main`'s
    /// tree it never writes, and every live file the mirror copied to a
    /// name the staging worktree keeps out, which is never staged.
    /// Staging-private names are left out.
    #[cfg(any(windows, target_os = "macos"))]
    pub fn cannot_exist(&self) -> Result<Vec<(String, crate::portable::NameIssue)>> {
        let mut out = BTreeMap::new();
        let names = tree_names(&self.git, "refs/heads/main")?;
        let unheld = Excluded::here(&self.git.repo, names.iter().map(Vec::as_slice));
        for name in &names {
            if let Some(issue) = unheld.issue(name) {
                out.insert(String::from_utf8_lossy(name).into_owned(), issue);
            }
        }
        let kept_out = excluded(&self.git, &[])?;
        if !kept_out.is_empty() {
            let mut files = Vec::new();
            collect_files(&self.staging, Path::new(""), &mut files)?;
            for f in files {
                let rel = crate::portable::git_rel(Path::new(&f));
                if let Some(issue) = kept_out.issue_folded(rel.as_bytes()) {
                    out.entry(rel).or_insert(issue);
                }
            }
        }
        out.retain(|rel, _| !rel.split('/').any(project::staging_private));
        Ok(out.into_iter().collect())
    }

    /// What each path is expected to hold in the live root right now, read
    /// from the pinned pre-merge commit.
    ///
    /// `None` for a path means "expected absent". A git failure that is not
    /// specifically "this path is not in that commit" is propagated: a
    /// transient error that looked like an absence would feed
    /// [`mirror::apply_to_root`] a wrong expectation, and it writes on a match.
    ///
    /// Envelopes are opened through the codec, so the snapshot holds what the
    /// live file holds; one it cannot open (locked, another key) is returned
    /// in [`Expected::held`] instead, never as an error.
    pub fn expected_bytes(&self, pre: Option<&str>, paths: &[PathBuf]) -> Result<Expected> {
        let mut snap = self.staged_bytes(pre, paths)?;
        let mut held = Vec::new();
        if let Some(codec) = &self.codec {
            for (rel, state) in snap.iter_mut() {
                let Some(state) = state.as_mut().filter(|s| crypt::is_envelope(&s.bytes)) else {
                    continue;
                };
                match codec.open(rel, &state.bytes)? {
                    Some(plain) => state.bytes = plain,
                    None => held.push(rel.clone()),
                }
            }
            for rel in &held {
                snap.remove(rel);
            }
        }
        Ok(Expected { snap, held })
    }

    /// [`Repo::expected_bytes`] as committed: envelopes stay sealed.
    fn staged_bytes(&self, pre: Option<&str>, paths: &[PathBuf]) -> Result<Snapshot> {
        let mut snap = Snapshot::new();
        let Some(pre) = pre else {
            for p in paths {
                snap.insert(p.clone(), None);
            }
            return Ok(snap);
        };
        let modes: BTreeMap<PathBuf, String> = self
            .ls_tree(pre)?
            .into_iter()
            .map(|(mode, path)| (path, mode))
            .collect();
        for p in paths {
            p.to_str()
                .ok_or_else(|| anyhow!("non-utf8 path {}", p.display()))?;
            let rel = crate::portable::git_rel(p);
            let out = self.git.run(&["show", &format!("{pre}:{rel}")])?;
            if out.status.success() {
                snap.insert(
                    p.clone(),
                    Some(FileState {
                        bytes: out.stdout,
                        executable: mirror::exec_bit(modes.get(p).is_some_and(|m| m == "100755")),
                    }),
                );
                continue;
            }
            let err = String::from_utf8_lossy(&out.stderr);
            let absent = out.status.code() == Some(128)
                && (err.contains("does not exist in")
                    || err.contains("exists on disk, but not in"));
            if absent {
                snap.insert(p.clone(), None);
            } else {
                bail!("git show {pre}:{rel} failed: {}", err.trim());
            }
        }
        Ok(snap)
    }

    /// `(mode, path)` for every entry of a commit's tree, recursively.
    fn ls_tree(&self, rev: &str) -> Result<Vec<(String, PathBuf)>> {
        let o = self
            .git
            .run(&["ls-tree", "-r", "-z", "--end-of-options", rev])?;
        if !o.status.success() {
            bail!(
                "git ls-tree {rev} failed: {}",
                String::from_utf8_lossy(&o.stderr).trim()
            );
        }
        let mut out = Vec::new();
        for entry in o.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            // "<mode> SP <type> SP <oid> TAB <path>"
            let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let meta = String::from_utf8_lossy(&entry[..tab]);
            let Some(mode) = meta.split(' ').next() else {
                continue;
            };
            // Exact on unix; on Windows a name it cannot hold is skipped.
            let Ok(rel) = crate::portable::rel_path_bytes(&entry[tab + 1..]) else {
                continue;
            };
            out.push((mode.to_string(), rel));
        }
        Ok(out)
    }

    /// Whether `live` is a version of `rel` that the history of `rev` holds.
    fn was_committed(&self, rev: &str, rel: &Path, live: &[u8]) -> Result<bool> {
        // `-m`: a merge's own result is a version too.
        let mut args = vec!["log", "--format=", "--raw", "--no-abbrev", "--no-renames"];
        let spec = literal_path(rel)?;
        args.extend(["-m", "--full-history", "--end-of-options", rev, "--", &spec]);
        let out = self.git.ok(&args)?;
        // ":<mode> <mode> <old oid> <new oid> <status>\t<path>"
        let oids: HashSet<&str> = out
            .lines()
            .filter_map(|l| l.split(' ').nth(3))
            .filter(|oid| !oid.bytes().all(|b| b == b'0'))
            .collect();
        let hash = self.git.run_input(&["hash-object", "--stdin"], live)?;
        if !hash.status.success() {
            bail!(
                "git hash-object failed: {}",
                String::from_utf8_lossy(&hash.stderr).trim()
            );
        }
        Ok(oids.contains(String::from_utf8_lossy(&hash.stdout).trim()))
    }

    // --- path history -----------------------------------------------------

    /// The user events that touched `rel` in the history of `rev`, newest
    /// first, at most `limit`.
    ///
    /// One `git log` call: `--raw` carries each event's blob and mode, so no
    /// per-event tree read is needed. `--full-history` keeps a peer's commit
    /// that reached `rev` through a merge's side parent; `--no-merges` drops
    /// the merges themselves. A commit that left something other than a
    /// regular file at `rel` (a symlink, a gitlink) is not an event.
    pub fn path_log(&self, rev: &str, rel: &Path, limit: usize) -> Result<Vec<PathEvent>> {
        if !valid_rev(rev) {
            bail!("invalid revision {rev:?}");
        }
        let spec = rel
            .to_str()
            .filter(|_| plain_rel(rel))
            .ok_or_else(|| anyhow!("unsafe path {}", rel.display()))?;
        let pathspec = literal(spec);
        let out = self.event_log(&["--end-of-options", rev, "--", &pathspec])?;
        let mut events = Vec::new();
        for (event, changes) in parse_event_log(&out) {
            // A literal pathspec also matches everything under `rel/`.
            let blob = changes
                .into_iter()
                .find(|(path, _)| *path == spec.as_bytes())
                .and_then(|(_, change)| change);
            if let Some(blob) = blob {
                events.push(PathEvent { blob, ..event });
            }
        }
        // git walks by commit date but is not a strict sort across a peer's
        // side branch; stable, so equal times keep git's order.
        events.sort_by_key(|e| std::cmp::Reverse(e.time));
        events.truncate(limit);
        Ok(events)
    }

    /// Paths absent from `main` that a user event deleted, each with its
    /// newest deleting event, newest first, at most `limit`.
    ///
    /// Only paths the current include-list tracks: an untracked path's
    /// deletion is a tombstone, not something to restore. Only paths whose
    /// live file is really gone: an exclusion keeps its live file.
    pub fn deleted_paths(&self, limit: usize) -> Result<Vec<(PathBuf, PathEvent)>> {
        const MAIN: &str = "refs/heads/main";
        if !self.has_main() {
            return Ok(Vec::new());
        }
        let out = self.event_log(&["--diff-filter=D", "--end-of-options", MAIN])?;
        let present: HashSet<PathBuf> = self.ls_tree(MAIN)?.into_iter().map(|(_, p)| p).collect();
        let entries = self.project_file()?.tracked();
        let mut seen = HashSet::new();
        let mut found = Vec::new();
        for (event, changes) in parse_event_log(&out) {
            for (path, change) in changes {
                if change != Some(None) {
                    continue;
                }
                let Some(rel) = usable_entry(path) else {
                    continue;
                };
                // An ignore, sensitive or size-limit exclusion deletes the
                // staging copy but keeps the live file: not a deletion.
                let gone = self
                    .live_path(&rel)
                    .is_ok_and(|live| live_absent(&self.root, &live));
                // The log is newest first: the first deletion seen wins.
                if present.contains(&rel)
                    || !entries.contains_rel(&rel)
                    || !gone
                    || !seen.insert(rel.clone())
                {
                    continue;
                }
                let event = PathEvent {
                    blob: None,
                    ..event.clone()
                };
                found.push((rel, event));
            }
        }
        found.sort_by_key(|(_, e)| std::cmp::Reverse(e.time));
        found.truncate(limit);
        Ok(found)
    }

    /// Raw `git log` output of the non-merge commits selected by `args`,
    /// with their `--raw` changes. Read whole: a `--max-count` would count
    /// the synthetic commits [`parse_event_log`] drops.
    fn event_log(&self, args: &[&str]) -> Result<Vec<u8>> {
        event_log(&self.git, args)
    }

    // --- transactions -----------------------------------------------------

    /// Begin a durable apply transaction detached at `start`.
    ///
    /// Pins the pre-merge head, creates `<home>/tmp/<slug>-tx-<id>` and fsyncs
    /// the journal in phase `Preparing` before anything is merged. `start` is
    /// `"HEAD"` for a normal cycle and the adopted remote ref when this device
    /// has no `main` yet.
    pub fn begin_tx(
        &self,
        provider_key: &str,
        start: &str,
        resolve_index: IndexResolver,
    ) -> Result<Transaction> {
        if self.journal_path().exists() {
            bail!(
                "a pending transaction is journalled for {}; recover it first",
                self.slug
            );
        }
        let id = unique_id();
        let start_rev = self
            .git
            .rev(start)
            .ok_or_else(|| anyhow!("cannot start a transaction at {start}: no such commit"))?;
        let pre = self.git.rev("refs/heads/main");

        self.git
            .ok(&["update-ref", &tx_ref(&id, "start"), &start_rev])?;
        if let Some(pre) = &pre {
            self.git.ok(&["update-ref", &tx_ref(&id, "pre"), pre])?;
        }

        let worktree = home_tmp_dir(&self.home)?.join(format!("{}-tx-{id}", self.slug));
        let _ = fs::remove_dir_all(&worktree);
        self.git.ok(&["worktree", "prune"])?;
        self.add_worktree(&worktree, &start_rev)?;

        let journal = Journal {
            version: JOURNAL_VERSION,
            slug: self.slug.clone(),
            id: id.clone(),
            worktree: worktree.clone(),
            provider_key: provider_key.to_string(),
            phase: Phase::Preparing,
            pre,
            start: start_rev,
            target: None,
            changes: Vec::new(),
            applied: Vec::new(),
            intent: None,
            attempts: 0,
        };
        let tx = self.tx_from(journal, resolve_index);
        tx.write_journal()?;
        Ok(tx)
    }

    /// `git worktree add --detach <worktree> <at>`. On Windows and macOS nothing is
    /// checked out until the new worktree's own sparse patterns exclude what
    /// this computer cannot hold; `read-tree -mu HEAD` then populates it. A
    /// crash in between leaves an empty worktree, which every later writer
    /// fills after its own [`refresh_sparse`].
    fn add_worktree(&self, worktree: &Path, at: &str) -> Result<()> {
        let path = worktree
            .to_str()
            .ok_or_else(|| anyhow!("non-utf8 worktree path"))?;
        #[cfg(not(any(windows, target_os = "macos")))]
        self.git
            .ok(&["worktree", "add", "-q", "--detach", path, at])?;
        #[cfg(any(windows, target_os = "macos"))]
        {
            self.git.ok(&[
                "worktree",
                "add",
                "-q",
                "--no-checkout",
                "--detach",
                path,
                at,
            ])?;
            let g = Git::new(worktree.to_path_buf(), &self.device_name, &self.my_id);
            refresh_sparse(&g, &["HEAD"])?;
            g.ok(&["read-tree", "-mu", "HEAD"])?;
        }
        Ok(())
    }

    /// The journalled transaction, if one was left behind by an earlier run.
    pub fn pending_tx(&self, resolve_index: IndexResolver) -> Result<Option<Transaction>> {
        let path = self.journal_path();
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let journal: Journal = serde_json::from_slice(&bytes)
            .with_context(|| format!("parsing {}", path.display()))?;
        if journal.version != JOURNAL_VERSION {
            bail!(
                "{} has journal version {}, expected {JOURNAL_VERSION}",
                path.display(),
                journal.version
            );
        }
        let tx = self.tx_from(journal, resolve_index);
        tx.ensure_worktree(self)?;
        Ok(Some(tx))
    }

    fn tx_from(&self, journal: Journal, resolve_index: IndexResolver) -> Transaction {
        Transaction {
            git: Git::new(journal.worktree.clone(), &self.device_name, &self.my_id),
            worktree: journal.worktree.clone(),
            id: journal.id.clone(),
            provider_key: journal.provider_key.clone(),
            journal_path: self.journal_path(),
            resolve_index,
            j: journal,
            blocked: Vec::new(),
            evicted: Vec::new(),
            wrote_trash: false,
            codec: self.codec.clone(),
        }
    }

    fn journal_path(&self) -> PathBuf {
        self.staging.join(".git").join("dotlore-apply.json")
    }

    /// Whether an apply journal is on disk. A stat only: no parse and no
    /// spawn. An error other than NotFound counts as present, so the caller
    /// takes the [`Repo::pending_tx`] path that reports it.
    pub fn has_journal(&self) -> bool {
        match fs::symlink_metadata(self.journal_path()) {
            Ok(_) => true,
            Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        }
    }

    /// Stat keys of the staging files the idle skip watches (C3): the index,
    /// `HEAD`, `main` (loose and packed), the delivery state, the committed
    /// include-list and both ignore files. Not a full picture of `.git`:
    /// objects and remote refs are not in it. Metadata only: no read and no
    /// spawn.
    pub fn staging_fingerprint(&self) -> Fingerprint {
        staging_print(&self.staging)
    }

    /// Whether this provider's `consumed` already covers every other
    /// device's bundle in `listing`, stubs included. Only the slot of
    /// `provider_key` counts: a missing slot or device is 0, so a provider
    /// switch never inherits another provider's acknowledgements. Own
    /// entries and invalid device ids are skipped, as in
    /// [`Repo::fetch_bundles`]. A file read only; an unreadable state or a
    /// slot that belongs to another path answers `false`, so the full cycle
    /// runs and reports it.
    pub fn consumed_covers(
        &self,
        listing: &Listing,
        provider_key: &str,
        base: &Path,
        own_device: &str,
    ) -> bool {
        let Ok(state) = self.load_state() else {
            return false;
        };
        let consumed = match state.providers.get(provider_key) {
            None => None,
            Some(slot) if slot.path == base => Some(&slot.consumed),
            Some(_) => return false,
        };
        listing
            .entries
            .iter()
            .filter(|b| b.device != own_device && valid_device(&b.device))
            .all(|b| {
                let seen = consumed.and_then(|c| c.get(&b.device)).copied();
                b.seq <= seen.unwrap_or(0)
            })
    }

    /// The live file a staging entry maps to.
    fn live_path(&self, rel: &Path) -> Result<PathBuf> {
        if !plain_rel(rel) {
            bail!("unsafe path {}", rel.display());
        }
        Ok(self.root.join(rel))
    }

    // --- held ledger ------------------------------------------------------

    fn held_path(&self) -> PathBuf {
        self.staging.join(".git").join(HELD_FILE)
    }

    /// The held ledger: every path an apply held, keyed by its rel. A missing
    /// file is an empty ledger; an unreadable or newer one is an error, never
    /// read as empty, since that would let a held path apply (or its old
    /// live bytes be published) while it cannot be checked.
    ///
    /// The mirror's keep set reads this: a path whose entry is not
    /// [`HeldEntry::superseded`] is neither copied nor removed from staging
    /// while its live file hashes ([`mirror::sha_hex`]) to
    /// [`HeldEntry::live`].
    pub fn held(&self) -> Result<BTreeMap<PathBuf, HeldEntry>> {
        read_held(&self.held_path())
    }

    /// How many paths wait in the held ledger: entries not yet
    /// [`HeldEntry::superseded`].
    pub fn held_count(&self) -> Result<usize> {
        held_count_in(&self.staging)
    }

    /// Write the ledger durably (temp + fsync + rename); an empty one
    /// removes the file.
    fn save_held(&self, ledger: &BTreeMap<PathBuf, HeldEntry>) -> Result<()> {
        let path = self.held_path();
        if ledger.is_empty() {
            return match fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(e).with_context(|| format!("removing {}", path.display()))
                }
                _ => Ok(()),
            };
        }
        let mut entries = BTreeMap::new();
        for (rel, e) in ledger {
            let key = rel
                .to_str()
                .ok_or_else(|| anyhow!("non-utf8 path {}", rel.display()))?;
            entries.insert(key.to_string(), e.clone());
        }
        let file = HeldFile {
            version: HELD_VERSION,
            entries,
        };
        write_durable(&path, &serde_json::to_vec(&file)?)
    }

    /// Before a capture of the staging worktree is committed: a held path
    /// whose staged blob is no longer the incoming one was edited (or
    /// deleted) by the user while held, and that edit is what the commit
    /// carries. The incoming envelope is written beside it as a conflict
    /// sibling, copied as is and never opened, and staged, so both reach the
    /// cloud in this cycle; the entry is marked superseded. Returns the
    /// ledger to save after the commit, or `None` when nothing changed.
    fn supersede_held(&self) -> Result<Option<BTreeMap<PathBuf, HeldEntry>>> {
        // Staging is behind the target while a journal is pending, so a
        // held path's staged blob is not the incoming one yet.
        if self.has_journal() {
            return Ok(None);
        }
        let mut ledger = self.held()?;
        let mut changed = false;
        for (rel, e) in ledger.iter_mut().filter(|(_, e)| !e.superseded) {
            if index_blob(&self.git, rel)? == e.incoming {
                continue;
            }
            if let Some(oid) = &e.incoming {
                match self.write_sibling(rel, e.from.as_deref(), oid)? {
                    SiblingWrite::Written(sibling) => {
                        self.git
                            .ok(&["add", "-f", "--", &literal_path(&sibling)?])?;
                    }
                    SiblingWrite::IndexOnly => {}
                    // Not written: the entry stays held, not superseded.
                    SiblingWrite::Refused => continue,
                }
            }
            e.superseded = true;
            changed = true;
        }
        Ok(changed.then_some(ledger))
    }

    /// Write blob `oid` into the staging worktree as the conflict sibling of
    /// `rel` (named for device `from`, or [`UNKNOWN_ID8`]) and return the
    /// sibling's rel. The bytes are copied as is: an envelope stays sealed.
    ///
    /// Windows and macOS: a sibling name this computer cannot hold is never written.
    /// It goes into the index only (`100644`, the mode a fresh file gets),
    /// skip-worktree: there is nothing to `add`. Nothing is written when a
    /// symlink is on the sibling's staging path: it would redirect the write
    /// outside staging.
    fn write_sibling(&self, rel: &Path, from: Option<&str>, oid: &str) -> Result<SiblingWrite> {
        let id8 = from
            .filter(|f| f.len() == 8 && f.bytes().all(|b| b.is_ascii_alphanumeric()))
            .unwrap_or(UNKNOWN_ID8);
        let name = crate::conflict::sibling_name(rel, id8, &oid[..7]);
        #[cfg(any(windows, target_os = "macos"))]
        {
            let git_name = crate::portable::git_rel(&name);
            let main = ["refs/heads/main"];
            if excluded_with(&self.git, &main, git_name.as_bytes())?
                .issue(git_name.as_bytes())
                .is_some()
            {
                let info = format!("100644,{oid},{git_name}");
                self.git
                    .ok(&["update-index", "--add", "--cacheinfo", &info])?;
                self.git
                    .ok(&["update-index", "--skip-worktree", "--", &git_name])?;
                refresh_sparse(&self.git, &main)?;
                return Ok(SiblingWrite::IndexOnly);
            }
        }
        let path = self.staging.join(&name);
        if mirror::symlink_on_path(&self.staging, &path) {
            eprintln!(
                "dotlore: not writing the sibling of held {}: a symlink is on its staging path",
                rel.display()
            );
            return Ok(SiblingWrite::Refused);
        }
        let bytes = blob_bytes(&self.git, oid)?;
        write_staged(&path, &bytes, mirror::exec_bit(false))?;
        Ok(SiblingWrite::Written(name))
    }

    /// The unlock pass: settle every held path now that an identity may be
    /// loaded. Runs only while no transaction journal is pending (its
    /// `finalize` would `reset --hard` over this commit), and refuses
    /// otherwise.
    ///
    /// Per entry, against the live file now:
    /// - superseded: the sibling is already committed; the entry is dropped;
    /// - the live file holds the incoming plaintext (or both are absent):
    ///   recorded as applied, and the codec cache learns the pair;
    /// - the live file is what it was when the path was held: the incoming
    ///   version is written (the old live file kept in the trash). "What it
    ///   was" is the hold-time hash [`HeldEntry::live`], or the plaintext of
    ///   [`HeldEntry::previous`] when the codec can tell it. The hold-time
    ///   hash comes first because the previous blob can be sealed to a key
    ///   this Mac no longer has (a re-wipe) or be absent while the live file
    ///   exists (a bootstrap link over existing files);
    /// - otherwise the live file is kept and captured, and the incoming
    ///   envelope is committed beside it as a conflict sibling, copied as is
    ///   and never opened.
    ///
    /// Captures and siblings go into one `local <id8>` commit. An entry
    /// whose incoming envelope still cannot be opened (locked, or sealed to
    /// another key), or whose live path is evicted or not ours, stays held
    /// and is returned in [`HeldOutcome::waiting`] with its reason; that is
    /// never an error.
    pub fn apply_held(&self) -> Result<HeldOutcome> {
        if self.has_journal() {
            bail!(
                "a pending transaction is journalled for {}; finish it before the held files",
                self.slug
            );
        }
        let mut ledger = self.held()?;
        let mut out = HeldOutcome::default();
        if ledger.is_empty() {
            return Ok(out);
        }
        let Some(codec) = self.codec.as_ref() else {
            #[cfg(target_os = "macos")]
            const NO_KEY: &str = "no key is set up on this Mac";
            #[cfg(windows)]
            const NO_KEY: &str = "no key is set up on this PC";
            #[cfg(target_os = "linux")]
            const NO_KEY: &str = "no key is set up on this computer";
            for rel in ledger.keys() {
                out.waiting.push((rel.clone(), NO_KEY.to_string()));
            }
            return Ok(out);
        };
        let trash = trash_dir(&self.home, &self.slug, SystemTime::now());
        let mut stage = Vec::new();
        let mut done = Vec::new();
        let mut result = Ok(());
        for (rel, e) in &ledger {
            if e.superseded {
                done.push(rel.clone());
                continue;
            }
            match self.settle_held(codec, rel, e, &trash, &mut stage) {
                Ok(Settled::Applied) => out.applied.push(rel.clone()),
                Ok(Settled::Kept) => out.kept.push(rel.clone()),
                Ok(Settled::Wait(why)) => {
                    out.waiting.push((rel.clone(), why));
                    continue;
                }
                Err(e) => {
                    result = Err(e);
                    break;
                }
            }
            done.push(rel.clone());
        }
        // Before `?`: a pass that fails part-way may have kept copies.
        if trash.exists() {
            self.wrote_trash.store(true, Ordering::Relaxed);
        }
        result?;
        if !stage.is_empty() {
            for rel in &stage {
                // A path absent from both the worktree and the index has
                // nothing to stage, and `git add` would refuse the pathspec.
                let present = fs::symlink_metadata(self.staging.join(rel)).is_ok();
                if present || index_blob(&self.git, rel)?.is_some() {
                    self.git
                        .ok(&["add", "-f", "-A", "--", &literal_path(rel)?])?;
                }
            }
            let staged = !self
                .git
                .run(&["diff", "--cached", "--quiet"])?
                .status
                .success();
            if staged {
                self.git
                    .ok(&["commit", "-m", &format!("local {}", self.id8())])?;
                out.committed = true;
            }
        }
        // A pass that settled nothing leaves the file as it is.
        if !done.is_empty() {
            for rel in done {
                ledger.remove(&rel);
            }
            self.save_held(&ledger)?;
        }
        Ok(out)
    }

    /// One entry of [`Repo::apply_held`]. Paths to stage go into `stage`.
    fn settle_held(
        &self,
        codec: &mirror::Codec,
        rel: &Path,
        e: &HeldEntry,
        trash: &Path,
        stage: &mut Vec<PathBuf>,
    ) -> Result<Settled> {
        let Ok(live) = self.live_path(rel) else {
            return Ok(Settled::Wait("not a plain relative path".to_string()));
        };
        let current = match live_state(&self.root, &live) {
            Ok(Some(current)) => current,
            Ok(None) => {
                return Ok(Settled::Wait(
                    "a symlink or a folder is in the way".to_string(),
                ))
            }
            // Windows: another program holds the live file open.
            Err(e) if crate::nofollow::in_use(&*e, false) => {
                return Ok(Settled::Wait(
                    "the live file is open in another program".to_string(),
                ))
            }
            Err(e) => return Err(e),
        };
        if current.is_none() && mirror::evicted_at(&live) {
            return Ok(Settled::Wait("the live file is in iCloud only".to_string()));
        }
        let incoming = match &e.incoming {
            Some(oid) => Some(blob_bytes(&self.git, oid)?),
            None => None,
        };
        let incoming_plain = match &incoming {
            Some(b) if crypt::is_envelope(b) => match codec.open(rel, b) {
                Ok(Some(plain)) => Some(plain),
                Ok(None) => return Ok(Settled::Wait(held_reason(codec))),
                Err(err) => return Ok(Settled::Wait(format!("{err:#}"))),
            },
            Some(b) => Some(b.clone()),
            None => None,
        };
        // Windows and macOS: the peer renamed the file by letter case only.
        // Both spellings are one file here, which takes the new name (its
        // class goes by the name); the other spelling's entry settles the
        // bytes.
        #[cfg(any(windows, target_os = "macos"))]
        if e.incoming.is_none() {
            if let Some(twin) = self.respelled_in_main(rel)? {
                let new = self.live_path(&twin)?;
                if current.is_some() && live_state(&self.root, &new)? == Some(current) {
                    fs::rename(&live, &new)
                        .with_context(|| format!("renaming {}", live.display()))?;
                }
                return Ok(Settled::Applied);
            }
        }
        let live_hash = current.as_ref().map(|s| mirror::sha_hex(&s.bytes));
        let main_blob = blob_at(&self.git, "refs/heads/main", rel)?;
        let in_main = main_blob == e.incoming;

        if live_hash == incoming_plain.as_deref().map(mirror::sha_hex) {
            if let (true, Some(env), Some(plain)) = (in_main, &incoming, &incoming_plain) {
                if crypt::is_envelope(env) {
                    codec.remember_pair(rel, plain, env)?;
                }
            }
            return Ok(Settled::Applied);
        }

        // Windows and macOS: a name this computer cannot hold is never checked out,
        // written or captured; it waits like a locked one.
        let unheld = refresh_sparse(&self.git, &["refs/heads/main"])?;
        if let Some(issue) = unheld.issue(crate::portable::git_rel(rel).as_bytes()) {
            return Ok(Settled::Wait(format!(
                "cannot exist on this computer ({issue})"
            )));
        }
        if in_main && self.held_unchanged(codec, rel, e, live_hash.as_deref())? {
            let status = match (&e.incoming, &current) {
                (None, _) => Status::Deleted,
                (Some(_), None) => Status::Added,
                (Some(_), Some(_)) => Status::Modified,
            };
            if e.incoming.is_some() {
                // The staging worktree holds `main`'s blob, which the write
                // below opens (and whose pair the cache learns). The
                // patterns were written for `main` just above.
                self.git
                    .ok(&["checkout", "refs/heads/main", "--", &literal_path(rel)?])?;
            }
            let mut snap = Snapshot::new();
            snap.insert(rel.to_path_buf(), current);
            let left = mirror::apply_to_root_codec(
                &self.staging,
                &self.root,
                &[(status, rel.to_path_buf())],
                &snap,
                trash,
                Some(codec),
            )?;
            return Ok(if left.is_empty() {
                Settled::Applied
            } else {
                Settled::Wait("the live file changed during the write".to_string())
            });
        }

        // A symlinked staging parent would redirect the sibling and the
        // capture below (a write or a remove) outside staging.
        if mirror::symlink_on_path(&self.staging, &self.staging.join(rel)) {
            eprintln!(
                "dotlore: not capturing held {}: a symlink is on its staging path",
                rel.display()
            );
            return Ok(Settled::Wait(
                "a symlink is on its staging path".to_string(),
            ));
        }
        if let Some(oid) = &e.incoming {
            match self.write_sibling(rel, e.from.as_deref(), oid)? {
                SiblingWrite::Written(sibling) => stage.push(sibling),
                SiblingWrite::IndexOnly => {}
                SiblingWrite::Refused => {
                    return Ok(Settled::Wait(
                        "a symlink is on its staging path".to_string(),
                    ));
                }
            }
        }
        self.capture_held(codec, rel, current.as_ref())?;
        stage.push(rel.to_path_buf());
        Ok(Settled::Kept)
    }

    /// The name `main` holds that is the same file as `rel` on this volume,
    /// spelled in another letter case.
    #[cfg(any(windows, target_os = "macos"))]
    fn respelled_in_main(&self, rel: &Path) -> Result<Option<PathBuf>> {
        let name = crate::portable::git_rel(rel);
        for twin in tree_names(&self.git, "refs/heads/main")? {
            let Some(twin_rel) = usable_entry(&twin) else {
                continue;
            };
            if twin != name.as_bytes()
                && String::from_utf8_lossy(&twin).to_lowercase() == name.to_lowercase()
                && !Excluded::here(&self.git.repo, [name.as_bytes(), &twin]).is_empty()
            {
                return Ok(Some(twin_rel));
            }
        }
        Ok(None)
    }

    /// Whether the live file (hash `live`) is still what it was when the
    /// path was held. See [`Repo::apply_held`].
    fn held_unchanged(
        &self,
        codec: &mirror::Codec,
        rel: &Path,
        e: &HeldEntry,
        live: Option<&str>,
    ) -> Result<bool> {
        if live == e.live.as_deref() {
            return Ok(true);
        }
        let (Some(live), Some(oid)) = (live, &e.previous) else {
            return Ok(false);
        };
        let previous = blob_bytes(&self.git, oid)?;
        Ok(codec.plain_hash(rel, &previous).ok().flatten().as_deref() == Some(live))
    }

    /// Put the live file `current` of held path `rel` into the staging
    /// worktree: sealed when the codec has a recipient (a held path always
    /// involved an envelope, so it is sticky), its staged copy kept when
    /// that already holds the same plaintext, removed when `current` is
    /// absent.
    fn capture_held(
        &self,
        codec: &mirror::Codec,
        rel: &Path,
        current: Option<&FileState>,
    ) -> Result<()> {
        let dst = self.staging.join(rel);
        let Some(state) = current else {
            return match fs::remove_file(&dst) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(e).with_context(|| format!("removing {}", dst.display()))
                }
                _ => Ok(()),
            };
        };
        if let Ok(md) = fs::symlink_metadata(&dst) {
            let same_mode = mirror::exec_of(&md) == state.executable;
            if md.is_file() && same_mode {
                let staged =
                    fs::read(&dst).with_context(|| format!("reading {}", dst.display()))?;
                let held = codec.plain_hash(rel, &staged).ok().flatten();
                if held.as_deref() == Some(mirror::sha_hex(&state.bytes).as_str()) {
                    return Ok(());
                }
            }
        }
        let bytes = match codec.recipient.as_ref() {
            Some(recipient) => {
                let sealed = codec.seal(rel, recipient, &state.bytes)?;
                codec.remember_pair(rel, &state.bytes, &sealed)?;
                sealed
            }
            None => state.bytes.clone(),
        };
        write_staged(&dst, &bytes, state.executable)
    }

    // --- delivery state ---------------------------------------------------

    fn state_path(&self) -> PathBuf {
        self.staging.join(".git").join(STATE_FILE)
    }

    fn load_state(&self) -> Result<State> {
        let path = self.state_path();
        match fs::read(&path) {
            Ok(b) => {
                serde_json::from_slice(&b).with_context(|| format!("parsing {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    fn save_state(&self, state: &State) -> Result<()> {
        write_durable(&self.state_path(), &serde_json::to_vec(state)?)
    }
}

// --- transaction ----------------------------------------------------------

/// One durable apply: an isolated detached worktree plus its journal.
///
/// `git` is bound to `worktree`, not to the staging repo, and is the handle
/// the conflict policy uses (`conflict::resolve_index(&tx.git, .., winner)` and
/// `conflict::resolve(tx, ..)`).
pub struct Transaction {
    pub git: Git,
    pub worktree: PathBuf,
    pub id: String,
    pub provider_key: String,
    journal_path: PathBuf,
    resolve_index: IndexResolver,
    j: Journal,
    /// The subset of the last [`Transaction::apply`] pass's skips that will
    /// not clear on their own. Not journalled: it is re-derived from the
    /// filesystem and the target on every pass.
    blocked: Vec<PathBuf>,
    /// The subset of the last [`Transaction::apply`] pass's skips whose live
    /// file macOS evicted to an iCloud placeholder. Not journalled, like
    /// `blocked`. They clear once the file is back or the placeholder is
    /// gone; a placeholder that never resolves needs the user, so the engine
    /// names them.
    evicted: Vec<PathBuf>,
    /// Set when an [`Transaction::apply`] pass on this handle displaced a live
    /// file into the trash, including the pass [`Transaction::resume`] runs
    /// and a pass that fails part-way, or when its reconcile capture kept a
    /// file the user deleted (see [`Repo::trash_local_deletions`]). Not
    /// journalled: a handle from
    /// [`Repo::pending_tx`] starts clear. The engine uses it to decide whether
    /// to prune the trash.
    wrote_trash: bool,
    /// A clone of the repo's codec, from [`Repo::begin_tx`] and
    /// [`Repo::pending_tx`] alike.
    codec: Option<mirror::Codec>,
}

impl Transaction {
    pub fn phase(&self) -> Phase {
        self.j.phase
    }

    /// The repo's codec this transaction seals and opens through.
    pub(crate) fn codec(&self) -> Option<&mirror::Codec> {
        self.codec.as_ref()
    }

    /// The pinned pre-merge head; `None` when this device had no history.
    pub fn pre(&self) -> Option<&str> {
        self.j.pre.as_deref()
    }

    /// The pinned merged commit, once [`Transaction::set_target`] has run.
    pub fn target(&self) -> Option<&str> {
        self.j.target.as_deref()
    }

    /// Paths the last [`Transaction::apply`] could not write and that no
    /// retry will fix: the live path is (or sits under) a symlink, or holds a
    /// directory, or the target's entry is not a regular file, or the entry
    /// maps to no live path at all ([`Repo::live_path`]). A caller that
    /// reports "skipped" as "pending" would retry these forever and freeze the
    /// root behind a status indistinguishable from "no bundles yet"; these are
    /// the ones a human has to clear.
    pub fn blocked(&self) -> &[PathBuf] {
        &self.blocked
    }

    /// Paths the last [`Transaction::apply`] skipped because their live file
    /// is evicted to an iCloud placeholder `.<name>.icloud`.
    pub fn evicted(&self) -> &[PathBuf] {
        &self.evicted
    }

    /// Whether an [`Transaction::apply`] pass displaced a live file into the
    /// trash, or its reconcile capture kept a file the user deleted; the
    /// engine uses it to decide whether to prune the trash.
    pub fn wrote_trash(&self) -> bool {
        self.wrote_trash
    }

    /// The entries this transaction will write to the live root.
    pub fn changes(&self) -> Vec<(Status, PathBuf)> {
        self.j
            .changes
            .iter()
            .map(|(s, p)| ((*s).into(), p.clone()))
            .collect()
    }

    /// Pin the merged worktree head as the target and move to `Applying`.
    ///
    /// Call once the merges are done; `main` is still untouched at this point.
    pub fn set_target(&mut self, repo: &Repo) -> Result<()> {
        if self.j.phase != Phase::Preparing {
            bail!("set_target in phase {:?}", self.j.phase);
        }
        let target = self
            .git
            .rev("HEAD")
            .ok_or_else(|| anyhow!("transaction worktree has no HEAD"))?;
        repo.git
            .ok(&["update-ref", &tx_ref(&self.id, "target"), &target])?;
        // The worktree holds what this computer can of the target: apply
        // reads each path's bytes from it.
        keeping_gitfile(&self.git, || narrow_sparse(&self.git))?;
        // Governing list is the merged TARGET's, not staging's: on a
        // bootstrap Link staging is empty and the peer's list arrives here.
        let entries = project::read(&self.worktree)?.tracked();
        self.j.changes = repo
            .tx_changes(self.j.pre.as_deref(), &target, &entries)?
            .into_iter()
            .map(|(s, p)| (s.into(), p))
            .collect();
        self.j.target = Some(target);
        self.j.applied.clear();
        self.j.phase = Phase::Applying;
        self.write_journal()
    }

    /// Write the target to the live root, one path at a time.
    ///
    /// Returns the paths that could not be applied; an empty result means the
    /// transaction is ready to [`Transaction::finalize`]. A path whose live
    /// value matches neither the expectation nor the target is a concurrent
    /// edit: apply stops and rebuilds the merge from a baseline that keeps
    /// both versions, then starts over.
    ///
    /// Held paths (see [`Repo::held`]) leave the change set at the top of
    /// every pass and are neither applied, drift-checked nor returned: the
    /// live file keeps its bytes and [`Repo::apply_held`] settles it later.
    pub fn apply(&mut self, repo: &Repo, home_dir: &Path) -> Result<Vec<PathBuf>> {
        if self.j.phase == Phase::Finalizing {
            return Ok(Vec::new());
        }
        if self.j.phase == Phase::Preparing {
            bail!("apply before set_target");
        }
        loop {
            let mut skipped = Vec::new();
            let mut drifted = false;
            self.blocked.clear();
            self.evicted.clear();
            // One `ls-tree` plus one `git show` per path, hoisted: the
            // expectations cannot change during a pass, and per-path they made
            // a bootstrap Link of a large root an O(n²) tree read. Recomputed
            // on every pass because `reconcile` moves `self.j.pre` and
            // rebuilds `self.j.changes`.
            let unapplied = self.unapplied();
            let expected = repo.expected_bytes(self.j.pre.as_deref(), &unapplied)?;
            // Held paths leave the apply set (and the drift check) before
            // anything is written, on every pass: a path the ledger already
            // holds, whatever the identity, and one whose target or pre blob
            // is an envelope this Mac cannot open. They are not skipped, so
            // finalize and publish go ahead for the rest.
            let mut hold: Vec<PathBuf> = repo
                .held()?
                .into_keys()
                .filter(|p| unapplied.contains(p))
                .collect();
            hold.extend(expected.held);
            hold.extend(self.held_targets());
            self.hold(repo, hold)?;
            let mut expectations = expected.snap;
            // Windows and macOS: what `pre` could not hold was never written here.
            let unheld_before = tree_excluded(&repo.git, self.j.pre.as_deref())?;
            let trash = trash_dir(&repo.home, &repo.slug, SystemTime::now());
            for (status, rel) in self.changes() {
                if self.j.applied.contains(&rel) {
                    continue;
                }
                let expected = expectations
                    .remove(&rel)
                    .ok_or_else(|| anyhow!("no expectation for {}", rel.display()))?;
                let desired = match desired_state(&self.worktree, &rel, status, self.codec())? {
                    Desired::Write(desired) => desired,
                    // The identity went away since the header check above
                    // (unlock and lock never wait for the engine).
                    Desired::Held => {
                        self.hold(repo, vec![rel])?;
                        continue;
                    }
                    // The target's source is missing or not a regular file:
                    // nothing safe to write, and re-reading the same pinned
                    // target will say the same thing next cycle.
                    Desired::Unusable => {
                        self.blocked.push(rel.clone());
                        skipped.push(rel);
                        continue;
                    }
                };
                let Ok(live) = repo.live_path(&rel) else {
                    // The entry maps to no live path at all: an unsafe
                    // relative path (`..`, absolute, empty). Reported per
                    // path like every other unwritable one; a hard `Err`
                    // here would abandon the journal mid-`Applying` and take
                    // the rest of the root down with the one bad entry.
                    self.blocked.push(rel.clone());
                    skipped.push(rel);
                    continue;
                };
                let current = match live_state(&repo.root, &live) {
                    Ok(Some(current)) => current,
                    // The live path is not ours to own — a symlink on it, or
                    // a directory where a file belongs. Fail closed, but say
                    // so: nothing here clears without the user moving it.
                    Ok(None) => {
                        self.blocked.push(rel.clone());
                        skipped.push(rel);
                        continue;
                    }
                    // Windows: another program holds the live file open
                    // without sharing it. Not blocked: the journal stays in
                    // `Applying` and the next cycle tries again.
                    Err(e) if crate::nofollow::in_use(&*e, false) => {
                        skipped.push(rel);
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                if current.is_none() && mirror::evicted_at(&live) {
                    // Evicted by macOS, its bytes still in iCloud: no write
                    // beside the placeholder, and no acknowledged delete
                    // that its return would undo. Not blocked: the engine
                    // asks for it back, and the journal retries next cycle.
                    self.evicted.push(rel.clone());
                    skipped.push(rel);
                    continue;
                }
                // A name `pre` could not hold that the target can (its
                // collider is gone): no capture read the live file since the
                // collision began, so it is replaced (kept in the trash),
                // never read as a drift that reconcile would meet again on
                // every attempt. An edit made here meanwhile also goes on in
                // a `.restored` file beside it.
                let expected = if is_unheld(&unheld_before, &rel) {
                    if let Some(live) = current.as_ref().filter(|_| current != desired) {
                        self.keep_collided_edit(repo, &rel, live)?;
                    }
                    current.clone()
                } else {
                    expected
                };

                if current == desired {
                    // Including after a crash between the write and its
                    // acknowledgement: record it, do not write again.
                    self.acknowledge(&rel)?;
                } else if current == expected {
                    self.j.intent = Some((status.into(), rel.clone()));
                    self.write_journal()?;
                    let mut snap = Snapshot::new();
                    snap.insert(rel.clone(), expected);
                    let left = mirror::apply_to_root_codec(
                        &self.worktree,
                        &repo.root,
                        &[(status, rel.clone())],
                        &snap,
                        &trash,
                        self.codec.as_ref(),
                    );
                    // Before `?`: a write that fails after its trash copy
                    // still displaced a file.
                    self.wrote_trash |= trash.exists();
                    let left = left?;
                    self.j.intent = None;
                    if left.is_empty() {
                        self.acknowledge(&rel)?;
                    } else {
                        skipped.push(rel);
                        self.write_journal()?;
                    }
                } else {
                    drifted = true;
                    break;
                }
            }

            if drifted {
                if self.reconcile(repo, home_dir)? {
                    continue;
                }
                return Ok(self.unapplied());
            }
            if skipped.is_empty() {
                self.j.phase = Phase::Finalizing;
                self.write_journal()?;
            }
            return Ok(skipped);
        }
    }

    /// Advance `main` to the pinned target and clear the transaction.
    ///
    /// Idempotent from phase `Finalizing` on, so a crash between the ref
    /// update and the staging reset repeats finalization instead of falling
    /// back to a mirror of a root that is already at the target.
    pub fn finalize(&mut self, repo: &Repo) -> Result<()> {
        let target = self
            .j
            .target
            .clone()
            .ok_or_else(|| anyhow!("finalize before set_target"))?;
        if self.j.phase != Phase::Finalizing {
            if !self.unapplied().is_empty() {
                bail!("finalize with unapplied paths");
            }
            self.j.phase = Phase::Finalizing;
            self.write_journal()?;
        }

        repo.git.ok(&["update-ref", "refs/heads/main", &target])?;
        refresh_sparse(&repo.git, &[&target])?;
        repo.git.ok(&["reset", "--hard", "refs/heads/main"])?;
        // A name only the union of the old index and the target kept out (a
        // case-only rename's other spelling, a collider that is gone) was
        // applied live: staging writes it now, so the next capture never
        // reads it as a deletion.
        narrow_sparse(&repo.git)?;

        // A target that some device already advertises is, by construction,
        // already in the cloud along with everything it reaches: adoption and
        // fast-forward both land here and need no bundle of their own.
        let sent_ref = format!("refs/dotlore/sent/{}", self.provider_key);
        if repo.git.rev(&sent_ref).as_deref() != Some(target.as_str())
            && remote_heads(repo, &self.provider_key)?.contains(&target)
        {
            repo.git.ok(&["update-ref", &sent_ref, &target])?;
        }

        self.cleanup(repo)
    }

    /// Resume a journalled transaction found at startup.
    pub fn resume(&mut self, repo: &Repo, home_dir: &Path) -> Result<ResumeOutcome> {
        match self.j.phase {
            Phase::Preparing => {
                // Nothing was applied and `main` never moved, so the merges
                // are simply redone. Clear a half-finished merge first, or the
                // worktree index stays unmerged forever.
                refresh_sparse(&self.git, &[&self.j.start, "HEAD"])?;
                keeping_gitfile(&self.git, || {
                    let _ = self.git.run(&["merge", "--abort"]);
                    self.git.ok(&["reset", "--hard", &self.j.start])
                })?;
                self.j.attempts = 0;
                self.write_journal()?;
                Ok(ResumeOutcome::Restart)
            }
            Phase::Applying | Phase::Reconciling => {
                // A crash during reconciliation left the journal on the old
                // target; the worktree goes back to it and apply hits the same
                // concurrent edit again, which is exactly the retry we want.
                let target = self
                    .j
                    .target
                    .clone()
                    .ok_or_else(|| anyhow!("journal in {:?} with no target", self.j.phase))?;
                refresh_sparse(&self.git, &[&target, "HEAD"])?;
                keeping_gitfile(&self.git, || {
                    let _ = self.git.run(&["merge", "--abort"]);
                    self.git.ok(&["reset", "--hard", &target])?;
                    narrow_sparse(&self.git)
                })?;
                #[cfg(target_os = "macos")]
                self.refit(repo, &target)?;
                self.j.phase = Phase::Applying;
                if let Some((_, rel)) = self.j.intent.take() {
                    sweep_tmp_litter(repo, &rel);
                }
                // The reconciliation budget bounds one cycle, not the journal:
                // a transaction that ran out of attempts while the user was
                // typing must get a fresh budget next cycle, or a root that
                // has gone quiet stays Pending forever.
                self.j.attempts = 0;
                self.write_journal()?;
                let skipped = self.apply(repo, home_dir)?;
                if skipped.is_empty() {
                    self.finalize(repo)?;
                    Ok(ResumeOutcome::Finished)
                } else {
                    Ok(ResumeOutcome::Pending(skipped))
                }
            }
            Phase::Finalizing => {
                self.finalize(repo)?;
                Ok(ResumeOutcome::Finished)
            }
        }
    }

    // --- internals --------------------------------------------------------

    /// Write `live`, the live file of `rel` whose name `pre` could not hold,
    /// to a `.restored` file beside it when `pre`'s history has no such
    /// version. Not where the name in any letter case is Secret, or sealed in
    /// `pre` or the target: the copy could miss that class, so the trash copy
    /// alone keeps the edit.
    fn keep_collided_edit(&self, repo: &Repo, rel: &Path, live: &FileState) -> Result<()> {
        let Some(pre) = self.j.pre.as_deref() else {
            return Ok(());
        };
        let name = crate::portable::git_rel(rel).to_lowercase();
        if self
            .codec()
            .is_some_and(|c| c.is_secret(rel) || c.is_secret(Path::new(&name)))
        {
            return Ok(());
        }
        for rev in [Some(pre), self.j.target.as_deref()].into_iter().flatten() {
            for (_, twin) in repo.ls_tree(rev)? {
                if crate::portable::git_rel(&twin).to_lowercase() != name {
                    continue;
                }
                let sealed = match blob_at(&repo.git, rev, &twin)? {
                    Some(b) => blob_bytes(&repo.git, &b).map_or(true, |b| crypt::is_envelope(&b)),
                    None => false,
                };
                if sealed || self.codec().is_some_and(|c| c.is_secret(&twin)) {
                    return Ok(());
                }
            }
        }
        if !repo.was_committed(pre, rel, &live.bytes)? {
            mirror::write_restored_sibling(&repo.root, rel, live, true)?;
        }
        Ok(())
    }

    /// macOS: bring a journal an older Dotlore left to the shape
    /// [`Repo::tx_changes`] gives a new one, which this leaves as it is. The
    /// old one lists names this Mac cannot hold, and may have added a
    /// case-only rename's new spelling before the deletion of the old one:
    /// both are one file, already done.
    #[cfg(target_os = "macos")]
    fn refit(&mut self, repo: &Repo, target: &str) -> Result<()> {
        let entries = project::read(&self.worktree)?.tracked();
        let changes = repo.fit_changes(self.changes(), self.j.pre.as_deref(), target, &entries)?;
        let fold = |p: &Path| p.to_string_lossy().to_lowercase();
        let written: HashSet<String> = changes
            .iter()
            .filter(|(s, p)| *s != Status::Deleted && self.j.applied.contains(p))
            .map(|(_, p)| fold(p))
            .collect();
        for (status, rel) in &changes {
            if *status == Status::Deleted
                && !self.j.applied.contains(rel)
                && written.contains(&fold(rel))
            {
                self.j.applied.push(rel.clone());
            }
        }
        self.j.changes = changes.into_iter().map(|(s, p)| (s.into(), p)).collect();
        Ok(())
    }

    /// Unapplied target entries that are envelopes the codec cannot open
    /// (locked, or sealed to another key): held, never an error. Reads only
    /// each file's header; a source that is missing, not a regular file or
    /// malformed is left to [`desired_state`]. Empty without a codec.
    fn held_targets(&self) -> Vec<PathBuf> {
        let Some(codec) = &self.codec else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (status, rel) in self.changes() {
            if status == Status::Deleted || self.j.applied.contains(&rel) {
                continue;
            }
            let src = self.worktree.join(&rel);
            if !fs::symlink_metadata(&src).is_ok_and(|m| m.file_type().is_file()) {
                continue;
            }
            let mut head = Vec::with_capacity(crypt::HEADER_LEN);
            let read = fs::File::open(&src)
                .and_then(|f| f.take(crypt::HEADER_LEN as u64).read_to_end(&mut head));
            if read.is_ok() && crypt::is_envelope(&head) && !can_open(codec, &head) {
                out.push(rel);
            }
        }
        out
    }

    /// Hold `rels`: record them in the held ledger, then drop them from the
    /// change set, ledger first so a crash between the two never loses a
    /// hold. A path the ledger already holds keeps its first entry's
    /// previous blob and hold-time live hash; only its incoming blob (and
    /// the device behind it) moves. A superseded entry is replaced by a
    /// fresh one: the user's edit it recorded is already captured.
    fn hold(&mut self, repo: &Repo, mut rels: Vec<PathBuf>) -> Result<()> {
        rels.sort();
        rels.dedup();
        if rels.is_empty() {
            return Ok(());
        }
        let target = self
            .j
            .target
            .clone()
            .ok_or_else(|| anyhow!("hold with no target"))?;
        let mut ledger = repo.held()?;
        let mut changed = false;
        for rel in &rels {
            let incoming = blob_at(&repo.git, &target, rel)?;
            match ledger.get_mut(rel) {
                Some(e) if !e.superseded => {
                    if e.incoming != incoming {
                        e.incoming = incoming;
                        e.from = last_author8(&repo.git, &target, rel);
                        changed = true;
                    }
                }
                _ => {
                    let previous = match &self.j.pre {
                        Some(pre) => blob_at(&repo.git, pre, rel)?,
                        None => None,
                    };
                    let mut evicted = false;
                    let live = match repo.live_path(rel) {
                        Ok(live) => match live_state(&repo.root, &live)? {
                            Some(Some(state)) => Some(mirror::sha_hex(&state.bytes)),
                            // Evicted reads as absent, but it comes back with
                            // the bytes it had: the `previous` plaintext.
                            Some(None) if mirror::evicted_at(&live) => {
                                let hash = self.previous_plain_hash(repo, rel, previous.as_deref());
                                evicted = hash.is_none();
                                hash
                            }
                            _ => None,
                        },
                        Err(_) => None,
                    };
                    let entry = HeldEntry {
                        incoming,
                        previous,
                        live,
                        evicted,
                        superseded: false,
                        from: last_author8(&repo.git, &target, rel),
                    };
                    ledger.insert(rel.clone(), entry);
                    changed = true;
                }
            }
        }
        if changed {
            repo.save_held(&ledger)?;
        }
        self.j.changes.retain(|(_, p)| !rels.contains(p));
        self.write_journal()
    }

    /// The plaintext hash of blob `previous` at `rel`: its own hash when it
    /// is plaintext, the codec cache's pair (which works while locked) or
    /// what opening it gives. `None` when no blob or no way to tell.
    fn previous_plain_hash(
        &self,
        repo: &Repo,
        rel: &Path,
        previous: Option<&str>,
    ) -> Option<String> {
        let bytes = blob_bytes(&repo.git, previous?).ok()?;
        match self.codec() {
            Some(codec) => codec.plain_hash(rel, &bytes).ok().flatten(),
            None => Some(mirror::sha_hex(&bytes)),
        }
    }

    fn unapplied(&self) -> Vec<PathBuf> {
        self.j
            .changes
            .iter()
            .map(|(_, p)| p.clone())
            .filter(|p| !self.j.applied.contains(p))
            .collect()
    }

    fn acknowledge(&mut self, rel: &Path) -> Result<()> {
        if !self.j.applied.contains(&rel.to_path_buf()) {
            self.j.applied.push(rel.to_path_buf());
        }
        self.j.intent = None;
        self.write_journal()
    }

    /// Rebuild the merge around a root file that changed under us.
    ///
    /// Baseline `B` = the pre-merge values for paths not yet applied plus the
    /// acknowledged target values for the ones that are — that is exactly what
    /// the root holds now. The freshly captured root becomes `L` (a child of
    /// `B` only), the desired tree becomes `T` (a child of `B` *and* of the
    /// old target, so the remote history it carries stays an ancestor and is
    /// never merged again), and the two are merged by the usual policy.
    ///
    /// Returns `false` when the attempt budget is spent; the caller reports
    /// the remaining paths as pending and the journal survives for next cycle.
    fn reconcile(&mut self, repo: &Repo, home_dir: &Path) -> Result<bool> {
        self.j.attempts += 1;
        if self.j.attempts > MAX_RECONCILE {
            return Ok(false);
        }
        self.j.phase = Phase::Reconciling;
        self.j.intent = None;
        self.write_journal()?;

        // Worktree still holds the merged target here; reset below would
        // drop `.dotloreproject`. Staging's list is the old one and would
        // skip a peer-just-tracked entry (see the named test).
        let entries = project::read(&self.worktree)?.tracked();

        let target = self
            .j
            .target
            .clone()
            .ok_or_else(|| anyhow!("reconcile with no target"))?;
        let g = &self.git;

        // B: the root as it stood when apply started, path by path.
        let mut revs = vec![target.as_str()];
        revs.extend(self.j.pre.as_deref());
        let unheld = refresh_sparse(g, &revs)?;
        match &self.j.pre {
            Some(pre) => keeping_gitfile(g, || g.ok(&["reset", "--hard", pre]))?,
            None => {
                let empty = g.ok(&["hash-object", "-w", "-t", "tree", "/dev/null"])?;
                let base = g.ok(&["commit-tree", "-m", "empty baseline", &empty])?;
                keeping_gitfile(g, || g.ok(&["reset", "--hard", &base]))?
            }
        };
        for rel in self.j.applied.clone() {
            let p = rel
                .to_str()
                .ok_or_else(|| anyhow!("non-utf8 path {}", rel.display()))?;
            // Windows and macOS: `checkout` writes a name the sparse patterns keep out
            // when its blob differs from the index, and `rm` refuses one
            // (exit 1). It stays at the baseline, skipped.
            if is_unheld(&unheld, &rel) {
                continue;
            }
            let spec = literal(p);
            if g.run(&["checkout", &target, "--", &spec])?.status.success() {
                continue;
            }
            // Absent in the target: the acknowledged desired value is deletion.
            g.ok(&["rm", "-q", "-f", "--ignore-unmatch", "--", &spec])?;
        }
        stage_worktree(g, &self.worktree, &unheld)?;
        g.ok(&["commit", "--allow-empty", "-m", "reconcile baseline"])?;
        let base = g
            .rev("HEAD")
            .ok_or_else(|| anyhow!("reconcile baseline has no commit"))?;
        // Windows and macOS: from here the patterns keep out what `B` alone or the
        // target alone cannot hold, never a name only because the other
        // tree spells it in another letter case. Kept out for that too, a
        // case-only rename's new spelling kept the live file at `B`'s
        // spelling out of `L`: a live edit there was never captured, and
        // every reconcile met the same drift until the budget was spent.
        let target_alone = tree_excluded(g, Some(&target))?;
        let unheld = keeping_gitfile(g, || narrow_sparse_with(g, &target_alone))?;

        // L: the same baseline carrying whatever the root holds right now.
        // Through the codec: a Secret file is captured sealed, and one whose
        // plaintext the baseline envelope already holds keeps that blob. A
        // staged envelope it cannot open is left at the baseline
        // ([`mirror::MirrorReport::locked`]), which is what L then says
        // about it, and so is a held path whose live file is unchanged.
        let held = repo.held()?;
        mirror::root_to_staging_codec(
            &repo.root,
            &self.worktree,
            &entries,
            &repo.ignore_text(home_dir),
            repo.limits,
            repo.reinclude_guard()?.as_ref(),
            self.codec.as_ref(),
            &held,
        )?;
        // The patterns are `B`'s, and `HEAD` is `B`: the held paths' checkout
        // below writes only names they let through, and the capture skips
        // every name they keep out.
        // Held paths stay at the baseline: no copy, no removal. Their live
        // file still holds the old bytes (or an edit made while held, which
        // the next mirror pass captures with the incoming envelope as a
        // sibling, see `Repo::stage_and_commit`), so capturing it here would
        // publish a revert of the change being held.
        for rel in held.keys() {
            // Windows and macOS: never checked out where the patterns keep it out.
            if is_unheld(&unheld, rel) {
                continue;
            }
            let spec = literal_path(rel)?;
            if !g.run(&["checkout", "HEAD", "--", &spec])?.status.success() {
                let _ = fs::remove_file(self.worktree.join(rel));
            }
        }
        unstage_overwritten_links(g, &self.worktree, &[])?;
        stage_worktree(g, &self.worktree, &unheld)?;
        // A file the user deleted during the apply is captured here, not by
        // `commit_local`: keep it in the trash before `L` is committed.
        let kept = repo.trash_local_deletions(g, &base);
        // Before `?`: a pass that fails part-way may have kept copies.
        self.wrote_trash |= !matches!(kept, Ok(false));
        kept?;
        g.ok(&[
            "commit",
            "--allow-empty",
            "-m",
            &format!("local {}", repo.id8()),
        ])?;
        let local = g
            .rev("HEAD")
            .ok_or_else(|| anyhow!("reconcile local has no commit"))?;

        // T: the desired tree, still descended from the merged remote history.
        let t = g.ok(&[
            "commit-tree",
            "-m",
            "merged",
            "-p",
            &base,
            "-p",
            &target,
            &format!("{target}^{{tree}}"),
        ])?;
        // No commit yet: the presence rule must see the merged index first.
        // `B` is a parent of both, so the histories are never unrelated.
        let unheld = refresh_sparse(g, &[&t])?;
        let out = merge_into(
            g,
            &self.scratch(),
            &["merge", "--no-commit", "--no-ff", "--end-of-options", &t],
            &unheld,
            &t,
        )?;
        let conflicted = !out.status.success();
        if conflicted {
            // `T` wins content conflicts: peers already hold it, so letting the
            // unpublished root edit win would flip their live file back. That
            // edit is this device's, so the sibling carries our id8. Only this
            // device makes this merge, so the cross-device `Newer` rule is not
            // needed, and with `L` and `T` often in the same second it was a
            // hash coin flip that put a peer's bytes under our id8.
            let before = new_siblings_base(self)?;
            (self.resolve_index)(g, &t, &repo.my_id, &repo.my_id, Winner::Theirs)?;
            drop_same_plaintext_siblings(self, &before, &t)?;
        }
        // Presence (delete vs re-add) is not a content conflict: the newer
        // user event wins, so a delete captured in `L` can beat `T`. `merged`
        // is a merge commit, so it is no event. `entries` is the merged list:
        // `L` keeps the baseline's `.dotloreproject`, so the merge takes `T`'s.
        crate::conflict::settle_presence(g, "HEAD", &t, &entries)?;
        if !unheld.is_empty() {
            refresh_sparse(g, &[&t])?;
        }
        if conflicted {
            g.ok(&["commit", "--no-edit", "-m", "reconcile"])?;
        } else {
            // git's own merge message, as the committed clean merge had.
            g.ok(&["commit", "--no-edit"])?;
        }

        let new_target = g
            .rev("HEAD")
            .ok_or_else(|| anyhow!("reconcile produced no commit"))?;
        repo.git
            .ok(&["update-ref", &tx_ref(&self.id, "base"), &base])?;
        repo.git
            .ok(&["update-ref", &tx_ref(&self.id, "local"), &local])?;
        repo.git
            .ok(&["update-ref", &tx_ref(&self.id, "target"), &new_target])?;

        // `local` is what the root holds right now — baseline values for the
        // paths this transaction never reached, acknowledged target values for
        // the ones it did, and the user's own edits on top — so it is the
        // expectation the retry must check against, and the applied set starts
        // over from it.
        keeping_gitfile(g, || narrow_sparse(g))?;
        self.j.changes = repo
            .tx_changes(Some(&local), &new_target, &entries)?
            .into_iter()
            .map(|(s, p)| (s.into(), p))
            .collect();
        self.j.pre = Some(local);
        self.j.target = Some(new_target);
        self.j.applied.clear();
        self.j.phase = Phase::Applying;
        self.write_journal()?;
        Ok(true)
    }

    /// Recreate the scratch worktree when a temp sweep removed it.
    fn ensure_worktree(&self, repo: &Repo) -> Result<()> {
        if self.worktree.join(".git").exists() {
            return Ok(());
        }
        let at = self
            .j
            .target
            .clone()
            .unwrap_or_else(|| self.j.start.clone());
        home_tmp_dir(&repo.home)?;
        let _ = fs::remove_dir_all(&self.worktree);
        repo.git.ok(&["worktree", "prune"])?;
        repo.add_worktree(&self.worktree, &at)
    }

    /// The empty work tree a Windows or macOS merge writes into instead of the
    /// transaction worktree ([`merge_into`]): beside it, named after it.
    fn scratch(&self) -> PathBuf {
        let mut name = self
            .worktree
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        name.push("-merge");
        self.worktree.with_file_name(name)
    }

    fn cleanup(&self, repo: &Repo) -> Result<()> {
        if let Some(w) = self.worktree.to_str() {
            let _ = repo.git.run(&["worktree", "remove", "--force", w]);
        }
        let _ = fs::remove_dir_all(&self.worktree);
        let _ = fs::remove_dir_all(self.scratch());
        let _ = repo.git.run(&["worktree", "prune"]);
        for name in ["start", "pre", "target", "base", "local"] {
            let _ = repo.git.run(&["update-ref", "-d", &tx_ref(&self.id, name)]);
        }
        // Last: while it exists, the transaction is still owed.
        match fs::remove_file(&self.journal_path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e).with_context(|| format!("removing {}", self.journal_path.display())),
        }
    }

    fn write_journal(&self) -> Result<()> {
        write_durable(&self.journal_path, &serde_json::to_vec(&self.j)?)
    }
}

// --- journal and delivery state -------------------------------------------

/// `Status` as stored in the journal; `mirror::Status` is not serializable and
/// is not ours to change.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
enum JStatus {
    Added,
    Modified,
    Deleted,
}

impl From<Status> for JStatus {
    fn from(s: Status) -> JStatus {
        match s {
            Status::Added => JStatus::Added,
            Status::Modified => JStatus::Modified,
            Status::Deleted => JStatus::Deleted,
        }
    }
}

impl From<JStatus> for Status {
    fn from(s: JStatus) -> Status {
        match s {
            JStatus::Added => Status::Added,
            JStatus::Modified => Status::Modified,
            JStatus::Deleted => Status::Deleted,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
struct Journal {
    version: u32,
    slug: String,
    id: String,
    worktree: PathBuf,
    provider_key: String,
    phase: Phase,
    /// Pre-merge head: what the live root is expected to match.
    pre: Option<String>,
    /// Where the scratch worktree was detached.
    start: String,
    target: Option<String>,
    changes: Vec<(JStatus, PathBuf)>,
    applied: Vec<PathBuf>,
    /// The path a write was started for but not yet acknowledged.
    intent: Option<(JStatus, PathBuf)>,
    attempts: u32,
}

/// See [`Repo::staging_fingerprint`]: one stat key per watched file, `None`
/// when it is absent (on unix, also when it cannot be stat'ed).
#[derive(PartialEq, Eq, Clone, Debug)]
pub struct Fingerprint(Vec<Option<StatKey>>);

/// The files [`Repo::staging_fingerprint`] stats in the staging repo at
/// `staging`.
fn fingerprint_paths(staging: &Path) -> Vec<PathBuf> {
    let dot_git = staging.join(".git");
    vec![
        dot_git.join("index"),
        dot_git.join("HEAD"),
        dot_git.join("refs").join("heads").join("main"),
        dot_git.join("packed-refs"),
        dot_git.join(STATE_FILE),
        staging.join(project::PROJECT_FILE),
        staging.join(project::IGNORE_FILE),
        staging.join(project::PROJECT_IGNORE_FILE),
    ]
}

/// [`Repo::staging_fingerprint`] of the staging repo at `staging`, without
/// opening it.
pub fn staging_print(staging: &Path) -> Fingerprint {
    fingerprint_of(&fingerprint_paths(staging))
}

fn fingerprint_of(paths: &[PathBuf]) -> Fingerprint {
    Fingerprint(paths.iter().map(|p| stat_key(p)).collect())
}

/// Stat keys of what [`Repo::published_to`] and [`Repo::own_data_lost`]
/// read in the staging repo at `staging` for `cloud`: the
/// [`Repo::staging_fingerprint`] files (the delivery state, `packed-refs`)
/// plus the loose `refs/dotlore/sent/<provider key>`. Remote refs are not
/// in it: only [`Repo::fetch_bundles`] moves them, and it saves the
/// delivery state with each. No `Repo`, no read and no spawn.
pub fn own_data_print(staging: &Path, cloud: &Cloud) -> Fingerprint {
    let mut paths = fingerprint_paths(staging);
    paths.push(
        staging
            .join(".git")
            .join("refs")
            .join("dotlore")
            .join("sent")
            .join(provider_key(cloud)),
    );
    fingerprint_of(&paths)
}

#[derive(PartialEq, Eq, Clone, Debug)]
struct StatKey {
    dev: u64,
    ino: u64,
    /// The high half of Windows' 128-bit file id.
    #[cfg(windows)]
    ino_hi: u64,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    /// 0 for a key read from the file; a fresh value for an existing file
    /// whose key could not be read, so it equals no other key.
    #[cfg(windows)]
    nonce: u64,
}

/// The stat key of `path` itself (never a symlink's target).
#[cfg(unix)]
fn stat_key(path: &Path) -> Option<StatKey> {
    let m = fs::symlink_metadata(path).ok()?;
    let ns = |s: i64, n: i64| i128::from(s) * 1_000_000_000 + i128::from(n);
    Some(StatKey {
        dev: m.dev(),
        ino: m.ino(),
        size: m.size(),
        mtime_ns: ns(m.mtime(), m.mtime_nsec()),
        ctime_ns: ns(m.ctime(), m.ctime_nsec()),
    })
}

/// The stat key of `path` itself, read from a handle opened on the name
/// (never a link's target): volume serial, 128-bit file id, size,
/// `LastWriteTime` and `ChangeTime`. `None` only when the name is missing.
/// An existing file without a readable key (a reparse point, a volume with
/// no file id or change time, any failed open or query) gets a fresh
/// `nonce`, so its key never equals an earlier one and the idle skip never
/// skips on it.
#[cfg(windows)]
fn stat_key(path: &Path) -> Option<StatKey> {
    use std::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(1);
    match crate::nofollow::path_stat(path) {
        Ok(s) => Some(StatKey {
            dev: s.volume,
            ino: s.id as u64,
            ino_hi: (s.id >> 64) as u64,
            size: s.size,
            mtime_ns: s.mtime_ns,
            ctime_ns: s.ctime_ns,
            nonce: 0,
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some(StatKey {
            dev: 0,
            ino: 0,
            ino_hi: 0,
            size: 0,
            mtime_ns: 0,
            ctime_ns: 0,
            nonce: NEXT.fetch_add(1, Ordering::Relaxed),
        }),
    }
}

/// Per-provider delivery state, kept out of the cloud and out of config.
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Eq, Debug)]
struct State {
    #[serde(default)]
    providers: BTreeMap<String, ProviderState>,
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Eq, Debug)]
struct ProviderState {
    /// The path the key was derived from, so a hash collision is an error
    /// rather than two providers quietly sharing one counter.
    path: PathBuf,
    #[serde(default)]
    consumed: BTreeMap<String, u64>,
    #[serde(default)]
    own_next_seq: u64,
}

fn provider_slot<'a>(
    state: &'a mut State,
    key: &str,
    base: &Path,
) -> Result<&'a mut ProviderState> {
    let slot = state
        .providers
        .entry(key.to_string())
        .or_insert_with(|| ProviderState {
            path: base.to_path_buf(),
            ..ProviderState::default()
        });
    if slot.path != base {
        bail!(
            "provider key {key} already belongs to {}, not {}",
            slot.path.display(),
            base.display()
        );
    }
    Ok(slot)
}

// --- free helpers ---------------------------------------------------------

/// The delivery-state namespace for a provider: the git blob hash of its
/// canonical base path.
///
/// Switching provider must not reuse another provider's acknowledgements, and
/// the key ends up inside ref names, so it has to be short and ref-safe.
pub fn provider_key(cloud: &Cloud) -> String {
    // Exact on unix. Elsewhere a base is a canonicalized UTF-8 string (IPC,
    // `config.json`) plus Dotlore's own names, so in practice this converts;
    // one that is not valid Unicode hashes its lossy form, so two such bases
    // never share the empty path's key.
    let path: std::borrow::Cow<'_, [u8]> = match crate::nofollow::path_as_bytes(&cloud.base) {
        Ok(bytes) => bytes.into(),
        Err(_) => cloud
            .base
            .to_string_lossy()
            .into_owned()
            .into_bytes()
            .into(),
    };
    let mut msg = format!("blob {}\0", path.len()).into_bytes();
    msg.extend_from_slice(&path);
    hex(&sha1(&msg))
}

/// `refs/remotes/<provider-key>/<device-id>/main` — the only place another
/// device's head is recorded, namespaced so a provider switch starts clean.
pub fn remote_ref(provider_key: &str, device_id: &str) -> String {
    format!("refs/remotes/{provider_key}/{device_id}/main")
}

/// Effective ignore text: the never-list, then the per-project list. A `\n`
/// goes between them when needed so the two never share a line. A project `!`
/// line re-includes a path the never-list ignores; the capture's
/// [`mirror::ReincludeGuard`] keeps the sensitive ones out, a peer's list
/// included.
pub fn join_ignore(never: &str, project: &str) -> String {
    let mut text = never.to_string();
    if !project.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(project);
    text
}

fn tx_ref(id: &str, name: &str) -> String {
    format!("refs/dotlore/tx/{id}/{name}")
}

fn remote_heads(repo: &Repo, provider_key: &str) -> Result<Vec<String>> {
    let prefix = format!("refs/remotes/{provider_key}/");
    let out = repo
        .git
        .ok(&["for-each-ref", "--format=%(objectname)", &prefix])?;
    Ok(out.lines().map(|l| l.trim().to_string()).collect())
}

fn short8(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// A relative path made only of plain names: no `..`, no root, no prefix.
fn plain_rel(rel: &Path) -> bool {
    !rel.as_os_str().is_empty() && rel.components().all(|c| matches!(c, Component::Normal(_)))
}

/// `[a-z0-9]+(-[a-z0-9]+)*` — also the shape that makes a slug safe as a
/// single path component.
pub(crate) fn valid_slug(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.ends_with('-')
        && !s.contains("--")
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Raw `git log` output of the non-merge commits selected by `args`, with
/// their `--raw` changes. See [`Repo::event_log`].
fn event_log(git: &Git, args: &[&str]) -> Result<Vec<u8>> {
    let mut argv = vec![
        "log",
        "--no-merges",
        "--full-history",
        "--raw",
        "--no-abbrev",
        "--no-renames",
        "-z",
        EVENT_FORMAT,
    ];
    argv.extend_from_slice(args);
    let o = git.run(&argv)?;
    if !o.status.success() {
        bail!(
            "git log failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(o.stdout)
}

/// The user events selected by `args` (revisions, negations, pathspecs),
/// each with its changed paths. Staging-private names (which include
/// conflict siblings) and undecodable names are dropped.
pub(crate) fn user_events(
    git: &Git,
    args: &[&str],
) -> Result<Vec<(PathEvent, Vec<(PathBuf, RawChange)>)>> {
    let out = event_log(git, args)?;
    Ok(parse_event_log(&out)
        .into_iter()
        .map(|(event, changes)| {
            let changes = changes
                .into_iter()
                .filter_map(|(path, change)| Some((usable_entry(path)?, change)))
                .collect();
            (event, changes)
        })
        .collect())
}

/// Does any user event separate `a` from `b`?
///
/// True when they share a merge-base and the symmetric difference `a...b`
/// holds at least one user event (a non-merge commit under
/// [`EVENT_SUBJECTS`]), on either side. Both identical-tree shortcuts ask
/// this, but about different commits: the engine's settled marker
/// (`needs_merge`) about the durable `main`, `merge_remote` adoption about
/// the transaction's HEAD, so their answers can differ within a cycle.
/// Either outcome is safe and settles on the next cycle. Without a
/// merge-base the presence rule does not run either, and the shortcut stays.
pub(crate) fn histories_differ(git: &Git, a: &str, b: &str) -> Result<bool> {
    if crate::conflict::merge_bases(git, a, b)?.is_empty() {
        return Ok(false);
    }
    let range = format!("{a}...{b}");
    Ok(!user_events(git, &["--end-of-options", &range])?.is_empty())
}

/// Staging-private entries, and names git can carry but we cannot pass to it.
///
/// On Windows also a name that computer cannot hold ([`crate::portable`]):
/// it never reaches apply. Unix keeps every name its paths can hold.
fn usable_entry(path: &[u8]) -> Option<PathBuf> {
    // `Git::run` takes `&str`, so a name we cannot decode could never be
    // handed back to git. Staging never creates one; another device might.
    let p = crate::portable::rel_path_bytes(path).ok()?;
    if p.as_os_str().is_empty() || p.to_str().is_none() {
        return None;
    }
    #[cfg(windows)]
    if crate::portable::name_issue(p.to_str()?).is_some() {
        return None;
    }
    let private = p.components().any(|c| match c {
        Component::Normal(n) => crate::project::staging_private(&n.to_string_lossy()),
        _ => true,
    });
    if private {
        None
    } else {
        Some(p)
    }
}

/// A full (SHA-1) commit id.
pub(crate) fn is_commit_id(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A full commit id, or a `refs/...` name of plain characters.
fn valid_rev(r: &str) -> bool {
    let commit = is_commit_id(r);
    let named = r.starts_with("refs/")
        && !r.contains("..")
        && !r.contains("//")
        && !r.ends_with('/')
        && r.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'));
    commit || named
}

/// What a `--raw` change left at its path.
pub(crate) type RawChange = Option<Option<(String, bool)>>;

/// The user events of an [`Repo::event_log`] stream, each with its
/// `(path, change)` entries.
///
/// The stream is NUL-separated: a header token (starting with the `%x1e`
/// marker), then `(meta, path)` token pairs, the first meta prefixed with a
/// newline. It is walked positionally, so a peer's path that starts with the
/// marker or with `:` is still read as a path. Headers that do not parse and
/// commits outside [`EVENT_SUBJECTS`] are dropped with their entries.
fn parse_event_log(out: &[u8]) -> Vec<(PathEvent, Vec<(&[u8], RawChange)>)> {
    let mut commits = Vec::new();
    let mut current: Option<(Option<PathEvent>, Vec<(&[u8], RawChange)>)> = None;
    let mut tokens = out.split(|b| *b == 0);
    while let Some(token) = tokens.next() {
        let token = token.strip_prefix(b"\n").unwrap_or(token);
        if let Some(meta) = token.strip_prefix(b":") {
            let Some(path) = tokens.next() else {
                break;
            };
            if let Some((_, changes)) = current.as_mut() {
                changes.push((path, raw_change(meta)));
            }
        } else if let Some(header) = token.strip_prefix(b"\x1e") {
            if let Some((Some(event), changes)) = current.take() {
                commits.push((event, changes));
            }
            current = Some((event_header(header), Vec::new()));
        }
    }
    if let Some((Some(event), changes)) = current {
        commits.push((event, changes));
    }
    commits
}

/// `%H %ct %ae %an %s` split by `%x1f`, or `None` for a malformed header or
/// a subject outside [`EVENT_SUBJECTS`]. Hash and time are validated, so a
/// separator inside a peer's name or email can only garble the strings after
/// it.
fn event_header(header: &[u8]) -> Option<PathEvent> {
    let text = String::from_utf8_lossy(header);
    let mut f = text.splitn(5, '\x1f');
    let commit = f.next()?;
    if !is_commit_id(commit) {
        return None;
    }
    let time = f.next()?.parse().ok()?;
    let email = f.next()?;
    let author = f.next()?;
    let subject = f.next()?;
    if !EVENT_SUBJECTS.iter().any(|s| subject.starts_with(s)) {
        return None;
    }
    let device_id = email
        .rsplit_once('@')
        .filter(|(id, domain)| *domain == "dotlore" && valid_device(id))
        .map(|(id, _)| id.to_string());
    Some(PathEvent {
        commit: commit.to_string(),
        time,
        device_id,
        author: author.to_string(),
        subject: subject.to_string(),
        blob: None,
    })
}

/// `<old mode> <new mode> <old oid> <new oid> <status>`: `Some(None)` for a
/// deletion, `Some(Some((oid, executable)))` for a regular file, `None` for
/// anything else (a symlink, a gitlink, a line that does not parse).
fn raw_change(meta: &[u8]) -> RawChange {
    let text = std::str::from_utf8(meta).ok()?;
    let f: Vec<&str> = text.split(' ').collect();
    let [_, mode, _, oid, status] = f.as_slice() else {
        return None;
    };
    if status.starts_with('D') {
        return Some(None);
    }
    let regular = mode.starts_with("100") && oid.len() == 40;
    regular.then(|| Some((oid.to_string(), *mode == "100755")))
}

/// Windows and macOS: rewrite the sparse-checkout file of `g`'s worktree for the names
/// in its index and in the trees of `revs`, so every name this computer
/// cannot hold ([`excluded`]) stays skip-worktree and is never written.
///
/// Call it right before each git command that writes that worktree from a
/// tree (`merge`, `merge --abort`, `reset --hard`, `read-tree -u`,
/// `checkout <rev> -- …`), naming every rev the command may write; never
/// rely on an earlier call. The file is per worktree (`--git-path`, asked
/// inside it), and a missing one makes git check out everything. Returns
/// the exclusions it wrote, for the pathspec calls that must skip them.
/// Does nothing elsewhere, where it returns none.
fn refresh_sparse(g: &Git, revs: &[&str]) -> Result<Excluded> {
    let unheld = excluded_here(g, revs)?;
    write_sparse(g, &unheld)?;
    Ok(unheld)
}

/// Windows and macOS: write `unheld` as the sparse-checkout file of `g`'s
/// worktree, and return whether the staging repo uses sparse patterns.
///
/// On Windows it always does (`Repo::windows_setup`). On macOS it starts to
/// at the first name this Mac cannot hold; until then nothing is written, so
/// a repo without such a name keeps its config and its plain checkouts. The
/// settings are the ones `windows_setup` explains, and stay on. Does nothing
/// elsewhere.
fn write_sparse(g: &Git, unheld: &Excluded) -> Result<bool> {
    #[cfg(target_os = "macos")]
    if g.run(&["config", "--get", "core.sparseCheckout"])?.stdout != b"true\n" {
        if unheld.is_empty() {
            return Ok(false);
        }
        for (k, v) in [
            ("core.sparseCheckoutCone", "false"),
            ("sparse.expectFilesOutsideOfPatterns", "true"),
            // Last: it is what the check above reads.
            ("core.sparseCheckout", "true"),
        ] {
            g.ok(&["config", k, v])?;
        }
    }
    #[cfg(any(windows, target_os = "macos"))]
    {
        let at = g
            .repo
            .join(g.ok(&["rev-parse", "--git-path", "info/sparse-checkout"])?);
        if let Some(dir) = at.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(&at, unheld.sparse_checkout())
            .with_context(|| format!("writing {}", at.display()))?;
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (g, unheld);
    Ok(cfg!(any(windows, target_os = "macos")))
}

/// macOS: mark every index entry `unheld` keeps out as skip-worktree. A
/// Dotlore from before the exclusion checked such names out, one file for
/// both spellings, and `git add -u` would commit that file over the entry it
/// was not written for.
#[cfg(target_os = "macos")]
fn skip_unheld(g: &Git, unheld: &Excluded) -> Result<()> {
    if unheld.is_empty() {
        return Ok(());
    }
    write_sparse(g, unheld)?;
    let mut names = Vec::new();
    // "<tag> SP <name>", `S` for an entry already skipped.
    for entry in listing(g, &["ls-files", "-t", "-z"])?.split(|b| *b == 0) {
        let Some(name) = entry.get(2..).filter(|_| entry[0] != b'S') else {
            continue;
        };
        if unheld.issue(name).is_some() {
            names.extend_from_slice(name);
            names.push(0);
        }
    }
    if names.is_empty() {
        return Ok(());
    }
    let args = ["update-index", "--skip-worktree", "-z", "--stdin"];
    let out = g.run_input(&args, &names)?;
    if !out.status.success() {
        bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

/// Windows and macOS: once a write left `g`'s index at one tree, fit the worktree's
/// sparse patterns to that tree alone ([`refresh_sparse`] with no rev) and
/// apply them (`sparse-checkout reapply`), so a name only the union of the
/// trees kept out (a case-only rename's other spelling, a collider that is
/// gone) is written now and the worktree holds what this computer can of
/// that tree. Verified against git 2.54: `reapply` leaves a file already at
/// such a path as it is, with a warning. Returns the exclusions in force.
/// Does nothing elsewhere.
fn narrow_sparse(g: &Git) -> Result<Excluded> {
    narrow_sparse_with(g, &Excluded::default())
}

/// [`narrow_sparse`], also keeping out what `also` does.
fn narrow_sparse_with(g: &Git, also: &Excluded) -> Result<Excluded> {
    let unheld = excluded_here(g, &[])?.union(also);
    if write_sparse(g, &unheld)? {
        g.ok(&["sparse-checkout", "reapply"])?;
    }
    Ok(unheld)
}

/// Run `write`, a git command that writes the transaction worktree of `g`
/// from a tree, and keep that worktree's gitfile.
///
/// Windows: verified against git 2.54, with
/// `sparse.expectFilesOutsideOfPatterns` a merge (fast-forward or not)
/// that drops a skip-worktree entry unlinks whatever file answers to its
/// name, and NTFS lets `.git ` or `.git.` answer to the gitfile. A peer that
/// deletes such a name would remove it, and the next `git -C <worktree>`
/// would look for a repository above the state folder. A removed gitfile
/// gets its bytes back before anything else runs there; one that changed is
/// an error. Elsewhere it only runs `write`.
fn keeping_gitfile<T>(g: &Git, write: impl FnOnce() -> Result<T>) -> Result<T> {
    #[cfg(windows)]
    {
        let gitfile = g.repo.join(".git");
        let before =
            fs::read(&gitfile).with_context(|| format!("reading {}", gitfile.display()))?;
        let out = write();
        match fs::read(&gitfile) {
            Ok(now) if now == before => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&gitfile)
                    .and_then(|mut f| f.write_all(&before))
                    .with_context(|| format!("restoring {}", gitfile.display()))?;
            }
            _ => bail!("{} changed under a git write", gitfile.display()),
        }
        out
    }
    #[cfg(not(windows))]
    {
        let _ = g;
        write()
    }
}

/// Run `args`, a `git merge` that may stop on a conflict, in the
/// transaction worktree of `g`, keeping its gitfile ([`keeping_gitfile`]).
///
/// Windows and macOS, when `unheld` (the [`refresh_sparse`] set for the merge) is not
/// empty: merge-ort writes a conflicted path to the worktree whatever the
/// sparse patterns say (verified against git 2.56.1: `docs/a:b.md` became
/// a file `docs/a` with a stream `b.md`, and `GIT~1/hooks/post-commit`
/// unlinked the gitfile `GIT~1` names and made a folder there). So the
/// merge writes into `scratch`, an empty folder that is no repository and
/// is removed right after, and [`sync_beside`] then brings the worktree to
/// the merged index for every name it can hold. The resolver settles the
/// conflicted names it cannot hold in the index only. `their` is the rev
/// `args` merges. Elsewhere, and with nothing excluded, the merge runs in
/// place as it always did.
fn merge_into(
    g: &Git,
    scratch: &Path,
    args: &[&str],
    unheld: &Excluded,
    their: &str,
) -> Result<Output> {
    #[cfg(any(windows, target_os = "macos"))]
    if !unheld.is_empty() {
        return keeping_gitfile(g, || merge_beside(g, scratch, args, their));
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (scratch, unheld, their);
    keeping_gitfile(g, || g.run(args))
}

/// The Windows and macOS part of [`merge_into`].
///
/// git reads a `\` in a name as part of a file name, NTFS as a folder:
/// writing a conflicted `docs\u.md` into the empty `scratch` fails ("No
/// such file or directory") and git aborts the whole merge with nothing
/// to resolve (verified against git 2.56.1, rename/rename on such names).
/// So the folders the names of the index and of `their` reach through a
/// `\` are made in `scratch` first; whatever git then writes there is
/// removed with it.
#[cfg(any(windows, target_os = "macos"))]
fn merge_beside(g: &Git, scratch: &Path, args: &[&str], their: &str) -> Result<Output> {
    let _ = fs::remove_dir_all(scratch);
    fs::create_dir(scratch).with_context(|| format!("creating {}", scratch.display()))?;
    #[cfg(not(windows))]
    let _ = their;
    #[cfg(windows)]
    let mut names = listing(g, &["ls-files", "-z"])?;
    #[cfg(windows)]
    names.push(0);
    #[cfg(windows)]
    names.extend(tree_names(g, their)?.join(&0u8));
    #[cfg(windows)]
    for name in names.split(|b| *b == 0) {
        let Some(cut) = name.iter().rposition(|b| *b == b'\\') else {
            continue;
        };
        let mut dir = scratch.to_path_buf();
        let parts = String::from_utf8_lossy(&name[..cut]).into_owned();
        // Only parts NTFS holds as plain names: pushing a `C:` would put
        // the folder on that drive instead, outside `scratch`. Folders for
        // any other name are left to git, which then fails as before.
        if parts.split(['/', '\\']).all(|p| {
            !p.is_empty() && p != "." && p != ".." && crate::portable::name_issue(p).is_none()
        }) {
            dir.extend(parts.split(['/', '\\']));
            let _ = fs::create_dir_all(&dir);
        }
    }
    let tree = scratch
        .to_str()
        .ok_or_else(|| anyhow!("non-utf8 path {}", scratch.display()))?;
    let out = g.run(&[&["--work-tree", tree][..], args].concat());
    // What it holds is never read: a name that failed to go is harmless
    // there and removed before the next merge.
    let _ = fs::remove_dir_all(scratch);
    let out = out?;
    sync_beside(g)?;
    Ok(out)
}

/// After [`merge_beside`]: the worktree of `g` still holds `HEAD`. Remove
/// each file the merge dropped from the index and write every merged
/// stage-0 entry that is not skip-worktree (`checkout-index -a`, which
/// leaves unmerged entries alone), as the merge itself would have. A
/// dropped name `HEAD`'s tree alone cannot hold was never written, and on
/// NTFS it can answer to another file (`.git ` to the gitfile, `docs\x.md`
/// to `docs/x.md`, one member of a case collision to the other), so it is
/// never removed. The rest go through the no-follow walker, including a
/// name kept out only because the merged-in tree spells it in another
/// letter case: that file was written, and left behind it would answer to
/// the new spelling with the old bytes.
#[cfg(any(windows, target_os = "macos"))]
fn sync_beside(g: &Git) -> Result<()> {
    let never_written = tree_excluded(g, Some("HEAD"))?;
    let dropped = listing(
        g,
        &[
            "diff-index",
            "--cached",
            "--name-only",
            "-z",
            "--no-renames",
            "--diff-filter=D",
            "HEAD",
            "--",
        ],
    )?;
    for name in dropped.split(|b| *b == 0).filter(|n| !n.is_empty()) {
        if never_written.issue_folded(name).is_some() {
            continue;
        }
        let Ok(rel) = crate::portable::rel_path_bytes(name) else {
            continue;
        };
        match crate::nofollow::remove_file(&g.repo, &rel) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("removing {}", g.repo.join(&rel).display()))
            }
        }
    }
    g.ok(&["checkout-index", "-f", "-u", "-a", "-q"])?;
    Ok(())
}

/// Windows and macOS: the names in `g`'s index and in the trees of `revs` (those that
/// resolve) that this computer cannot hold, as git's raw names. The one
/// place the engine decides which tree names stay out of a worktree.
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn excluded(g: &Git, revs: &[&str]) -> Result<Excluded> {
    excluded_with(g, revs, b"")
}

/// [`excluded`] with one more raw name, `extra` (none when empty): a name
/// about to be added, which may collide with the others.
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn excluded_with(g: &Git, revs: &[&str], extra: &[u8]) -> Result<Excluded> {
    let mut names = listing(g, &["ls-files", "-z"])?;
    names.push(0);
    names.extend_from_slice(extra);
    names.push(0);
    for rev in revs {
        if let Some(commit) = g.rev(rev) {
            names.extend(listing(
                g,
                &["ls-tree", "-r", "-z", "--name-only", &commit],
            )?);
        }
    }
    Ok(Excluded::here(
        &g.repo,
        names.split(|b| *b == 0).filter(|n| !n.is_empty()),
    ))
}

/// [`excluded`] on Windows and macOS; none elsewhere, where no git runs.
pub(crate) fn excluded_here(g: &Git, revs: &[&str]) -> Result<Excluded> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        excluded(g, revs)
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = (g, revs);
        Ok(Excluded::default())
    }
}

/// Windows and macOS: the names `rev`'s tree alone cannot hold here (no index):
/// what a commit holds on this computer is its tree minus these. None for
/// `None`, and none (no git) elsewhere.
fn tree_excluded(g: &Git, rev: Option<&str>) -> Result<Excluded> {
    #[cfg(any(windows, target_os = "macos"))]
    if let Some(rev) = rev {
        let names = tree_names(g, rev)?;
        return Ok(Excluded::here(&g.repo, names.iter().map(Vec::as_slice)));
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    let _ = (g, rev);
    Ok(Excluded::default())
}

/// The raw names of `rev`'s tree; none when `rev` does not resolve.
#[cfg(any(windows, target_os = "macos"))]
fn tree_names(g: &Git, rev: &str) -> Result<Vec<Vec<u8>>> {
    let Some(commit) = g.rev(rev) else {
        return Ok(Vec::new());
    };
    let out = listing(g, &["ls-tree", "-r", "-z", "--name-only", &commit])?;
    Ok(out
        .split(|b| *b == 0)
        .filter(|n| !n.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

/// The stdout of a git listing that must succeed.
#[cfg(any(windows, target_os = "macos"))]
fn listing(g: &Git, args: &[&str]) -> Result<Vec<u8>> {
    let out = g.run(args)?;
    if !out.status.success() {
        bail!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// Whether `unheld` keeps `rel` out of a worktree.
fn is_unheld(unheld: &Excluded, rel: &Path) -> bool {
    !unheld.is_empty()
        && unheld
            .issue(crate::portable::git_rel(rel).as_bytes())
            .is_some()
}

/// Stage exactly what the mirror left in the staging worktree.
///
/// Literal pathspecs with `-f`: a `.gitignore` that happens to have been
/// copied in from the tracked root governs that project's repo, never ours,
/// and must not be able to drop a file out of the synced set. `git add -u`
/// then picks up tracked files the mirror deleted.
///
/// A file at a name `unheld` keeps out of the worktree (Windows and macOS: a live file
/// the mirror copied to a name this computer cannot hold) is never staged:
/// git refuses a path outside the sparse definition (exit 1), which would
/// stop every cycle. git compares those patterns without regard to ASCII
/// case on a case-insensitive volume, so the check does too. `add -u`
/// leaves skip-worktree entries alone, so their blobs stay.
fn stage_worktree(git: &Git, worktree: &Path, unheld: &Excluded) -> Result<()> {
    let mut files = Vec::new();
    collect_files(worktree, Path::new(""), &mut files)?;
    if !unheld.is_empty() {
        files.retain(|f| {
            let rel = crate::portable::git_rel(Path::new(f));
            unheld.issue_folded(rel.as_bytes()).is_none()
        });
    }
    #[cfg(target_os = "macos")]
    let respelled = drop_respelled(git, worktree, &mut files, unheld)?;
    files.sort();
    for chunk in files.chunks(ADD_CHUNK) {
        let mut args = vec!["add", "-f", "--"];
        let specs: Vec<String> = chunk.iter().map(|f| literal(f)).collect();
        args.extend(specs.iter().map(String::as_str));
        git.ok(&args)?;
    }
    // Not `add`: it reads the folder, which has the other spelling, to match
    // a pathspec.
    #[cfg(target_os = "macos")]
    for chunk in respelled.chunks(ADD_CHUNK) {
        let mut args = vec!["update-index", "--add", "--"];
        args.extend(chunk.iter().map(String::as_str));
        git.ok(&args)?;
    }
    git.ok(&["add", "-u"])?;
    Ok(())
}

/// macOS: take out of `files` the ones the index or `unheld` names in another
/// spelling of the same file. git folds only ASCII letters and composes
/// accents (`core.precomposeUnicode`); the volume folds every letter and
/// both forms of an accent. Added, such a file would become its own twin, or
/// be refused as a path outside the sparse definition. The volume is asked
/// (same inode), so no folding rule is copied here. `git add -u` takes the
/// tracked ones under their tracked name; returned are the new files of a
/// respelled folder, under the folder's tracked name.
#[cfg(target_os = "macos")]
fn drop_respelled(
    git: &Git,
    worktree: &Path,
    files: &mut Vec<String>,
    unheld: &Excluded,
) -> Result<Vec<String>> {
    use std::os::unix::fs::MetadataExt;
    let mut respelled = Vec::new();
    if files.iter().all(|f| f.is_ascii()) {
        return Ok(respelled);
    }
    let id = |rel: &str| {
        let md = fs::symlink_metadata(worktree.join(rel)).ok()?;
        Some((md.dev(), md.ino()))
    };
    /// `rel`, then each folder it is in, the innermost first.
    fn upward(rel: &str) -> impl Iterator<Item = &str> {
        std::iter::successors(Some(rel), |p| p.rsplit_once('/').map(|(folder, _)| folder))
    }
    let index = listing(git, &["ls-files", "-z"])?;
    let index: HashSet<&str> = index
        .split(|b| *b == 0)
        .filter_map(|n| std::str::from_utf8(n).ok())
        .filter(|n| !n.is_ascii())
        .collect();
    let names: HashSet<&str> = index.iter().flat_map(|n| upward(n)).collect();
    let tracked: BTreeMap<(u64, u64), &str> =
        names.iter().filter_map(|n| Some((id(n)?, *n))).collect();
    let excluded: HashSet<(u64, u64)> = unheld
        .iter()
        .filter_map(|(p, _)| id(std::str::from_utf8(p).ok()?))
        .collect();
    files.retain(|f| {
        if f.is_ascii() || index.contains(f.as_str()) {
            return true;
        }
        let ids: Vec<(&str, (u64, u64))> = upward(f).filter_map(|p| Some((p, id(p)?))).collect();
        if ids.iter().any(|(_, i)| excluded.contains(i)) {
            return false;
        }
        match ids.iter().find_map(|(p, i)| Some((*p, *tracked.get(i)?))) {
            Some((p, name)) if p != name => {
                if p != f {
                    respelled.push(format!("{name}{}", &f[p.len()..]));
                }
                false
            }
            _ => true,
        }
    });
    Ok(respelled)
}

/// Under `core.symlinks=false` git checks a mode-120000 entry out as a plain
/// file holding the link text, and `git add` keeps the recorded mode
/// whatever is written over it; receivers drop non-regular modes, so the
/// path would stop syncing for good. Every stage-0 such entry under `specs`
/// (literal pathspecs; the whole index when empty) whose worktree file no
/// longer holds the link text leaves the index, so the next add records a
/// regular file. One untouched since checkout stays as it is.
///
/// `git ls-files -m` decides "no longer holds": under `core.symlinks=false`
/// it compares a regular file with the link blob, from the index stat when
/// that still matches and by content otherwise. After the `ls-files -s`
/// listing, one `-m` spawn per chunk of such entries, never one per entry,
/// and none when there are none.
pub(crate) fn unstage_overwritten_links(
    git: &Git,
    worktree: &Path,
    specs: &[String],
) -> Result<()> {
    let mut args = vec!["ls-files", "-s", "-z", "--"];
    args.extend(specs.iter().map(String::as_str));
    let out = git.run(&args)?;
    if !out.status.success() {
        bail!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let mut links = Vec::new();
    // "<mode> SP <oid> SP <stage> TAB <path>"
    for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&entry[..tab]);
        let f: Vec<&str> = meta.split(' ').collect();
        let ["120000", _, "0"] = f.as_slice() else {
            continue;
        };
        let Ok(rel) = std::str::from_utf8(&entry[tab + 1..]) else {
            continue;
        };
        let path = worktree.join(rel);
        if mirror::symlink_on_path(worktree, &path)
            || !fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
        {
            continue;
        }
        links.push(literal(rel));
    }
    let mut drop = Vec::new();
    for chunk in links.chunks(ADD_CHUNK) {
        let mut args = vec!["ls-files", "-m", "-z", "--"];
        args.extend(chunk.iter().map(String::as_str));
        let out = git.run(&args)?;
        if !out.status.success() {
            bail!(
                "git ls-files -m failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        for rel in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
            if let Ok(rel) = std::str::from_utf8(rel) {
                drop.push(literal(rel));
            }
        }
    }
    for chunk in drop.chunks(ADD_CHUNK) {
        let mut args = vec!["rm", "--cached", "-f", "-q", "--"];
        args.extend(chunk.iter().map(String::as_str));
        git.ok(&args)?;
    }
    Ok(())
}

/// `:(literal)` disables pathspec globbing, so a file really called `a[b].md`
/// is staged as itself.
fn literal(rel: &str) -> String {
    format!(":(literal){rel}")
}

fn collect_files(base: &Path, rel: &Path, out: &mut Vec<String>) -> Result<()> {
    let dir = base.join(rel);
    for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name == ".git" {
            continue;
        }
        let child = rel.join(&name);
        let md = fs::symlink_metadata(entry.path())?;
        if md.is_dir() {
            collect_files(base, &child, out)?;
        } else if let Some(s) = child.to_str() {
            out.push(s.to_string());
        }
    }
    Ok(())
}

/// The siblings in `tx`'s index before a resolver call, so
/// [`drop_same_plaintext_siblings`] can tell the ones it adds. Empty (and no
/// git call) without a codec.
fn new_siblings_base(tx: &Transaction) -> Result<HashSet<PathBuf>> {
    if tx.codec.is_none() {
        return Ok(HashSet::new());
    }
    Ok(crate::conflict::list(&tx.git)?
        .into_iter()
        .map(|c| c.sibling)
        .collect())
}

/// After a resolver call: a sibling it just added whose envelope holds the
/// same plaintext as the winner's envelope is no conflict (two seals of one
/// plaintext never compare equal as blobs), so it is removed and the winner
/// kept. `before` is [`new_siblings_base`] from before the call; `their` is
/// the merged-in commit (`HEAD` is the local side).
///
/// When the codec cannot open one of the two envelopes (locked, another key,
/// damaged) the locked rule applies instead: if the local side is a pure
/// reseal ([`local_is_pure_reseal`]), the remote side becomes the result,
/// whichever side the resolver picked, and the sibling is removed; nothing
/// of this Mac's is lost. Otherwise the resolver's winner and sibling stay,
/// so a real conflict is published at once, the loser copied as is.
///
/// Returns the live paths whose sibling was removed. Does nothing without
/// a codec.
fn drop_same_plaintext_siblings(
    tx: &Transaction,
    before: &HashSet<PathBuf>,
    their: &str,
) -> Result<Vec<PathBuf>> {
    let Some(codec) = &tx.codec else {
        return Ok(Vec::new());
    };
    let g = &tx.git;
    // Stage 0 of the index, as raw bytes: what the resolver staged.
    let staged = |rel: &Path| -> Result<Option<Vec<u8>>> {
        let p = rel
            .to_str()
            .ok_or_else(|| anyhow!("non-utf8 path {}", rel.display()))?;
        let out = g.run(&["cat-file", "blob", &format!(":0:{p}")])?;
        Ok((out.status.success() && crypt::is_envelope(&out.stdout)).then_some(out.stdout))
    };
    // Windows and macOS: `checkout` writes a name the sparse patterns keep out and
    // `rm` refuses one (exit 1); such a pair keeps the resolver's winner and
    // sibling.
    let unheld = excluded_here(g, &[their])?;
    let mut dropped = Vec::new();
    for c in crate::conflict::list(g)? {
        if before.contains(&c.sibling) {
            continue;
        }
        if is_unheld(&unheld, &c.live) || is_unheld(&unheld, &c.sibling) {
            continue;
        }
        let (Some(winner), Some(loser)) = (staged(&c.live)?, staged(&c.sibling)?) else {
            continue;
        };
        let opened = (
            codec.open(&c.live, &winner).ok().flatten(),
            codec.open(&c.sibling, &loser).ok().flatten(),
        );
        let drop = match opened {
            (Some(w), Some(l)) => w == l,
            _ => {
                let pure = local_is_pure_reseal(g, codec, &c.live, their)?;
                if pure {
                    g.ok(&["checkout", their, "--", &literal_path(&c.live)?])?;
                }
                pure
            }
        };
        if drop {
            g.ok(&["rm", "-q", "-f", "--", &literal_path(&c.sibling)?])?;
            dropped.push(c.live);
        }
    }
    Ok(dropped)
}

/// Whether the local side (`HEAD`) of a conflicted merge with `their`
/// changed nothing at `rel` but the encryption: both sides are envelopes,
/// and the local envelope's plaintext hash (from the codec cache, or by
/// opening it) equals the plaintext hash of `rel` in every merge base.
///
/// A base blob that is plaintext is hashed as is; a base envelope only
/// counts when the cache holds its pair or the codec can open it — the
/// cache keeps one entry per path, normally the local envelope's, so a
/// sealed base this Mac cannot open proves nothing and the answer is
/// `false`. So is a merge with no base (an `AA` of unrelated histories) and
/// a base without the path: the sibling then stays, never hiding a
/// conflict.
fn local_is_pure_reseal(g: &Git, codec: &mirror::Codec, rel: &Path, their: &str) -> Result<bool> {
    let side = |rev: &str| -> Result<Option<Vec<u8>>> {
        let Some(oid) = blob_at(g, rev, rel)? else {
            return Ok(None);
        };
        Ok(Some(blob_bytes(g, &oid)?))
    };
    let (Some(local), Some(remote)) = (side("HEAD")?, side(their)?) else {
        return Ok(false);
    };
    if !crypt::is_envelope(&local) || !crypt::is_envelope(&remote) {
        return Ok(false);
    }
    let Some(plain) = codec.plain_hash(rel, &local).ok().flatten() else {
        return Ok(false);
    };
    let bases = crate::conflict::merge_bases(g, "HEAD", their)?;
    if bases.is_empty() {
        return Ok(false);
    }
    for base in &bases {
        let Some(bytes) = side(base)? else {
            return Ok(false);
        };
        if codec.plain_hash(rel, &bytes).ok().flatten().as_deref() != Some(plain.as_str()) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The held ledger file `path` (see [`Repo::held`]). A missing file is an
/// empty ledger; an unreadable or newer one is an error.
fn read_held(path: &Path) -> Result<BTreeMap<PathBuf, HeldEntry>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let file: HeldFile =
        serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?;
    if file.version != HELD_VERSION {
        bail!(
            "{} has version {}, expected {HELD_VERSION}",
            path.display(),
            file.version
        );
    }
    Ok(file
        .entries
        .into_iter()
        .map(|(rel, e)| (PathBuf::from(rel), e))
        .collect())
}

/// [`Repo::held_count`] for the staging repo at `staging`, without opening
/// it: one file read, for callers that only show the count.
pub fn held_count_in(staging: &Path) -> Result<usize> {
    let ledger = read_held(&staging.join(".git").join(HELD_FILE))?;
    Ok(ledger.values().filter(|e| !e.superseded).count())
}

/// One held entry's outcome in [`Repo::apply_held`].
enum Settled {
    Applied,
    Kept,
    Wait(String),
}

/// Why an envelope [`mirror::Codec::open`] could not open stays held: no
/// identity is loaded, or the envelope names another key.
fn held_reason(codec: &mirror::Codec) -> String {
    let locked = codec
        .identity
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_none();
    if locked {
        "waiting for the password".to_string()
    } else {
        #[cfg(target_os = "macos")]
        const OTHER_KEY: &str = "sealed to a key this Mac does not have";
        #[cfg(windows)]
        const OTHER_KEY: &str = "sealed to a key this PC does not have";
        #[cfg(target_os = "linux")]
        const OTHER_KEY: &str = "sealed to a key this computer does not have";
        OTHER_KEY.to_string()
    }
}

/// `:(literal)<rel>` for a path argument.
fn literal_path(rel: &Path) -> Result<String> {
    let p = rel
        .to_str()
        .ok_or_else(|| anyhow!("non-utf8 path {}", rel.display()))?;
    Ok(literal(p))
}

/// The blob id `rev` holds at `rel`, or `None` when it holds none.
fn blob_at(git: &Git, rev: &str, rel: &Path) -> Result<Option<String>> {
    rel.to_str()
        .ok_or_else(|| anyhow!("non-utf8 path {}", rel.display()))?;
    let p = crate::portable::git_rel(rel);
    let out = git.run(&["rev-parse", "--verify", "-q", &format!("{rev}:{p}")])?;
    let oid = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok((out.status.success() && is_commit_id(&oid)).then_some(oid))
}

/// The stage-0 blob id the index holds at `rel`, or `None`.
fn index_blob(git: &Git, rel: &Path) -> Result<Option<String>> {
    let out = git.run(&["ls-files", "-s", "-z", "--", &literal_path(rel)?])?;
    if !out.status.success() {
        bail!(
            "git ls-files {} failed: {}",
            rel.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    // "<mode> SP <oid> SP <stage> TAB <path>"
    for entry in out.stdout.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let Some(tab) = entry.iter().position(|b| *b == b'\t') else {
            continue;
        };
        let meta = String::from_utf8_lossy(&entry[..tab]);
        let f: Vec<&str> = meta.split(' ').collect();
        if let [_, oid, "0"] = f.as_slice() {
            if &entry[tab + 1..] == crate::nofollow::path_as_bytes(rel)? {
                return Ok(Some(oid.to_string()));
            }
        }
    }
    Ok(None)
}

/// The bytes of blob `oid`.
fn blob_bytes(git: &Git, oid: &str) -> Result<Vec<u8>> {
    if !is_commit_id(oid) {
        bail!("not a blob id: {oid:?}");
    }
    let out = git.run(&["cat-file", "blob", oid])?;
    if !out.status.success() {
        bail!(
            "git cat-file {oid} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

/// The id8 of the device whose non-merge commit last changed `rel` in
/// `rev`'s history, from its `<id>@dotlore` author email.
fn last_author8(git: &Git, rev: &str, rel: &Path) -> Option<String> {
    let spec = literal_path(rel).ok()?;
    let email = git
        .ok(&["log", "-1", "--no-merges", "--format=%ae", rev, "--", &spec])
        .ok()?;
    let (id, domain) = email.trim().rsplit_once('@')?;
    (domain == "dotlore" && valid_device(id)).then(|| short8(id).to_string())
}

/// Write `bytes` to the staging worktree file `path` (0644 or 0755),
/// replacing whatever non-directory entry is there.
fn write_staged(path: &Path, bytes: &[u8], executable: Option<bool>) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
        fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
    }
    fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))?;
    // No mode bits elsewhere: the default per-user ACLs apply, and git
    // keeps the index mode (`core.filemode=false`).
    #[cfg(unix)]
    if let Some(executable) = executable {
        let mode = if executable { 0o755 } else { 0o644 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}

/// What [`Repo::write_sibling`] did with a held path's incoming blob.
enum SiblingWrite {
    /// Written into the staging worktree at this rel: `add` it.
    Written(PathBuf),
    /// Windows and macOS: put in the index only, at a name this computer cannot hold.
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    IndexOnly,
    /// Not written: a symlink is on its staging path.
    Refused,
}

/// What [`desired_state`] found in the target.
enum Desired {
    /// The source is unusable (missing, or not a regular file — git stores a
    /// symlink as a mode-120000 blob): drift to report, not an absence to act
    /// on.
    Unusable,
    /// An envelope the codec cannot open (locked, or another key).
    Held,
    /// What the live file is to hold; `None` = absent.
    Write(Option<FileState>),
}

/// What the target wants this path to hold. With a codec an envelope is
/// opened, so this is what the live file is to hold; one it cannot open is
/// [`Desired::Held`], never an error.
fn desired_state(
    worktree: &Path,
    rel: &Path,
    status: Status,
    codec: Option<&mirror::Codec>,
) -> Result<Desired> {
    if status == Status::Deleted {
        return Ok(Desired::Write(None));
    }
    let src = worktree.join(rel);
    let md = match fs::symlink_metadata(&src) {
        Ok(md) => md,
        Err(_) => return Ok(Desired::Unusable),
    };
    if !md.file_type().is_file() {
        return Ok(Desired::Unusable);
    }
    let mut bytes = fs::read(&src).with_context(|| format!("reading {}", src.display()))?;
    if let Some(codec) = codec.filter(|_| crypt::is_envelope(&bytes)) {
        match codec.open(rel, &bytes)? {
            Some(plain) => bytes = plain,
            None => return Ok(Desired::Held),
        }
    }
    Ok(Desired::Write(Some(FileState {
        bytes,
        executable: mirror::exec_of(&md),
    })))
}

/// Whether `codec` holds the key the envelope header `head` names. A header
/// too short to name one counts as openable, so opening it reports it.
pub(crate) fn can_open(codec: &mirror::Codec, head: &[u8]) -> bool {
    let identity = codec.identity.read().unwrap_or_else(|e| e.into_inner());
    match (identity.as_ref(), crypt::envelope_fingerprint(head)) {
        (None, _) => false,
        (Some(_), None) => true,
        (Some(id), Some(fp)) => fp == crypt::fingerprint(&id.recipient()),
    }
}

/// What the live root holds. Outer `None` means "not something we may own
/// here": a symlink on the path, a directory where a file belongs, or a path
/// that cannot be stat'ed at all.
fn live_state(root: &Path, target: &Path) -> Result<Option<Option<FileState>>> {
    let mut at = Some(target);
    while let Some(p) = at {
        if !p.starts_with(root) {
            break;
        }
        if fs::symlink_metadata(p)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return Ok(None);
        }
        at = p.parent();
    }
    match fs::symlink_metadata(target) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(None)),
        Err(_) => Ok(None),
        Ok(md) if md.is_file() => Ok(Some(Some(FileState {
            bytes: fs::read(target)?,
            executable: mirror::exec_of(&md),
        }))),
        Ok(_) => Ok(None),
    }
}

/// Whether the live file at `target` is really gone: no symlink on the path
/// from `root` down to it (`symlink_metadata` only refuses to follow the last
/// component, so every ancestor is checked), and `NotFound` at the leaf or an
/// ancestor. Anything present, or any other stat error, is not an absence.
/// Metadata only: unlike [`live_state`] it never reads the file.
fn live_absent(root: &Path, target: &Path) -> bool {
    let mut at = Some(target);
    while let Some(p) = at {
        if !p.starts_with(root) {
            break;
        }
        if fs::symlink_metadata(p)
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            return false;
        }
        at = p.parent();
    }
    matches!(
        fs::symlink_metadata(target),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound
    )
}

/// Remove the temp files a crashed write of `rel` left in the live root.
///
/// The only reader of `Journal::intent`, and the reason it is written: a crash
/// inside `mirror::write_atomic` between its write and its rename leaves a
/// full copy of the tracked bytes beside the target, and `mirror`'s
/// `protected_name` makes every later mirror pass ignore that name forever —
/// so without this the copy stays in the user's real root for good. Best
/// effort throughout: an unwritable or vanished parent is litter left behind,
/// never a failed resume.
///
/// Matches `write_atomic`'s `.<name>.<pid>.dotlore-tmp` by prefix and suffix,
/// because the pid in the name belongs to the process that died. That is a
/// coupling to a private name in `mirror`; the two must change together.
fn sweep_tmp_litter(repo: &Repo, rel: &Path) {
    let Ok(live) = repo.live_path(rel) else {
        return;
    };
    let (Some(dir), Some(name)) = (live.parent(), live.file_name()) else {
        return;
    };
    let prefix = format!(".{}.", name.to_string_lossy());
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let found = entry.file_name().to_string_lossy().into_owned();
        // `remove_file` unlinks a symlink rather than following it, so a
        // planted link of this name costs its target nothing.
        if found.starts_with(&prefix) && found.ends_with(".dotlore-tmp") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// `<home>/tmp`, created and kept at 0700.
///
/// Everything staged here — the outgoing bundle, a transaction worktree — is a
/// copy of every tracked byte. `git bundle create` makes its file itself at a
/// umask-derived mode, so dotlore cannot close that window on the file; a 0700
/// parent closes it on the directory instead, since no other local account can
/// open, or even stat, an entry in a directory it cannot search. Chmodded on
/// every call rather than only on creation: that is self-healing, and it needs
/// no race-free "did I create it" check.
///
/// `<home>` itself is the wider perimeter — `<home>/repos/<slug>` holds the
/// same bytes at rest, permanently — and it is created by `config::lock`,
/// which every operation calls first. That is where its mode belongs.
fn home_tmp_dir(home: &Path) -> Result<PathBuf> {
    let dir = home.join("tmp");
    fs::create_dir_all(&dir)?;
    // Elsewhere the default per-user ACLs of the state dir apply.
    #[cfg(unix)]
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("securing {}", dir.display()))?;
    Ok(dir)
}

/// `<home>/trash/<slug>/<YYYY-MM-DD>/<HHMMSS>` in local time: where one apply
/// pass keeps the live files it deletes or overwrites. It sits in the state
/// dir, so it is never captured into a root and never published. A folder per
/// second of each pass, not per day, so a file replaced by a directory of the
/// same name later that day cannot collide with its earlier copy.
pub(crate) fn trash_dir(home: &Path, slug: &str, now: SystemTime) -> PathBuf {
    let secs = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    #[cfg(unix)]
    let (day, time) = {
        #[repr(C)]
        struct Tm {
            sec: i32,
            min: i32,
            hour: i32,
            mday: i32,
            mon: i32,
            year: i32,
            wday: i32,
            yday: i32,
            isdst: i32,
            gmtoff: std::os::raw::c_long,
            zone: *const std::os::raw::c_char,
        }
        extern "C" {
            fn localtime_r(t: *const i64, out: *mut Tm) -> *mut Tm;
        }
        let mut tm = Tm {
            sec: 0,
            min: 0,
            hour: 0,
            mday: 0,
            mon: 0,
            year: 0,
            wday: 0,
            yday: 0,
            isdst: 0,
            gmtoff: 0,
            zone: std::ptr::null(),
        };
        // SAFETY: `localtime_r` is in libSystem and glibc, with `time_t` as i64
        // and this `struct tm` layout on both 64-bit targets. It writes only `tm`.
        let ok = !unsafe { localtime_r(&secs, &mut tm) }.is_null();
        if ok {
            (
                format!("{:04}-{:02}-{:02}", tm.year + 1900, tm.mon + 1, tm.mday),
                format!("{:02}{:02}{:02}", tm.hour, tm.min, tm.sec),
            )
        } else {
            ("undated".to_string(), secs.to_string())
        }
    };
    // `now` as a FILETIME (100 ns ticks since 1601-01-01 UTC), then to the
    // local wall clock of that instant.
    #[cfg(windows)]
    let (day, time) = {
        use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
        use windows_sys::Win32::System::Time::{
            FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime,
        };
        let nanos = now
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos())
            .unwrap_or(0);
        let ticks = secs as u64 * 10_000_000 + u64::from(nanos / 100) + 116_444_736_000_000_000;
        let ft = FILETIME {
            dwLowDateTime: ticks as u32,
            dwHighDateTime: (ticks >> 32) as u32,
        };
        let zero = SYSTEMTIME {
            wYear: 0,
            wMonth: 0,
            wDayOfWeek: 0,
            wDay: 0,
            wHour: 0,
            wMinute: 0,
            wSecond: 0,
            wMilliseconds: 0,
        };
        let (mut utc, mut st) = (zero, zero);
        // SAFETY: both calls read only `ft` / `utc` and write only the
        // `SYSTEMTIME` they are given; a null zone means the current one.
        let ok = unsafe {
            FileTimeToSystemTime(&ft, &mut utc) != 0
                && SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut st) != 0
        };
        if ok {
            (
                format!("{:04}-{:02}-{:02}", st.wYear, st.wMonth, st.wDay),
                format!("{:02}{:02}{:02}", st.wHour, st.wMinute, st.wSecond),
            )
        } else {
            ("undated".to_string(), secs.to_string())
        }
    };
    home.join("trash").join(slug).join(day).join(time)
}

/// A name no other process can predict: 16 bytes from the OS CSPRNG
/// (`getrandom`) as hex, the same source `config::random_id` uses.
///
/// Names built from this are the only thing standing between a temp path and a
/// symlink pre-planted at it by another process of the same user, so the pid +
/// wall-clock nanos this used to be was not enough: the pid is readable and
/// the nanos are enumerable by anyone willing to plant a dense set of links
/// over a future window. That pair is kept only as the fallback for a
/// failing CSPRNG read —
/// unique, so nothing collides or corrupts, merely guessable. Failing a whole
/// sync over it would be the worse trade.
pub(crate) fn unique_id() -> String {
    let mut buf = [0u8; 16];
    if getrandom::getrandom(&mut buf).is_ok() {
        return buf.iter().map(|b| format!("{b:02x}")).collect();
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:x}-{nanos:x}", std::process::id())
}

/// Atomically replace `path` and make it durable before the rename is visible.
/// Same shape as `mirror::write_atomic`: `O_EXCL` refuses a pre-planted
/// symlink, the mode is restored on the handle, and `sync_all` runs before the
/// rename so a crash cannot leave a journal that is visible but truncated.
fn write_durable(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| anyhow!("no parent directory for {}", path.display()))?;
    fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .ok_or_else(|| anyhow!("bad file name for {}", path.display()))?
        .to_string_lossy()
        .into_owned();
    let tmp = dir.join(format!(".{name}.{}.tmp", unique_id()));
    let res = (|| -> Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        // Elsewhere the default per-user ACLs of the state dir apply.
        #[cfg(unix)]
        opts.mode(0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        #[cfg(unix)]
        f.set_permissions(fs::Permissions::from_mode(0o600))?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.with_context(|| format!("writing {}", path.display()))
}

// --- sha1 -----------------------------------------------------------------

/// SHA-1 of `data`. Used only to name a provider's delivery namespace, so that
/// `provider_key` is a real `git hash-object` id (pinned by a test) without a
/// hash crate; the locked dependency set has none and stdlib's hasher is not
/// stable across toolchains.
fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bits = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());

    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 80];
        for (i, c) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([c[0], c[1], c[2], c[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::ffi::OsStrExt;
    use std::sync::{Arc, RwLock};
    use tempfile::TempDir;

    const ID_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ID_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    /// Task 2 owns the real policy; nothing here reaches an unmerged index.
    fn no_resolver(_: &Git, _: &str, _: &str, _: &str, _: Winner) -> Result<Vec<PathBuf>> {
        bail!("index resolver not expected in this test")
    }

    struct Fx {
        home: TempDir,
        root: TempDir,
        provider: TempDir,
        repo: Repo,
    }

    fn fixture() -> Fx {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let repo = Repo::init(home.path(), "proj-claude", root.path(), "Mac A Pro", ID_A).unwrap();
        Fx {
            home,
            root,
            provider,
            repo,
        }
    }

    impl Fx {
        fn cloud(&self) -> Cloud {
            Cloud::new_open(self.provider.path().join("dotlore"))
        }
        fn write(&self, rel: &str, body: &[u8]) {
            let p = self.root.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
            self.track(&[rel]);
        }
        fn track(&self, keys: &[&str]) {
            let mut file = project::read(&self.repo.staging).unwrap();
            for k in keys {
                file.entries.insert(
                    (*k).to_string(),
                    project::EntryRecord {
                        gen: 1,
                        state: project::State::Tracked,
                    },
                );
            }
            project::write(&self.repo.staging, &file).unwrap();
        }
        fn commit(&self) -> bool {
            self.repo.commit_local(false, self.home.path()).unwrap().0
        }
    }

    // --- provider key -----------------------------------------------------

    /// `provider_key` claims to be a git blob id; if the hand-rolled SHA-1
    /// drifts from that, this fails.
    #[cfg(unix)]
    #[test]
    fn provider_key_is_the_git_hash_of_the_base_path() {
        let fx = fixture();
        let cloud = fx.cloud();
        let path_bytes = cloud.base.as_os_str().as_bytes().to_vec();
        let f = fx.home.path().join("keysrc");
        fs::write(&f, &path_bytes).unwrap();
        let expect = fx
            .repo
            .git
            .ok(&["hash-object", "--", f.to_str().unwrap()])
            .unwrap();

        assert_eq!(provider_key(&cloud), expect);
        assert_eq!(provider_key(&cloud).len(), 40);
    }

    #[test]
    fn provider_key_separates_two_providers() {
        let a = Cloud::new_open(PathBuf::from("/tmp/one/dotlore"));
        let b = Cloud::new_open(PathBuf::from("/tmp/two/dotlore"));
        assert_ne!(provider_key(&a), provider_key(&b));
        // Windows: a base that is not valid Unicode still has a key of its
        // own, never the empty path's.
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            let odd = |dir: &str| {
                let mut wide: Vec<u16> = format!(r"C:\{dir}\").encode_utf16().collect();
                wide.push(0xD800);
                Cloud::new_open(PathBuf::from(std::ffi::OsString::from_wide(&wide)))
            };
            let empty = provider_key(&Cloud::new_open(PathBuf::new()));
            assert_ne!(provider_key(&odd("one")), empty);
            assert_ne!(provider_key(&odd("one")), provider_key(&odd("two")));
        }
    }

    // --- commit_local -----------------------------------------------------

    /// I6: a `.gitignore` copied in from the tracked root governs that
    /// project's repo, not ours. Drop `-f`/literal pathspecs and `docs/x.md`
    /// silently stops syncing.
    #[test]
    fn a_copied_gitignore_cannot_exclude_a_mirrored_file() {
        let fx = fixture();
        fx.write(".gitignore", b"docs/\n*.md\n");
        fx.write("docs/x.md", b"x");
        fx.write("docs/nested/.gitignore", b"*\n");
        fx.write("docs/nested/y.md", b"y");
        fx.write("we[i]rd/z.md", b"z");

        assert!(fx.commit());
        let tracked = fx.repo.git.ok(&["ls-files"]).unwrap();
        for want in [
            ".gitignore",
            "docs/x.md",
            "docs/nested/.gitignore",
            "docs/nested/y.md",
            "we[i]rd/z.md",
        ] {
            assert!(
                tracked.lines().any(|l| l == want),
                "missing {want}:\n{tracked}"
            );
        }
    }

    /// Under `core.symlinks=false` a peer's mode-120000 entry checks out as a
    /// plain file, and `git add` keeps the recorded mode whatever is written
    /// over it. Receivers drop non-regular modes, so the path would stop
    /// syncing for good: a capture over it is committed as a regular file.
    #[test]
    fn a_capture_over_a_peer_symlink_entry_commits_a_regular_file() {
        let fx = fixture();
        fx.write("CLAUDE.md", b"one\n");
        assert!(fx.commit());
        let g = &fx.repo.git;
        let text = fx.home.path().join("link-text");
        fs::write(&text, b"/Users/x/.ssh/id_rsa").unwrap();
        let oid = g
            .ok(&["hash-object", "-w", "--", text.to_str().unwrap()])
            .unwrap();
        let info = format!("120000,{oid},CLAUDE.md");
        g.ok(&["update-index", "--cacheinfo", &info]).unwrap();
        g.ok(&["commit", "-m", "peer"]).unwrap();
        g.ok(&["checkout", "--", "CLAUDE.md"]).unwrap();
        assert!(fs::symlink_metadata(fx.repo.staging.join("CLAUDE.md"))
            .unwrap()
            .is_file());

        fs::write(fx.root.path().join("CLAUDE.md"), b"two\n").unwrap();
        assert!(fx.commit());

        let tree = g.ok(&["ls-tree", "HEAD", "--", "CLAUDE.md"]).unwrap();
        assert!(tree.starts_with("100644 blob "), "{tree}");
        assert_eq!(g.ok(&["show", "HEAD:CLAUDE.md"]).unwrap(), "two");
        // What a receiver takes from this history.
        let entries = project::read(&fx.repo.staging).unwrap().tracked();
        let changes = fx.repo.changes_since(None, "HEAD", &entries).unwrap();
        assert!(
            changes.iter().any(|(_, p)| p == Path::new("CLAUDE.md")),
            "{changes:?}"
        );
    }

    #[test]
    fn commit_local_is_idempotent_and_records_deletions() {
        let fx = fixture();
        fx.write("CLAUDE.md", b"one\n");
        assert!(fx.commit());
        assert!(!fx.commit(), "a quiet root must not mint a commit");

        assert!(!fx.repo.wrote_trash(), "no deletion, no trash copy");
        assert!(!fx.home.path().join("trash").exists());

        fs::remove_file(fx.root.path().join("CLAUDE.md")).unwrap();
        assert!(fx.commit());
        let tracked = fx.repo.git.ok(&["ls-files"]).unwrap();
        assert!(
            !tracked.lines().any(|l| l == "CLAUDE.md"),
            "deleted live file must leave the index: {tracked}"
        );
        assert_eq!(tracked, ".dotloreproject");

        // The user's deletion keeps the last captured bytes in the trash, at
        // `<home>/trash/<slug>/<day>/<pass>/<rel>`.
        assert!(fx.repo.wrote_trash());
        let kept = trash_files(fx.home.path());
        assert_eq!(kept.len(), 1, "{kept:?}");
        let (path, bytes) = &kept[0];
        assert_eq!(path.components().count(), 3, "{}", path.display());
        assert!(path.ends_with("CLAUDE.md"), "{}", path.display());
        assert_eq!(bytes, b"one\n");

        assert!(!fx.commit(), "the deletion is already captured");
        assert_eq!(trash_files(fx.home.path()), kept, "nothing more is kept");
    }

    /// The idle skip compares this fingerprint after a mirror pass, so a
    /// staging git write must change it and a quiet mirror pass must not.
    #[test]
    fn staging_fingerprint_moves_with_git_writes_only() {
        let fx = fixture();
        fx.write("CLAUDE.md", b"one\n");
        assert!(fx.commit());
        let clean = fx.repo.staging_fingerprint();
        assert_eq!(fx.repo.staging_fingerprint(), clean, "nothing ran");
        let report = fx.repo.mirror_pass(fx.home.path()).unwrap();
        assert!(!report.changed);
        assert_eq!(
            fx.repo.staging_fingerprint(),
            clean,
            "a quiet mirror pass writes no git state"
        );

        fs::write(fx.root.path().join("CLAUDE.md"), b"two\n").unwrap();
        assert!(fx.repo.mirror_pass(fx.home.path()).unwrap().changed);
        fx.repo.git.ok(&["add", "--", "CLAUDE.md"]).unwrap();
        let staged = fx.repo.staging_fingerprint();
        assert_ne!(staged, clean, "git add rewrites the index");
        fx.repo.git.ok(&["commit", "-m", "local test"]).unwrap();
        assert_ne!(fx.repo.staging_fingerprint(), staged, "a commit moves main");
    }

    /// Every file under `<home>/trash/proj-claude`, as `(<day>/<pass>/<rel>,
    /// bytes)`, sorted.
    fn trash_files(home: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        fn walk(base: &Path, dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(base, &path, out);
                } else {
                    let rel = path.strip_prefix(base).unwrap().to_path_buf();
                    out.push((rel, fs::read(&path).unwrap()));
                }
            }
        }
        let base = home.join("trash").join("proj-claude");
        let mut out = Vec::new();
        if base.exists() {
            walk(&base, &base, &mut out);
        }
        out.sort();
        out
    }

    /// An ignore pattern drops the staging copy while the live file stays:
    /// that staged deletion is not the user's, so nothing reaches the trash.
    #[test]
    fn an_ignore_driven_staging_deletion_keeps_nothing_in_the_trash() {
        let fx = fixture();
        fx.write("CLAUDE.md", b"one\n");
        fx.write("notes/a.md", b"note\n");
        assert!(fx.commit());

        fs::write(
            fx.repo.staging.join(project::PROJECT_IGNORE_FILE),
            "notes/a.md\n",
        )
        .unwrap();
        assert!(fx.commit());

        let tracked = fx.repo.git.ok(&["ls-files"]).unwrap();
        assert!(
            !tracked.lines().any(|l| l == "notes/a.md"),
            "the ignored file must leave the index: {tracked}"
        );
        assert_eq!(
            fs::read(fx.root.path().join("notes/a.md")).unwrap(),
            b"note\n"
        );
        assert!(!fx.repo.wrote_trash());
        assert!(!fx.home.path().join("trash").exists());
    }

    /// A live path under a symlinked folder is not ours to judge: even when
    /// the link's target lacks the file, nothing reaches the trash.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_parent_on_the_live_path_keeps_nothing_in_the_trash() {
        let fx = fixture();
        fx.write("docs/a.md", b"doc\n");
        assert!(fx.commit());

        // The mirror keeps a symlinked folder opaque, so stage the deletion
        // by hand to reach the live-path check.
        fx.repo
            .git
            .ok(&["rm", "--cached", "-q", "--", "docs/a.md"])
            .unwrap();
        let outside = TempDir::new().unwrap();
        fs::remove_dir_all(fx.root.path().join("docs")).unwrap();
        std::os::unix::fs::symlink(outside.path(), fx.root.path().join("docs")).unwrap();

        assert!(!fx.repo.trash_local_deletions(&fx.repo.git, "HEAD").unwrap());
        assert!(!fx.home.path().join("trash").exists());
        assert_eq!(fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn allow_empty_first_only_applies_to_a_repo_without_main() {
        let fx = fixture();
        assert!(!fx.repo.has_main());
        assert!(fx.repo.commit_local(true, fx.home.path()).unwrap().0);
        assert!(fx.repo.has_main());
        assert!(!fx.repo.commit_local(true, fx.home.path()).unwrap().0);
    }

    // --- changes_since ----------------------------------------------------

    #[test]
    fn changes_since_parses_name_status_and_drops_private_entries() {
        let fx = fixture();
        fx.write("CLAUDE.md", b"one\n");
        fx.write("gone.md", b"g");
        fx.commit();
        let pre = fx.repo.git.rev("HEAD").unwrap();

        fx.write("CLAUDE.md", b"two\n");
        fx.write("new file.md", b"n");
        fs::remove_file(fx.root.path().join("gone.md")).unwrap();
        // Staging-private entries: committed here, never applied to a root.
        fs::write(fx.repo.staging.join(".dotloreignore"), "x\n").unwrap();
        project::write(&fx.repo.staging, &fx.repo.project_file().unwrap()).unwrap();
        fs::write(
            fx.repo.staging.join("CLAUDE.conflict-bbbbbbbb-1234567.md"),
            "loser",
        )
        .unwrap();
        fs::write(fx.repo.staging.join("a.dotlore-tmp"), "tmp").unwrap();
        fx.commit();
        // Re-add the project file so `usable_entry` is what drops it.
        project::write(&fx.repo.staging, &fx.repo.project_file().unwrap()).unwrap();
        fx.repo
            .git
            .ok(&["add", "-f", "--", ":(literal).dotloreproject"])
            .unwrap();
        if !fx
            .repo
            .git
            .run(&["diff", "--cached", "--quiet"])
            .unwrap()
            .status
            .success()
        {
            fx.repo
                .git
                .ok(&["commit", "-m", "private peer paths"])
                .unwrap();
        }
        let target = fx.repo.git.rev("HEAD").unwrap();

        let mut got = fx
            .repo
            .changes_since(
                Some(&pre),
                &target,
                &fx.repo.project_file().unwrap().tracked(),
            )
            .unwrap();
        got.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(
            got,
            vec![
                (Status::Modified, PathBuf::from("CLAUDE.md")),
                (Status::Deleted, PathBuf::from("gone.md")),
                (Status::Added, PathBuf::from("new file.md")),
            ]
        );
        // Git refuses to store `.git/x` in a tree, so pin the predicate
        // `changes_since` uses. `a.dotlore-tmp` is also in the peer tree
        // above; this names the path the assert_eq would miss if it leaked.
        assert!(usable_entry(b".git/x").is_none());
        assert!(usable_entry(b"a.dotlore-tmp").is_none());
    }

    /// macOS keeps every tree name a unix path can hold, Windows-illegal
    /// ones included: only a name git's `&str` argv cannot carry is dropped.
    #[cfg(unix)]
    #[test]
    fn usable_entry_keeps_windows_illegal_names_on_unix() {
        for name in [
            &b"docs/a\\b.md"[..],
            b"a\x01b.md",
            b"a:b.md",
            b"CON.md",
            b"GIT~1/hooks/x",
            b".git./config",
            b"trail. ",
            b"a*b.md",
        ] {
            let got = usable_entry(name).unwrap();
            assert_eq!(got.as_os_str().as_bytes(), name);
        }
        assert!(usable_entry(b"caf\xe9.md").is_none());
    }

    /// Windows: a tree name that computer cannot hold never reaches apply,
    /// so a Mac file `docs\x.md` can never stand for the live `docs/x.md`.
    #[cfg(windows)]
    #[test]
    fn usable_entry_skips_names_windows_cannot_hold() {
        for name in [
            &b"docs\\x.md"[..],
            b"a:b.md",
            b"docs/a:b.md",
            b"CON.md",
            b"GIT~1/hooks/x",
            b".git./config",
            b"a\x01b.md",
            b"caf\xe9.md",
        ] {
            assert!(
                usable_entry(name).is_none(),
                "{}",
                String::from_utf8_lossy(name)
            );
        }
        assert_eq!(
            usable_entry(b"docs/x.md").unwrap().to_str(),
            Some("docs/x.md")
        );
    }

    #[cfg(unix)]
    #[test]
    fn changes_since_none_lists_regular_files_only() {
        let fx = fixture();
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        // A symlink can only reach staging from another device's commit.
        std::os::unix::fs::symlink("CLAUDE.md", fx.repo.staging.join("link.md")).unwrap();
        fx.repo
            .git
            .ok(&["add", "-f", "--", ":(literal)link.md"])
            .unwrap();
        fx.repo.git.ok(&["commit", "-m", "link"]).unwrap();
        let target = fx.repo.git.rev("HEAD").unwrap();

        let got = fx
            .repo
            .changes_since(None, &target, &fx.repo.project_file().unwrap().tracked())
            .unwrap();
        assert_eq!(got, vec![(Status::Added, PathBuf::from("CLAUDE.md"))]);
    }

    fn tracked_list(keys: &[&str]) -> EntryList {
        let mut file = ProjectFile::default();
        for k in keys {
            file.entries.insert(
                (*k).to_string(),
                project::EntryRecord {
                    gen: 1,
                    state: project::State::Tracked,
                },
            );
        }
        file.tracked()
    }

    #[test]
    fn changes_since_drops_entries_outside_the_include_list() {
        let fx = fixture();
        assert!(fx.repo.commit_local(true, fx.home.path()).unwrap().0);
        let pre = fx.repo.git.rev("HEAD").unwrap();

        fx.write("in.md", b"in");
        fx.write("out.md", b"out");
        fx.commit();
        let target = fx.repo.git.rev("HEAD").unwrap();
        let only_in = tracked_list(&["in.md"]);

        let mut got = fx
            .repo
            .changes_since(Some(&pre), &target, &only_in)
            .unwrap();
        got.sort_by(|a, b| a.1.cmp(&b.1));
        assert_eq!(got, vec![(Status::Added, PathBuf::from("in.md"))]);

        let got = fx.repo.changes_since(None, &target, &only_in).unwrap();
        assert_eq!(got, vec![(Status::Added, PathBuf::from("in.md"))]);
    }

    #[test]
    fn a_bootstrap_link_change_set_is_scoped_to_the_target_include_list() {
        let fx = fixture();
        fx.write("keep.md", b"keep");
        fx.write("secret.md", b"secret");
        fx.commit();

        let mut file = fx.repo.project_file().unwrap();
        file.untrack(Path::new("secret.md")).unwrap();
        project::write(&fx.repo.staging, &file).unwrap();
        fx.repo
            .git
            .ok(&["add", "-f", "--", ":(literal).dotloreproject"])
            .unwrap();
        fx.repo
            .git
            .ok(&["commit", "-m", "tombstone secret.md"])
            .unwrap();

        let target = fx.repo.git.rev("HEAD").unwrap();
        let tree = fx.repo.ls_tree(&target).unwrap();
        assert!(
            tree.iter().any(|(_, p)| p == Path::new("secret.md")),
            "tombstoned blob must remain in the tree: {tree:?}"
        );

        let entries = fx.repo.project_file().unwrap().tracked();
        let got = fx.repo.changes_since(None, &target, &entries).unwrap();
        assert!(
            !got.iter().any(|(_, p)| p == Path::new("secret.md")),
            "tombstoned blob must not enter a bootstrap change set: {got:?}"
        );
        assert_eq!(got, vec![(Status::Added, PathBuf::from("keep.md"))]);
    }

    // --- expected_bytes ---------------------------------------------------

    /// The discrimination the fail-closed apply rests on: "not in that commit"
    /// is an absence, anything else is an error. Collapse the two and a
    /// transient git failure starts authorising writes over live files.
    #[cfg(unix)]
    #[test]
    fn expected_bytes_separates_an_absent_path_from_a_git_error() {
        let fx = fixture();
        fx.write("CLAUDE.md", b"one\n");
        fx.write("hooks/run.sh", b"#!/bin/sh\n");
        fs::set_permissions(
            fx.root.path().join("hooks/run.sh"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        fx.commit();
        let pre = fx.repo.git.rev("HEAD").unwrap();

        let snap = fx
            .repo
            .expected_bytes(
                Some(&pre),
                &[
                    PathBuf::from("CLAUDE.md"),
                    PathBuf::from("hooks/run.sh"),
                    PathBuf::from("nope.md"),
                ],
            )
            .unwrap()
            .snap;
        assert_eq!(
            snap[Path::new("CLAUDE.md")],
            Some(FileState {
                bytes: b"one\n".to_vec(),
                executable: Some(false)
            })
        );
        assert_eq!(
            snap[Path::new("hooks/run.sh")].as_ref().unwrap().executable,
            Some(true)
        );
        assert_eq!(snap[Path::new("nope.md")], None);

        // A git failure that is not "this path is not in that commit" must
        // stay an error. `git show` exits 128 for both, so only the message
        // tells them apart — and treating the wrong one as an absence hands
        // `apply_to_root` an expectation of "absent" that authorises a write.
        let err = fx
            .repo
            .expected_bytes(Some(&pre), &[PathBuf::from("../outside.md")])
            .unwrap_err();
        assert!(err.to_string().contains("outside"), "{err}");

        let err = fx
            .repo
            .expected_bytes(Some("no-such-rev"), &[PathBuf::from("CLAUDE.md")])
            .unwrap_err();
        assert!(err.to_string().contains("no-such-rev"), "{err}");
    }

    #[test]
    fn expected_bytes_without_a_pre_commit_expects_absence() {
        let fx = fixture();
        let snap = fx
            .repo
            .expected_bytes(None, &[PathBuf::from("CLAUDE.md")])
            .unwrap()
            .snap;
        assert_eq!(snap[Path::new("CLAUDE.md")], None);
    }

    // --- delivery state ---------------------------------------------------

    /// A device's sequence is local state; the cloud listing is only a floor.
    /// Read the next seq from the cloud alone and an evicted bundle hands its
    /// number back out, which `publish_bundle` then refuses forever.
    #[test]
    fn own_sequence_survives_an_evicted_own_bundle() {
        let fx = fixture();
        let cloud = fx.cloud();
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        assert_eq!(fx.repo.publish(&cloud).unwrap(), Some(1));
        fx.write("CLAUDE.md", b"two\n");
        fx.commit();
        assert_eq!(fx.repo.publish(&cloud).unwrap(), Some(2));

        let dev = cloud
            .slug_dir("proj-claude")
            .unwrap()
            .join("devices")
            .join(ID_A);
        fs::rename(dev.join("000002.bundle"), dev.join(".000002.bundle.icloud")).unwrap();

        fx.write("CLAUDE.md", b"three\n");
        fx.commit();
        assert_eq!(fx.repo.publish(&cloud).unwrap(), Some(3));
        assert!(dev.join("000003.bundle").is_file());
    }

    #[test]
    fn publish_is_skipped_when_main_is_already_sent() {
        let fx = fixture();
        let cloud = fx.cloud();
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        assert_eq!(fx.repo.publish(&cloud).unwrap(), Some(1));
        assert_eq!(fx.repo.publish(&cloud).unwrap(), None);
    }

    /// Delivery state is per provider: a switch must not inherit the other
    /// provider's acknowledgements or counter.
    #[test]
    fn a_second_provider_gets_its_own_sequence() {
        let fx = fixture();
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        assert_eq!(fx.repo.publish(&fx.cloud()).unwrap(), Some(1));

        let other = TempDir::new().unwrap();
        let cloud2 = Cloud::new_open(other.path().join("dotlore"));
        assert_eq!(fx.repo.publish(&cloud2).unwrap(), Some(1));
        assert!(other
            .path()
            .join("dotlore/proj-claude/devices")
            .join(ID_A)
            .join("000001.bundle")
            .is_file());
    }

    /// A closed gate refuses before a sequence number is reserved: nothing
    /// reaches the cloud, `sent` stays put and no number is burned.
    #[test]
    fn a_closed_gate_refuses_publish_without_burning_a_seq() {
        let fx = fixture();
        let cloud = fx.cloud();
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        assert_eq!(fx.repo.publish(&cloud).unwrap(), Some(1));

        fx.write("CLAUDE.md", b"two\n");
        fx.commit();
        cloud.gate().set_open(false);
        let err = fx.repo.publish(&cloud).unwrap_err();
        assert!(err.downcast_ref::<cloud::CloudRefused>().is_some());
        let dev = cloud
            .slug_dir("proj-claude")
            .unwrap()
            .join("devices")
            .join(ID_A);
        let names: Vec<_> = fs::read_dir(&dev)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["000001.bundle"]);

        cloud.gate().set_open(true);
        assert_eq!(fx.repo.publish(&cloud).unwrap(), Some(2));
    }

    /// Our own bundles gone while `sent` is set is a suspected wipe; an
    /// evicted (placeholder) bundle is still in the cloud.
    #[test]
    fn own_data_is_lost_only_when_our_sent_bundles_are_gone() {
        let fx = fixture();
        let cloud = fx.cloud();
        assert!(!fx.repo.own_data_lost(&cloud).unwrap());
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();
        assert!(!fx.repo.own_data_lost(&cloud).unwrap());

        let dev = cloud
            .slug_dir("proj-claude")
            .unwrap()
            .join("devices")
            .join(ID_A);
        fs::rename(dev.join("000001.bundle"), dev.join(".000001.bundle.icloud")).unwrap();
        assert!(!fx.repo.own_data_lost(&cloud).unwrap());

        fs::remove_file(dev.join(".000001.bundle.icloud")).unwrap();
        assert!(fx.repo.own_data_lost(&cloud).unwrap());
    }

    // --- fetch_bundles ----------------------------------------------------

    /// Two devices publishing into one provider folder.
    fn two_devices() -> (Fx, Repo, TempDir) {
        let fx = fixture();
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        fx.repo.publish(&fx.cloud()).unwrap();

        let b_home = TempDir::new().unwrap();
        let b = Repo::init(
            b_home.path(),
            "proj-claude",
            fx.root.path(),
            "Mac B Pro",
            ID_B,
        )
        .unwrap();
        (fx, b, b_home)
    }

    #[test]
    fn fetch_creates_the_remote_ref_and_records_consumed() {
        let (fx, b, _bh) = two_devices();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);

        let devs = b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        assert_eq!(devs, vec![ID_A.to_string()]);
        assert!(b.git.rev(&remote_ref(&key, ID_A)).is_some());
        assert_eq!(
            provider_slot(&mut b.load_state().unwrap(), &key, &cloud.base)
                .unwrap()
                .consumed
                .get(ID_A),
            Some(&1)
        );
    }

    /// Bug regression (Windows two-device sync): `fs::canonicalize` gives a
    /// `\\?\C:\…` base; `git bundle verify` could not open the bundle there
    /// and `git fetch` read it as an ssh host, so a peer never got another
    /// device's history.
    #[cfg(windows)]
    #[test]
    fn fetch_bundles_reads_a_verbatim_provider_base() {
        let fx = fixture();
        let cloud = Cloud::new_open(
            fs::canonicalize(fx.provider.path())
                .unwrap()
                .join("dotlore"),
        );
        assert!(cloud.base.to_str().unwrap().starts_with(r"\\?\"));
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();
        let b_home = TempDir::new().unwrap();
        let b = Repo::init(
            b_home.path(),
            "proj-claude",
            fx.root.path(),
            "Mac B Pro",
            ID_B,
        )
        .unwrap();

        let devs = b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        assert_eq!(devs, vec![ID_A.to_string()]);
    }

    /// Bug regression (provider switch): the idle skip must read only the
    /// current provider's `consumed`. The new provider's slot does not exist
    /// yet, so the peer's seq-1 bundle there is new, even though the old
    /// provider's slot acknowledged a higher seq for the same device.
    #[test]
    fn consumed_covers_reads_only_the_current_providers_slot() {
        let (fx, b, _bh) = two_devices();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        let old = Cloud::new_open(PathBuf::from("/old/provider/dotlore"));
        let mut state = State::default();
        state.providers.insert(
            provider_key(&old),
            ProviderState {
                path: old.base.clone(),
                consumed: BTreeMap::from([(ID_A.to_string(), 5)]),
                own_next_seq: 0,
            },
        );
        b.save_state(&state).unwrap();

        let listing = cloud.bundle_listing("proj-claude");
        assert!(!b.consumed_covers(&listing, &key, &cloud.base, ID_B));

        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        assert!(b.consumed_covers(&listing, &key, &cloud.base, ID_B));
    }

    /// An unreadable bundle stops that device's chain for the pass without
    /// touching `consumed`, so the later bundle is not skipped over once the
    /// missing one materialises. Bump `consumed` on failure and the device
    /// loses that commit permanently.
    #[test]
    fn a_corrupt_bundle_stops_the_chain_and_keeps_consumed() {
        let (fx, b, _bh) = two_devices();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write("CLAUDE.md", b"two\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();
        fx.write("CLAUDE.md", b"three\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let dev = cloud
            .slug_dir("proj-claude")
            .unwrap()
            .join("devices")
            .join(ID_A);
        let good = fs::read(dev.join("000002.bundle")).unwrap();
        fs::write(dev.join("000002.bundle"), b"not a bundle").unwrap();

        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        assert_eq!(
            provider_slot(&mut b.load_state().unwrap(), &key, &cloud.base)
                .unwrap()
                .consumed
                .get(ID_A),
            Some(&1),
            "a failed verify must not acknowledge the bundle"
        );
        let after_stop = b.git.rev(&remote_ref(&key, ID_A));

        fs::write(dev.join("000002.bundle"), &good).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        assert_eq!(
            provider_slot(&mut b.load_state().unwrap(), &key, &cloud.base)
                .unwrap()
                .consumed
                .get(ID_A),
            Some(&3),
            "the rest of the chain must follow once the gap is filled"
        );
        assert_ne!(after_stop, b.git.rev(&remote_ref(&key, ID_A)));
    }

    #[test]
    fn normal_mode_skips_own_bundles_and_recovery_does_not() {
        let fx = fixture();
        let cloud = fx.cloud();
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();
        let key = provider_key(&cloud);

        assert!(fx
            .repo
            .fetch_bundles(&cloud, FetchMode::Normal)
            .unwrap()
            .is_empty());
        assert!(fx.repo.git.rev(&remote_ref(&key, ID_A)).is_none());

        assert_eq!(
            fx.repo.fetch_bundles(&cloud, FetchMode::Recovery).unwrap(),
            vec![ID_A.to_string()]
        );
        assert!(fx.repo.git.rev(&remote_ref(&key, ID_A)).is_some());
    }

    // --- transaction ------------------------------------------------------

    #[test]
    fn a_journalled_transaction_round_trips_and_blocks_a_second_one() {
        let fx = fixture();
        let key = provider_key(&fx.cloud());
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        let head = fx.repo.git.rev("HEAD").unwrap();

        let tx = fx.repo.begin_tx(&key, "HEAD", no_resolver).unwrap();
        assert_eq!(tx.phase(), Phase::Preparing);
        assert_eq!(tx.pre(), Some(head.as_str()));
        assert!(tx.worktree.join("CLAUDE.md").is_file());
        assert!(fx.repo.begin_tx(&key, "HEAD", no_resolver).is_err());

        let again = fx.repo.pending_tx(no_resolver).unwrap().unwrap();
        assert_eq!(again.phase(), Phase::Preparing);
        assert_eq!(again.pre(), Some(head.as_str()));
        assert_eq!(again.worktree, tx.worktree);
        assert_eq!(again.provider_key, key);
    }

    /// The whole point of the transaction: merging must not move `main` or the
    /// live root until the apply says so.
    #[test]
    fn merging_leaves_main_and_the_root_untouched_until_finalize() {
        let (fx, _b, bh) = two_devices();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        // B links the same cloud slug onto its own empty root.
        let b_root = TempDir::new().unwrap();
        let b = Repo::open(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();

        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        assert!(!b.has_main(), "main must not exist yet");
        tx.set_target(&b).unwrap();
        assert_eq!(
            tx.changes(),
            vec![(Status::Added, PathBuf::from("CLAUDE.md"))]
        );
        assert!(!b.has_main(), "set_target must not advance main");
        assert!(!b_root.path().join("CLAUDE.md").exists());

        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        assert_eq!(
            fs::read(b_root.path().join("CLAUDE.md")).unwrap(),
            b"one\n",
            "apply writes the live root"
        );
        assert!(!b.has_main(), "apply must not advance main either");
        assert_eq!(tx.phase(), Phase::Finalizing);

        tx.finalize(&b).unwrap();
        assert!(b.has_main());
        assert_eq!(
            b.git.rev("refs/heads/main"),
            fx.repo.git.rev("refs/heads/main")
        );
        assert!(b.pending_tx(no_resolver).unwrap().is_none());
        assert!(!tx.worktree.exists());
        // A's head came in over a bundle, so it is already in the cloud.
        assert_eq!(b.publish(&cloud).unwrap(), None);
    }

    /// A crash mid-apply must resume, not re-mirror a half-applied root onto
    /// the merged head.
    #[test]
    fn a_pending_apply_resumes_from_its_journal() {
        let (fx, _b, bh) = two_devices();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        let b_root = TempDir::new().unwrap();
        let b = Repo::open(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();

        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        drop(tx); // crash before apply

        let mut tx = b.pending_tx(no_resolver).unwrap().unwrap();
        assert_eq!(tx.phase(), Phase::Applying);
        assert_eq!(tx.resume(&b, bh.path()).unwrap(), ResumeOutcome::Finished);
        assert_eq!(fs::read(b_root.path().join("CLAUDE.md")).unwrap(), b"one\n");
        assert!(b.pending_tx(no_resolver).unwrap().is_none());
    }

    /// A partial apply, reachable without forging a journal: one live path is
    /// blocked by a symlink the user put there, the other is written and
    /// acknowledged. The blocked one is reported as *blocked*, not as a race
    /// to retry forever, and removing the symlink lets the journalled
    /// transaction finish on the next resume — the "crash between two applies"
    /// case, with the fail-closed guarantee checked on the symlink's target.
    #[cfg(unix)]
    #[test]
    fn one_blocked_path_leaves_a_partial_apply_that_resumes_once_it_is_cleared() {
        let fx = fixture();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write("CLAUDE.md", b"one\n");
        fx.write("agents/x.md", b"agent x\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let b = Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();

        // The user has symlinked one of the incoming files out to a dotfiles
        // repo of their own — a very ordinary setup, and not ours to own.
        let elsewhere = bh.path().join("elsewhere.md");
        fs::write(&elsewhere, b"not ours\n").unwrap();
        fs::create_dir_all(b_root.path().join("agents")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, b_root.path().join("agents/x.md")).unwrap();

        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        let skipped = tx.apply(&b, bh.path()).unwrap();
        assert_eq!(skipped, vec![PathBuf::from("agents/x.md")]);
        assert_eq!(
            tx.blocked(),
            skipped,
            "a symlinked live path never clears on its own; calling it a race \
             freezes the root behind an indistinguishable Pending"
        );
        assert_eq!(
            fs::read(b_root.path().join("CLAUDE.md")).unwrap(),
            b"one\n",
            "the paths that are ours are still applied"
        );
        assert_eq!(
            fs::read(&elsewhere).unwrap(),
            b"not ours\n",
            "fail closed: nothing is written through the symlink"
        );
        assert!(b_root
            .path()
            .join("agents/x.md")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(!b.has_main(), "nothing finalizes while a path is blocked");

        // Same answer on every retry, not a drifting one.
        let mut tx = b.pending_tx(no_resolver).unwrap().unwrap();
        assert_eq!(
            tx.resume(&b, bh.path()).unwrap(),
            ResumeOutcome::Pending(vec![PathBuf::from("agents/x.md")])
        );

        // The user moves their symlink out of the way.
        fs::remove_file(b_root.path().join("agents/x.md")).unwrap();
        let mut tx = b.pending_tx(no_resolver).unwrap().unwrap();
        assert_eq!(tx.resume(&b, bh.path()).unwrap(), ResumeOutcome::Finished);
        assert!(tx.blocked().is_empty());
        assert_eq!(
            fs::read(b_root.path().join("agents/x.md")).unwrap(),
            b"agent x\n"
        );
        assert!(b.pending_tx(no_resolver).unwrap().is_none());
        assert_eq!(
            b.git.rev("refs/heads/main"),
            fx.repo.git.rev("refs/heads/main")
        );
    }

    /// A peer-chosen path outside this device's include-list must never reach
    /// the live root, and must not leak into an error message (the name is an
    /// OSC-52 clipboard write — the error must not echo that path).
    #[test]
    fn an_out_of_list_entry_from_a_peer_never_reaches_the_live_root() {
        const POISON: &str = "\u{1b}]52;c;ZXZpbA==\u{7}x";

        let fx = fixture();
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        // Plumbing: Windows cannot create a file with this name.
        let src = fx.home.path().join("poison");
        fs::write(&src, b"peer secret\n").unwrap();
        let oid = fx
            .repo
            .git
            .ok(&["hash-object", "-w", src.to_str().unwrap()])
            .unwrap();
        let info = format!("100644,{oid},{POISON}");
        fx.repo
            .git
            .ok(&[
                "-c",
                "core.protectNTFS=false",
                "update-index",
                "--add",
                "--cacheinfo",
                &info,
            ])
            .unwrap();
        fx.repo
            .git
            .ok(&["commit", "-m", "peer planted poison"])
            .unwrap();
        fx.repo.publish(&fx.cloud()).unwrap();

        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let b = Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&fx.cloud(), FetchMode::Normal).unwrap();

        let key = provider_key(&fx.cloud());
        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();

        let entries = project::read(&tx.worktree).unwrap().tracked();
        let target = tx.git.rev("HEAD").unwrap();
        let changes = match b.changes_since(None, &target, &entries) {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("{e:?}");
                assert!(
                    !msg.contains(POISON) && !msg.contains("\u{1b}"),
                    "error carries peer bytes: {msg:?}"
                );
                panic!("changes_since failed: {e}");
            }
        };
        assert!(
            !changes
                .iter()
                .any(|(_, p)| p.to_string_lossy().contains(POISON)
                    || p.as_os_str().to_string_lossy().contains('\u{1b}')),
            "poison path entered the change set: {changes:?}"
        );
        assert_eq!(changes, vec![(Status::Added, PathBuf::from("CLAUDE.md"))]);

        match tx.apply(&b, bh.path()) {
            Ok(skipped) => {
                assert!(
                    skipped.iter().all(|p| {
                        let s = p.to_string_lossy();
                        !s.contains(POISON) && !s.contains('\u{1b}')
                    }),
                    "blocked paths carry peer bytes: {skipped:?}"
                );
            }
            Err(e) => {
                let msg = format!("{e:?}");
                assert!(
                    !msg.contains(POISON) && !msg.contains("\u{1b}"),
                    "error carries peer bytes: {msg:?}"
                );
                panic!("apply failed: {e}");
            }
        }
        assert!(!b_root.path().join(POISON).exists());
        assert_eq!(fs::read(b_root.path().join("CLAUDE.md")).unwrap(), b"one\n");
        let names: Vec<_> = fs::read_dir(b_root.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.to_string_lossy().contains('\u{1b}')),
            "poison name written under the live root: {names:?}"
        );
    }

    /// Phase `Preparing` never touched anything, so recovery just redoes the
    /// merges rather than trying to apply a target that was never computed.
    #[test]
    fn resuming_a_preparing_transaction_restarts_it() {
        let fx = fixture();
        let key = provider_key(&fx.cloud());
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        let head = fx.repo.git.rev("HEAD").unwrap();
        let tx = fx.repo.begin_tx(&key, "HEAD", no_resolver).unwrap();
        // Simulate a merge that got part-way before the crash.
        fs::write(tx.worktree.join("CLAUDE.md"), "half merged").unwrap();
        drop(tx);

        let mut tx = fx.repo.pending_tx(no_resolver).unwrap().unwrap();
        assert_eq!(
            tx.resume(&fx.repo, fx.home.path()).unwrap(),
            ResumeOutcome::Restart
        );
        assert_eq!(tx.git.rev("HEAD"), Some(head.clone()));
        assert_eq!(fs::read(tx.worktree.join("CLAUDE.md")).unwrap(), b"one\n");
        assert_eq!(fx.repo.git.rev("refs/heads/main"), Some(head));
    }

    /// A live file that changed under the transaction is never overwritten
    /// from the stale expectation: the merge is rebuilt from a baseline that
    /// keeps both sides. Skip reconciliation and the hand edit is lost.
    #[test]
    fn a_concurrent_root_edit_is_reconciled_without_losing_either_side() {
        let lines = |first: &str, twentieth: &str| -> Vec<u8> {
            (1..=30)
                .map(|i| match i {
                    1 => format!("{first}\n"),
                    20 => format!("{twentieth}\n"),
                    n => format!("line {n}\n"),
                })
                .collect::<String>()
                .into_bytes()
        };

        let fx = fixture();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write("CLAUDE.md", &lines("line 1", "line 20"));
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        // B adopts A's history onto an empty root, so the two share a base.
        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let b = Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();

        // A edits line 1 and publishes; B starts the merge for it.
        fx.write("CLAUDE.md", &lines("A EDIT", "line 20"));
        fx.commit();
        fx.repo.publish(&cloud).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b.begin_tx(&key, "HEAD", no_resolver).unwrap();
        assert_eq!(
            b.merge_remote(&tx, ID_A).unwrap(),
            MergeOutcome::FastForward
        );
        tx.set_target(&b).unwrap();
        assert_eq!(
            tx.changes(),
            vec![(Status::Modified, PathBuf::from("CLAUDE.md"))]
        );

        // The user edits line 20 of that very file after the target was
        // pinned but before it was written.
        let hand = lines("line 1", "B EDIT");
        fs::write(b_root.path().join("CLAUDE.md"), &hand).unwrap();

        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();

        let got = fs::read(b_root.path().join("CLAUDE.md")).unwrap();
        assert_eq!(got, lines("A EDIT", "B EDIT"), "both edits must survive");
        assert!(b.pending_tx(no_resolver).unwrap().is_none());
        // The merged remote head stays an ancestor, so A is never re-merged.
        let theirs = b.git.rev(&remote_ref(&key, ID_A)).unwrap();
        assert!(b.git.is_ancestor(&theirs, "refs/heads/main"));
    }

    /// A peer's deletion and a peer's edit both reach the live root, and both
    /// displaced files stay under `<home>/trash/<slug>/<date>/<time>/` so the
    /// user can restore them even after the deletion syncs everywhere.
    #[test]
    fn applied_deletions_and_overwrites_keep_the_old_file_in_the_trash() {
        let fx = fixture();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write("CLAUDE.md", b"plan v1\n");
        fx.write("agents/x.md", b"agent x\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let b = Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();
        // A bootstrap only adds files: nothing was displaced.
        assert!(!bh.path().join("trash").exists());

        fs::remove_file(fx.root.path().join("agents/x.md")).unwrap();
        fx.write("CLAUDE.md", b"plan v2\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b.begin_tx(&key, "HEAD", no_resolver).unwrap();
        b.merge_remote(&tx, ID_A).unwrap();
        tx.set_target(&b).unwrap();
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();

        assert!(!b_root.path().join("agents/x.md").exists());
        let days: Vec<_> = fs::read_dir(bh.path().join("trash/proj-claude"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(days.len(), 1);
        let day = days[0].file_name().unwrap().to_str().unwrap().to_owned();
        assert_eq!(day.len(), "2026-10-13".len(), "{day}");
        let times: Vec<_> = fs::read_dir(&days[0])
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(times.len(), 1);
        assert_eq!(
            fs::read(times[0].join("agents/x.md")).unwrap(),
            b"agent x\n"
        );
        assert_eq!(fs::read(times[0].join("CLAUDE.md")).unwrap(), b"plan v1\n");
    }

    /// The engine prunes the trash only after a cycle that wrote to it, so
    /// `apply` reports whether any pass displaced a live file.
    #[test]
    fn apply_reports_whether_it_wrote_to_the_trash() {
        let fx = fixture();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write("CLAUDE.md", b"plan v1\n");
        fx.write("agents/x.md", b"agent x\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let b = Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        assert!(!tx.wrote_trash(), "a bootstrap only adds files");
        tx.finalize(&b).unwrap();

        fs::remove_file(fx.root.path().join("agents/x.md")).unwrap();
        fx.write("CLAUDE.md", b"plan v2\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b.begin_tx(&key, "HEAD", no_resolver).unwrap();
        b.merge_remote(&tx, ID_A).unwrap();
        tx.set_target(&b).unwrap();
        assert!(!tx.wrote_trash());
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        assert!(
            tx.wrote_trash(),
            "a deletion and an overwrite displace files"
        );
        tx.finalize(&b).unwrap();
    }

    /// A bootstrapped B and A's next change to `CLAUDE.md` and `agents/x.md`,
    /// ready for B to merge.
    #[cfg(unix)]
    fn b_behind_a_on_two_files() -> (Fx, Repo, TempDir, TempDir, String) {
        let fx = fixture();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write("CLAUDE.md", b"plan v1\n");
        fx.write("agents/x.md", b"agent x\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let b = Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();

        fx.write("CLAUDE.md", b"plan v2\n");
        fx.write("agents/x.md", b"agent x v2\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        (fx, b, bh, b_root, key)
    }

    /// The engine reads the flag after `resume` too: the fresh handle's own
    /// apply pass sets it.
    #[cfg(unix)]
    #[test]
    fn a_resume_that_displaces_a_file_reports_it_wrote_to_the_trash() {
        let (_fx, b, bh, b_root, key) = b_behind_a_on_two_files();
        let live = b_root.path().join("CLAUDE.md");
        let elsewhere = bh.path().join("elsewhere.md");
        fs::write(&elsewhere, b"plan v1\n").unwrap();
        fs::remove_file(&live).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &live).unwrap();

        let mut tx = b.begin_tx(&key, "HEAD", no_resolver).unwrap();
        b.merge_remote(&tx, ID_A).unwrap();
        tx.set_target(&b).unwrap();
        assert_eq!(
            tx.apply(&b, bh.path()).unwrap(),
            vec![PathBuf::from("CLAUDE.md")]
        );
        drop(tx);

        fs::remove_file(&live).unwrap();
        fs::write(&live, b"plan v1\n").unwrap();
        let mut tx = b.pending_tx(no_resolver).unwrap().unwrap();
        assert!(!tx.wrote_trash());
        assert_eq!(tx.resume(&b, bh.path()).unwrap(), ResumeOutcome::Finished);
        assert!(tx.wrote_trash(), "the resumed pass overwrote CLAUDE.md");
    }

    /// A pass that fails after displacing a file still reports the trash write.
    #[cfg(unix)]
    #[test]
    fn an_apply_that_fails_mid_pass_still_reports_the_trash_write() {
        let (_fx, b, bh, b_root, key) = b_behind_a_on_two_files();
        let mut tx = b.begin_tx(&key, "HEAD", no_resolver).unwrap();
        b.merge_remote(&tx, ID_A).unwrap();
        tx.set_target(&b).unwrap();

        // The old agents/x.md reaches the trash, then its write fails.
        let agents = b_root.path().join("agents");
        fs::set_permissions(&agents, fs::Permissions::from_mode(0o555)).unwrap();
        let res = tx.apply(&b, bh.path());
        fs::set_permissions(&agents, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(res.is_err());
        assert!(tx.wrote_trash());
    }

    /// A file the user deletes while an apply is running is captured by
    /// `reconcile`, not `commit_local`, and must reach the trash there too.
    #[test]
    fn a_reconcile_capture_keeps_a_user_deletion_in_the_trash() {
        let fx = fixture();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write("CLAUDE.md", b"plan v1\n");
        fx.write("agents/x.md", b"agent x\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let b = Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();

        // A changes only CLAUDE.md; B's user deletes agents/x.md mid-apply.
        fx.write("CLAUDE.md", b"plan v2\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b.begin_tx(&key, "HEAD", no_resolver).unwrap();
        b.merge_remote(&tx, ID_A).unwrap();
        tx.set_target(&b).unwrap();
        fs::remove_file(b_root.path().join("agents/x.md")).unwrap();

        // Checked before `apply`: its overwrite of CLAUDE.md trashes too.
        assert!(tx.reconcile(&b, bh.path()).unwrap());
        assert!(tx.wrote_trash());
        let kept = trash_files(bh.path());
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert!(kept[0].0.ends_with("agents/x.md"), "{kept:?}");
        assert_eq!(kept[0].1, b"agent x\n");

        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();
        assert!(!b_root.path().join("agents/x.md").exists());
        let tracked = b.git.ok(&["ls-files"]).unwrap();
        assert!(!tracked.lines().any(|l| l == "agents/x.md"), "{tracked}");
        assert_eq!(
            fs::read(b_root.path().join("CLAUDE.md")).unwrap(),
            b"plan v2\n"
        );
    }

    /// When the hand edit and the remote edit touch the same line, the
    /// already-published target keeps the live file and the hand edit becomes
    /// a sibling under this device's id8. Before `Winner::Theirs` this rode on
    /// commit hash order whenever `local` and `merged` shared a second, so it
    /// could not fail deterministically.
    #[test]
    fn a_conflicting_root_edit_loses_to_the_published_target_under_our_id() {
        let fx = fixture();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write("CLAUDE.md", b"base\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let b = Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();

        fx.write("CLAUDE.md", b"A EDIT\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, "HEAD", crate::conflict::resolve_index)
            .unwrap();
        assert_eq!(
            b.merge_remote(&tx, ID_A).unwrap(),
            MergeOutcome::FastForward
        );
        tx.set_target(&b).unwrap();

        fs::write(b_root.path().join("CLAUDE.md"), b"B EDIT\n").unwrap();
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();

        assert_eq!(
            fs::read(b_root.path().join("CLAUDE.md")).unwrap(),
            b"A EDIT\n"
        );
        // Siblings are staging-private: they live in `main`, not the root.
        let tree = b
            .git
            .ok(&["ls-tree", "-r", "--name-only", "refs/heads/main"])
            .unwrap();
        let siblings: Vec<&str> = tree
            .lines()
            .filter(|n| n.starts_with("CLAUDE.conflict-"))
            .collect();
        assert_eq!(siblings.len(), 1, "{siblings:?}");
        assert!(
            siblings[0].starts_with(&format!("CLAUDE.conflict-{}-", &ID_B[..8])),
            "{siblings:?}"
        );
        let bytes = b
            .git
            .ok(&["show", &format!("refs/heads/main:{}", siblings[0])])
            .unwrap();
        assert_eq!(bytes, "B EDIT");
    }

    // --- exec bit on Windows ------------------------------------------------

    /// A Mac peer's `chmod +x` on `rel`: NTFS cannot hold the bit, so it is
    /// planted in the peer's staging index and committed as a user event.
    #[cfg(windows)]
    fn chmod_x(repo: &Repo, rel: &str) {
        repo.git
            .ok(&["update-index", "--chmod=+x", "--", rel])
            .unwrap();
        repo.git
            .ok(&["commit", "-q", "-m", &format!("local {}", repo.id8())])
            .unwrap();
    }

    #[cfg(windows)]
    fn head_mode(repo: &Repo, rel: &str) -> String {
        let entry = repo.git.ok(&["ls-tree", "HEAD", "--", rel]).unwrap();
        entry
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string()
    }

    /// Device B links `fx`'s published project onto its own empty root.
    #[cfg(windows)]
    fn link_b(fx: &Fx) -> (Repo, TempDir, TempDir) {
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let b = Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();
        (b, bh, b_root)
    }

    /// B merges what A published since, applies it and finalizes.
    #[cfg(windows)]
    fn sync_b(fx: &Fx, b: &Repo, bh: &TempDir) -> MergeOutcome {
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, "HEAD", crate::conflict::resolve_index)
            .unwrap();
        let outcome = b.merge_remote(&tx, ID_A).unwrap();
        tx.set_target(b).unwrap();
        assert_eq!(tx.apply(b, bh.path()).unwrap(), Vec::<PathBuf>::new());
        tx.finalize(b).unwrap();
        outcome
    }

    /// Bug regression (Windows exec bit): a Mac peer edits an executable
    /// file. The Windows apply writes the new bytes: the `100755` it expects
    /// is not drift against a live file that has no exec bit.
    #[cfg(windows)]
    #[test]
    fn exec_bit_a_peer_edit_of_an_executable_file_is_applied() {
        let fx = fixture();
        fx.write("run.sh", b"one\n");
        fx.commit();
        chmod_x(&fx.repo, "run.sh");
        fx.repo.publish(&fx.cloud()).unwrap();
        let (b, bh, b_root) = link_b(&fx);
        assert_eq!(fs::read(b_root.path().join("run.sh")).unwrap(), b"one\n");

        fx.write("run.sh", b"peer edit\n");
        assert!(fx.commit());
        assert_eq!(head_mode(&fx.repo, "run.sh"), "100755");
        fx.repo.publish(&fx.cloud()).unwrap();
        assert_eq!(sync_b(&fx, &b, &bh), MergeOutcome::FastForward);

        assert_eq!(
            fs::read(b_root.path().join("run.sh")).unwrap(),
            b"peer edit\n"
        );
        assert_eq!(head_mode(&b, "run.sh"), "100755");
    }

    /// Contract (Windows exec bit): a clean merge brings a Mac peer's
    /// `100644` -> `100755` change in; a Windows edit after it keeps `100755`.
    #[cfg(windows)]
    #[test]
    fn exec_bit_a_windows_edit_after_merging_a_peer_chmod_keeps_100755() {
        let fx = fixture();
        fx.write("run.sh", b"one\n");
        fx.write("notes.md", b"notes\n");
        fx.commit();
        fx.repo.publish(&fx.cloud()).unwrap();
        let (b, bh, b_root) = link_b(&fx);
        assert_eq!(head_mode(&b, "run.sh"), "100644");

        chmod_x(&fx.repo, "run.sh");
        fx.repo.publish(&fx.cloud()).unwrap();
        fs::write(b_root.path().join("notes.md"), b"windows notes\n").unwrap();
        assert!(b.commit_local(false, bh.path()).unwrap().0);
        assert_eq!(sync_b(&fx, &b, &bh), MergeOutcome::Clean);
        assert_eq!(head_mode(&b, "run.sh"), "100755");

        fs::write(b_root.path().join("run.sh"), b"windows edit\n").unwrap();
        assert!(b.commit_local(false, bh.path()).unwrap().0);
        assert_eq!(head_mode(&b, "run.sh"), "100755");
        assert_eq!(b.git.ok(&["show", "HEAD:run.sh"]).unwrap(), "windows edit");
    }

    /// A resumed transaction whose Secret path drifted under it captures the
    /// live edit sealed: the `local` commit holds an envelope of the edit,
    /// keeps the staged blob of an unchanged Secret file, and no object in
    /// the history holds a plaintext.
    #[test]
    fn a_resumed_drift_on_a_secret_path_commits_an_envelope() {
        let mut fx = fixture();
        let id = crypt::generate().unwrap();
        let codec = |staging: &Path| {
            mirror::Codec::new(
                Some(id.recipient()),
                Arc::new(RwLock::new(Some(id.clone()))),
                SensitiveMatcher::default_secret(),
                staging,
            )
        };
        let a_staging = fx.repo.staging.clone();
        fx.repo.set_codec(codec(&a_staging));
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write(".npmrc", b"TOKEN=base\n");
        fx.write("secrets.yaml", b"TOKEN=kept\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let mut b = Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        let b_staging = b.staging.clone();
        b.set_codec(codec(&b_staging));
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();
        let live = b_root.path().join(".npmrc");
        assert_eq!(fs::read(&live).unwrap(), b"TOKEN=base\n");
        let kept = b.git.ok(&["rev-parse", "refs/heads/main:secrets.yaml"]);

        fx.write(".npmrc", b"TOKEN=from-a\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, "HEAD", crate::conflict::resolve_index)
            .unwrap();
        assert_eq!(
            b.merge_remote(&tx, ID_A).unwrap(),
            MergeOutcome::FastForward
        );
        tx.set_target(&b).unwrap();
        drop(tx); // crash before apply

        fs::write(&live, b"TOKEN=from-b\n").unwrap();
        let mut tx = b
            .pending_tx(crate::conflict::resolve_index)
            .unwrap()
            .unwrap();
        assert_eq!(tx.resume(&b, bh.path()).unwrap(), ResumeOutcome::Finished);
        assert_eq!(fs::read(&live).unwrap(), b"TOKEN=from-a\n");

        // `reconcile`'s merge has `local` as its first parent.
        let subject = b
            .git
            .ok(&["log", "-1", "--format=%s", "refs/heads/main^1"])
            .unwrap();
        assert_eq!(subject, format!("local {}", &ID_B[..8]));
        let local = b.git.run(&["show", "refs/heads/main^1:.npmrc"]).unwrap();
        assert!(local.status.success());
        assert!(crypt::is_envelope(&local.stdout));
        assert_eq!(crypt::open(&id, &local.stdout).unwrap(), b"TOKEN=from-b\n");
        let unchanged = b.git.ok(&["rev-parse", "refs/heads/main^1:secrets.yaml"]);
        assert_eq!(unchanged.unwrap(), kept.unwrap());
        let objects = b
            .git
            .ok(&["rev-list", "--objects", "refs/heads/main"])
            .unwrap();
        for line in objects.lines() {
            let oid = line.split(' ').next().unwrap();
            let body = b.git.run(&["cat-file", "-p", oid]).unwrap().stdout;
            assert!(!body.windows(6).any(|w| w == b"TOKEN="), "{line}");
        }
    }

    /// The publish backstop keeps the builtin Secret floor: under a custom
    /// sensitive list without it, a tracked plaintext `.npmrc` is refused.
    #[test]
    fn refuse_plaintext_keeps_the_builtin_secret_floor() {
        let mut fx = fixture();
        let cloud = fx.cloud();
        fx.write("CLAUDE.md", b"one\n");
        fx.write(".npmrc", b"TOKEN=plain\n");
        fx.commit();

        let id = crypt::generate().unwrap();
        let cfg = crate::config::Config {
            sensitive_patterns: Some(vec!["*.secret".into()]),
            ..Default::default()
        };
        let staging = fx.repo.staging.clone();
        fx.repo.set_codec(mirror::Codec::new(
            Some(id.recipient()),
            Arc::new(RwLock::new(Some(id))),
            crate::engine::sensitive_matcher_of(&cfg),
            &staging,
        ));
        let err = fx.repo.publish(&cloud).unwrap_err();
        let refused = err.downcast_ref::<PlaintextRefused>().expect("not refused");
        assert_eq!(refused.paths, vec![PathBuf::from(".npmrc")]);
    }

    /// An untracked file's plaintext blob stays in `main`'s tree. A Secret
    /// pattern added later that matches it never blocks publishing: only a
    /// tracked plaintext Secret path is refused, and once it is resealed
    /// the next publish goes through.
    #[test]
    fn an_untracked_plaintext_blob_never_blocks_publishing() {
        let mut fx = fixture();
        let cloud = fx.cloud();
        fx.write("CLAUDE.md", b"one\n");
        fx.write("config.yaml", b"plain: yes\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let mut file = project::read(&fx.repo.staging).unwrap();
        file.entries.get_mut("config.yaml").unwrap().state = project::State::Removed;
        project::write(&fx.repo.staging, &file).unwrap();
        fx.write(".npmrc", b"TOKEN=plain\n");
        fx.commit();
        let kept = fx.repo.git.run(&["show", "refs/heads/main:config.yaml"]);
        assert!(!crypt::is_envelope(&kept.unwrap().stdout));

        let id = crypt::generate().unwrap();
        let mut patterns: Vec<String> = project::SECRET_PATTERNS
            .iter()
            .map(|p| p.to_string())
            .collect();
        patterns.push("config.yaml".into());
        let staging = fx.repo.staging.clone();
        fx.repo.set_codec(mirror::Codec::new(
            Some(id.recipient()),
            Arc::new(RwLock::new(Some(id))),
            SensitiveMatcher::new(&patterns).unwrap(),
            &staging,
        ));
        let err = fx.repo.publish(&cloud).unwrap_err();
        let refused = err.downcast_ref::<PlaintextRefused>().expect("not refused");
        assert_eq!(refused.paths, vec![PathBuf::from(".npmrc")]);

        fx.write("CLAUDE.md", b"two\n");
        fx.commit();
        let npmrc = fx.repo.git.run(&["show", "refs/heads/main:.npmrc"]);
        assert!(crypt::is_envelope(&npmrc.unwrap().stdout));
        assert!(fx.repo.publish(&cloud).unwrap().is_some());
    }

    /// The publish backstop classifies a tree name as git spells it, even
    /// one Windows cannot hold or turn into a path: a tracked plaintext
    /// `*.pem` a peer named `keys/a:b.pem` or `keys/x\y.pem` is refused on
    /// every OS, never skipped (fail closed).
    #[test]
    fn refuse_plaintext_classifies_names_windows_cannot_hold() {
        let mut fx = fixture();
        let cloud = fx.cloud();
        fx.write("CLAUDE.md", b"one\n");
        fx.track(&["keys/"]);
        fx.commit();

        // A peer's names, built with plumbing: no filesystem holds them.
        let g = &fx.repo.git;
        let src = fx.home.path().join("blob");
        fs::write(&src, b"-----BEGIN PRIVATE KEY-----\n").unwrap();
        let oid = g.ok(&["hash-object", "-w", src.to_str().unwrap()]).unwrap();
        let names = ["keys/a:b.pem", "keys/x\\y.pem"];
        for name in names {
            let info = format!("100644,{oid},{name}");
            g.ok(&[
                "-c",
                "core.protectNTFS=false",
                "update-index",
                "--add",
                "--cacheinfo",
                &info,
            ])
            .unwrap();
        }
        g.ok(&["commit", "-q", "-m", "peer names"]).unwrap();

        let id = crypt::generate().unwrap();
        let staging = fx.repo.staging.clone();
        fx.repo.set_codec(mirror::Codec::new(
            Some(id.recipient()),
            Arc::new(RwLock::new(Some(id))),
            SensitiveMatcher::default_secret(),
            &staging,
        ));
        let err = fx.repo.publish(&cloud).unwrap_err();
        let refused = err.downcast_ref::<PlaintextRefused>().expect("not refused");
        let mut got: Vec<&str> = refused.paths.iter().map(|p| p.to_str().unwrap()).collect();
        got.sort();
        assert_eq!(got, names);
    }

    /// A and B seal concurrent edits of `.npmrc` (`a`, `b`) to one key and
    /// B merges A. Returns the outcome and every `.npmrc*` file of the
    /// merged tree, each asserted to be an envelope and opened.
    fn concurrent_sealed_edits(a: &[u8], b: &[u8]) -> (MergeOutcome, Vec<(String, Vec<u8>)>) {
        let mut fx = fixture();
        let id = crypt::generate().unwrap();
        let codec = |staging: &Path| {
            mirror::Codec::new(
                Some(id.recipient()),
                Arc::new(RwLock::new(Some(id.clone()))),
                SensitiveMatcher::default_secret(),
                staging,
            )
        };
        let a_staging = fx.repo.staging.clone();
        fx.repo.set_codec(codec(&a_staging));
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write(".npmrc", b"TOKEN=base\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let mut repo_b =
            Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        let b_staging = repo_b.staging.clone();
        repo_b.set_codec(codec(&b_staging));
        repo_b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = repo_b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&repo_b).unwrap();
        assert!(tx.apply(&repo_b, bh.path()).unwrap().is_empty());
        tx.finalize(&repo_b).unwrap();

        fx.write(".npmrc", a);
        assert!(fx.commit());
        fx.repo.publish(&cloud).unwrap();
        fs::write(b_root.path().join(".npmrc"), b).unwrap();
        assert!(repo_b.commit_local(false, bh.path()).unwrap().0);
        repo_b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        // Two seals never share a blob, so git sees a real conflict.
        let theirs = format!("{}:.npmrc", remote_ref(&key, ID_A));
        assert_ne!(
            repo_b
                .git
                .ok(&["rev-parse", "refs/heads/main:.npmrc"])
                .unwrap(),
            repo_b.git.ok(&["rev-parse", &theirs]).unwrap()
        );

        let tx = repo_b
            .begin_tx(&key, "HEAD", crate::conflict::resolve_index)
            .unwrap();
        let outcome = repo_b.merge_remote(&tx, ID_A).unwrap();
        let mut files = Vec::new();
        let tree = tx
            .git
            .ok(&["ls-tree", "-r", "--name-only", "HEAD"])
            .unwrap();
        for name in tree.lines().filter(|n| n.starts_with(".npmrc")) {
            let blob = tx
                .git
                .run(&["cat-file", "blob", &format!("HEAD:{name}")])
                .unwrap()
                .stdout;
            assert!(crypt::is_envelope(&blob), "{name} is not sealed");
            files.push((name.to_string(), crypt::open(&id, &blob).unwrap()));
        }
        (outcome, files)
    }

    /// Equal plaintext under two different envelopes is the same file: the
    /// winner stays and no sibling is written.
    #[test]
    fn equal_plaintext_under_two_seals_merges_without_a_sibling() {
        let (outcome, files) = concurrent_sealed_edits(b"TOKEN=same\n", b"TOKEN=same\n");
        assert_eq!(outcome, MergeOutcome::Resolved(Vec::new()));
        assert_eq!(
            files,
            vec![(".npmrc".to_string(), b"TOKEN=same\n".to_vec())]
        );
    }

    /// Different plaintexts still give a winner and a sibling, both sealed.
    #[test]
    fn different_plaintext_keeps_a_sealed_winner_and_a_sealed_sibling() {
        let (outcome, files) = concurrent_sealed_edits(b"TOKEN=a\n", b"TOKEN=b\n");
        assert_eq!(
            outcome,
            MergeOutcome::Resolved(vec![PathBuf::from(".npmrc")])
        );
        assert_eq!(files.len(), 2, "{files:?}");
        assert!(files.iter().any(|(name, _)| name == ".npmrc"), "{files:?}");
        let mut plain: Vec<Vec<u8>> = files.into_iter().map(|(_, p)| p).collect();
        plain.sort();
        assert_eq!(plain, vec![b"TOKEN=a\n".to_vec(), b"TOKEN=b\n".to_vec()]);
    }

    // --- held ledger ------------------------------------------------------

    /// A held `.npmrc` on B, after B linked A's `.npmrc` (`v1`) and
    /// `CLAUDE.md` unlocked, then merged A's edit of both while locked.
    struct Held {
        fx: Fx,
        b: Repo,
        b_home: TempDir,
        b_root: TempDir,
        /// B's identity handle: `None` inside means locked.
        b_id: crypt::IdentityHandle,
        id: crypt::Identity,
        key: String,
    }

    const NPMRC: &str = ".npmrc";

    impl Held {
        fn live(&self, rel: &str) -> Vec<u8> {
            fs::read(self.b_root.path().join(rel)).unwrap()
        }
        fn set_locked(&self, locked: bool) {
            *self.b_id.write().unwrap() = (!locked).then(|| self.id.clone());
        }
        /// A edits `.npmrc`, publishes, and B merges it in one transaction.
        fn a_edits(&self, body: &[u8]) -> (Transaction, Vec<PathBuf>) {
            self.fx.write(NPMRC, body);
            assert!(self.fx.commit());
            let cloud = self.fx.cloud();
            self.fx.repo.publish(&cloud).unwrap();
            self.b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
            let mut tx = self
                .b
                .begin_tx(&self.key, "HEAD", crate::conflict::resolve_index)
                .unwrap();
            self.b.merge_remote(&tx, ID_A).unwrap();
            tx.set_target(&self.b).unwrap();
            let left = tx.apply(&self.b, self.b_home.path()).unwrap();
            (tx, left)
        }
        fn a_blob(&self) -> String {
            super::blob_at(&self.fx.repo.git, "refs/heads/main", Path::new(NPMRC))
                .unwrap()
                .unwrap()
        }
    }

    fn held_npmrc() -> Held {
        let h = linked_npmrc();
        hold_npmrc(&h);
        h
    }

    /// B, locked, merges A's edit of `CLAUDE.md` and `.npmrc` (`v2`): the
    /// first applies and `.npmrc` is held.
    fn hold_npmrc(h: &Held) {
        h.set_locked(true);
        h.fx.write("CLAUDE.md", b"two\n");
        let (mut tx, left) = h.a_edits(b"TOKEN=v2\n");
        assert!(left.is_empty(), "a held path counted as skipped: {left:?}");
        assert_eq!(tx.phase(), Phase::Finalizing);
        tx.finalize(&h.b).unwrap();
    }

    /// B linked A's `.npmrc` (`v1`) and `CLAUDE.md` unlocked.
    fn linked_npmrc() -> Held {
        let mut fx = fixture();
        let id = crypt::generate().unwrap();
        let a_staging = fx.repo.staging.clone();
        fx.repo.set_codec(mirror::Codec::new(
            Some(id.recipient()),
            Arc::new(RwLock::new(Some(id.clone()))),
            SensitiveMatcher::default_secret(),
            &a_staging,
        ));
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write(NPMRC, b"TOKEN=v1\n");
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let b_home = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let mut b = Repo::init(
            b_home.path(),
            "proj-claude",
            b_root.path(),
            "Mac B Pro",
            ID_B,
        )
        .unwrap();
        let b_id: crypt::IdentityHandle = Arc::new(RwLock::new(Some(id.clone())));
        let b_staging = b.staging.clone();
        b.set_codec(mirror::Codec::new(
            Some(id.recipient()),
            b_id.clone(),
            SensitiveMatcher::default_secret(),
            &b_staging,
        ));
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        assert!(tx.apply(&b, b_home.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();
        let h = Held {
            fx,
            b,
            b_home,
            b_root,
            b_id,
            id,
            key,
        };
        assert_eq!(h.live(NPMRC), b"TOKEN=v1\n");
        h
    }

    /// Evict B's live `rel` to an iCloud placeholder, or bring it back.
    fn evict_live(h: &Held, rel: &str, back: Option<&[u8]>) {
        let live = h.b_root.path().join(rel);
        let stub = live.with_file_name(format!(".{rel}.icloud"));
        match back {
            None => {
                fs::remove_file(&live).unwrap();
                fs::write(&stub, b"stub").unwrap();
            }
            Some(bytes) => {
                fs::remove_file(&stub).unwrap();
                fs::write(&live, bytes).unwrap();
            }
        }
    }

    /// A held file evicted to iCloud at hold time is not "absent": once it
    /// comes back with its old bytes, a locked capture leaves it alone (no
    /// edit, no sibling), whether the codec cache told its hash at hold time
    /// or not, and the unlock pass then writes the incoming version.
    #[test]
    fn a_held_file_evicted_at_hold_time_is_not_an_edit_when_it_comes_back() {
        for cached in [true, false] {
            let h = linked_npmrc();
            if !cached {
                h.b.codec().unwrap().forget(Path::new(NPMRC));
            }
            evict_live(&h, NPMRC, None);
            hold_npmrc(&h);
            let e = h.b.held().unwrap()[Path::new(NPMRC)].clone();
            if cached {
                assert_eq!(e.live, Some(mirror::sha_hex(b"TOKEN=v1\n")), "{e:?}");
                assert!(!e.evicted, "{e:?}");
            } else {
                assert_eq!((e.live.as_deref(), e.evicted), (None, true), "{e:?}");
            }

            evict_live(&h, NPMRC, Some(b"TOKEN=v1\n"));
            let main = h.b.git.rev("refs/heads/main");
            assert!(!h.b.commit_local(false, h.b_home.path()).unwrap().0);
            assert_eq!(h.b.git.rev("refs/heads/main"), main);
            assert!(crate::conflict::list(&h.b.git).unwrap().is_empty());
            assert_eq!(h.b.held().unwrap()[Path::new(NPMRC)], e);

            h.set_locked(false);
            let out = h.b.apply_held().unwrap();
            assert_eq!(out.applied, vec![PathBuf::from(NPMRC)], "{out:?}");
            assert_eq!(h.live(NPMRC), b"TOKEN=v2\n");
            assert!(h.b.held().unwrap().is_empty());
            assert!(crate::conflict::list(&h.b.git).unwrap().is_empty());
        }
    }

    /// Locked, a Secret change is held while the ordinary one in the same
    /// merge applies: no error, nothing skipped, `main` advances, and the
    /// ledger records the hold.
    #[test]
    fn a_locked_apply_holds_the_secret_path_and_applies_the_rest() {
        let h = held_npmrc();
        assert_eq!(h.live("CLAUDE.md"), b"two\n");
        assert_eq!(h.live(NPMRC), b"TOKEN=v1\n");
        assert_eq!(
            h.b.git.rev("refs/heads/main"),
            h.fx.repo.git.rev("refs/heads/main")
        );
        let ledger = h.b.held().unwrap();
        let e = &ledger[Path::new(NPMRC)];
        assert_eq!(e.incoming.as_deref(), Some(h.a_blob().as_str()));
        assert!(e.previous.is_some() && e.previous != e.incoming, "{e:?}");
        assert_eq!(e.live, Some(mirror::sha_hex(b"TOKEN=v1\n")));
        assert!(!e.superseded);
        assert_eq!(e.from.as_deref(), Some(&ID_A[..8]));
        assert_eq!(h.b.held_count().unwrap(), 1);

        // Still locked: the unlock pass leaves it held, with a reason.
        let out = h.b.apply_held().unwrap();
        assert_eq!(out.waiting.len(), 1, "{out:?}");
        assert!(out.waiting[0].1.contains("password"), "{out:?}");
        assert_eq!(h.b.held().unwrap(), ledger);
    }

    /// Once held, a path stays held after the identity is back, until the
    /// unlock pass: a later peer edit moves only the entry's incoming blob,
    /// and `apply_held` then writes the newest version, the old live file
    /// kept in the trash.
    #[test]
    fn a_held_path_stays_held_until_apply_held_writes_the_incoming_version() {
        let h = held_npmrc();
        let first = h.b.held().unwrap()[Path::new(NPMRC)].clone();
        h.set_locked(false);
        let (mut tx, left) = h.a_edits(b"TOKEN=v3\n");
        assert!(left.is_empty(), "{left:?}");
        tx.finalize(&h.b).unwrap();
        assert_eq!(h.live(NPMRC), b"TOKEN=v1\n", "applied before apply_held");
        let e = &h.b.held().unwrap()[Path::new(NPMRC)];
        assert_eq!(e.incoming.as_deref(), Some(h.a_blob().as_str()));
        assert_eq!((&e.previous, &e.live), (&first.previous, &first.live));

        let out = h.b.apply_held().unwrap();
        assert_eq!(out.applied, vec![PathBuf::from(NPMRC)], "{out:?}");
        assert!(!out.committed);
        assert_eq!(h.live(NPMRC), b"TOKEN=v3\n");
        assert!(h.b.held().unwrap().is_empty());
        let trash = trash_files(h.b_home.path());
        assert!(
            trash.iter().any(|(_, body)| body == b"TOKEN=v1\n"),
            "{trash:?}"
        );
        // The pair is cached: the next capture changes nothing.
        assert!(!h.b.commit_local(false, h.b_home.path()).unwrap().0);
    }

    /// A held file edited live keeps the edit at unlock: it is committed
    /// sealed, with the incoming envelope beside it as a sibling, byte for
    /// byte, in one `local` commit.
    #[test]
    fn apply_held_keeps_a_live_edit_and_adds_the_incoming_envelope_as_a_sibling() {
        let h = held_npmrc();
        fs::write(h.b_root.path().join(NPMRC), b"TOKEN=edit\n").unwrap();
        h.set_locked(false);
        let before = h.b.git.rev("refs/heads/main").unwrap();

        let out = h.b.apply_held().unwrap();
        assert_eq!(out.kept, vec![PathBuf::from(NPMRC)], "{out:?}");
        assert!(out.committed);
        assert_eq!(h.live(NPMRC), b"TOKEN=edit\n");
        assert!(h.b.held().unwrap().is_empty());
        let main = h.b.git.rev("refs/heads/main").unwrap();
        assert_eq!(h.b.git.rev("refs/heads/main^").unwrap(), before);
        let subject = h.b.git.ok(&["log", "-1", "--format=%s", "refs/heads/main"]);
        assert_eq!(subject.unwrap(), format!("local {}", &ID_B[..8]));

        let sealed = h.b.git.run(&["show", &format!("{main}:{NPMRC}")]).unwrap();
        assert_eq!(crypt::open(&h.id, &sealed.stdout).unwrap(), b"TOKEN=edit\n");
        let siblings = crate::conflict::list(&h.b.git).unwrap();
        assert_eq!(siblings.len(), 1, "{siblings:?}");
        assert_eq!(siblings[0].live, Path::new(NPMRC));
        assert_eq!(siblings[0].loser_id8, &ID_A[..8]);
        assert_eq!(
            super::blob_at(&h.b.git, &main, &siblings[0].sibling).unwrap(),
            Some(h.a_blob())
        );
        // Nothing left to capture.
        assert!(!h.b.commit_local(false, h.b_home.path()).unwrap().0);
    }

    /// H2: a held path whose staging parent is a symlink (a peer's tree
    /// checked it out) stays held: neither its capture nor its sibling is
    /// written through the symlink, outside staging.
    #[test]
    fn apply_held_never_writes_through_a_symlinked_staging_parent() {
        let h = held_npmrc();
        let mut ledger = h.b.held().unwrap();
        let e = ledger.remove(Path::new(NPMRC)).unwrap();
        let rel = PathBuf::from("sub").join(NPMRC);
        ledger.insert(rel.clone(), e);
        h.b.save_held(&ledger).unwrap();
        fs::create_dir_all(h.b_root.path().join("sub")).unwrap();
        fs::write(h.b_root.path().join(&rel), b"TOKEN=edit\n").unwrap();
        let outside = h.b_home.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        crate::nofollow::dir_link(&h.b.staging.join("sub"), &outside);
        h.set_locked(false);

        let out = h.b.apply_held().unwrap();

        assert!(out.kept.is_empty(), "{out:?}");
        assert_eq!(out.waiting.len(), 1, "{out:?}");
        assert_eq!(out.waiting[0].0, rel);
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert!(h.b.held().unwrap().contains_key(&rel));
    }

    /// H2, the capture pass: a held path under a symlinked staging parent is
    /// not superseded, and its sibling is never written through the
    /// symlink, outside staging.
    #[test]
    fn supersede_held_never_writes_through_a_symlinked_staging_parent() {
        let h = held_npmrc();
        let mut ledger = h.b.held().unwrap();
        let e = ledger.remove(Path::new(NPMRC)).unwrap();
        let rel = PathBuf::from("sub").join(NPMRC);
        ledger.insert(rel.clone(), e);
        h.b.save_held(&ledger).unwrap();
        let outside = h.b_home.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        crate::nofollow::dir_link(&h.b.staging.join("sub"), &outside);

        let got = h.b.supersede_held();

        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        assert_eq!(got.unwrap(), None);
        assert!(!h.b.held().unwrap()[&rel].superseded);
    }

    /// A reconcile with a held path keeps it at the baseline even once the
    /// identity is back: the old live bytes are never captured over the
    /// held envelope, the path stays held with its first entry, and no
    /// sibling of it appears.
    #[test]
    fn a_reconcile_never_captures_a_held_file_over_its_envelope() {
        let h = held_npmrc();
        let first = h.b.held().unwrap()[Path::new(NPMRC)].clone();
        h.set_locked(false);
        h.fx.write(NPMRC, b"TOKEN=v3\n");
        h.fx.write("CLAUDE.md", b"three\n");
        assert!(h.fx.commit());
        let cloud = h.fx.cloud();
        h.fx.repo.publish(&cloud).unwrap();
        h.b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx =
            h.b.begin_tx(&h.key, "HEAD", crate::conflict::resolve_index)
                .unwrap();
        h.b.merge_remote(&tx, ID_A).unwrap();
        tx.set_target(&h.b).unwrap();
        drop(tx); // crash before apply

        fs::write(h.b_root.path().join("CLAUDE.md"), b"edit on b\n").unwrap();
        let mut tx =
            h.b.pending_tx(crate::conflict::resolve_index)
                .unwrap()
                .unwrap();
        assert_eq!(
            tx.resume(&h.b, h.b_home.path()).unwrap(),
            ResumeOutcome::Finished
        );
        // It did reconcile: `main`'s first parent is the `local` capture.
        let subject =
            h.b.git
                .ok(&["log", "-1", "--format=%s", "refs/heads/main^1"]);
        assert_eq!(subject.unwrap(), format!("local {}", &ID_B[..8]));
        assert_eq!(h.live(NPMRC), b"TOKEN=v1\n");
        assert_eq!(
            super::blob_at(&h.b.git, "refs/heads/main", Path::new(NPMRC)).unwrap(),
            Some(h.a_blob())
        );
        let e = &h.b.held().unwrap()[Path::new(NPMRC)];
        assert_eq!(e.incoming.as_deref(), Some(h.a_blob().as_str()));
        assert_eq!((&e.previous, &e.live), (&first.previous, &first.live));
        let siblings = crate::conflict::list(&h.b.git).unwrap();
        assert!(
            siblings.iter().all(|c| c.live != Path::new(NPMRC)),
            "{siblings:?}"
        );
    }

    /// The unlock pass never runs over a pending transaction.
    #[test]
    fn apply_held_refuses_while_a_journal_is_pending() {
        let h = held_npmrc();
        h.set_locked(false);
        let _tx =
            h.b.begin_tx(&h.key, "HEAD", crate::conflict::resolve_index)
                .unwrap();
        assert!(h.b.apply_held().is_err());
        assert_eq!(h.b.held_count().unwrap(), 1);
    }

    /// Reconcile must mirror with the merged target's include-list, not
    /// staging's. A peer that just tracked `b` would otherwise be missing
    /// from `local` and show up as `Added` against a live root that already
    /// has it.
    #[test]
    fn reconcile_uses_the_merged_targets_include_list() {
        let lines = |first: &str, twentieth: &str| -> Vec<u8> {
            (1..=30)
                .map(|i| match i {
                    1 => format!("{first}\n"),
                    20 => format!("{twentieth}\n"),
                    n => format!("line {n}\n"),
                })
                .collect::<String>()
                .into_bytes()
        };

        let fx = fixture();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write("a", &lines("line 1", "line 20"));
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let b = Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();

        fx.write("a", &lines("A EDIT", "line 20"));
        fx.write("b", b"peer-b\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        fs::write(b_root.path().join("b"), b"peer-b\n").unwrap();

        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b.begin_tx(&key, "HEAD", no_resolver).unwrap();
        assert_eq!(
            b.merge_remote(&tx, ID_A).unwrap(),
            MergeOutcome::FastForward
        );
        tx.set_target(&b).unwrap();

        let staging_list = project::read(&b.staging).unwrap();
        assert!(
            staging_list.entries.contains_key("a") && !staging_list.entries.contains_key("b"),
            "staging list must still be [a]: {:?}",
            staging_list.entries.keys().collect::<Vec<_>>()
        );
        let target_list = project::read(&tx.worktree).unwrap();
        assert!(
            target_list.entries.contains_key("b"),
            "target must track [a, b]: {:?}",
            target_list.entries.keys().collect::<Vec<_>>()
        );

        fs::write(b_root.path().join("a"), &lines("line 1", "B EDIT")).unwrap();
        let skipped = tx.apply(&b, bh.path()).unwrap();
        assert!(skipped.is_empty(), "nothing blocked: {skipped:?}");
        assert!(tx.blocked().is_empty());
        assert!(
            tx.worktree.join("b").is_file(),
            "b must be mirrored into the tx worktree"
        );
        assert!(
            !tx.changes()
                .iter()
                .any(|(s, p)| *s == Status::Added && p == Path::new("b")),
            "change set must not carry Added b: {:?}",
            tx.changes()
        );

        let local = b.git.rev(&tx_ref(&tx.id, "local")).unwrap();
        let local_tree = b.ls_tree(&local).unwrap();
        assert!(
            local_tree.iter().any(|(_, p)| p == Path::new("b")),
            "b must be in the mirrored local tree: {local_tree:?}"
        );
    }

    fn now_epoch() -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64
    }

    fn in_main(b: &Repo, rel: &str) -> bool {
        let tree = b
            .git
            .ok(&["ls-tree", "-r", "--name-only", "refs/heads/main"])
            .unwrap();
        tree.lines().any(|l| l == rel)
    }

    /// Device B linked to A's `CLAUDE.md` and `f.md` (`"f\n"`), holding a
    /// transaction pinned on A's next head and not yet applied. That head
    /// edits `CLAUDE.md` and runs `peer` on `f.md` at pinned epochs (`true`
    /// writes the base bytes back), so the peer's events have known times.
    /// B's own `local` commit in `reconcile` is dated now.
    fn presence_tx(
        peer: &[PresenceEvent],
        resolve: IndexResolver,
    ) -> (Fx, TempDir, TempDir, Repo, Transaction) {
        let fx = fixture();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write("CLAUDE.md", b"plan v1\n");
        fx.write("f.md", b"f\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let bh = TempDir::new().unwrap();
        let b_root = TempDir::new().unwrap();
        let b = Repo::init(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();

        stage_file(&fx, "CLAUDE.md", b"plan v2\n");
        for &(epoch, present) in peer {
            if present {
                stage_file(&fx, "f.md", b"f\n");
            } else {
                unstage_file(&fx, "f.md");
            }
            commit_at(&fx, ID_A, &format!("local {}", short8(ID_A)), epoch);
        }
        fx.repo.publish(&cloud).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();
        let mut tx = b.begin_tx(&key, "HEAD", resolve).unwrap();
        assert_eq!(
            b.merge_remote(&tx, ID_A).unwrap(),
            MergeOutcome::FastForward
        );
        tx.set_target(&b).unwrap();
        (fx, bh, b_root, b, tx)
    }

    /// R1: the peer deleted and re-added `f.md`, then B's user deletes it
    /// mid-apply. That newer delete, captured as `local`, beats the older
    /// re-add. `merged` is a merge commit, so it is no event and cannot date
    /// the re-add to now.
    #[test]
    fn reconcile_keeps_a_newer_local_delete_over_an_older_peer_re_add() {
        let now = now_epoch();
        let (_fx, bh, b_root, b, mut tx) =
            presence_tx(&[(now - 200, false), (now - 100, true)], no_resolver);
        fs::remove_file(b_root.path().join("f.md")).unwrap();

        assert!(tx.reconcile(&b, bh.path()).unwrap());
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();
        assert!(!b_root.path().join("f.md").exists());
        assert!(!in_main(&b, "f.md"));
        assert_eq!(
            fs::read(b_root.path().join("CLAUDE.md")).unwrap(),
            b"plan v2\n"
        );
    }

    /// R1, converse: a peer re-add newer than B's mid-apply delete brings the
    /// file back, though git alone would merge the delete (the re-add wrote
    /// the base bytes back). The deleted copy stays in the trash.
    #[test]
    fn reconcile_restores_a_peer_re_add_newer_than_the_local_delete() {
        let now = now_epoch();
        let (_fx, bh, b_root, b, mut tx) =
            presence_tx(&[(now - 200, false), (now + 3600, true)], no_resolver);
        fs::remove_file(b_root.path().join("f.md")).unwrap();

        assert!(tx.reconcile(&b, bh.path()).unwrap());
        assert!(tx.wrote_trash());
        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();
        assert_eq!(fs::read(b_root.path().join("f.md")).unwrap(), b"f\n");
        assert!(in_main(&b, "f.md"));
    }

    /// R2: the peer deleted `f.md`; B's user deletes it and writes the same
    /// bytes back while the transaction applies. `local` equals the baseline,
    /// so git sees only the peer's delete and no event re-adds the file:
    /// apply removes it and keeps the live copy in the trash.
    #[test]
    fn reconcile_lets_a_peer_delete_remove_an_identical_re_add() {
        let now = now_epoch();
        let (_fx, bh, b_root, b, mut tx) = presence_tx(&[(now - 100, false)], no_resolver);
        let f = b_root.path().join("f.md");
        fs::remove_file(&f).unwrap();
        fs::write(&f, b"f\n").unwrap();

        assert!(tx.reconcile(&b, bh.path()).unwrap());
        assert!(!tx.wrote_trash(), "the capture saw no deletion");
        let base = b.git.rev(&tx_ref(&tx.id, "base")).unwrap();
        let local = b.git.rev(&tx_ref(&tx.id, "local")).unwrap();
        assert_eq!(
            b.git.ok(&["diff", "--name-only", &base, &local]).unwrap(),
            ""
        );

        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();
        assert!(!f.exists());
        assert!(!in_main(&b, "f.md"));
        let kept = trash_files(bh.path());
        assert!(
            kept.iter()
                .any(|(p, bytes)| p.ends_with("f.md") && bytes == b"f\n"),
            "{kept:?}"
        );
    }

    /// R3: the peer deleted `f.md`; B's user writes different bytes to it
    /// while the transaction applies. The drift reconciles, and the edit
    /// beats the delete even though the delete is newer: it is no file the
    /// deleter ever saw.
    #[test]
    fn reconcile_keeps_a_live_edit_over_a_newer_peer_delete() {
        let now = now_epoch();
        let (_fx, bh, b_root, b, mut tx) =
            presence_tx(&[(now + 3600, false)], crate::conflict::resolve_index);
        fs::write(b_root.path().join("f.md"), b"user\n").unwrap();

        assert!(tx.apply(&b, bh.path()).unwrap().is_empty());
        tx.finalize(&b).unwrap();
        assert_eq!(fs::read(b_root.path().join("f.md")).unwrap(), b"user\n");
        assert_eq!(b.git.ok(&["show", "refs/heads/main:f.md"]).unwrap(), "user");
        let subjects = b
            .git
            .ok(&["log", "--format=%s", "refs/heads/main"])
            .unwrap();
        assert!(subjects.lines().any(|s| s == "reconcile"), "{subjects}");
        let tree = b
            .git
            .ok(&["ls-tree", "-r", "--name-only", "refs/heads/main"])
            .unwrap();
        assert!(!tree.contains(".conflict-"), "{tree}");
    }

    // --- merge_remote -----------------------------------------------------

    /// Identical trees on diverged heads: both devices pick the same side, so
    /// no merge commit is minted and the pair stops trading bundles.
    #[test]
    fn identical_trees_on_diverged_heads_adopt_the_smaller_hash() {
        let fx = fixture();
        let key = provider_key(&fx.cloud());
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        let base = fx.repo.git.rev("HEAD").unwrap();

        // Two commits with the same tree on top of the same base.
        let tree = fx.repo.git.ok(&["rev-parse", "HEAD^{tree}"]).unwrap();
        let mut heads = Vec::new();
        for msg in ["left", "right"] {
            heads.push(
                fx.repo
                    .git
                    .ok(&["commit-tree", "-m", msg, "-p", &base, &tree])
                    .unwrap(),
            );
        }
        heads.sort();
        let (small, large) = (heads[0].clone(), heads[1].clone());

        fx.repo
            .git
            .ok(&["update-ref", "refs/heads/main", &large])
            .unwrap();
        fx.repo
            .git
            .ok(&["update-ref", &remote_ref(&key, ID_B), &small])
            .unwrap();
        let tx = fx
            .repo
            .begin_tx(&key, "refs/heads/main", no_resolver)
            .unwrap();
        assert_eq!(
            fx.repo.merge_remote(&tx, ID_B).unwrap(),
            MergeOutcome::Adopted
        );
        assert_eq!(tx.git.rev("HEAD"), Some(small.clone()));

        // The mirror image: the device already holding the smaller hash keeps
        // it, so both end on the same commit and neither mints a merge.
        fx.repo
            .git
            .ok(&["update-ref", "refs/heads/main", &small])
            .unwrap();
        fx.repo
            .git
            .ok(&["update-ref", &remote_ref(&key, ID_B), &large])
            .unwrap();
        assert_eq!(
            fx.repo.merge_remote(&tx, ID_B).unwrap(),
            MergeOutcome::AlreadyMerged
        );
    }

    /// A base holding `f.md`, then two children of it that each delete it:
    /// `(D_A, D_C)`, user events from two devices with identical trees.
    fn twin_deletes(fx: &Fx) -> (String, String) {
        fx.track(&["f.md"]);
        stage_file(fx, "f.md", b"f\n");
        let base = commit_at(fx, ID_A, "local aaaaaaaa", 100);
        let delete = |id: &str, epoch: i64| -> String {
            pinned_git(
                &fx.repo.staging,
                epoch,
                id,
                &["reset", "-q", "--hard", &base],
            );
            unstage_file(fx, "f.md");
            commit_at(fx, id, &format!("local {}", short8(id)), epoch)
        };
        let d_a = delete(ID_A, 200);
        let d_c = delete(ID_B, 150);
        let tree = |c: &str| fx.repo.git.ok(&["rev-parse", &format!("{c}^{{tree}}")]);
        assert_eq!(tree(&d_a).unwrap(), tree(&d_c).unwrap());
        (d_a, d_c)
    }

    /// Point the transaction at `ours` and device B's ref at `theirs`.
    fn face(fx: &Fx, tx: &Transaction, key: &str, ours: &str, theirs: &str) {
        tx.git.ok(&["reset", "-q", "--hard", ours]).unwrap();
        fx.repo
            .git
            .ok(&["update-ref", &remote_ref(key, ID_B), theirs])
            .unwrap();
    }

    /// Identical trees, but each head carries a user delete the other lacks.
    /// Adopting one would drop the other's event from every later presence
    /// decision, so a real merge with the same tree is minted, in either
    /// hash order.
    #[test]
    fn identical_trees_with_differing_user_events_mint_a_merge() {
        let fx = fixture();
        let key = provider_key(&fx.cloud());
        let (d_a, d_c) = twin_deletes(&fx);
        let tree = fx.repo.git.ok(&["rev-parse", "HEAD^{tree}"]).unwrap();
        let tx = fx
            .repo
            .begin_tx(&key, "refs/heads/main", no_resolver)
            .unwrap();
        for (ours, theirs) in [(&d_a, &d_c), (&d_c, &d_a)] {
            face(&fx, &tx, &key, ours, theirs);
            assert_eq!(
                fx.repo.merge_remote(&tx, ID_B).unwrap(),
                MergeOutcome::Clean
            );
            assert_eq!(tx.git.rev("HEAD^1").as_ref(), Some(ours));
            assert_eq!(tx.git.rev("HEAD^2").as_ref(), Some(theirs));
            assert_eq!(tx.git.ok(&["rev-parse", "HEAD^{tree}"]).unwrap(), tree);
        }
    }

    /// The fixpoint: two devices that each minted that merge hold equivalent
    /// merges whose only differing commits are merges. The smaller hash is
    /// adopted as before, so the pair stops trading bundles.
    #[test]
    fn equivalent_merges_of_differing_events_adopt_the_smaller_hash() {
        let fx = fixture();
        let key = provider_key(&fx.cloud());
        let (d_a, d_c) = twin_deletes(&fx);
        let tree = fx.repo.git.ok(&["rev-parse", "HEAD^{tree}"]).unwrap();
        let mut merges =
            [(&d_a, &d_c, "Merge one"), (&d_c, &d_a, "Merge two")].map(|(p1, p2, msg)| {
                fx.repo
                    .git
                    .ok(&["commit-tree", "-m", msg, "-p", p1, "-p", p2, &tree])
                    .unwrap()
            });
        merges.sort();
        let [small, large] = merges;

        let tx = fx
            .repo
            .begin_tx(&key, "refs/heads/main", no_resolver)
            .unwrap();
        face(&fx, &tx, &key, &large, &small);
        assert_eq!(
            fx.repo.merge_remote(&tx, ID_B).unwrap(),
            MergeOutcome::Adopted
        );
        assert_eq!(tx.git.rev("HEAD"), Some(small.clone()));
        face(&fx, &tx, &key, &small, &large);
        assert_eq!(
            fx.repo.merge_remote(&tx, ID_B).unwrap(),
            MergeOutcome::AlreadyMerged
        );
        assert_eq!(tx.git.rev("HEAD"), Some(small));
    }

    /// Synthetic commits record a device catching up, not a user action:
    /// heads that differ only in those still take the shortcut.
    #[test]
    fn identical_trees_differing_only_in_synthetic_commits_adopt() {
        let fx = fixture();
        let key = provider_key(&fx.cloud());
        fx.track(&["f.md"]);
        stage_file(&fx, "f.md", b"f\n");
        let base = commit_at(&fx, ID_A, "local aaaaaaaa", 100);
        let mut heads = [(ID_A, "reconcile baseline", 200), (ID_B, "merged", 150)].map(
            |(id, subject, epoch)| {
                pinned_git(
                    &fx.repo.staging,
                    epoch,
                    id,
                    &["reset", "-q", "--hard", &base],
                );
                unstage_file(&fx, "f.md");
                commit_at(&fx, id, subject, epoch)
            },
        );
        heads.sort();
        let [small, large] = heads;

        let tx = fx
            .repo
            .begin_tx(&key, "refs/heads/main", no_resolver)
            .unwrap();
        face(&fx, &tx, &key, &large, &small);
        assert_eq!(
            fx.repo.merge_remote(&tx, ID_B).unwrap(),
            MergeOutcome::Adopted
        );
        face(&fx, &tx, &key, &small, &large);
        assert_eq!(
            fx.repo.merge_remote(&tx, ID_B).unwrap(),
            MergeOutcome::AlreadyMerged
        );
    }

    /// One presence event on `f.md`: `true` writes the base bytes back,
    /// `false` deletes it, at the given epoch.
    type PresenceEvent = (i64, bool);

    /// Merge two histories of `f.md` that diverge from a base holding it
    /// (ours as `main`, theirs as device B's head) and report whether the
    /// merged HEAD keeps it. Every merge here is clean as far as git is
    /// concerned: re-adds write the base bytes back.
    fn presence_merge(ours: &[PresenceEvent], theirs: &[PresenceEvent]) -> bool {
        let fx = fixture();
        let key = provider_key(&fx.cloud());
        fx.track(&["f.md"]);
        stage_file(&fx, "f.md", b"f\n");
        let base = commit_at(&fx, ID_A, "local aaaaaaaa", 100);
        let side = |id: &str, events: &[PresenceEvent]| -> String {
            pinned_git(&fx.repo.staging, 100, id, &["reset", "-q", "--hard", &base]);
            for &(epoch, present) in events {
                if present {
                    stage_file(&fx, "f.md", b"f\n");
                } else {
                    unstage_file(&fx, "f.md");
                }
                commit_at(&fx, id, &format!("local {}", short8(id)), epoch);
            }
            fx.repo.git.rev("HEAD").unwrap()
        };
        let theirs = side(ID_B, theirs);
        let ours = side(ID_A, ours);
        fx.repo
            .git
            .ok(&["update-ref", &remote_ref(&key, ID_B), &theirs])
            .unwrap();

        let tx = fx
            .repo
            .begin_tx(&key, "refs/heads/main", no_resolver)
            .unwrap();
        assert_eq!(
            fx.repo.merge_remote(&tx, ID_B).unwrap(),
            MergeOutcome::Clean
        );
        // Still a real merge commit: both tips are its parents.
        assert_eq!(tx.git.rev("HEAD^1"), Some(ours));
        assert_eq!(tx.git.rev("HEAD^2"), Some(theirs));
        let tree = tx.git.ok(&["ls-tree", "--name-only", "HEAD"]).unwrap();
        let kept = tree.lines().any(|l| l == "f.md");
        assert_eq!(tx.worktree.join("f.md").is_file(), kept);
        kept
    }

    /// Theirs deleted and later restored `f.md`; our older delete must not
    /// take it away again.
    #[test]
    fn a_newer_peer_re_add_beats_an_older_local_delete() {
        assert!(presence_merge(
            &[(200, false)],
            &[(150, false), (300, true)]
        ));
    }

    /// The mirror image: our newer restore beats the peer's older delete.
    #[test]
    fn a_newer_local_re_add_beats_an_older_peer_delete() {
        assert!(presence_merge(
            &[(150, false), (300, true)],
            &[(200, false)]
        ));
    }

    /// A delete newer than the re-add still removes the file.
    #[test]
    fn a_newer_delete_beats_an_older_re_add() {
        assert!(!presence_merge(
            &[(150, false), (200, true)],
            &[(300, false)]
        ));
    }

    // --- input boundaries -------------------------------------------------

    /// `engine::live_root_path` already refused `..` / empty / absolute; this
    /// one used to `join` them. The stricter guard wins.
    #[test]
    fn live_path_rejects_a_relative_path_that_is_not_plain() {
        let fx = fixture();
        assert!(
            fx.repo.live_path(Path::new("../escape")).is_err(),
            "parent component must not map onto a live path"
        );
    }

    #[test]
    fn unsafe_slugs_and_device_ids_are_refused() {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        for slug in ["../escape", "", "Proj", "a--b", "-a", "a/b"] {
            assert!(
                Repo::init(home.path(), slug, root.path(), "n", ID_A).is_err(),
                "accepted slug {slug:?}"
            );
        }
        assert!(Repo::init(home.path(), "ok", root.path(), "n", "../x").is_err());
        assert!(Repo::open(home.path(), "ok", root.path(), "n", ID_A).is_err());
    }

    /// A tracked root's own `.gitattributes` is mirrored into staging and
    /// staged like any other file (`add -f` with a literal pathspec disables
    /// *pathspecs*, not attributes). With `* text=auto` in it, `git add` would
    /// normalise CRLF on check-in: this device keeps its CRLF bytes forever
    /// while every linking device writes LF into its live root. That is a
    /// permanent byte divergence between two roots, so `Repo::init` neutralises
    /// attributes in `info/attributes`, which outranks the copied file.
    #[test]
    fn a_mirrored_gitattributes_cannot_rewrite_the_bytes_we_publish() {
        let fx = fixture();
        fx.write(".gitattributes", b"* text=auto\n* eol=lf\n");
        fx.write("crlf.md", b"a\r\nb\r\n");
        assert!(fx.commit());

        // It really is tracked; otherwise this test would pass vacuously.
        assert!(fx
            .repo
            .git
            .ok(&["ls-files"])
            .unwrap()
            .lines()
            .any(|l| l == ".gitattributes"));
        assert_eq!(
            fx.repo
                .git
                .ok(&["check-attr", "text", "--", "crlf.md"])
                .unwrap(),
            "crlf.md: text: unset"
        );

        let blob = fx
            .repo
            .git
            .run(&["cat-file", "blob", "HEAD:crlf.md"])
            .unwrap();
        assert_eq!(
            blob.stdout, b"a\r\nb\r\n",
            "the committed blob is not the user's bytes"
        );

        // The main worktree is not where merges happen: every merge and every
        // `stage_worktree` runs in the transaction worktree. If the override
        // did not reach there, `git add` would normalise a CRLF root into the
        // `local` commit, `expected_bytes` would hand back LF, the live root
        // would never match it, and the path would loop through
        // `MAX_RECONCILE` into a permanent `Pending`.
        let tx = fx
            .repo
            .begin_tx(&provider_key(&fx.cloud()), "HEAD", no_resolver)
            .unwrap();
        assert!(
            tx.worktree.join(".gitattributes").is_file(),
            "the tx worktree has no .gitattributes, so this would pass vacuously"
        );
        assert_eq!(
            tx.git.ok(&["check-attr", "text", "--", "crlf.md"]).unwrap(),
            "crlf.md: text: unset"
        );

        // And the bytes a linking device would write back are the same ones.
        let snap = fx
            .repo
            .expected_bytes(
                Some(&fx.repo.git.rev("HEAD").unwrap()),
                &[PathBuf::from("crlf.md")],
            )
            .unwrap()
            .snap;
        assert_eq!(
            snap[Path::new("crlf.md")].as_ref().unwrap().bytes,
            b"a\r\nb\r\n"
        );
    }

    /// Everything in `<home>/tmp` is a copy of every tracked byte: the
    /// outgoing bundle, which `git bundle create` creates itself at a
    /// umask-derived mode before `publish` can tighten it, and a transaction
    /// worktree for as long as an apply runs. The directory is the only guard
    /// that covers the window git owns.
    #[cfg(unix)]
    #[test]
    fn the_home_tmp_directory_is_kept_private() {
        let fx = fixture();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        fx.write("CLAUDE.md", b"one\n");
        fx.commit();
        fx.repo.publish(&cloud).unwrap();

        let tmp = fx.home.path().join("tmp");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&tmp), 0o700, "publish left {:o}", mode(&tmp));

        // Repaired, not merely set at creation: a directory left loose by an
        // older build or a stray chmod is tightened on the next use.
        fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)).unwrap();
        fx.repo.begin_tx(&key, "HEAD", no_resolver).unwrap();
        assert_eq!(mode(&tmp), 0o700, "begin_tx left {:o}", mode(&tmp));
    }

    /// Temp names are the whole defence against a symlink pre-planted by
    /// another process of the same user, so they must be unguessable, not just
    /// unused: the pid-and-nanos format this replaced was neither.
    #[test]
    fn unique_id_is_unguessable_hex() {
        let id = unique_id();
        assert_eq!(id.len(), 32, "{id}");
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{id} is not lowercase hex"
        );
        assert_ne!(id, unique_id());
    }

    /// `Journal::intent` exists to be read. A crash inside
    /// `mirror::write_atomic` leaves `.<name>.<pid>.dotlore-tmp` beside the
    /// target holding a full copy of the tracked bytes, and `mirror` protects
    /// that name from every later pass — so unless the resume sweeps it, it
    /// stays in the user's real root forever. Only the intent's own path is
    /// swept: over-matching here would delete live files.
    #[test]
    fn a_resume_sweeps_the_temp_file_a_crashed_write_left_in_the_root() {
        let (fx, _b, bh) = two_devices();
        let cloud = fx.cloud();
        let key = provider_key(&cloud);
        let b_root = TempDir::new().unwrap();
        let b = Repo::open(bh.path(), "proj-claude", b_root.path(), "Mac B Pro", ID_B).unwrap();
        b.fetch_bundles(&cloud, FetchMode::Normal).unwrap();

        let mut tx = b
            .begin_tx(&key, &remote_ref(&key, ID_A), no_resolver)
            .unwrap();
        tx.set_target(&b).unwrap();
        // Exactly the state a crash between `write_atomic`'s write and its
        // rename leaves: the intent journalled, the copy on disk under a pid
        // that is no longer running.
        tx.j.intent = Some((JStatus::Added, PathBuf::from("CLAUDE.md")));
        tx.write_journal().unwrap();
        let litter = b_root.path().join(".CLAUDE.md.99999.dotlore-tmp");
        fs::write(&litter, b"one\n").unwrap();
        let bystander = b_root.path().join(".other.md.99999.dotlore-tmp");
        fs::write(&bystander, b"another path's business\n").unwrap();
        drop(tx); // crash

        let mut tx = b.pending_tx(no_resolver).unwrap().unwrap();
        assert_eq!(tx.resume(&b, bh.path()).unwrap(), ResumeOutcome::Finished);
        assert_eq!(fs::read(b_root.path().join("CLAUDE.md")).unwrap(), b"one\n");
        assert!(
            !litter.exists(),
            "the crashed write's copy is still in the live root"
        );
        assert!(
            bystander.is_file(),
            "the sweep removed a file that was not the intent's"
        );
    }

    #[test]
    fn ignore_text_prefers_the_committed_file() {
        let fx = fixture();
        assert_eq!(
            fx.repo.ignore_text(fx.home.path()),
            project::DEFAULT_NEVER_IGNORE
        );
        fs::write(fx.repo.staging.join(".dotloreignore"), "custom\n").unwrap();
        assert_eq!(fx.repo.ignore_text(fx.home.path()), "custom\n");
    }

    #[test]
    fn ignore_text_appends_the_project_list() {
        let fx = fixture();
        fs::write(fx.repo.staging.join(".dotloreignore"), "a").unwrap();
        assert_eq!(fx.repo.ignore_text(fx.home.path()), "a");
        fs::write(fx.repo.staging.join(".dotloreignore-project"), "b\n").unwrap();
        assert_eq!(fx.repo.ignore_text(fx.home.path()), "a\nb\n");
    }

    #[test]
    fn join_ignore_keeps_project_negations() {
        assert_eq!(
            join_ignore("/auth.json\n", "!/auth.json\nb\n  !c\n"),
            "/auth.json\n!/auth.json\nb\n  !c\n"
        );
    }

    #[test]
    fn ignore_text_falls_back_to_the_default_never_list_when_staging_has_none() {
        let home = TempDir::new().unwrap();
        let home_dir = TempDir::new().unwrap();
        let claude = home_dir.path().join(".claude");
        fs::create_dir_all(&claude).unwrap();
        let repo = Repo::init(home.path(), "home-claude", &claude, "n", ID_A).unwrap();
        assert!(
            !repo.staging.join(project::IGNORE_FILE).exists(),
            "a freshly inited repo has no committed ignore file"
        );
        assert_eq!(
            repo.ignore_text(home_dir.path()),
            project::DEFAULT_NEVER_IGNORE
        );
    }

    // --- path history -----------------------------------------------------

    /// A staging git call at a pinned time, by device `id`.
    ///
    /// `Git`'s child environment is an allowlist without the date variables
    /// (production commits are dated now); it is replicated here, plus the
    /// two dates, rather than widened there. Same approach as the conflict
    /// fixtures.
    fn pinned_git(repo: &Path, epoch: i64, id: &str, args: &[&str]) {
        let date = format!("@{epoch} +0000");
        let name = format!("Mac {}", short8(id));
        let email = format!("{id}@dotlore");
        let mut c = std::process::Command::new("git");
        c.arg("-C")
            .arg(repo)
            .args(args)
            .env_clear()
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", &name)
            .env("GIT_COMMITTER_NAME", &name)
            .env("GIT_AUTHOR_EMAIL", &email)
            .env("GIT_COMMITTER_EMAIL", &email)
            .env("GIT_EDITOR", "true")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date);
        if let Some(p) = std::env::var_os("PATH") {
            c.env("PATH", p);
        }
        #[cfg(windows)]
        crate::git::no_window(&mut c);
        let out = c.output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Commit everything in staging as device `id` at `epoch`; the new HEAD.
    fn commit_at(fx: &Fx, id: &str, subject: &str, epoch: i64) -> String {
        pinned_git(&fx.repo.staging, epoch, id, &["add", "-A"]);
        pinned_git(
            &fx.repo.staging,
            epoch,
            id,
            &["commit", "-q", "--allow-empty", "-m", subject],
        );
        fx.repo.git.rev("HEAD").unwrap()
    }

    fn stage_file(fx: &Fx, rel: &str, body: &[u8]) {
        let p = fx.repo.staging.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn unstage_file(fx: &Fx, rel: &str) {
        fs::remove_file(fx.repo.staging.join(rel)).unwrap();
    }

    fn blob_at(fx: &Fx, commit: &str, rel: &str) -> String {
        fx.repo
            .git
            .ok(&["rev-parse", &format!("{commit}:{rel}")])
            .unwrap()
    }

    type EventSummary = (String, i64, Option<(String, bool)>);

    fn summary(events: &[PathEvent]) -> Vec<EventSummary> {
        events
            .iter()
            .map(|e| (e.commit.clone(), e.time, e.blob.clone()))
            .collect()
    }

    #[test]
    fn path_log_lists_modify_delete_and_re_add_newest_first() {
        let fx = fixture();
        fx.track(&["f.md"]);
        stage_file(&fx, "f.md", b"one");
        let c1 = commit_at(&fx, ID_A, "local aaaaaaaa", 1_000);
        stage_file(&fx, "f.md", b"two");
        let c2 = commit_at(&fx, ID_A, "local aaaaaaaa", 2_000);
        unstage_file(&fx, "f.md");
        let c3 = commit_at(&fx, ID_B, "local bbbbbbbb", 3_000);
        stage_file(&fx, "f.md", b"three");
        let c4 = commit_at(&fx, ID_A, "resolve f.md", 4_000);
        // Touches another path only: not an event of f.md.
        stage_file(&fx, "g.md", b"g");
        commit_at(&fx, ID_A, "local aaaaaaaa", 5_000);

        let log = fx
            .repo
            .path_log("refs/heads/main", Path::new("f.md"), 200)
            .unwrap();
        assert_eq!(
            summary(&log),
            vec![
                (c4.clone(), 4_000, Some((blob_at(&fx, &c4, "f.md"), false))),
                (c3.clone(), 3_000, None),
                (c2.clone(), 2_000, Some((blob_at(&fx, &c2, "f.md"), false))),
                (c1.clone(), 1_000, Some((blob_at(&fx, &c1, "f.md"), false))),
            ]
        );
        assert_eq!(log[1].device_id.as_deref(), Some(ID_B));
        assert_eq!(log[1].author, "Mac bbbbbbbb");
        assert_eq!(log[1].subject, "local bbbbbbbb");
        assert_eq!(log[0].subject, "resolve f.md");

        let capped = fx
            .repo
            .path_log("refs/heads/main", Path::new("f.md"), 2)
            .unwrap();
        assert_eq!(
            capped.iter().map(|e| e.commit.clone()).collect::<Vec<_>>(),
            vec![c4.clone(), c3]
        );
        let at_c4 = fx.repo.path_log(&c4, Path::new("f.md"), 200).unwrap();
        assert_eq!(at_c4.len(), 4);
    }

    #[test]
    fn path_log_keeps_a_peer_deletion_merged_in_but_not_the_merge() {
        let fx = fixture();
        fx.track(&["f.md", "g.md"]);
        stage_file(&fx, "f.md", b"one");
        let c1 = commit_at(&fx, ID_A, "local aaaaaaaa", 1_000);
        let s = &fx.repo.staging;
        pinned_git(s, 1_500, ID_B, &["checkout", "-q", "-b", "peer"]);
        unstage_file(&fx, "f.md");
        let del = commit_at(&fx, ID_B, "local bbbbbbbb", 2_000);
        pinned_git(s, 2_500, ID_A, &["checkout", "-q", "main"]);
        stage_file(&fx, "g.md", b"g");
        commit_at(&fx, ID_A, "local aaaaaaaa", 3_000);
        pinned_git(s, 4_000, ID_A, &["merge", "-q", "--no-edit", "peer"]);
        let merge = fx.repo.git.rev("HEAD").unwrap();
        assert!(!s.join("f.md").exists(), "the merge deleted f.md");

        let log = fx
            .repo
            .path_log("refs/heads/main", Path::new("f.md"), 200)
            .unwrap();
        assert_eq!(
            summary(&log),
            vec![
                (del, 2_000, None),
                (c1.clone(), 1_000, Some((blob_at(&fx, &c1, "f.md"), false))),
            ]
        );
        assert!(log.iter().all(|e| e.commit != merge));
        assert_eq!(log[0].device_id.as_deref(), Some(ID_B));
    }

    /// A peer deleted and restored `f.md` to the same bytes, so the merge is
    /// treesame to our side for it; default history simplification would
    /// hide both of the peer's events.
    #[test]
    fn path_log_keeps_peer_events_a_treesame_merge_would_hide() {
        let fx = fixture();
        fx.track(&["f.md", "g.md"]);
        stage_file(&fx, "f.md", b"one");
        let c1 = commit_at(&fx, ID_A, "local aaaaaaaa", 1_000);
        let s = &fx.repo.staging;
        pinned_git(s, 1_500, ID_B, &["checkout", "-q", "-b", "peer"]);
        unstage_file(&fx, "f.md");
        let del = commit_at(&fx, ID_B, "local bbbbbbbb", 2_000);
        stage_file(&fx, "f.md", b"one");
        let back = commit_at(&fx, ID_B, "local bbbbbbbb", 2_500);
        pinned_git(s, 2_600, ID_A, &["checkout", "-q", "main"]);
        stage_file(&fx, "g.md", b"g");
        commit_at(&fx, ID_A, "local aaaaaaaa", 3_000);
        pinned_git(s, 4_000, ID_A, &["merge", "-q", "--no-edit", "peer"]);

        let log = fx
            .repo
            .path_log("refs/heads/main", Path::new("f.md"), 200)
            .unwrap();
        let blob = blob_at(&fx, &c1, "f.md");
        assert_eq!(
            summary(&log),
            vec![
                (back, 2_500, Some((blob.clone(), false))),
                (del, 2_000, None),
                (c1, 1_000, Some((blob, false))),
            ]
        );
    }

    #[test]
    fn path_log_drops_synthetic_baselines() {
        let fx = fixture();
        fx.track(&["f.md"]);
        stage_file(&fx, "f.md", b"one");
        let c1 = commit_at(&fx, ID_A, "local aaaaaaaa", 1_000);
        unstage_file(&fx, "f.md");
        commit_at(&fx, ID_A, "reconcile baseline", 2_000);
        stage_file(&fx, "f.md", b"two");
        commit_at(&fx, ID_A, "empty baseline", 3_000);
        stage_file(&fx, "f.md", b"three");
        commit_at(&fx, ID_A, "merged", 4_000);

        let log = fx
            .repo
            .path_log("refs/heads/main", Path::new("f.md"), 200)
            .unwrap();
        assert_eq!(
            summary(&log),
            vec![(c1.clone(), 1_000, Some((blob_at(&fx, &c1, "f.md"), false)))]
        );
    }

    #[cfg(unix)]
    #[test]
    fn path_log_reads_the_executable_bit() {
        let fx = fixture();
        fx.track(&["run.sh"]);
        stage_file(&fx, "run.sh", b"#!/bin/sh\n");
        let c1 = commit_at(&fx, ID_A, "local aaaaaaaa", 1_000);
        let p = fx.repo.staging.join("run.sh");
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        let c2 = commit_at(&fx, ID_A, "local aaaaaaaa", 2_000);

        let log = fx
            .repo
            .path_log("refs/heads/main", Path::new("run.sh"), 200)
            .unwrap();
        let blob = blob_at(&fx, &c1, "run.sh");
        assert_eq!(
            summary(&log),
            vec![
                (c2, 2_000, Some((blob.clone(), true))),
                (c1, 1_000, Some((blob, false))),
            ]
        );
    }

    #[test]
    fn path_log_refuses_an_unsafe_rev_or_path() {
        let fx = fixture();
        stage_file(&fx, "f.md", b"one");
        commit_at(&fx, ID_A, "local aaaaaaaa", 1_000);
        for rev in ["--all", "HEAD", "refs/heads/../main", "main"] {
            assert!(
                fx.repo.path_log(rev, Path::new("f.md"), 200).is_err(),
                "{rev}"
            );
        }
        for rel in ["../f.md", "/f.md", ""] {
            assert!(
                fx.repo
                    .path_log("refs/heads/main", Path::new(rel), 200)
                    .is_err(),
                "{rel}"
            );
        }
    }

    #[test]
    fn deleted_paths_lists_tracked_deletions_absent_from_main_newest_first() {
        let fx = fixture();
        fx.track(&["a.md", "b.md", "again.md", "twice.md"]);
        for rel in ["a.md", "b.md", "again.md", "twice.md", "untracked.md"] {
            stage_file(&fx, rel, rel.as_bytes());
        }
        commit_at(&fx, ID_A, "local aaaaaaaa", 1_000);
        unstage_file(&fx, "twice.md");
        commit_at(&fx, ID_A, "local aaaaaaaa", 1_500);
        stage_file(&fx, "twice.md", b"back");
        commit_at(&fx, ID_A, "local aaaaaaaa", 1_600);
        unstage_file(&fx, "a.md");
        let del_a = commit_at(&fx, ID_A, "local aaaaaaaa", 2_000);
        unstage_file(&fx, "again.md");
        commit_at(&fx, ID_A, "local aaaaaaaa", 2_200);
        unstage_file(&fx, "twice.md");
        let del_twice = commit_at(&fx, ID_B, "local bbbbbbbb", 2_600);
        unstage_file(&fx, "b.md");
        let del_b = commit_at(&fx, ID_B, "local bbbbbbbb", 3_000);
        stage_file(&fx, "again.md", b"again");
        commit_at(&fx, ID_A, "local aaaaaaaa", 3_500);
        unstage_file(&fx, "untracked.md");
        commit_at(&fx, ID_A, "local aaaaaaaa", 4_000);

        let got = fx.repo.deleted_paths(500).unwrap();
        let summary: Vec<(PathBuf, EventSummary)> = got
            .iter()
            .map(|(p, e)| (p.clone(), (e.commit.clone(), e.time, e.blob.clone())))
            .collect();
        assert_eq!(
            summary,
            vec![
                (PathBuf::from("b.md"), (del_b.clone(), 3_000, None)),
                (PathBuf::from("twice.md"), (del_twice, 2_600, None)),
                (PathBuf::from("a.md"), (del_a, 2_000, None)),
            ]
        );
        assert_eq!(got[0].1.device_id.as_deref(), Some(ID_B));

        let capped = fx.repo.deleted_paths(1).unwrap();
        assert_eq!(capped.len(), 1);
        assert_eq!(capped[0].0, PathBuf::from("b.md"));
        assert_eq!(capped[0].1.commit, del_b);
    }

    /// An ignore pattern drops a tracked file from staging while its live
    /// copy stays: that file is not deleted, so it is not listed.
    #[test]
    fn deleted_paths_skips_an_ignore_driven_deletion_whose_live_file_stays() {
        let fx = fixture();
        fx.write("CLAUDE.md", b"one\n");
        fx.write("notes/a.md", b"note\n");
        fx.write("gone.md", b"gone\n");
        assert!(fx.commit());

        fs::write(
            fx.repo.staging.join(project::PROJECT_IGNORE_FILE),
            "notes/a.md\n",
        )
        .unwrap();
        fs::remove_file(fx.root.path().join("gone.md")).unwrap();
        assert!(fx.commit());
        assert!(fx.root.path().join("notes/a.md").exists());

        let got: Vec<PathBuf> = fx
            .repo
            .deleted_paths(500)
            .unwrap()
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(got, vec![PathBuf::from("gone.md")]);
    }

    #[test]
    fn deleted_paths_is_empty_without_main() {
        let fx = fixture();
        assert!(fx.repo.deleted_paths(500).unwrap().is_empty());
    }
}
