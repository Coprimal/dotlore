//! Copying a tracked root into and out of its staging worktree.
//!
//! This is the only place that moves bytes between a live tracked root and its
//! staging git worktree, and the only one that writes into a live root at all
//! (a user restore from the trash included). Two rules shape everything here:
//! nothing git-private (`.git`, `.dotloreignore`, `*.conflict-*`) ever reaches
//! the root, and a root file is only overwritten when its current bytes and
//! mode are exactly what the caller expected them to be.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Context, Result};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::crypt::{self, IdentityHandle, Recipient};
use crate::nofollow::{
    held_open, in_use, is_unsafe_open, list_dir, listing_replace_hook, open_chain, open_child,
    open_dir_nofollow, open_root_dir, read_dir_fd, replace_hook,
};
#[cfg(test)]
use crate::nofollow::{with_listing_hook, with_replace_hook};
use crate::project::{
    EntryList, Limits, SensitiveMatcher, Sensitivity, NEVER_FLOOR, NEVER_REINCLUDE,
};
use crate::repo::HeldEntry;

/// What happened to one logical entry between two staging commits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Status {
    Added,
    Modified,
    Deleted,
}

/// The content of one file as far as dotlore cares: bytes plus the only mode
/// bit git records.
///
/// `executable` comes from [`exec_bit`]: `Some` on unix, `None` on Windows,
/// which has no exec bit. `None` is not "not executable": nothing sets a
/// mode on the way out, and git keeps the index mode on the way in.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct FileState {
    pub bytes: Vec<u8>,
    pub executable: Option<bool>,
}

/// Expected current root content per logical relative path; `None` means the
/// path is expected to be absent.
pub type Snapshot = HashMap<PathBuf, Option<FileState>>;

/// Result of one root → staging pass. Paths are relative to the root.
#[derive(Debug, Default)]
pub struct MirrorReport {
    pub changed: bool,
    pub skipped_symlinks: Vec<PathBuf>,
    /// Regular files over `Limits.max_file_bytes`. They are opaque: not
    /// copied, and not pruned from staging.
    pub skipped_too_large: Vec<(PathBuf, u64)>,
    /// Wanted files macOS evicted to an iCloud placeholder `.<name>.icloud`.
    /// Opaque like too-large files: staging keeps its copy, never prunes it.
    pub evicted: Vec<PathBuf>,
    /// Files whose staged envelope this Mac cannot open (locked, or sealed
    /// to another key) and the codec cache does not know: the live file
    /// cannot be compared with it, so the staged envelope is kept as is,
    /// never resealed. Not an error, and not a held-ledger entry: nothing
    /// incoming waits to be applied, and the next pass that can compare
    /// captures the live file (an edit made meanwhile included).
    pub locked: Vec<PathBuf>,
    /// Windows: wanted files and folders another program holds open
    /// without sharing them (or refuses to let this app read). Opaque like
    /// evicted files: not read, not pruned from staging, retried by the next
    /// pass. Always empty elsewhere.
    pub in_use: Vec<PathBuf>,
}

/// Keeps `NEVER_FLOOR` files out of capture, and sensitive files a project
/// `!` line re-included past the never-list.
pub struct ReincludeGuard {
    never: Gitignore,
    builtin: Gitignore,
    floor: Gitignore,
    sensitive: Arc<SensitiveMatcher>,
}

impl ReincludeGuard {
    /// `never_text` is the never-list alone, without the project list.
    pub fn new(
        root: &Path,
        never_text: &str,
        sensitive: impl Into<Arc<SensitiveMatcher>>,
    ) -> Result<Self> {
        Ok(ReincludeGuard {
            never: build_ignore(root, never_text)?,
            builtin: build_ignore(root, &NEVER_REINCLUDE.join("\n"))?,
            floor: build_floor(root)?,
            sensitive: sensitive.into(),
        })
    }

    /// True when `NEVER_FLOOR` matches `rel`, whatever the never-list says,
    /// or when the never-list ignores `rel` (or a parent) and `rel` is in
    /// `NEVER_REINCLUDE` or Secret-sensitive. Only files the effective ignore
    /// text let through reach this, so a never-list match here means a `!`
    /// line re-included it.
    pub fn blocks(&self, rel: &Path) -> bool {
        if self
            .floor
            .matched_path_or_any_parents(rel, false)
            .is_ignore()
        {
            return true;
        }
        self.never
            .matched_path_or_any_parents(rel, false)
            .is_ignore()
            && (self
                .builtin
                .matched_path_or_any_parents(rel, false)
                .is_ignore()
                || self.sensitive.classify(rel) == Some(Sensitivity::Secret))
    }
}

/// The stat of one file that the stat cache compares. `ctime` is the field
/// that matters: the kernel moves it on every write, chmod and `touch -r`,
/// and nothing in user space can set it back (Windows' `ChangeTime` alike).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct StatKey {
    dev: u64,
    ino: u64,
    /// The high half of Windows' 128-bit file id.
    #[cfg(windows)]
    ino_hi: u64,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
    mode: u32,
}

impl StatKey {
    #[cfg(unix)]
    fn of(md: &fs::Metadata) -> StatKey {
        StatKey {
            dev: md.dev(),
            ino: md.ino(),
            size: md.size(),
            mtime_ns: ns(md.mtime(), md.mtime_nsec()),
            ctime_ns: ns(md.ctime(), md.ctime_nsec()),
            mode: md.mode(),
        }
    }

    /// The key of `f`, an open no-follow handle whose `fstat` is `md`.
    #[cfg(unix)]
    fn of_open(_f: &File, md: &fs::Metadata) -> Option<StatKey> {
        Some(StatKey::of(md))
    }

    /// The key of the regular file at `path` itself, never a link's target;
    /// `None` for anything else or a failed `lstat`.
    #[cfg(unix)]
    fn at(path: &Path) -> Option<StatKey> {
        fs::symlink_metadata(path)
            .ok()
            .filter(|md| md.is_file())
            .map(|md| StatKey::of(&md))
    }

    /// The key of the staging file `dst`, whose `lstat` is `md`.
    #[cfg(unix)]
    fn of_staged(_dst: &Path, md: &fs::Metadata) -> Option<StatKey> {
        Some(StatKey::of(md))
    }

    /// Windows: read from the handle. `dev` is the volume serial, `ino` and
    /// `ino_hi` the two halves of the 128-bit file id, `ctime_ns` the
    /// `ChangeTime` (moved by every write, never by `SetFileTime`), `mode`
    /// the attributes.
    #[cfg(windows)]
    fn of_stat(s: crate::nofollow::HandleStat) -> StatKey {
        StatKey {
            dev: s.volume,
            ino: s.id as u64,
            ino_hi: (s.id >> 64) as u64,
            size: s.size,
            mtime_ns: s.mtime_ns,
            ctime_ns: s.ctime_ns,
            mode: s.attributes,
        }
    }

    /// No key for a reparse point or a volume without file ids or change
    /// times (FAT, exFAT): the cache records nothing and every compare
    /// reads the bytes.
    #[cfg(windows)]
    fn of_open(f: &File, _md: &fs::Metadata) -> Option<StatKey> {
        crate::nofollow::handle_stat(f).ok().map(StatKey::of_stat)
    }

    #[cfg(windows)]
    fn at(path: &Path) -> Option<StatKey> {
        crate::nofollow::path_stat(path)
            .ok()
            .filter(|s| !s.directory)
            .map(StatKey::of_stat)
    }

    /// Opened again by path: `md` carries no change time or file id.
    #[cfg(windows)]
    fn of_staged(dst: &Path, _md: &fs::Metadata) -> Option<StatKey> {
        StatKey::at(dst)
    }

    /// Both times at or before `cutoff_ns`, so a later write cannot share
    /// this key's timestamp tick.
    fn settled(&self, cutoff_ns: i128) -> bool {
        self.mtime_ns <= cutoff_ns && self.ctime_ns <= cutoff_ns
    }
}

#[cfg(unix)]
fn ns(secs: i64, nsec: i64) -> i128 {
    i128::from(secs) * 1_000_000_000 + i128::from(nsec)
}

/// Keys newer than this, at the start of a pass, are not recorded: it covers
/// timestamp ticks up to FAT's 2 s, so a second write in the tick of the
/// first cannot leave the key unchanged.
const RACY_WINDOW: Duration = Duration::from_secs(2);

/// Per-root memory of file pairs [`root_to_staging_cached`] found identical:
/// rel → (live key, staging key), both taken before the bytes were compared.
/// Only a byte compare that finds them equal records a pair; a copy records
/// nothing, so the next settled pass compares and records it. When the
/// walk's live key and a staging `lstat` still match, neither file is opened
/// or read. In memory only; any doubt is a miss and a byte compare, exactly
/// as [`root_to_staging`] does.
#[derive(Debug, Default)]
pub struct StatCache {
    entries: HashMap<PathBuf, (StatKey, StatKey)>,
    /// Only keys [`StatKey::settled`] at this are recorded. 0 records nothing.
    cutoff_ns: i128,
}

// --- codec ----------------------------------------------------------------

/// Seals Secret files on their way into staging and opens envelopes on their
/// way out to the live root. Encrypt by pattern (or sticky), decrypt by
/// content: a path is sealed when the local matcher calls it Secret or its
/// staged blob already is an envelope; an envelope is recognised by its
/// magic, never by the matcher. Cheap to clone: clones share the cache.
#[derive(Clone)]
pub struct Codec {
    /// Who new envelopes are sealed to. `None` (encryption off in this
    /// epoch) never seals, but still opens envelopes it meets.
    pub recipient: Option<Recipient>,
    /// The unlocked identity; `None` inside means locked.
    pub identity: IdentityHandle,
    /// The user's sensitive patterns.
    pub matcher: Arc<SensitiveMatcher>,
    /// The plaintext-hash cache `<staging>/.git/dotlore-codec.json`.
    cache: Arc<Mutex<PlainCache>>,
}

/// An envelope this Mac cannot open: no identity is loaded, or the envelope
/// is sealed to another key. Nothing was written to a live file for these
/// paths and no envelope was re-sealed. Returned through `anyhow`; find it
/// with `downcast_ref::<Locked>()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locked {
    pub paths: Vec<PathBuf>,
}

impl std::fmt::Display for Locked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<_> = self
            .paths
            .iter()
            .map(|p| crate::portable::git_rel(p))
            .collect();
        write!(
            f,
            "encrypted files wait for the password (locked, or sealed to another key): {}",
            names.join(", ")
        )
    }
}

impl std::error::Error for Locked {}

/// rel → (sha-256 of the plaintext, sha-256 of the staged blob), lowercase
/// hex. Local and unsynced. An entry only counts while its staged hash
/// equals the hash of the staged bytes at hand, so one entry serves the
/// staging worktree and a transaction worktree alike, and a lost or stale
/// entry only costs an open (or, while locked, a [`Locked`] apply or a
/// [`MirrorReport::locked`] capture).
struct PlainCache {
    path: PathBuf,
    /// `None` until first used.
    entries: Option<BTreeMap<String, CacheEntry>>,
    dirty: bool,
}

#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
struct CacheEntry {
    plain: String,
    staged: String,
}

#[derive(Default, Serialize, Deserialize)]
struct CacheFile {
    entries: BTreeMap<String, CacheEntry>,
}

/// The cache file inside the main staging repo's git dir.
const CODEC_CACHE: &str = "dotlore-codec.json";

impl PlainCache {
    fn entries(&mut self) -> &mut BTreeMap<String, CacheEntry> {
        let path = &self.path;
        self.entries.get_or_insert_with(|| {
            // A missing or unreadable cache is an empty one.
            fs::read(path)
                .ok()
                .and_then(|b| serde_json::from_slice::<CacheFile>(&b).ok())
                .unwrap_or_default()
                .entries
        })
    }

    fn save(&mut self) -> Result<()> {
        let Some(entries) = self.entries.as_ref().filter(|_| self.dirty) else {
            return Ok(());
        };
        let bytes = serde_json::to_vec(&CacheFile {
            entries: entries.clone(),
        })?;
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, bytes)
            .and_then(|()| fs::rename(&tmp, &self.path))
            .with_context(|| format!("writing {}", self.path.display()))?;
        self.dirty = false;
        Ok(())
    }
}

/// Lowercase hex SHA-256: the hash format of the codec cache, and of the
/// held ledger's hold-time live hash (`repo::HeldEntry::live`).
pub(crate) fn sha_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn cache_key(rel: &Path) -> String {
    rel.to_string_lossy().into_owned()
}

impl Codec {
    /// A codec for the staging repo at `staging` (the main staging
    /// worktree, whose `.git` is a directory: never a transaction worktree).
    pub fn new(
        recipient: Option<Recipient>,
        identity: IdentityHandle,
        matcher: impl Into<Arc<SensitiveMatcher>>,
        staging: &Path,
    ) -> Codec {
        Codec {
            recipient,
            identity,
            matcher: matcher.into(),
            cache: Arc::new(Mutex::new(PlainCache {
                path: staging.join(".git").join(CODEC_CACHE),
                entries: None,
                dirty: false,
            })),
        }
    }

    fn with_cache<T>(&self, f: impl FnOnce(&mut PlainCache) -> T) -> T {
        f(&mut self.cache.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// The plaintext hash the cache holds for `rel` while its staged blob
    /// hashes to `staged`.
    fn cached_plain(&self, rel: &Path, staged: &str) -> Option<String> {
        self.with_cache(|c| {
            c.entries()
                .get(&cache_key(rel))
                .filter(|e| e.staged == staged)
                .map(|e| e.plain.clone())
        })
    }

    fn remember(&self, rel: &Path, plain: String, staged: String) {
        self.with_cache(|c| {
            let entry = CacheEntry { plain, staged };
            if c.entries().insert(cache_key(rel), entry.clone()) != Some(entry) {
                c.dirty = true;
            }
        })
    }

    pub(crate) fn forget(&self, rel: &Path) {
        self.with_cache(|c| {
            if c.entries().remove(&cache_key(rel)).is_some() {
                c.dirty = true;
            }
        })
    }

    fn save_cache(&self) -> Result<()> {
        self.with_cache(PlainCache::save)
    }

    /// The plaintext hash (see [`sha_hex`]) of the staged blob `staged` of
    /// `rel`: its own hash when it is not an envelope, else the cache's
    /// entry when it is for this blob, else the hash of what opening it
    /// gives. `None` when it would have to open it and cannot (locked or
    /// another key). Never records anything: the cache holds one entry per
    /// path, and an old blob's pair must not evict the current one.
    pub(crate) fn plain_hash(&self, rel: &Path, staged: &[u8]) -> Result<Option<String>> {
        if !crypt::is_envelope(staged) {
            return Ok(Some(sha_hex(staged)));
        }
        if let Some(plain) = self.cached_plain(rel, &sha_hex(staged)) {
            return Ok(Some(plain));
        }
        Ok(self.open(rel, staged)?.map(|p| sha_hex(&p)))
    }

    /// Record that the staged blob `staged` of `rel` holds `plain`, and save
    /// the cache.
    pub(crate) fn remember_pair(&self, rel: &Path, plain: &[u8], staged: &[u8]) -> Result<()> {
        self.remember(rel, sha_hex(plain), sha_hex(staged));
        self.save_cache()
    }

    /// Secret by the local matcher, by `rel` itself or, for a "Keep both"
    /// copy `<stem>.restored[.N]<ext>`, by the source it was restored from.
    pub fn is_secret(&self, rel: &Path) -> bool {
        let secret = |p: &Path| self.matcher.classify(p) == Some(Sensitivity::Secret);
        secret(rel) || restored_sources(rel).iter().any(|p| secret(p))
    }

    /// Whether new bytes for `rel` are sealed because of its class alone.
    fn seals(&self, rel: &Path) -> bool {
        self.recipient.is_some() && self.is_secret(rel)
    }

    /// Seal `plain` for `rel` and remember the pair. Needs only the
    /// recipient, never the identity.
    pub fn seal(&self, rel: &Path, recipient: &Recipient, plain: &[u8]) -> Result<Vec<u8>> {
        let sealed =
            crypt::seal(recipient, plain).map_err(|e| anyhow!("sealing {}: {e}", rel.display()))?;
        self.remember(rel, sha_hex(plain), sha_hex(&sealed));
        Ok(sealed)
    }

    /// Open `envelope`. `None` when no identity is loaded or the envelope
    /// names another key (wrong key = locked); a damaged envelope with this
    /// key's fingerprint is an error.
    pub fn open(&self, rel: &Path, envelope: &[u8]) -> Result<Option<Vec<u8>>> {
        let identity = self.identity.read().unwrap_or_else(|e| e.into_inner());
        let Some(identity) = identity.as_ref() else {
            return Ok(None);
        };
        let Some(fp) = crypt::envelope_fingerprint(envelope) else {
            bail!("{} holds a malformed envelope", rel.display());
        };
        if fp != crypt::fingerprint(&identity.recipient()) {
            return Ok(None);
        }
        crypt::open(identity, envelope)
            .map(Some)
            .map_err(|e| anyhow!("opening {}: {e}", rel.display()))
    }

    /// Whether the staged envelope `staged` holds `live`'s plaintext: from
    /// the cache when it knows this blob, else by opening it (and filling
    /// the cache). `None` when it would have to open it and cannot.
    fn holds_plain(&self, rel: &Path, staged: &[u8], live: &[u8]) -> Result<Option<bool>> {
        let staged_hash = sha_hex(staged);
        if let Some(plain) = self.cached_plain(rel, &staged_hash) {
            return Ok(Some(plain == sha_hex(live)));
        }
        let Some(plain) = self.open(rel, staged)? else {
            return Ok(None);
        };
        self.remember(rel, sha_hex(&plain), staged_hash);
        Ok(Some(plain == live))
    }

    /// The plaintext of `state` for a live write: as is unless it is an
    /// envelope, which is opened, or refused with [`Locked`].
    fn open_state<'a>(&self, rel: &Path, state: &'a FileState) -> Result<Cow<'a, FileState>> {
        if !crypt::is_envelope(&state.bytes) {
            return Ok(Cow::Borrowed(state));
        }
        match self.open(rel, &state.bytes)? {
            Some(bytes) => Ok(Cow::Owned(FileState {
                bytes,
                executable: state.executable,
            })),
            None => Err(locked(rel)),
        }
    }
}

fn locked(rel: &Path) -> anyhow::Error {
    Locked {
        paths: vec![rel.to_path_buf()],
    }
    .into()
}

/// The rels a "Keep both" copy `<stem>.restored[.N]<ext>` may have been
/// restored from (see [`write_restored_sibling`]). `x.restored.1` is either
/// copy 1 of `x` or the first copy of `x.1`, so both are returned.
fn restored_sources(rel: &Path) -> Vec<PathBuf> {
    let Some(name) = rel.file_name().and_then(OsStr::to_str) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (at, _) in name.match_indices(".restored") {
        let (stem, rest) = (&name[..at], &name[at + ".restored".len()..]);
        if stem.is_empty() {
            continue;
        }
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        let ext = |s: &str| !s.is_empty() && !s.contains('.');
        let mut add = |source: String| out.push(rel.with_file_name(source));
        match rest.strip_prefix('.') {
            None if rest.is_empty() => add(stem.to_string()),
            None => {}
            Some(tail) => match tail.split_once('.') {
                None if digits(tail) => {
                    add(stem.to_string());
                    add(format!("{stem}.{tail}"));
                }
                None if ext(tail) => add(format!("{stem}.{tail}")),
                None => {}
                Some((n, e)) if digits(n) && ext(e) => add(format!("{stem}.{e}")),
                Some(_) => {}
            },
        }
    }
    out
}

/// Copy a tracked root into its staging worktree, scoped by `entries` and
/// filtered by `ignore_text` (gitignore syntax; the caller reads
/// `<staging>/.dotloreignore` or passes a default). Files `guard` blocks are
/// left out like ignored ones, so staging drops any copy it already has.
/// Byte- and mode-identical files are left untouched, so a quiet root reports
/// `changed == false`.
pub fn root_to_staging(
    root: &Path,
    staging: &Path,
    entries: &EntryList,
    ignore_text: &str,
    limits: Limits,
    guard: Option<&ReincludeGuard>,
) -> Result<MirrorReport> {
    root_to_staging_codec(
        root,
        staging,
        entries,
        ignore_text,
        limits,
        guard,
        None,
        &BTreeMap::new(),
    )
}

/// [`root_to_staging`] through `codec` (see [`Codec`]) and the held ledger
/// `held` (see `Repo::held`): Secret or sticky files are staged as
/// envelopes, an unchanged plaintext keeps its staged envelope, and staged
/// plaintext of a Secret path is resealed once, opaque paths included. A
/// staged envelope it would have to open while locked is left alone and
/// listed in [`MirrorReport::locked`], never an error.
///
/// A held path (an entry not yet superseded) is never compared with its
/// staged blob, the incoming version this Mac has not applied: it is left
/// alone, neither copied nor removed, while its live file hashes
/// ([`sha_hex`]) to the entry's hold-time hash, or stays absent when it was
/// absent then. A live file that changed since is an edit and is staged
/// (sealed when the codec has a recipient) without opening the staged blob;
/// the commit then marks the entry superseded. `None` and an empty `held` are exactly
/// [`root_to_staging`].
pub fn root_to_staging_codec(
    root: &Path,
    staging: &Path,
    entries: &EntryList,
    ignore_text: &str,
    limits: Limits,
    guard: Option<&ReincludeGuard>,
    codec: Option<&Codec>,
    held: &BTreeMap<PathBuf, HeldEntry>,
) -> Result<MirrorReport> {
    mirror_root(
        root,
        staging,
        entries,
        ignore_text,
        limits,
        guard,
        None,
        codec,
        held,
    )
}

/// [`root_to_staging`] that skips reading a file pair whose live and staging
/// stat keys both equal the ones `cache` recorded for it. What it writes is
/// the same: a miss runs the uncached compare and copy.
pub fn root_to_staging_cached(
    root: &Path,
    staging: &Path,
    entries: &EntryList,
    ignore_text: &str,
    limits: Limits,
    guard: Option<&ReincludeGuard>,
    cache: &mut StatCache,
) -> Result<MirrorReport> {
    root_to_staging_codec_cached(
        root,
        staging,
        entries,
        ignore_text,
        limits,
        guard,
        cache,
        None,
        &BTreeMap::new(),
    )
}

/// [`root_to_staging_codec`] with the stat cache of
/// [`root_to_staging_cached`]. A stat-cache hit on a Secret path whose
/// staged blob is still plaintext is ignored, so the reseal is not skipped,
/// and a held path is never served from it.
pub fn root_to_staging_codec_cached(
    root: &Path,
    staging: &Path,
    entries: &EntryList,
    ignore_text: &str,
    limits: Limits,
    guard: Option<&ReincludeGuard>,
    cache: &mut StatCache,
    codec: Option<&Codec>,
    held: &BTreeMap<PathBuf, HeldEntry>,
) -> Result<MirrorReport> {
    // A clock before 1970 or 2 s after it records nothing.
    cache.cutoff_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| d.checked_sub(RACY_WINDOW))
        .map_or(0, |d| d.as_nanos() as i128);
    mirror_root(
        root,
        staging,
        entries,
        ignore_text,
        limits,
        guard,
        Some(cache),
        codec,
        held,
    )
}

fn mirror_root(
    root: &Path,
    staging: &Path,
    entries: &EntryList,
    ignore_text: &str,
    limits: Limits,
    guard: Option<&ReincludeGuard>,
    mut cache: Option<&mut StatCache>,
    codec: Option<&Codec>,
    held: &BTreeMap<PathBuf, HeldEntry>,
) -> Result<MirrorReport> {
    let md = fs::symlink_metadata(root)
        .with_context(|| format!("tracked root {} is unreadable", root.display()))?;
    if md.file_type().is_symlink() {
        bail!("tracked root {} is a symlink", root.display());
    }
    if !md.is_dir() {
        bail!("tracked root {} is not a directory", root.display());
    }

    // Rel paths of regular files the include-list wants copied into staging,
    // with the walk's size and no-follow stat key.
    let mut want: HashMap<PathBuf, (u64, Option<StatKey>)> = HashMap::new();
    // Paths the walk could not look inside (symlinks, undecodable names). We
    // know nothing about what the root holds there, so staging keeps whatever
    // it has at or under them: deleting it would publish a deletion of data
    // another device legitimately owns.
    let mut opaque: HashSet<PathBuf> = HashSet::new();
    let mut report = MirrorReport::default();

    let ignore = build_ignore(root, ignore_text)?;
    walk(
        root,
        None,
        Path::new(""),
        entries,
        &ignore,
        limits,
        &mut want,
        &mut opaque,
        &mut report,
    )?;
    want.retain(|rel, _| !guard.is_some_and(|g| g.blocks(rel)));
    // An evicted file is opaque: staging keeps its copy. A guarded one is
    // not wanted at all, so staging drops it as it would the live file.
    report
        .evicted
        .retain(|rel| !guard.is_some_and(|g| g.blocks(rel)));
    opaque.extend(report.evicted.iter().cloned());

    // Held paths not yet superseded, with their hold-time live hash. A
    // superseded entry's edit is already captured: it mirrors as usual.
    let holds: HashMap<&Path, &HeldEntry> = held
        .iter()
        .filter(|(_, e)| !e.superseded)
        .map(|(rel, e)| (rel.as_path(), e))
        .collect();

    fs::create_dir_all(staging)?;
    // A held path whose live file was absent when it was held and still is
    // (a new Mac that lacks the file) keeps its staged blob: removing it
    // would publish a deletion of the incoming version. So does one whose
    // live file is still there in another letter case: a peer renamed it that
    // way, and the rename waits with the hold.
    let fold = |rel: &Path| crate::portable::git_rel(rel).to_lowercase();
    let folded: HashSet<String> = if holds.is_empty() {
        HashSet::new()
    } else {
        want.keys()
            .chain(&report.evicted)
            .map(|rel| fold(rel))
            .collect()
    };
    let keep: HashSet<&Path> = want
        .keys()
        .map(PathBuf::as_path)
        .chain(
            holds
                .iter()
                .filter(|(rel, e)| e.live.is_none() || folded.contains(&fold(rel)))
                .map(|(rel, _)| *rel),
        )
        .collect();
    report.changed = delete_stale(staging, Path::new(""), &keep, &opaque, entries)?;
    let mut locked = Vec::new();
    for (rel, &(_, walked)) in &want {
        // `delete_stale` ran above with `keep` built from `want`, which holds
        // `rel`, so a skipped entry keeps whatever staging already has.
        let dst = staging.join(rel);
        let held = holds.contains_key(rel.as_path());
        // A full stat-cache hit opens, reads and writes nothing: skip it
        // before the guard below, which costs an `lstat` per component.
        if !held
            && cache.as_deref().is_some_and(|c| {
                stat_hit(c, rel, &dst, walked, codec.is_some_and(|k| k.seals(rel)))
            })
        {
            continue;
        }
        // A symlinked parent a peer's tree checked out in staging would
        // redirect the write or delete below outside staging: never follow
        // it. A symlink at the leaf is removed, not followed, and replaced.
        if symlink_on_path(staging, dst.parent().unwrap_or(staging)) {
            eprintln!(
                "dotlore: not capturing {}: a symlink is on its staging path",
                rel.display()
            );
            report.skipped_symlinks.push(rel.clone());
            continue;
        }
        let copied = match (holds.get(rel.as_path()), codec, cache.as_deref_mut()) {
            (Some(hold), codec, cache) => {
                if let Some(cache) = cache {
                    cache.entries.remove(rel);
                }
                copy_held(root, rel, &dst, hold, codec)
            }
            (None, Some(codec), cache) => {
                copy_if_changed_codec(root, rel, &dst, walked, cache, codec, &mut locked)
            }
            (None, None, Some(cache)) => {
                copy_if_changed_cached(root, rel, &dst, walked, Some(cache))
            }
            (None, None, None) => copy_if_changed(root, rel, &dst),
        };
        let copied = match copied {
            // Windows: taken (or locked) by another program since the walk;
            // staging keeps its copy until the next pass.
            Err(e) if in_use(&*e, true) => {
                report.in_use.push(rel.clone());
                continue;
            }
            other => other?,
        };
        match copied {
            Some(changed) => report.changed |= changed,
            None => report.skipped_symlinks.push(rel.clone()),
        }
    }
    // Files that left the list or the root: a recreated one must miss.
    if let Some(cache) = cache {
        cache.entries.retain(|rel, _| want.contains_key(rel));
    }
    if let Some(codec) = codec {
        // Opaque paths are never read from the root, but their staged
        // plaintext of a Secret path is resealed all the same.
        if codec.recipient.is_some() {
            for rel in &opaque {
                report.changed |= reseal_staged(staging, rel, entries, codec, &holds)?;
            }
        }
        codec.save_cache()?;
    }
    locked.sort();
    report.locked = locked;
    Ok(report)
}

/// Seal, in place, every staged plaintext file at or under the opaque `rel`
/// that `codec` classes Secret, held paths (`holds`) excepted: their staged
/// blob is the incoming version. Never follows a symlink, never touches a
/// staging-private name. Returns whether anything was sealed.
fn reseal_staged(
    staging: &Path,
    rel: &Path,
    entries: &EntryList,
    codec: &Codec,
    holds: &HashMap<&Path, &HeldEntry>,
) -> Result<bool> {
    let Some(recipient) = codec.recipient.as_ref() else {
        return Ok(false);
    };
    if protected(rel) || holds.contains_key(rel) {
        return Ok(false);
    }
    let path = staging.join(rel);
    // A symlinked parent would redirect the seal outside staging.
    if symlink_on_path(staging, &path) {
        eprintln!(
            "dotlore: not resealing {}: a symlink is on its staging path",
            rel.display()
        );
        return Ok(false);
    }
    let Ok(md) = fs::symlink_metadata(&path) else {
        return Ok(false);
    };
    if md.is_dir() {
        let mut changed = false;
        for entry in fs::read_dir(&path).with_context(|| format!("reading {}", path.display()))? {
            changed |= reseal_staged(
                staging,
                &rel.join(entry?.file_name()),
                entries,
                codec,
                holds,
            )?;
        }
        return Ok(changed);
    }
    if !md.is_file() || !entries.contains_rel(rel) || !codec.is_secret(rel) {
        return Ok(false);
    }
    let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    if crypt::is_envelope(&bytes) {
        return Ok(false);
    }
    let sealed = codec.seal(rel, recipient, &bytes)?;
    fs::write(&path, sealed).with_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

/// Apply staging changes back to the live root.
///
/// `snap` holds the expected current root state per logical path; any entry
/// whose real state differs is left alone and returned, as is any path that is
/// (or sits under) a symlink and any whose staging source is missing or not a
/// regular file. A missing expectation is an error: every write must be
/// justified by one.
///
/// Every live file this deletes or overwrites is first copied to
/// `<trash>/<rel>`, or `<trash>-N/<rel>` when that is taken (see
/// [`keep_in_trash`]), and a failed copy aborts before the live file is
/// touched: a sync never destroys the only local copy of a file.
pub fn apply_to_root(
    staging: &Path,
    root: &Path,
    changes: &[(Status, PathBuf)],
    snap: &Snapshot,
    trash: &Path,
) -> Result<Vec<PathBuf>> {
    apply_to_root_codec(staging, root, changes, snap, trash, None)
}

/// [`apply_to_root`] through `codec`: a staged envelope is opened and its
/// plaintext written, and the codec cache learns the pair (saved before the
/// live write). One this Mac cannot open fails the call with [`Locked`]
/// before anything for that path is kept in the trash or written. `snap`
/// holds plaintext expectations. `None` is exactly [`apply_to_root`].
pub fn apply_to_root_codec(
    staging: &Path,
    root: &Path,
    changes: &[(Status, PathBuf)],
    snap: &Snapshot,
    trash: &Path,
    codec: Option<&Codec>,
) -> Result<Vec<PathBuf>> {
    let mut skipped = Vec::new();
    for (status, rel) in changes {
        if !plain_rel(rel) {
            bail!("unsafe path in change set: {}", rel.display());
        }
        if protected(rel) {
            continue;
        }
        let target = root.join(rel);

        if symlink_on_path(root, &target) {
            skipped.push(rel.clone());
            continue;
        }
        let expected = snap
            .get(rel)
            .ok_or_else(|| anyhow!("no apply expectation for {}", rel.display()))?;
        let current = match current_state(&target) {
            Ok(Some(state)) => state,
            // A directory where a file belongs, or a file where a parent
            // directory belongs: never ours to replace. Windows: or a file
            // another program holds open without sharing it, retried next
            // cycle.
            Ok(None) => {
                skipped.push(rel.clone());
                continue;
            }
            Err(e) if in_use(&*e, false) => {
                skipped.push(rel.clone());
                continue;
            }
            Err(e) => return Err(e),
        };

        // Evicted by macOS: its bytes are still in iCloud, so neither a
        // write beside the placeholder nor a delete is ours to make yet.
        if current.is_none() && evicted_at(&target) {
            skipped.push(rel.clone());
            continue;
        }
        if &current != expected {
            skipped.push(rel.clone());
            continue;
        }
        // Windows: a live file another program holds open without sharing
        // delete cannot be replaced or removed. Skipped before its trash
        // copy, so retries never pile up copies; retried next cycle.
        if current.is_some() && held_open(&target) {
            skipped.push(rel.clone());
            continue;
        }

        match status {
            Status::Added | Status::Modified => {
                let src = staging.join(rel);
                // A staging entry that is missing or not a regular file (git
                // stores symlinks as ordinary blobs) is drift like any other:
                // skipped and reported, never an abort that would leave the
                // root half-applied and re-fail on every retry.
                match fs::symlink_metadata(&src) {
                    Ok(md) if md.file_type().is_file() => {
                        let plain = match codec {
                            Some(codec) => Some(open_staged(codec, rel, &src)?),
                            None => None,
                        };
                        if let Some(old) = &current {
                            keep_in_trash(trash, rel, old)?;
                        }
                        let written = match plain {
                            Some(bytes) => write_atomic_bytes(&bytes, exec_of(&md), &target),
                            None => write_atomic(&src, &target),
                        };
                        match written {
                            Ok(()) => {}
                            // Windows: taken by another program after the
                            // probe above (the rename over it is refused).
                            Err(e) if in_use(&*e, true) && held_open(&target) => {
                                skipped.push(rel.clone())
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    _ => skipped.push(rel.clone()),
                }
            }
            Status::Deleted => {
                if let Some(old) = &current {
                    keep_in_trash(trash, rel, old)?;
                }
                match fs::remove_file(&target) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) if in_use(&e, true) && held_open(&target) => skipped.push(rel.clone()),
                    Err(e) => {
                        return Err(e).with_context(|| format!("removing {}", target.display()))
                    }
                }
            }
        }
    }
    Ok(skipped)
}

/// The bytes to write live for the staged regular file `src`: as is, or the
/// plaintext of an envelope, whose pair the codec cache learns and saves
/// first. An envelope this Mac cannot open is a [`Locked`] error.
fn open_staged(codec: &Codec, rel: &Path, src: &Path) -> Result<Vec<u8>> {
    let staged = fs::read(src).with_context(|| format!("reading {}", src.display()))?;
    if !crypt::is_envelope(&staged) {
        return Ok(staged);
    }
    let plain = codec.open(rel, &staged)?.ok_or_else(|| locked(rel))?;
    codec.remember(rel, sha_hex(&plain), sha_hex(&staged));
    codec.save_cache()?;
    Ok(plain)
}

/// Copy the live bytes about to be deleted or overwritten to `<trash>/<rel>`.
///
/// The bytes are the ones the expectation check just read, so the copy is
/// exactly what the apply displaces. An existing copy is never replaced: a
/// taken name goes to the next sibling pass folder, `<trash>-1/<rel>`,
/// `<trash>-2/<rel>`, ..., so every copy keeps its exact rel. Copies are
/// private (0600, or 0700 when executable), since roots hold secrets.
pub(crate) fn keep_in_trash(trash: &Path, rel: &Path, old: &FileState) -> Result<()> {
    let mode = Some(if old.executable == Some(true) {
        0o700
    } else {
        0o600
    });
    let mut n = 0u32;
    loop {
        let pass = if n == 0 {
            trash.to_path_buf()
        } else {
            let mut name = trash.file_name().unwrap_or_default().to_os_string();
            name.push(format!("-{n}"));
            trash.with_file_name(name)
        };
        let path = pass.join(rel);
        let dir = path.parent().unwrap_or(&pass);
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        match create_mode(fs::OpenOptions::new().write(true).create_new(true), mode).open(&path) {
            Ok(mut f) => {
                f.write_all(&old.bytes)
                    .and_then(|()| f.sync_all())
                    .with_context(|| format!("writing {}", path.display()))?;
                return Ok(());
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => n += 1,
            Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
        }
    }
}

/// What [`restore_to_root`] does when a different live file is in the way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnExisting {
    /// Write nothing and report [`Restored::Exists`], so the user can choose.
    Ask,
    /// Keep the live file in the trash first, then overwrite it.
    Replace,
    /// Leave the live file alone and write a `.restored` sibling.
    KeepBoth,
}

/// The outcome of one [`restore_to_root`].
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Restored {
    /// The rel actually written, relative to the root.
    Written(PathBuf),
    /// The live file already holds these bytes and exec bit.
    Same,
    /// A different live file exists and `on_existing` was `Ask`.
    Exists,
    /// A protected name, a symlink on the path, or a target that is not ours.
    Skipped,
}

/// Restore one trash copy `src` into the live root at `rel`, on the user's
/// request: reads `src`, which must be a regular file so a symlink planted in
/// the trash is never read through, and hands its bytes and exec bit to
/// [`restore_state_to_root`]. Trash copies are 0600/0700, so only their exec
/// bit carries over: a new file gets the same 0644/0755 a sync-created one
/// would.
#[cfg(test)]
pub(crate) fn restore_to_root(
    root: &Path,
    rel: &Path,
    src: &Path,
    displaced: &Path,
    on_existing: OnExisting,
) -> Result<Restored> {
    restore_to_root_codec(root, rel, src, displaced, on_existing, None)
}

/// [`restore_to_root`] that opens an envelope source through `codec` (see
/// [`restore_state_to_root_codec`]).
pub(crate) fn restore_to_root_codec(
    root: &Path,
    rel: &Path,
    src: &Path,
    displaced: &Path,
    on_existing: OnExisting,
    codec: Option<&Codec>,
) -> Result<Restored> {
    let state = read_restore_source(src)?;
    restore_state_to_root_codec(root, rel, &state, displaced, on_existing, codec)
}

/// Restore `state` into the live root at `rel`, on the user's request.
///
/// Together with [`restore_to_root`] this is the only write into a live root
/// that is not a sync apply, so it keeps every guard [`apply_to_root`] has:
/// an unsafe `rel` is an error, a staging-private name is never written (it
/// would be mirrored on towards the cloud), and a symlink on the path, a
/// directory, or an unstatable target is skipped rather than written through.
///
/// A live file holding the same bytes is left alone. A different one is
/// never lost: `Ask` writes nothing, `Replace` first keeps it in `displaced`
/// (see [`keep_in_trash`]; a failed copy aborts before the live file is
/// touched), and `KeepBoth` writes a new `.restored` sibling instead.
#[cfg(test)]
pub(crate) fn restore_state_to_root(
    root: &Path,
    rel: &Path,
    state: &FileState,
    displaced: &Path,
    on_existing: OnExisting,
) -> Result<Restored> {
    restore_state_to_root_codec(root, rel, state, displaced, on_existing, None)
}

/// [`restore_state_to_root`] of the plaintext of `state`: an envelope is
/// opened through `codec` before any check or write, and one this Mac
/// cannot open is a [`Locked`] error with nothing written. The codec cache
/// is not touched: the restored bytes are not the staged blob.
pub(crate) fn restore_state_to_root_codec(
    root: &Path,
    rel: &Path,
    state: &FileState,
    displaced: &Path,
    on_existing: OnExisting,
    codec: Option<&Codec>,
) -> Result<Restored> {
    let state = open_restore_state(codec, rel, state)?;
    let state = state.as_ref();
    let current = match restore_check_state(root, rel, state)? {
        Check::Done(out) => return Ok(out),
        Check::Missing => {
            write_atomic_bytes(&state.bytes, state.executable, &root.join(rel))?;
            return Ok(Restored::Written(rel.to_path_buf()));
        }
        Check::Differs { current } => current,
    };
    match on_existing {
        OnExisting::Ask => Ok(Restored::Exists),
        OnExisting::Replace => {
            keep_in_trash(displaced, rel, &current)?;
            write_atomic_bytes(&state.bytes, state.executable, &root.join(rel))?;
            Ok(Restored::Written(rel.to_path_buf()))
        }
        OnExisting::KeepBoth => write_restored_sibling(root, rel, state, false),
    }
}

/// What [`restore_to_root_codec`] with `OnExisting::Ask` would return,
/// writing nothing: `Written(rel)` here means "would be written". Lets a
/// batch restore find every `Exists` before it writes a single file. An
/// envelope source is compared as its plaintext (see
/// [`restore_state_to_root_codec`]).
pub(crate) fn restore_preview_codec(
    root: &Path,
    rel: &Path,
    src: &Path,
    codec: Option<&Codec>,
) -> Result<Restored> {
    let state = read_restore_source(src)?;
    let state = open_restore_state(codec, rel, &state)?;
    Ok(match restore_check_state(root, rel, state.as_ref())? {
        Check::Done(out) => out,
        Check::Missing => Restored::Written(rel.to_path_buf()),
        Check::Differs { .. } => Restored::Exists,
    })
}

/// Where a restore stands before anything is written.
enum Check {
    /// Nothing to write: `Skipped` or `Same`.
    Done(Restored),
    /// No live file at `rel`.
    Missing,
    /// A live file with other bytes or exec bit.
    Differs { current: FileState },
}

/// The bytes and exec bit of a restore source, which must be a regular file.
fn read_restore_source(src: &Path) -> Result<FileState> {
    let md = fs::symlink_metadata(src).with_context(|| format!("reading {}", src.display()))?;
    if !md.file_type().is_file() {
        bail!("{} is not a regular file", src.display());
    }
    Ok(FileState {
        bytes: fs::read(src).with_context(|| format!("reading {}", src.display()))?,
        executable: exec_of(&md),
    })
}

/// `state` as a restore writes it: opened through `codec` when it is an
/// envelope; as is otherwise (the live writers refuse an envelope).
fn open_restore_state<'a>(
    codec: Option<&Codec>,
    rel: &Path,
    state: &'a FileState,
) -> Result<Cow<'a, FileState>> {
    match codec {
        Some(codec) => codec.open_state(rel, state),
        None => Ok(Cow::Borrowed(state)),
    }
}

/// Every guard of [`restore_state_to_root`], none of its writes.
fn restore_check_state(root: &Path, rel: &Path, state: &FileState) -> Result<Check> {
    if !plain_rel(rel) {
        bail!("unsafe restore path: {}", rel.display());
    }
    if protected(rel) {
        return Ok(Check::Done(Restored::Skipped));
    }
    let target = root.join(rel);
    if symlink_on_path(root, &target) {
        return Ok(Check::Done(Restored::Skipped));
    }
    Ok(match current_state(&target)? {
        None => Check::Done(Restored::Skipped),
        Some(None) => Check::Missing,
        Some(Some(current)) if current == *state => Check::Done(Restored::Same),
        Some(Some(current)) => Check::Differs { current },
    })
}

/// Write `state` to a new `<stem>.restored.<ext>`, `<stem>.restored.1.<ext>`,
/// ... next to `rel`, never touching `rel` itself. `create_new` (`O_EXCL`)
/// treats any existing name, a planted symlink included, as taken. Refuses
/// envelope bytes, like [`write_atomic_bytes`]. With `reuse` a name that
/// already holds `state` is the answer, so a retry writes nothing new.
pub(crate) fn write_restored_sibling(
    root: &Path,
    rel: &Path,
    state: &FileState,
    reuse: bool,
) -> Result<Restored> {
    refuse_envelope(&state.bytes, &root.join(rel))?;
    let name = Path::new(rel.file_name().unwrap_or_default());
    let stem = name.file_stem().unwrap_or_default().to_string_lossy();
    let ext = name
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let mode = mode_like(&root.join(rel), state.executable);
    let mut n = 0u32;
    loop {
        let num = if n == 0 {
            String::new()
        } else {
            format!(".{n}")
        };
        let sibling = rel.with_file_name(format!("{stem}.restored{num}{ext}"));
        // Every numbered name shares the stem and extension, so a protected
        // first candidate means they all are.
        if protected(&sibling) {
            return Ok(Restored::Skipped);
        }
        let path = root.join(&sibling);
        if symlink_on_path(root, path.parent().unwrap_or(root)) {
            return Ok(Restored::Skipped);
        }
        let mut f = match create_mode(fs::OpenOptions::new().write(true).create_new(true), mode)
            .open(&path)
        {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                if reuse && current_state(&path)?.flatten().as_ref() == Some(state) {
                    return Ok(Restored::Written(sibling));
                }
                n += 1;
                continue;
            }
            Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
        };
        // `mode` was masked by the umask at open; `fchmod` on the handle.
        let res = set_file_mode(&f, mode)
            .and_then(|()| f.write_all(&state.bytes))
            .and_then(|()| f.sync_all());
        if let Err(e) = res {
            drop(f);
            let _ = fs::remove_file(&path);
            return Err(e).with_context(|| format!("writing {}", path.display()));
        }
        return Ok(Restored::Written(sibling));
    }
}

/// A NUL byte in the first 8000 bytes, the same heuristic git uses.
pub fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|&b| b == 0)
}

// --- root -> staging ------------------------------------------------------

/// `NEVER_FLOOR`, matched case-insensitively: APFS is, so `/AUTH.json` is
/// the same file as `/auth.json`. User lists keep git's case-sensitive rule.
fn build_floor(root: &Path) -> Result<Gitignore> {
    let mut b = GitignoreBuilder::new(root);
    b.case_insensitive(true)?;
    for line in NEVER_FLOOR {
        b.add_line(None, line)?;
    }
    Ok(b.build()?)
}

pub(crate) fn build_ignore(root: &Path, ignore_text: &str) -> Result<Gitignore> {
    let mut b = GitignoreBuilder::new(root);
    for line in ignore_text.lines() {
        b.add_line(None, line)?;
    }
    Ok(b.build()?)
}

/// Walk the directory `rel`, opened from the open `parent` directory (from
/// the root when `None`). Each entry is opened from its already-open parent
/// with `O_NOFOLLOW` rather than from the root, so only the directory fds of
/// the current path are held. `want` maps each wanted file to the size and
/// stat key its no-follow `fstat` gave (no key when it was looked up again
/// from the root).
fn walk(
    root: &Path,
    parent: Option<&File>,
    rel: &Path,
    entries: &EntryList,
    ignore: &Gitignore,
    limits: Limits,
    want: &mut HashMap<PathBuf, (u64, Option<StatKey>)>,
    opaque: &mut HashSet<PathBuf>,
    report: &mut MirrorReport,
) -> Result<()> {
    // Missing tracked directories are ordinary deletions; a missing or
    // unsafe root has nothing to list and nothing to mark.
    let (dir, names) = match list_at(root, parent, rel) {
        // Off unix `mirror_root` found the root through Win32, which drops a
        // trailing dot or space (`<root>.` reaches `<root>`), while the walk
        // opens each name exactly: a root it cannot find was never listed,
        // and reading it as empty would make the pass delete all of staging.
        #[cfg(not(unix))]
        Ok(None) if rel.as_os_str().is_empty() => bail!(
            "tracked root {} cannot be opened by its exact name",
            root.display()
        ),
        Ok(None) => return Ok(()),
        // Windows: a folder another program has (see `MirrorReport::in_use`).
        Err(e) if !rel.as_os_str().is_empty() && in_use(&*e, true) => {
            opaque.insert(rel.to_path_buf());
            report.in_use.push(rel.to_path_buf());
            return Ok(());
        }
        Err(e) => return Err(e),
        Ok(Some(Err(()))) => {
            // Off unix the root is opened as a no-follow chain from its
            // volume's root, so a link (junction, symlink, mount point) or a
            // file on the root's own path makes it unsafe here although
            // `mirror_root`'s `symlink_metadata` followed it to a directory.
            // Nothing listed would make the pass delete all of staging;
            // abort it instead.
            #[cfg(not(unix))]
            if rel.as_os_str().is_empty() {
                bail!(
                    "tracked root {} cannot be opened safely (a link, a file or an \
                     unverified reparse point on its path)",
                    root.display()
                );
            }
            if !rel.as_os_str().is_empty() {
                mark_opaque(rel, opaque, report);
            }
            return Ok(());
        }
        Ok(Some(Ok(listed))) => listed,
    };
    // A placeholder is staging-private and skipped below; the file it stands
    // for is not in the listing at all.
    for raw in &names {
        if let Some(stub) = raw.to_str() {
            if let Some(inner) = crate::project::icloud_placeholder(stub) {
                let stub = rel.join(stub);
                note_evicted(root, &dir, &stub, &rel.join(inner), entries, ignore, report)?;
            }
        }
    }
    for raw in names {
        let name = match raw.into_string() {
            Ok(n) => n,
            Err(raw) => {
                opaque.insert(rel.join(raw));
                continue;
            }
        };
        if protected_name(&name) || name == ".DS_Store" {
            continue;
        }
        let child = rel.join(&name);
        let (node, key) = match inspect_at(root, &dir, &child) {
            Ok(found) => found,
            // Windows: a file another program has (see `MirrorReport::in_use`).
            // Only a path the walk would read counts: an ignored or
            // unlisted one (a session lock file) is skipped as before.
            Err(e) if in_use(&*e, true) => {
                let as_file = entries.contains_rel(&child)
                    && !ignore
                        .matched_path_or_any_parents(&child, false)
                        .is_ignore();
                let as_dir = (entries.contains_rel(&child)
                    || entries.has_tracked_descendant(&child))
                    && !ignore.matched_path_or_any_parents(&child, true).is_ignore();
                if as_file || as_dir {
                    opaque.insert(child.clone());
                    report.in_use.push(child);
                }
                continue;
            }
            Err(e) => return Err(e),
        };
        match node {
            Node::Missing => {}
            Node::Opaque => mark_opaque(&child, opaque, report),
            Node::File { len } => {
                if expects_dir(entries, &child) {
                    mark_opaque(&child, opaque, report);
                    continue;
                }
                if ignore
                    .matched_path_or_any_parents(&child, false)
                    .is_ignore()
                {
                    continue;
                }
                if skip_too_large(&child, len, limits, opaque, report) {
                    continue;
                }
                if entries.contains_rel(&child) {
                    want.insert(child, (len, key));
                }
            }
            Node::Dir => {
                if expects_file(entries, &child) {
                    mark_opaque(&child, opaque, report);
                    continue;
                }
                if ignore.matched_path_or_any_parents(&child, true).is_ignore() {
                    continue;
                }
                if entries.contains_rel(&child) || entries.has_tracked_descendant(&child) {
                    walk(
                        root,
                        Some(&dir),
                        &child,
                        entries,
                        ignore,
                        limits,
                        want,
                        opaque,
                        report,
                    )?;
                }
            }
        }
    }
    Ok(())
}

/// Record `rel`, whose iCloud placeholder `stub` sits in the open directory
/// `dir`, as evicted when it is absent and the walk would want it as a file.
/// Its bytes are still in iCloud: an absent file here is not a deletion.
/// Only a regular-file placeholder counts, as in [`evicted_at`]: a symlink
/// or a directory with that name is not one.
fn note_evicted(
    root: &Path,
    dir: &File,
    stub: &Path,
    rel: &Path,
    entries: &EntryList,
    ignore: &Gitignore,
    report: &mut MirrorReport,
) -> Result<()> {
    let name = rel.file_name().unwrap_or_default().to_string_lossy();
    if protected_name(&name)
        || name == ".DS_Store"
        || !entries.contains_rel(rel)
        || expects_dir(entries, rel)
        || ignore.matched_path_or_any_parents(rel, false).is_ignore()
        || !matches!(inspect_at(root, dir, stub)?.0, Node::File { .. })
    {
        return Ok(());
    }
    if matches!(inspect_at(root, dir, rel)?.0, Node::Missing) {
        report.evicted.push(rel.to_path_buf());
    }
    Ok(())
}

fn mark_opaque(rel: &Path, opaque: &mut HashSet<PathBuf>, report: &mut MirrorReport) {
    opaque.insert(rel.to_path_buf());
    report.skipped_symlinks.push(rel.to_path_buf());
}

/// Live include-list files with sizes, using the same walk and `guard` as
/// `root_to_staging`. `too_large` is true when the file exceeds
/// `limits.max_file_bytes` and was therefore not copied into staging.
pub(crate) fn list_live(
    root: &Path,
    entries: &EntryList,
    ignore_text: &str,
    limits: Limits,
    guard: Option<&ReincludeGuard>,
) -> Result<Vec<(PathBuf, u64, bool)>> {
    let mut want: HashMap<PathBuf, (u64, Option<StatKey>)> = HashMap::new();
    let mut opaque: HashSet<PathBuf> = HashSet::new();
    let mut report = MirrorReport::default();
    let ignore = build_ignore(root, ignore_text)?;
    walk(
        root,
        None,
        Path::new(""),
        entries,
        &ignore,
        limits,
        &mut want,
        &mut opaque,
        &mut report,
    )?;
    want.retain(|rel, _| !guard.is_some_and(|g| g.blocks(rel)));
    // Sizes are the walk's own no-follow `fstat`s: no second pass.
    let mut out: Vec<_> = want
        .into_iter()
        .map(|(rel, (len, _))| (rel, len, false))
        .collect();
    for (rel, len) in report.skipped_too_large {
        if entries.contains_rel(&rel) && !guard.is_some_and(|g| g.blocks(&rel)) {
            out.push((rel, len, true));
        }
    }
    Ok(out)
}

/// Strict `>`: a file exactly at the limit still syncs. Opaque so a later
/// growth does not publish a deletion of whatever staging already holds.
fn skip_too_large(
    rel: &Path,
    len: u64,
    limits: Limits,
    opaque: &mut HashSet<PathBuf>,
    report: &mut MirrorReport,
) -> bool {
    if len > limits.max_file_bytes {
        opaque.insert(rel.to_path_buf());
        report.skipped_too_large.push((rel.to_path_buf(), len));
        true
    } else {
        false
    }
}

/// Directory include-list keys cover any child; a file key does not.
fn expects_dir(entries: &EntryList, rel: &Path) -> bool {
    entries.is_explicit(rel) && entries.contains_rel(&rel.join("_"))
}

fn expects_file(entries: &EntryList, rel: &Path) -> bool {
    entries.is_explicit(rel) && !entries.contains_rel(&rel.join("_"))
}

/// Remove staging files that the root no longer has, pruning directories left
/// empty. Returns whether anything was removed.
///
/// `opaque` holds root paths the walk refused to look inside; staging keeps
/// everything at or under them, recursion included.
fn delete_stale(
    staging: &Path,
    rel: &Path,
    keep: &HashSet<&Path>,
    opaque: &HashSet<PathBuf>,
    entries: &EntryList,
) -> Result<bool> {
    if under_opaque(rel, opaque) {
        return Ok(false);
    }
    let dir = staging.join(rel);
    if symlink_on_path(staging, &dir) {
        eprintln!(
            "dotlore: not pruning {}: a symlink is on its staging path",
            dir.display()
        );
        return Ok(false);
    }
    let mut changed = false;
    for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let name = match entry.file_name().into_string() {
            Ok(n) => n,
            Err(_) => continue,
        };
        if protected_name(&name) {
            continue;
        }
        let child = rel.join(&name);
        if under_opaque(&child, opaque) {
            continue;
        }
        let path = entry.path();
        if fs::symlink_metadata(&path)?.is_dir() {
            if entries.contains_rel(&child) || entries.has_tracked_descendant(&child) {
                changed |= delete_stale(staging, &child, keep, opaque, entries)?;
                if fs::read_dir(&path)?.next().is_none() {
                    fs::remove_dir(&path)?;
                }
            }
        } else if name == ".DS_Store" {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            changed = true;
        } else if entries.contains_rel(&child) && !keep.contains(child.as_path()) {
            fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
            changed = true;
        }
    }
    Ok(changed)
}

fn under_opaque(rel: &Path, opaque: &HashSet<PathBuf>) -> bool {
    rel.ancestors()
        .any(|a| !a.as_os_str().is_empty() && opaque.contains(a))
}

/// `None` means the source was not a regular file when we got to it and was
/// left alone. `walk` filters symlinks out of `want`, but it stats the whole
/// tree before this loop runs: an entry swapped for a symlink inside that
/// window would otherwise be read through and its target's bytes published.
fn copy_if_changed(root: &Path, rel: &Path, dst: &Path) -> Result<Option<bool>> {
    copy_if_changed_cached(root, rel, dst, None, None)
}

/// [`copy_if_changed`] that skips both opens and reads on a full `cache`
/// hit: `walked`, the walk's no-follow `fstat` of the live file (opened from
/// its held parent fd under the root), equals the recorded live key, and an
/// `lstat` of `dst` equals the recorded staging key. A write to the file or
/// a swap of the file itself moves ino or ctime, so a later walk misses. A
/// swap of an ancestor leaves the key alone, but the next walk starts from
/// the root and goes opaque there. Either way a hit reads and writes
/// nothing, so a swap after the walk is harmless. A miss
/// drops the entry and runs the uncached compare and copy, which records the
/// pair only when the bytes already match. With no cache this is the plain
/// byte compare and copy.
fn copy_if_changed_cached(
    root: &Path,
    rel: &Path,
    dst: &Path,
    walked: Option<StatKey>,
    mut cache: Option<&mut StatCache>,
) -> Result<Option<bool>> {
    if let Some(cache) = cache.as_deref_mut() {
        if stat_hit(cache, rel, dst, walked, false) {
            return Ok(Some(false));
        }
        cache.entries.remove(rel);
    }
    // File bytes only ever come from this from-root, no-follow chain open,
    // never from the walk's handle or any other path; its `fstat`, taken
    // before the read, is the live key a compare records.
    let mut src = match open_chain(root, rel, false) {
        Ok(f) => f,
        Err(e) if in_use(&e, true) => return Err(e.into()),
        Err(_) => return Ok(None),
    };
    let md = src.metadata()?;
    if !md.is_file() {
        return Ok(None);
    }
    let live = StatKey::of_open(&src, &md);
    let executable = exec_of(&md);
    let mut bytes = Vec::new();
    src.read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", root.join(rel).display()))?;

    match fs::symlink_metadata(dst) {
        Ok(dmd) if dmd.is_file() => {
            // Keyed before the read, like `live`.
            let staged = cache.as_ref().and_then(|_| StatKey::of_staged(dst, &dmd));
            if exec_of(&dmd) == executable && fs::read(dst)? == bytes {
                record(cache, rel, live, staged);
                return Ok(Some(false));
            }
        }
        Ok(dmd) if dmd.is_dir() => fs::remove_dir_all(dst)?,
        Ok(_) => fs::remove_file(dst)?,
        Err(_) => {}
    }
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(dst, &bytes).with_context(|| format!("writing {}", dst.display()))?;
    set_staged_exec(dst, executable)?;
    Ok(Some(true))
}

/// A full `cache` hit for `rel`: `walked` equals the recorded live key and
/// an `lstat` of `dst` the recorded staging key. A path to be resealed
/// (`reseal`) hits only while its staged blob already is an envelope.
fn stat_hit(
    cache: &StatCache,
    rel: &Path,
    dst: &Path,
    walked: Option<StatKey>,
    reseal: bool,
) -> bool {
    let (Some(walked), Some(&(l, s))) = (walked, cache.entries.get(rel)) else {
        return false;
    };
    l == walked && StatKey::at(dst) == Some(s) && (!reseal || staged_is_envelope(dst))
}

/// [`copy_if_changed_cached`] through `codec`. Compared by plaintext: a
/// staged envelope holding the live bytes is kept (cache hit, or opened on a
/// miss); one this Mac cannot open is left alone and `rel` pushed to
/// `locked`. New bytes are sealed when `rel` is Secret or its staged blob was
/// an envelope (sticky), and a Secret path's staged plaintext is resealed
/// even when it equals the live file. A stat-cache hit is ignored for such a
/// path, so the reseal is never skipped. A path that is neither Secret nor
/// staged as an envelope compares and copies exactly as without a codec.
fn copy_if_changed_codec(
    root: &Path,
    rel: &Path,
    dst: &Path,
    walked: Option<StatKey>,
    mut cache: Option<&mut StatCache>,
    codec: &Codec,
    locked: &mut Vec<PathBuf>,
) -> Result<Option<bool>> {
    let reseal = codec.seals(rel);
    if let Some(cache) = cache.as_deref_mut() {
        if stat_hit(cache, rel, dst, walked, reseal) {
            return Ok(Some(false));
        }
        cache.entries.remove(rel);
    }
    // The same from-root, no-follow read as `copy_if_changed_cached`.
    let mut src = match open_chain(root, rel, false) {
        Ok(f) => f,
        Err(e) if in_use(&e, true) => return Err(e.into()),
        Err(_) => return Ok(None),
    };
    let md = src.metadata()?;
    if !md.is_file() {
        return Ok(None);
    }
    let live = StatKey::of_open(&src, &md);
    let executable = exec_of(&md);
    let mut bytes = Vec::new();
    src.read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", root.join(rel).display()))?;

    let mut sticky = false;
    match fs::symlink_metadata(dst) {
        Ok(dmd) if dmd.is_file() => {
            let same_mode = exec_of(&dmd) == executable;
            // Keyed before the read, like `live`.
            let staged_key = cache.as_ref().and_then(|_| StatKey::of_staged(dst, &dmd));
            let staged = fs::read(dst)?;
            if crypt::is_envelope(&staged) {
                sticky = true;
                match codec.holds_plain(rel, &staged, &bytes)? {
                    None => {
                        locked.push(rel.to_path_buf());
                        return Ok(Some(false));
                    }
                    Some(true) if same_mode => {
                        record(cache, rel, live, staged_key);
                        return Ok(Some(false));
                    }
                    // Only the exec bit moved: no new envelope for it.
                    Some(true) => {
                        set_staged_exec(dst, executable)?;
                        return Ok(Some(true));
                    }
                    Some(false) => {}
                }
            } else if same_mode && staged == bytes && !reseal {
                record(cache, rel, live, staged_key);
                return Ok(Some(false));
            }
        }
        Ok(dmd) if dmd.is_dir() => fs::remove_dir_all(dst)?,
        Ok(_) => fs::remove_file(dst)?,
        Err(_) => {}
    }
    let out = match codec.recipient.as_ref() {
        Some(recipient) if reseal || sticky => codec.seal(rel, recipient, &bytes)?,
        _ => {
            codec.forget(rel);
            bytes
        }
    };
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(dst, &out).with_context(|| format!("writing {}", dst.display()))?;
    set_staged_exec(dst, executable)?;
    Ok(Some(true))
}

/// A held path (see [`root_to_staging_codec`]): its staged blob is the
/// incoming version this Mac has not applied, so the live file is never
/// compared with it. While the live bytes hash to `hold.live`, the hash when
/// the path was held, nothing is read from or written to staging, and
/// neither is it for a file that was evicted to iCloud at hold time with no
/// known hash (`hold.evicted`): it comes back with its old bytes, which the
/// unlock pass compares with the previous plaintext. Otherwise the user edited the file: its bytes are staged, sealed when
/// `codec` has a recipient (a held path always involved an envelope, so it
/// is sticky), plain without one. Sealing needs only the recipient, so the
/// staged blob is never opened, locked or not; a staged envelope the codec
/// cache already maps to the live plaintext (this pass's own seal, seen
/// again before the commit) is kept. Same `None` contract as
/// [`copy_if_changed`].
fn copy_held(
    root: &Path,
    rel: &Path,
    dst: &Path,
    hold: &HeldEntry,
    codec: Option<&Codec>,
) -> Result<Option<bool>> {
    // The same from-root, no-follow read as `copy_if_changed_cached`.
    let mut src = match open_chain(root, rel, false) {
        Ok(f) => f,
        Err(e) if in_use(&e, true) => return Err(e.into()),
        Err(_) => return Ok(None),
    };
    let md = src.metadata()?;
    if !md.is_file() {
        return Ok(None);
    }
    let executable = exec_of(&md);
    let mut bytes = Vec::new();
    src.read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", root.join(rel).display()))?;
    let live_hash = sha_hex(&bytes);
    if hold.evicted || hold.live.as_deref() == Some(live_hash.as_str()) {
        return Ok(Some(false));
    }

    match fs::symlink_metadata(dst) {
        Ok(dmd) if dmd.is_file() => {
            if exec_of(&dmd) == executable {
                let staged = fs::read(dst)?;
                let same = if crypt::is_envelope(&staged) {
                    codec.and_then(|c| c.cached_plain(rel, &sha_hex(&staged))) == Some(live_hash)
                } else {
                    staged == bytes
                };
                if same {
                    return Ok(Some(false));
                }
            }
        }
        Ok(dmd) if dmd.is_dir() => fs::remove_dir_all(dst)?,
        Ok(_) => fs::remove_file(dst)?,
        Err(_) => {}
    }
    let out = match codec {
        Some(codec) => match codec.recipient.as_ref() {
            Some(recipient) => codec.seal(rel, recipient, &bytes)?,
            None => {
                codec.forget(rel);
                bytes
            }
        },
        None => bytes,
    };
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(dst, &out).with_context(|| format!("writing {}", dst.display()))?;
    set_staged_exec(dst, executable)?;
    Ok(Some(true))
}

/// Whether the regular file `path` starts with the envelope magic. Reads
/// only the magic's length.
fn staged_is_envelope(path: &Path) -> bool {
    let mut head = [0u8; crypt::MAGIC.len()];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok_and(|()| crypt::is_envelope(&head))
}

/// Remember that `rel`'s live file at `live` matched its staging copy at
/// `staged`, unless either key is missing or inside the racy window.
fn record(
    cache: Option<&mut StatCache>,
    rel: &Path,
    live: Option<StatKey>,
    staged: Option<StatKey>,
) {
    let (Some(cache), Some(live), Some(staged)) = (cache, live, staged) else {
        return;
    };
    if live.settled(cache.cutoff_ns) && staged.settled(cache.cutoff_ns) {
        cache.entries.insert(rel.to_path_buf(), (live, staged));
    }
}

#[derive(Debug)]
pub(crate) enum Node {
    Missing,
    Opaque,
    File { len: u64 },
    Dir,
}

/// Measured size of one entry. Over-limit files are excluded from `bytes`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TreeMeasure {
    pub bytes: u64,
    pub skipped_too_large: Vec<(PathBuf, u64)>,
}

/// Ignore-aware, no-follow size of `rel` (file or folder). Unsafe, ignored,
/// and over-`max_file_bytes` content is left out of `bytes`.
pub fn measure_tree(
    root: &Path,
    rel: &Path,
    ignore_text: &str,
    limits: Limits,
) -> Result<TreeMeasure> {
    let ignore = build_ignore(root, ignore_text)?;
    let mut out = TreeMeasure::default();
    measure_walk(root, rel, &ignore, limits, &mut out)?;
    Ok(out)
}

fn measure_walk(
    root: &Path,
    rel: &Path,
    ignore: &Gitignore,
    limits: Limits,
    out: &mut TreeMeasure,
) -> Result<()> {
    match inspect(root, rel)? {
        Node::Missing | Node::Opaque => Ok(()),
        Node::File { len } => {
            if rel.as_os_str().is_empty() {
                return Ok(());
            }
            if ignore.matched_path_or_any_parents(rel, false).is_ignore() {
                return Ok(());
            }
            if len > limits.max_file_bytes {
                out.skipped_too_large.push((rel.to_path_buf(), len));
                return Ok(());
            }
            out.bytes = out.bytes.saturating_add(len);
            Ok(())
        }
        Node::Dir => {
            if !rel.as_os_str().is_empty()
                && ignore.matched_path_or_any_parents(rel, true).is_ignore()
            {
                return Ok(());
            }
            let names = match list_dir(root, rel)? {
                None => return Ok(()),
                Some(Err(())) => return Ok(()),
                Some(Ok(names)) => names,
            };
            for raw in names {
                let name = match raw.into_string() {
                    Ok(n) => n,
                    Err(_) => continue,
                };
                if protected_name(&name) || name == ".DS_Store" {
                    continue;
                }
                measure_walk(root, &rel.join(&name), ignore, limits, out)?;
            }
            Ok(())
        }
    }
}

/// Inspect `rel` from `root` with no-follow semantics on every component.
/// The test seam fires before each component is opened so a replacement
/// cannot be missed by a preflight-only canonicalize.
pub(crate) fn inspect(root: &Path, rel: &Path) -> Result<Node> {
    if rel.as_os_str().is_empty() {
        return match open_root_dir(root) {
            Ok(f) => {
                let md = f.metadata()?;
                if md.is_dir() {
                    Ok(Node::Dir)
                } else {
                    Ok(Node::Opaque)
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Node::Missing),
            Err(e) if is_unsafe_open(&e) => Ok(Node::Opaque),
            Err(e) => Err(e).with_context(|| format!("inspecting {}", root.display())),
        };
    }
    match open_chain(root, rel, false) {
        Ok(f) => Ok(node_of(&f.metadata()?)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Node::Missing),
        Err(e) if is_unsafe_open(&e) => Ok(Node::Opaque),
        Err(e) => Err(e).with_context(|| format!("inspecting {}", root.join(rel).display())),
    }
}

/// [`inspect`] of `rel`, opened by its last name from `dir`, the open
/// no-follow fd of its parent, instead of from the root. A name gone from
/// `dir` is looked up again from the root exactly as [`inspect`] does: `dir`
/// may itself have been unlinked and its path taken by a symlink, which must
/// stay opaque rather than read as a deletion. The stat key is that of the
/// no-follow handle opened from `dir`; the from-root fallback gives none.
fn inspect_at(root: &Path, dir: &File, rel: &Path) -> Result<(Node, Option<StatKey>)> {
    let Some(name) = rel.file_name() else {
        return Ok((inspect(root, rel)?, None));
    };
    replace_hook(&root.join(rel));
    match open_child(dir, name, false) {
        Ok(f) => {
            let md = f.metadata()?;
            Ok((node_of(&md), StatKey::of_open(&f, &md)))
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok((inspect(root, rel)?, None)),
        Err(e) if is_unsafe_open(&e) => Ok((Node::Opaque, None)),
        Err(e) => Err(e).with_context(|| format!("inspecting {}", root.join(rel).display())),
    }
}

/// The kind of an entry from the `fstat` of its no-follow handle.
fn node_of(md: &fs::Metadata) -> Node {
    if md.is_dir() {
        Node::Dir
    } else if md.is_file() {
        Node::File { len: md.len() }
    } else {
        Node::Opaque
    }
}

/// [`list_dir`] of `rel`, opened by its last name from `parent`, the open
/// no-follow fd of its parent directory (from the root when `None`), and
/// returned with the listing so its children can be opened from it. A name
/// gone from `parent` is opened again from the root exactly as [`list_dir`]
/// does, so an unlinked parent whose path is now a symlink stays opaque.
fn list_at(
    root: &Path,
    parent: Option<&File>,
    rel: &Path,
) -> Result<Option<Result<(File, Vec<OsString>), ()>>> {
    let path = if rel.as_os_str().is_empty() {
        root.to_path_buf()
    } else {
        root.join(rel)
    };
    listing_replace_hook(&path);
    let opened = match (parent, rel.file_name()) {
        (Some(parent), Some(name)) => match open_child(parent, name, true) {
            Err(e) if e.kind() == ErrorKind::NotFound => open_dir_nofollow(root, rel),
            other => other,
        },
        _ => open_dir_nofollow(root, rel),
    };
    let dir = match opened {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) if is_unsafe_open(&e) => return Ok(Some(Err(()))),
        Err(e) => return Err(e).with_context(|| format!("opening {}", path.display())),
    };
    // `read_dir_fd` consumes its fd; the original stays open for the children.
    match dir.try_clone().and_then(read_dir_fd) {
        Ok(names) => Ok(Some(Ok((dir, names)))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) if is_unsafe_open(&e) => Ok(Some(Err(()))),
        Err(e) => Err(e).with_context(|| format!("listing {}", path.display())),
    }
}

// --- staging -> root ------------------------------------------------------

/// `None` means "the real state is not something we can own here" — a
/// directory where a file belongs, or a path we cannot even stat (`ENOTDIR`:
/// a regular file sits where a parent directory belongs). Both are drift, to
/// be skipped and reported, never a hard error that would abort a
/// half-finished apply and recur on every retry.
fn current_state(path: &Path) -> Result<Option<Option<FileState>>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == ErrorKind::NotFound && !blocked_ancestor(path) => Ok(Some(None)),
        Err(_) => Ok(None),
        Ok(md) if md.is_file() => Ok(Some(Some(FileState {
            bytes: fs::read(path)?,
            executable: exec_of(&md),
        }))),
        Ok(_) => Ok(None),
    }
}

/// Unix reports a file where a parent directory belongs as `ENOTDIR`, which
/// [`current_state`] already reads as drift.
#[cfg(not(windows))]
fn blocked_ancestor(_: &Path) -> bool {
    false
}

/// Windows reports a file where a parent directory belongs as not found
/// (`ERROR_PATH_NOT_FOUND`), so the nearest existing ancestor decides: not a
/// real directory (a file, or a symlink/junction, which std never calls a
/// directory) or not stat-able is drift, as `ENOTDIR` is on unix.
#[cfg(windows)]
fn blocked_ancestor(path: &Path) -> bool {
    for dir in path.ancestors().skip(1) {
        match fs::symlink_metadata(dir) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => return true,
            Ok(md) => return !md.is_dir(),
        }
    }
    false
}

/// True when an iCloud placeholder `.<name>.icloud` (a regular file) sits
/// beside `target`. The caller has already found `target` itself absent:
/// macOS evicted it, and its bytes are still in iCloud.
pub(crate) fn evicted_at(target: &Path) -> bool {
    let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
        return false;
    };
    let mut stub = OsString::from(".");
    stub.push(name);
    stub.push(".icloud");
    fs::symlink_metadata(dir.join(stub)).is_ok_and(|md| md.is_file())
}

/// True when `target`, the tracked root itself, or any directory between
/// them, is a symlink. The root is included on purpose: writing through a
/// symlinked root lands the bytes in whatever it points at.
pub(crate) fn symlink_on_path(root: &Path, target: &Path) -> bool {
    let mut at = Some(target);
    while let Some(p) = at {
        if !p.starts_with(root) {
            break;
        }
        if is_symlink(p) {
            return true;
        }
        at = p.parent();
    }
    false
}

fn is_symlink(p: &Path) -> bool {
    fs::symlink_metadata(p)
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
}

fn write_atomic(src: &Path, dst: &Path) -> Result<()> {
    let md = fs::symlink_metadata(src)
        .with_context(|| format!("staging file {} is missing", src.display()))?;
    // `fs::read` follows symlinks, and staging holds whatever another device
    // committed: a mode-120000 blob pointing at ~/.ssh/id_rsa would otherwise
    // be read through and republished as ordinary content. `apply_to_root`
    // already skips these; this is the guard nearest the `fs::read`.
    if !md.file_type().is_file() {
        bail!("staging file {} is not a regular file", src.display());
    }
    let bytes = fs::read(src)?;
    write_atomic_bytes(&bytes, exec_of(&md), dst)
}

/// Write `bytes` to `dst` atomically: a private temp file beside it, synced,
/// then renamed over it. An existing regular `dst` keeps its permissions;
/// only the exec bit follows `executable` (see [`mode_like`]). Bytes that
/// start with the envelope magic are refused before anything is created: a
/// ciphertext never lands in a live file.
fn write_atomic_bytes(bytes: &[u8], executable: Option<bool>, dst: &Path) -> Result<()> {
    refuse_envelope(bytes, dst)?;
    let mode = mode_like(dst, executable);

    let dir = dst
        .parent()
        .ok_or_else(|| anyhow!("no parent directory for {}", dst.display()))?;
    fs::create_dir_all(dir)?;
    let name = dst
        .file_name()
        .ok_or_else(|| anyhow!("bad target {}", dst.display()))?
        .to_string_lossy()
        .into_owned();
    let tmp = dir.join(format!(".{name}.{}.dotlore-tmp", std::process::id()));

    let res = (|| -> Result<()> {
        // `create_new` + `mode`: the temp file never exists at the default
        // 0644 holding secret bytes, and `O_EXCL` refuses to follow a symlink
        // pre-planted at the predictable pid-based temp path. A leftover from
        // a crashed run of the same pid is removed once, then retried.
        let mut opts = fs::OpenOptions::new();
        create_mode(opts.write(true).create_new(true), mode);
        let mut f = match opts.open(&tmp) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                fs::remove_file(&tmp)?;
                opts.open(&tmp)?
            }
            other => other?,
        };
        f.write_all(bytes)?;
        // `mode` was masked by the umask at open; restore it exactly. On the
        // open handle: `File::set_permissions` is `fchmod`, so it cannot be
        // redirected by swapping the predictable temp path for a symlink.
        set_file_mode(&f, mode)?;
        // Without this the rename can be durable while the bytes are not: a
        // crash would leave a truncated live file that the next mirror pass
        // reads as a user edit and publishes to every other device.
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, dst)?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.with_context(|| format!("writing {}", dst.display()))
}

/// The fail-closed guard of every live writer.
fn refuse_envelope(bytes: &[u8], dst: &Path) -> Result<()> {
    if crypt::is_envelope(bytes) {
        bail!("refusing to write encrypted bytes to {}", dst.display());
    }
    Ok(())
}

// --- shared ---------------------------------------------------------------

/// The exec bit as this OS records it: `Some(bit)` on unix; `None` on
/// Windows, which has no exec bit. Every exec bit of a [`FileState`], read
/// from a file or from a git tree mode (`mode == "100755"`), goes through
/// here, so on Windows the apply expectation and the live state agree, copy-in
/// never stages a mode change (`core.filemode=false` keeps the index mode)
/// and copy-out never sets one.
pub(crate) fn exec_bit(bit: bool) -> Option<bool> {
    cfg!(unix).then_some(bit)
}

/// The exec bit of the file `md` describes (see [`exec_bit`]).
#[cfg(unix)]
pub(crate) fn exec_of(md: &fs::Metadata) -> Option<bool> {
    exec_bit(md.permissions().mode() & 0o111 != 0)
}

/// The exec bit of the file `md` describes (see [`exec_bit`]).
#[cfg(not(unix))]
pub(crate) fn exec_of(_md: &fs::Metadata) -> Option<bool> {
    None
}

/// The mode for bytes written at or beside `template`; `None` sets none.
/// Only the executable bit is ours to set. An existing regular file keeps
/// its own permissions: settings.json holds API keys and is routinely 0600,
/// and a fixed 0644 would silently make it (or a copy next to it)
/// world-readable. An unknown bit leaves the template's bits as they are.
#[cfg(unix)]
fn mode_like(template: &Path, exec: Option<bool>) -> Option<u32> {
    Some(match fs::symlink_metadata(template) {
        Ok(md) if md.file_type().is_file() => {
            let cur = md.permissions().mode() & 0o777;
            match exec {
                Some(true) => cur | 0o111,
                Some(false) => cur & !0o111,
                None => cur,
            }
        }
        _ => mode_for(exec),
    })
}

/// No mode bits off unix: the default per-user ACLs apply.
#[cfg(not(unix))]
fn mode_like(_template: &Path, _exec: Option<bool>) -> Option<u32> {
    None
}

#[cfg(unix)]
fn mode_for(exec: Option<bool>) -> u32 {
    if exec == Some(true) {
        0o755
    } else {
        0o644
    }
}

#[cfg(unix)]
fn create_mode(opts: &mut fs::OpenOptions, mode: Option<u32>) -> &mut fs::OpenOptions {
    match mode {
        Some(mode) => opts.mode(mode),
        None => opts,
    }
}

#[cfg(not(unix))]
fn create_mode(opts: &mut fs::OpenOptions, _mode: Option<u32>) -> &mut fs::OpenOptions {
    opts
}

/// `fchmod` on the open handle.
#[cfg(unix)]
fn set_file_mode(f: &File, mode: Option<u32>) -> std::io::Result<()> {
    match mode {
        Some(mode) => f.set_permissions(fs::Permissions::from_mode(mode)),
        None => Ok(()),
    }
}

#[cfg(not(unix))]
fn set_file_mode(_f: &File, _mode: Option<u32>) -> std::io::Result<()> {
    Ok(())
}

/// A staging copy's mode: 0755 or 0644 by the exec bit; nothing when it is
/// unknown (Windows), where git keeps the index mode.
#[cfg(unix)]
fn set_staged_exec(path: &Path, exec: Option<bool>) -> std::io::Result<()> {
    match exec {
        Some(_) => fs::set_permissions(path, fs::Permissions::from_mode(mode_for(exec))),
        None => Ok(()),
    }
}

#[cfg(not(unix))]
fn set_staged_exec(_path: &Path, _exec: Option<bool>) -> std::io::Result<()> {
    Ok(())
}

/// Names that are staging-private and must never be mirrored either way.
/// `.dotlore-tmp` is included because a crash between `write_atomic`'s write
/// and its rename leaves a full copy of the file in the real root; mirroring
/// it would carry that copy on towards the shared cloud folder.
fn protected_name(name: &str) -> bool {
    crate::project::staging_private(name)
}

fn protected(rel: &Path) -> bool {
    rel.components()
        .any(|c| matches!(c, Component::Normal(n) if protected_name(&n.to_string_lossy())))
}

/// A relative path made only of plain names: no `..`, no root, no prefix.
fn plain_rel(rel: &Path) -> bool {
    !rel.as_os_str().is_empty() && rel.components().all(|c| matches!(c, Component::Normal(_)))
}

/// Test seam: record `rel` as an identical pair at both files' current stat
/// keys, whatever their bytes, as a stat key blind to an edit would.
#[cfg(test)]
impl StatCache {
    pub(crate) fn plant(&mut self, root: &Path, staging: &Path, rel: &Path) {
        let key = |p: PathBuf| StatKey::at(&p).unwrap();
        self.entries.insert(
            rel.to_path_buf(),
            (key(root.join(rel)), key(staging.join(rel))),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::symlink;
    use tempfile::TempDir;

    fn put(path: &Path, body: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    #[cfg(unix)]
    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// Every file under `dir`, relative and sorted.
    fn files(dir: &Path) -> Vec<String> {
        fn go(base: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if fs::symlink_metadata(&p).unwrap().is_dir() {
                    go(base, &p, out);
                } else {
                    let rel = p.strip_prefix(base).unwrap();
                    let parts: Vec<_> = rel.iter().map(|c| c.to_string_lossy()).collect();
                    out.push(parts.join("/"));
                }
            }
        }
        let mut out = Vec::new();
        go(dir, dir, &mut out);
        out.sort();
        out
    }

    fn dirs(td: &TempDir) -> (PathBuf, PathBuf) {
        let root = td.path().join("root");
        let staging = td.path().join("staging");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&staging).unwrap();
        (root, staging)
    }

    fn tracked(keys: &[&str]) -> EntryList {
        let mut file = crate::project::ProjectFile::default();
        for k in keys {
            file.entries.insert(
                (*k).to_string(),
                crate::project::EntryRecord {
                    gen: 1,
                    state: crate::project::State::Tracked,
                },
            );
        }
        file.tracked()
    }

    fn to_staging(root: &Path, staging: &Path, keys: &[&str], ignore: &str) -> MirrorReport {
        to_staging_with(root, staging, keys, ignore, Limits::default())
    }

    fn to_staging_with(
        root: &Path,
        staging: &Path,
        keys: &[&str],
        ignore: &str,
        limits: Limits,
    ) -> MirrorReport {
        root_to_staging(root, staging, &tracked(keys), ignore, limits, None).unwrap()
    }

    fn tiny_limits(max_file_bytes: u64) -> Limits {
        Limits {
            max_file_bytes,
            max_seed_folder_bytes: u64::MAX,
        }
    }

    #[test]
    fn home_claude_ignore_keeps_the_whitelist_only() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("agents/x.md"), "a");
        put(&root.join("settings.json"), "{}");
        put(&root.join("plugins/installed_plugins.json"), "{}");
        put(&root.join("projects/a.jsonl"), "{}");
        put(&root.join("plugins/marketplaces/m/README.md"), "m");
        put(&root.join("cache/x"), "c");

        let rep = to_staging(
            &root,
            &staging,
            &[
                "agents/",
                "settings.json",
                "plugins/",
                "projects/",
                "cache/",
            ],
            crate::project::DEFAULT_NEVER_IGNORE,
        );

        assert!(rep.changed);
        assert_eq!(
            files(&staging),
            vec![
                "agents/x.md".to_string(),
                "plugins/installed_plugins.json".to_string(),
                "plugins/marketplaces/m/README.md".to_string(),
                "settings.json".to_string(),
            ]
        );
    }

    #[test]
    fn nested_git_directory_is_pruned() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("sub/file.txt"), "hi");
        put(&root.join("sub/.git/HEAD"), "ref: refs/heads/main\n");
        put(&root.join("sub/.git/config"), "[core]\n");

        to_staging(&root, &staging, &["sub/"], "");

        assert_eq!(files(&staging), vec!["sub/file.txt".to_string()]);
    }

    #[test]
    fn second_unchanged_run_reports_no_change() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("a.md"), "one");
        put(&root.join("deep/b.md"), "two");

        assert!(to_staging(&root, &staging, &["a.md", "deep/"], "").changed);
        assert!(!to_staging(&root, &staging, &["a.md", "deep/"], "").changed);

        fs::remove_file(root.join("deep/b.md")).unwrap();
        assert!(to_staging(&root, &staging, &["a.md", "deep/"], "").changed);
        assert_eq!(files(&staging), vec!["a.md".to_string()]);
    }

    #[test]
    fn a_file_path_is_rejected_as_a_root() {
        let td = TempDir::new().unwrap();
        let staging = td.path().join("staging");
        let file = td.path().join("CLAUDE.md");
        put(&file, "guidance");
        fs::create_dir_all(&staging).unwrap();

        let err = root_to_staging(
            &file,
            &staging,
            &tracked(&["CLAUDE.md"]),
            "",
            Limits::default(),
            None,
        )
        .unwrap_err();
        assert!(err.to_string().contains("is not a directory"));
        assert_eq!(files(&staging), Vec::<String>::new());
    }

    /// Capture with the never-list `never` plus the project list `project`,
    /// guarded by the builtin sensitive patterns.
    fn to_staging_guarded(
        root: &Path,
        staging: &Path,
        keys: &[&str],
        never: &str,
        project: &str,
    ) -> MirrorReport {
        let guard = ReincludeGuard::new(
            root,
            never,
            crate::project::SensitiveMatcher::default_secret(),
        )
        .unwrap();
        root_to_staging(
            root,
            staging,
            &tracked(keys),
            &format!("{never}{project}"),
            Limits::default(),
            Some(&guard),
        )
        .unwrap()
    }

    #[test]
    fn a_reincluded_sensitive_file_is_never_staged() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        for rel in [
            "projects/a.md",
            "projects/x/.env",
            ".credentials.json",
            ".claude.json",
            "keep.log",
            "credentials.log",
        ] {
            put(&root.join(rel), "x");
        }

        to_staging_guarded(
            &root,
            &staging,
            &[
                "projects/",
                ".credentials.json",
                ".claude.json",
                "keep.log",
                "credentials.log",
            ],
            "/.credentials.json\n/.claude.json\n/projects/\n*.log\n",
            "!/projects/\n!/.credentials.json\n!/.claude.json\n!*.log\n",
        );

        assert_eq!(
            files(&staging),
            vec!["keep.log".to_string(), "projects/a.md".to_string()]
        );
    }

    #[test]
    fn a_reincluded_folder_never_stages_claude_json_copies() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        for rel in [
            "backups/.claude.json.backup.1",
            "backups/x/.claude.json",
            "backups/ok.md",
        ] {
            put(&root.join(rel), "x");
        }

        to_staging_guarded(
            &root,
            &staging,
            &["backups/"],
            "/backups/\n",
            "!/backups/\n",
        );

        assert_eq!(files(&staging), vec!["backups/ok.md".to_string()]);
    }

    #[test]
    fn list_live_leaves_out_a_blocked_oversized_file() {
        let td = TempDir::new().unwrap();
        let (root, _) = dirs(&td);
        put(&root.join("docs/credentials.log"), "too large");
        put(&root.join("docs/big.log"), "too large");
        let guard = ReincludeGuard::new(
            &root,
            "*.log\n",
            crate::project::SensitiveMatcher::default_secret(),
        )
        .unwrap();

        let mut live = list_live(
            &root,
            &tracked(&["docs/"]),
            "*.log\n!*.log\n",
            tiny_limits(4),
            Some(&guard),
        )
        .unwrap();
        live.sort();

        assert_eq!(live, vec![(PathBuf::from("docs/big.log"), 9, true)]);
    }

    /// APFS is case-insensitive, so `/AUTH.json` is the floor's `/auth.json`:
    /// the floor blocks a case variant even with an empty never-list.
    #[test]
    fn the_floor_blocks_case_variants() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        for rel in ["AUTH.json", ".Credentials.json", "keep.md"] {
            put(&root.join(rel), "x");
        }

        to_staging_guarded(
            &root,
            &staging,
            &["AUTH.json", ".Credentials.json", "keep.md"],
            "",
            "",
        );

        assert_eq!(files(&staging), vec!["keep.md".to_string()]);
    }

    #[test]
    fn a_sensitive_file_outside_the_never_list_is_not_blocked() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/.env"), "TOKEN=x");

        to_staging_guarded(&root, &staging, &["docs/"], "/projects/\n", "!/projects/\n");

        assert_eq!(files(&staging), vec!["docs/.env".to_string()]);
    }

    #[test]
    fn a_blocked_file_already_in_staging_is_pruned() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join(".credentials.json"), "{}");
        put(&staging.join(".credentials.json"), "{}");

        let rep = to_staging_guarded(
            &root,
            &staging,
            &[".credentials.json"],
            "/.credentials.json\n",
            "!/.credentials.json\n",
        );

        assert!(rep.changed);
        assert_eq!(files(&staging), Vec::<String>::new());
    }

    #[test]
    fn apply_skips_paths_that_drifted_from_the_snapshot() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&staging.join("drifted.md"), "fresh");
        put(&staging.join("clean.md"), "fresh");
        put(&root.join("drifted.md"), "new");
        put(&root.join("clean.md"), "old");

        let old = || {
            Some(FileState {
                bytes: b"old".to_vec(),
                executable: exec_bit(false),
            })
        };
        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("drifted.md"), old());
        snap.insert(PathBuf::from("clean.md"), old());

        let skipped = apply_to_root(
            &staging,
            &root,
            &[
                (Status::Modified, PathBuf::from("drifted.md")),
                (Status::Modified, PathBuf::from("clean.md")),
            ],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert_eq!(skipped, vec![PathBuf::from("drifted.md")]);
        assert_eq!(fs::read(root.join("drifted.md")).unwrap(), b"new");
        assert_eq!(fs::read(root.join("clean.md")).unwrap(), b"fresh");
    }

    #[test]
    fn apply_without_an_expectation_is_an_error() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&staging.join("a.md"), "fresh");

        let err = apply_to_root(
            &staging,
            &root,
            &[(Status::Added, PathBuf::from("a.md"))],
            &Snapshot::new(),
            &td.path().join("trash"),
        )
        .unwrap_err();

        assert!(err.to_string().contains("no apply expectation"));
        assert!(!root.join("a.md").exists());
    }

    #[test]
    fn binary_detection() {
        assert!(is_binary(b"a\0b"));
        assert!(!is_binary(b"hello"));
    }

    #[cfg(unix)]
    #[test]
    fn executable_bit_survives_both_directions() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("hooks/run.sh"), "#!/bin/sh\n");
        chmod(&root.join("hooks/run.sh"), 0o755);
        put(&root.join("hooks/notes.md"), "plain");

        to_staging(&root, &staging, &["hooks/"], "");
        assert_eq!(mode_of(&staging.join("hooks/run.sh")), 0o755);
        assert_eq!(mode_of(&staging.join("hooks/notes.md")), 0o644);

        let other = td.path().join("other");
        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("hooks/run.sh"), None);
        let skipped = apply_to_root(
            &staging,
            &other,
            &[(Status::Added, PathBuf::from("hooks/run.sh"))],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert!(skipped.is_empty());
        assert_eq!(mode_of(&other.join("hooks/run.sh")), 0o755);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_never_followed_in_either_direction() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("agents/x.md"), "a");
        fs::create_dir_all(root.join("skills")).unwrap();
        symlink("../agents", root.join("skills/link")).unwrap();

        let rep = to_staging(&root, &staging, &["agents/", "skills/"], "");
        assert_eq!(rep.skipped_symlinks, vec![PathBuf::from("skills/link")]);
        assert_eq!(files(&staging), vec!["agents/x.md".to_string()]);

        // Applying onto a root path that is a symlink leaves it alone.
        let other = td.path().join("other");
        fs::create_dir_all(&other).unwrap();
        put(&other.join("real.md"), "user data");
        symlink("real.md", other.join("x.md")).unwrap();
        put(&staging.join("x.md"), "incoming");

        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("x.md"), None);
        let skipped = apply_to_root(
            &staging,
            &other,
            &[(Status::Modified, PathBuf::from("x.md"))],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert_eq!(skipped, vec![PathBuf::from("x.md")]);
        assert!(fs::symlink_metadata(other.join("x.md"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read(other.join("real.md")).unwrap(), b"user data");
    }

    #[test]
    fn staging_private_files_never_reach_the_root() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&staging.join(".dotloreignore"), "*.log\n");
        put(&staging.join(".dotloreignore-project"), "*.tmp\n");
        put(&staging.join(".dotloreproject"), "{}\n");
        put(&staging.join("a.conflict-dev2.md"), "loser");
        put(&root.join("keep.md"), "keep");

        let skipped = apply_to_root(
            &staging,
            &root,
            &[
                (Status::Added, PathBuf::from(".dotloreignore")),
                (Status::Added, PathBuf::from(".dotloreignore-project")),
                (Status::Added, PathBuf::from(".dotloreproject")),
                (Status::Added, PathBuf::from("a.conflict-dev2.md")),
            ],
            &Snapshot::new(),
            &td.path().join("trash"),
        )
        .unwrap();

        assert!(skipped.is_empty());
        assert_eq!(files(&root), vec!["keep.md".to_string()]);

        // ...and the mirror leaves them in staging instead of deleting them.
        let rep = to_staging(&root, &staging, &["keep.md"], "");
        assert!(rep.changed);
        assert_eq!(
            files(&staging),
            vec![
                ".dotloreignore".to_string(),
                ".dotloreignore-project".to_string(),
                ".dotloreproject".to_string(),
                "a.conflict-dev2.md".to_string(),
                "keep.md".to_string(),
            ]
        );
    }

    /// `delete_stale` must still prune a Finder file the walk never copies.
    /// Collapsing `.DS_Store` into the shared staging-private predicate
    /// would skip it here and leave the stray in the worktree forever.
    #[test]
    fn a_stray_ds_store_is_still_pruned_from_staging() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("keep.md"), "keep");
        put(&staging.join(".DS_Store"), "finder");
        put(&staging.join("keep.md"), "keep");

        let rep = to_staging(&root, &staging, &["keep.md"], "");
        assert!(rep.changed);
        assert_eq!(files(&staging), vec!["keep.md".to_string()]);
    }

    /// M1: a FIFO with no writer must not block the walk's open, and a unix
    /// socket (whose open fails) must not fail it. Both are opaque; the walk
    /// runs on a thread so a blocking open fails the test instead of hanging it.
    #[cfg(unix)]
    #[test]
    fn a_fifo_and_a_socket_are_opaque_and_the_walk_completes() {
        use crate::nofollow::O_NONBLOCK;
        use std::ffi::CString;
        use std::os::raw::{c_char, c_int};
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::OpenOptionsExt;
        use std::os::unix::net::UnixListener;
        use std::sync::mpsc;

        // `mode_t` is `u16` on macOS, `u32` on Linux.
        #[cfg(target_os = "macos")]
        type ModeT = u16;
        #[cfg(target_os = "linux")]
        type ModeT = u32;
        extern "C" {
            fn mkfifo(path: *const c_char, mode: ModeT) -> c_int;
        }

        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("agents/x.md"), "a");
        let fifo = root.join("agents/pipe");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let _sock = UnixListener::bind(root.join("agents/sock")).unwrap();

        let (tx, rx) = mpsc::channel();
        let (r, s) = (root.clone(), staging.clone());
        std::thread::spawn(move || {
            let rep = root_to_staging(&r, &s, &tracked(&["agents/"]), "", Limits::default(), None)
                .map(|rep| rep.skipped_symlinks)
                .map_err(|e| format!("{e:#}"));
            // The from-root chain open (`inspect`) is opaque for both too.
            let chained = ["agents/pipe", "agents/sock"]
                .map(|rel| matches!(inspect(&r, Path::new(rel)), Ok(Node::Opaque)));
            let _ = tx.send((rep, chained));
        });
        let got = match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(got) => got,
            Err(_) => {
                // Unblock a walk stuck opening the FIFO so the process exits.
                let _ = fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(O_NONBLOCK)
                    .open(&fifo);
                panic!("the walk blocked on the FIFO");
            }
        };

        let (got, chained) = got;
        assert_eq!(chained, [true, true]);
        let mut skipped = got.expect("the walk completes");
        skipped.sort();
        assert_eq!(
            skipped,
            vec![PathBuf::from("agents/pipe"), PathBuf::from("agents/sock")]
        );
        assert_eq!(files(&staging), vec!["agents/x.md".to_string()]);
    }

    /// C1: a symlink in the root hides a whole subtree from the walk. Staging
    /// must keep what another device published under it, or the next commit
    /// would publish a deletion of that device's own files.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_subtree_is_never_deleted_from_staging() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("a.md"), "mine");
        fs::create_dir_all(root.join("skills")).unwrap();
        symlink("../elsewhere", root.join("skills/link")).unwrap();
        // What device B published and the merge brought into staging.
        put(&staging.join("skills/link/a.md"), "device B data");
        put(&staging.join("a.md"), "mine");

        let rep = to_staging(&root, &staging, &["a.md", "skills/"], "");

        assert!(!rep.changed);
        assert_eq!(rep.skipped_symlinks, vec![PathBuf::from("skills/link")]);
        assert_eq!(
            fs::read(staging.join("skills/link/a.md")).unwrap(),
            b"device B data"
        );
    }

    /// I1: a tracked root that is itself a symlink must never be written
    /// through.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_root_is_never_written_through() {
        let td = TempDir::new().unwrap();
        let staging = td.path().join("staging");
        let real = td.path().join("real");
        fs::create_dir_all(&real).unwrap();
        put(&real.join("keep.md"), "user data");
        let link = td.path().join("link");
        symlink(&real, &link).unwrap();
        put(&staging.join("a.md"), "incoming");

        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("a.md"), None);
        let skipped = apply_to_root(
            &staging,
            &link,
            &[(Status::Added, PathBuf::from("a.md"))],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert_eq!(skipped, vec![PathBuf::from("a.md")]);
        assert_eq!(files(&real), vec!["keep.md".to_string()]);
    }

    /// H2: a symlink a peer's tree checked out in staging, as the parent of
    /// tracked entries, must not redirect a capture's write or delete outside
    /// staging.
    #[cfg(unix)]
    #[test]
    fn a_symlinked_staging_parent_is_never_written_or_deleted_through() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let outside = td.path().join("outside");
        put(&outside.join("Documents/keep.md"), "outside data");
        put(&outside.join("notes.md"), "outside notes");
        symlink(&outside, staging.join("x")).unwrap();
        put(&root.join("a.md"), "mine");
        put(&root.join("x/Documents"), "live doc");
        put(&root.join("x/notes.md"), "live notes");
        // A symlink at the leaf redirects nothing: it is removed, not
        // followed, and replaced by the live file.
        put(&outside.join("target.md"), "outside target");
        symlink(outside.join("target.md"), staging.join("b.md")).unwrap();
        put(&root.join("b.md"), "live b");

        let mut rep = to_staging(
            &root,
            &staging,
            &["a.md", "b.md", "x/Documents", "x/notes.md"],
            "",
        );

        assert_eq!(
            files(&outside),
            vec![
                "Documents/keep.md".to_string(),
                "notes.md".to_string(),
                "target.md".to_string()
            ]
        );
        assert_eq!(
            fs::read(outside.join("target.md")).unwrap(),
            b"outside target"
        );
        assert!(fs::symlink_metadata(staging.join("b.md"))
            .unwrap()
            .is_file());
        assert_eq!(fs::read(staging.join("b.md")).unwrap(), b"live b");
        assert_eq!(
            fs::read(outside.join("Documents/keep.md")).unwrap(),
            b"outside data"
        );
        assert_eq!(
            fs::read(outside.join("notes.md")).unwrap(),
            b"outside notes"
        );
        assert_eq!(fs::read(staging.join("a.md")).unwrap(), b"mine");
        rep.skipped_symlinks.sort();
        assert_eq!(
            rep.skipped_symlinks,
            vec![PathBuf::from("x/Documents"), PathBuf::from("x/notes.md")]
        );
    }

    /// H2: an opaque (evicted) Secret path under a symlinked staging parent
    /// is never resealed through it: the file outside staging stays as is.
    #[test]
    fn an_opaque_secret_path_under_a_symlinked_staging_parent_is_never_resealed() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let (codec, _) = codec_for(&staging);
        let outside = td.path().join("outside");
        put(&outside.join(".npmrc"), "TOKEN=outside\n");
        crate::nofollow::dir_link(&staging.join("x"), &outside);
        put(&root.join("x/..npmrc.icloud"), "stub");

        let rep = codec_pass(&root, &staging, &["x/.npmrc"], &codec).unwrap();

        assert_eq!(rep.evicted, vec![PathBuf::from("x/.npmrc")]);
        assert_eq!(
            fs::read(outside.join(".npmrc")).unwrap(),
            b"TOKEN=outside\n"
        );
    }

    /// I2: a regular file where a parent directory belongs is drift, not a
    /// hard error — the rest of the change set must still be applied.
    #[test]
    fn an_unstattable_path_is_drift_and_does_not_abort_the_apply() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&staging.join("agents/x.md"), "incoming");
        put(&staging.join("b.md"), "incoming");
        // A regular file where the `agents` directory belongs: stat of
        // `agents/x.md` fails with ENOTDIR.
        put(&root.join("agents"), "not a directory");

        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("agents/x.md"), None);
        snap.insert(PathBuf::from("b.md"), None);
        let skipped = apply_to_root(
            &staging,
            &root,
            &[
                (Status::Added, PathBuf::from("agents/x.md")),
                (Status::Added, PathBuf::from("b.md")),
            ],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert_eq!(skipped, vec![PathBuf::from("agents/x.md")]);
        assert_eq!(fs::read(root.join("agents")).unwrap(), b"not a directory");
        assert_eq!(fs::read(root.join("b.md")).unwrap(), b"incoming");
    }

    /// I6: applying to an existing file keeps its permissions; only the
    /// executable bit follows the staging file.
    #[cfg(unix)]
    #[test]
    fn apply_keeps_the_existing_targets_permissions() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&staging.join("settings.json"), r#"{"key":"new"}"#);
        put(&root.join("settings.json"), r#"{"key":"old"}"#);
        chmod(&root.join("settings.json"), 0o600);

        let mut snap = Snapshot::new();
        snap.insert(
            PathBuf::from("settings.json"),
            Some(FileState {
                bytes: br#"{"key":"old"}"#.to_vec(),
                executable: exec_bit(false),
            }),
        );
        let skipped = apply_to_root(
            &staging,
            &root,
            &[(Status::Modified, PathBuf::from("settings.json"))],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert!(skipped.is_empty());
        assert_eq!(
            fs::read(root.join("settings.json")).unwrap(),
            br#"{"key":"new"}"#
        );
        assert_eq!(mode_of(&root.join("settings.json")), 0o600);
    }

    /// Pins `write_atomic`'s `set_permissions` on the open handle: 0o666 is a
    /// mode the umask actually masks, so without that call the temp file stays
    /// at 0o644 and the rename carries 0o644 onto the target. Discriminates
    /// under umask 022, 002 and 077; under umask 000 it passes either way
    /// (vacuous, never flaky).
    #[cfg(unix)]
    #[test]
    fn apply_restores_a_mode_the_umask_would_have_masked() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&staging.join("notes.md"), "new");
        put(&root.join("notes.md"), "old");
        chmod(&root.join("notes.md"), 0o666);

        let mut snap = Snapshot::new();
        snap.insert(
            PathBuf::from("notes.md"),
            Some(FileState {
                bytes: b"old".to_vec(),
                executable: exec_bit(false),
            }),
        );
        let skipped = apply_to_root(
            &staging,
            &root,
            &[(Status::Modified, PathBuf::from("notes.md"))],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert!(skipped.is_empty());
        assert_eq!(fs::read(root.join("notes.md")).unwrap(), b"new");
        assert_eq!(mode_of(&root.join("notes.md")), 0o666);
    }

    /// I6, both directions: the executable bit follows staging, every other
    /// permission bit of an existing target is left alone.
    #[cfg(unix)]
    #[test]
    fn apply_toggles_only_the_exec_bit_on_an_existing_target() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        // 0o600 target + executable staging file -> 0o711.
        put(&staging.join("run.sh"), "new");
        chmod(&staging.join("run.sh"), 0o755);
        put(&root.join("run.sh"), "old");
        chmod(&root.join("run.sh"), 0o600);
        // 0o755 target + plain staging file -> 0o644.
        put(&staging.join("notes.md"), "new");
        chmod(&staging.join("notes.md"), 0o644);
        put(&root.join("notes.md"), "old");
        chmod(&root.join("notes.md"), 0o755);

        let state = |exec| {
            Some(FileState {
                bytes: b"old".to_vec(),
                executable: exec_bit(exec),
            })
        };
        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("run.sh"), state(false));
        snap.insert(PathBuf::from("notes.md"), state(true));
        let skipped = apply_to_root(
            &staging,
            &root,
            &[
                (Status::Modified, PathBuf::from("run.sh")),
                (Status::Modified, PathBuf::from("notes.md")),
            ],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert!(skipped.is_empty());
        assert_eq!(mode_of(&root.join("run.sh")), 0o711);
        assert_eq!(mode_of(&root.join("notes.md")), 0o644);
        assert_eq!(fs::read(root.join("run.sh")).unwrap(), b"new");
        assert_eq!(fs::read(root.join("notes.md")).unwrap(), b"new");
    }

    /// R2/F1: staging is filled by another device's commit, and git stores
    /// symlinks as ordinary blobs. Reading through one would republish the
    /// target's bytes to the shared cloud folder. It is reported in `skipped`
    /// rather than aborting: an abort would leave the root half-applied and
    /// re-fail identically on every retry, wedging the slug for good.
    #[cfg(unix)]
    #[test]
    fn a_symlink_in_staging_is_never_read_through() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let secret = td.path().join("id_rsa");
        put(&secret, "PRIVATE KEY");
        symlink(&secret, staging.join("settings.json")).unwrap();
        put(&staging.join("b.md"), "incoming");

        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("settings.json"), None);
        snap.insert(PathBuf::from("b.md"), None);
        let skipped = apply_to_root(
            &staging,
            &root,
            &[
                (Status::Added, PathBuf::from("settings.json")),
                (Status::Added, PathBuf::from("b.md")),
            ],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert_eq!(skipped, vec![PathBuf::from("settings.json")]);
        assert_eq!(fs::read(&secret).unwrap(), b"PRIVATE KEY");
        // The entry after the hostile one is still applied.
        assert_eq!(files(&root), vec!["b.md".to_string()]);
    }

    /// F1: a staging entry that vanished between the diff and the apply is
    /// skipped too, and does not abort the entries behind it.
    #[test]
    fn a_missing_staging_entry_is_skipped_not_fatal() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&staging.join("b.md"), "incoming");

        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("gone.md"), None);
        snap.insert(PathBuf::from("b.md"), None);
        let skipped = apply_to_root(
            &staging,
            &root,
            &[
                (Status::Added, PathBuf::from("gone.md")),
                (Status::Added, PathBuf::from("b.md")),
            ],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert_eq!(skipped, vec![PathBuf::from("gone.md")]);
        assert_eq!(files(&root), vec!["b.md".to_string()]);
    }

    /// F2: `walk` stats the whole tree before the copy loop runs, so a root
    /// entry swapped for a symlink inside that window reaches
    /// `copy_if_changed` as a symlink. The window is not deterministically
    /// drivable through `root_to_staging`, so the guard is exercised directly.
    #[cfg(unix)]
    #[test]
    fn a_root_entry_swapped_for_a_symlink_is_not_copied_into_staging() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let secret = td.path().join("id_rsa");
        put(&secret, "PRIVATE KEY");
        symlink(&secret, root.join("a.md")).unwrap();
        put(&staging.join("a.md"), "device B data");

        assert_eq!(
            copy_if_changed(&root, Path::new("a.md"), &staging.join("a.md")).unwrap(),
            None
        );
        assert_eq!(fs::read(staging.join("a.md")).unwrap(), b"device B data");

        // With a warm stat cache, filled by a compare of equal bytes.
        let td2 = TempDir::new().unwrap();
        let (root2, staging2) = dirs(&td2);
        put(&root2.join("a.md"), "live");
        put(&staging2.join("a.md"), "live");
        let mut cache = warm_cache();
        let rel = Path::new("a.md");
        let dst = staging2.join(rel);
        let walked = Some(StatKey::of(&fs::symlink_metadata(root2.join(rel)).unwrap()));
        assert_eq!(
            copy_if_changed_cached(&root2, rel, &dst, walked, Some(&mut cache)).unwrap(),
            Some(false)
        );
        let entry = cache.entries[rel];
        replace_with_symlink(&root2.join(rel), &secret);

        // Swapped after the walk took its key: a hit opens and reads
        // nothing, so staging stays exactly as it was.
        assert_eq!(
            copy_if_changed_cached(&root2, rel, &dst, walked, Some(&mut cache)).unwrap(),
            Some(false)
        );
        assert_eq!(fs::read(&dst).unwrap(), b"live");
        // The next pass's walk sees the symlink: skipped, entry dropped.
        let rep = cached(&root2, &staging2, &["a.md"], &mut cache);
        assert!(rep.skipped_symlinks.iter().any(|p| p == rel));
        assert!(!cache.entries.contains_key(rel));
        assert_eq!(fs::read(&dst).unwrap(), b"live");

        // A miss is caught at the copy's own no-follow open, before any
        // byte is read, and the entry is dropped.
        cache.entries.insert(rel.to_path_buf(), entry);
        assert_eq!(
            copy_if_changed_cached(&root2, rel, &dst, None, Some(&mut cache)).unwrap(),
            None
        );
        assert!(!cache.entries.contains_key(rel));
        assert_eq!(fs::read(&dst).unwrap(), b"live");
    }

    /// A cache that records every key, as if each file were older than the
    /// racy window.
    fn warm_cache() -> StatCache {
        StatCache {
            cutoff_ns: i128::MAX,
            ..StatCache::default()
        }
    }

    fn cached(root: &Path, staging: &Path, keys: &[&str], cache: &mut StatCache) -> MirrorReport {
        mirror_root(
            root,
            staging,
            &tracked(keys),
            "",
            Limits::default(),
            None,
            Some(cache),
            None,
            &BTreeMap::new(),
        )
        .unwrap()
    }

    /// Bug regression: a same-size edit whose mtime was put back (`touch -r`)
    /// still moves ctime, so the stat cache misses and the edit is captured.
    #[cfg(unix)]
    #[test]
    fn a_same_size_edit_with_its_mtime_restored_is_still_captured() {
        use std::os::unix::fs::MetadataExt;
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let live = root.join("a.md");
        put(&live, "aaaa");
        let mut cache = warm_cache();
        assert!(cached(&root, &staging, &["a.md"], &mut cache).changed);
        assert!(!cached(&root, &staging, &["a.md"], &mut cache).changed);
        assert!(cache.entries.contains_key(Path::new("a.md")));

        let before = fs::symlink_metadata(&live).unwrap();
        // Linux stamps files from a clock that moves every few ms.
        #[cfg(target_os = "linux")]
        std::thread::sleep(Duration::from_millis(50));
        fs::write(&live, "bbbb").unwrap();
        File::options()
            .write(true)
            .open(&live)
            .unwrap()
            .set_modified(before.modified().unwrap())
            .unwrap();
        let after = fs::symlink_metadata(&live).unwrap();
        assert_eq!(
            (after.len(), after.mtime(), after.mtime_nsec()),
            (before.len(), before.mtime(), before.mtime_nsec())
        );
        assert_ne!(
            (after.ctime(), after.ctime_nsec()),
            (before.ctime(), before.ctime_nsec())
        );

        assert!(cached(&root, &staging, &["a.md"], &mut cache).changed);
        assert_eq!(fs::read(staging.join("a.md")).unwrap(), b"bbbb");
    }

    /// Bug regression (Windows): a same-size edit whose `LastWriteTime` was
    /// put back (`SetFileTime`) still moves `ChangeTime`, read from the
    /// file's handle, so the stat cache misses and the edit is captured. And
    /// the key's times are Unix-epoch nanoseconds: a file written just now
    /// is not settled at the pass cutoff, and is a minute later.
    #[cfg(windows)]
    #[test]
    fn a_same_size_edit_with_restored_mtime_is_captured_windows() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let live = root.join("a.md");
        put(&live, "aaaa");
        let mut cache = warm_cache();
        assert!(cached(&root, &staging, &["a.md"], &mut cache).changed);
        assert!(!cached(&root, &staging, &["a.md"], &mut cache).changed);
        assert!(cache.entries.contains_key(Path::new("a.md")));

        let before_md = fs::symlink_metadata(&live).unwrap();
        let before = StatKey::at(&live).unwrap();
        // Past the coarse NTFS clock tick of the first write.
        std::thread::sleep(Duration::from_millis(50));
        fs::write(&live, "bbbb").unwrap();
        File::options()
            .write(true)
            .open(&live)
            .unwrap()
            .set_modified(before_md.modified().unwrap())
            .unwrap();
        let after_md = fs::symlink_metadata(&live).unwrap();
        let after = StatKey::at(&live).unwrap();
        assert_eq!(after_md.modified().unwrap(), before_md.modified().unwrap());
        assert_eq!(
            (after.dev, after.ino, after.size, after.mtime_ns),
            (before.dev, before.ino, before.size, before.mtime_ns)
        );
        assert_ne!(after.ctime_ns, before.ctime_ns);

        assert!(cached(&root, &staging, &["a.md"], &mut cache).changed);
        assert_eq!(fs::read(staging.join("a.md")).unwrap(), b"bbbb");

        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i128;
        let fresh = root.join("fresh.md");
        put(&fresh, "new");
        let key = StatKey::at(&fresh).unwrap();
        let minute = 60_000_000_000_i128;
        assert!(!key.settled(now_ns - RACY_WINDOW.as_nanos() as i128));
        assert!(key.settled(now_ns + minute));
        assert!((key.mtime_ns - now_ns).abs() < minute);
        assert!((key.ctime_ns - now_ns).abs() < minute);
    }

    /// Bug regression: a staging copy changed under an unchanged live file
    /// misses on its staging key and is rewritten, as without the cache.
    #[test]
    fn a_staging_copy_changed_under_an_unchanged_live_file_is_rewritten() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("a.md"), "live");
        let dst = staging.join("a.md");
        let mut cache = warm_cache();
        assert!(cached(&root, &staging, &["a.md"], &mut cache).changed);
        assert!(!cached(&root, &staging, &["a.md"], &mut cache).changed);
        assert!(cache.entries.contains_key(Path::new("a.md")));

        // NTFS and Linux times move in coarse clock ticks, so a write in
        // the tick of the copy keeps the key; `warm_cache` skips the racy
        // window that guards against that outside tests.
        #[cfg(not(target_os = "macos"))]
        std::thread::sleep(Duration::from_millis(50));
        fs::write(&dst, "evil").unwrap();
        assert!(cached(&root, &staging, &["a.md"], &mut cache).changed);
        assert_eq!(fs::read(&dst).unwrap(), b"live");

        // The cache is really consulted: with both keys matching, a hit
        // reads neither file, so a differing staging copy is left alone.
        assert!(!cached(&root, &staging, &["a.md"], &mut cache).changed);
        fs::write(&dst, "evil").unwrap();
        cache.entries.get_mut(Path::new("a.md")).unwrap().1 = StatKey::at(&dst).unwrap();
        assert!(!cached(&root, &staging, &["a.md"], &mut cache).changed);
        assert_eq!(fs::read(&dst).unwrap(), b"evil");
    }

    /// H2 with the stat cache: the guard runs after the hit check, so a
    /// staging parent swapped for a symlink makes a miss, and the miss is
    /// never written through it.
    #[test]
    fn a_stat_cache_miss_under_a_symlinked_staging_parent_writes_nothing() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("x/a.md"), "live");
        let mut cache = warm_cache();
        assert!(cached(&root, &staging, &["x/a.md"], &mut cache).changed);
        assert!(!cached(&root, &staging, &["x/a.md"], &mut cache).changed);
        assert!(cache.entries.contains_key(Path::new("x/a.md")));

        let outside = td.path().join("outside");
        put(&outside.join("a.md"), "outside");
        fs::remove_dir_all(staging.join("x")).unwrap();
        crate::nofollow::dir_link(&staging.join("x"), &outside);
        let rep = cached(&root, &staging, &["x/a.md"], &mut cache);

        assert_eq!(fs::read(outside.join("a.md")).unwrap(), b"outside");
        assert_eq!(rep.skipped_symlinks, vec![PathBuf::from("x/a.md")]);
    }

    /// Safety: keys taken inside the racy window are never recorded, so a
    /// second write in the same timestamp tick cannot hide behind them.
    #[test]
    fn fresh_files_are_not_recorded_in_the_stat_cache() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("a.md"), "live");
        put(&staging.join("a.md"), "live");
        let mut cache = StatCache::default();
        let rep = root_to_staging_cached(
            &root,
            &staging,
            &tracked(&["a.md"]),
            "",
            Limits::default(),
            None,
            &mut cache,
        )
        .unwrap();
        assert!(!rep.changed);
        assert!(cache.entries.is_empty());
    }

    /// The compare path is the only one that fills the cache: equal live and
    /// staging bytes, both settled, are recorded and report no change.
    #[test]
    fn equal_bytes_fill_the_stat_cache_through_the_compare() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("a.md"), "same");
        put(&staging.join("a.md"), "same");
        let mut cache = warm_cache();
        assert!(!cached(&root, &staging, &["a.md"], &mut cache).changed);
        assert!(cache.entries.contains_key(Path::new("a.md")));
    }

    /// A hit is decided from the walk's own `fstat`: the live file is not
    /// opened again from the root. The replace hook fires once per no-follow
    /// open of the path, so the walk alone is one fire and the copy's
    /// from-root chain a second.
    #[cfg(unix)]
    #[test]
    fn a_stat_cache_hit_does_not_reopen_the_live_file() {
        use std::cell::Cell;
        use std::rc::Rc;
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("a.md"), "same");
        put(&staging.join("a.md"), "same");
        let mut cache = warm_cache();
        let opens = Rc::new(Cell::new(0usize));
        let pass = |cache: &mut StatCache| {
            let (opens, path) = (opens.clone(), root.join("a.md"));
            opens.set(0);
            let rep = with_replace_hook(
                move |p| {
                    if p == path.as_path() {
                        opens.set(opens.get() + 1);
                    }
                },
                || cached(&root, &staging, &["a.md"], cache),
            );
            assert!(!rep.changed);
        };
        pass(&mut cache);
        assert_eq!(opens.get(), 2, "a miss opens from the root");
        assert!(cache.entries.contains_key(Path::new("a.md")));
        pass(&mut cache);
        assert_eq!(opens.get(), 1, "a hit must not open from the root");
        assert!(cache.entries.contains_key(Path::new("a.md")));
    }

    /// F4: the delete arm — a clean delete, a drifted path that must survive,
    /// and an already-absent path that must not error.
    #[test]
    fn deletes_respect_the_snapshot_and_are_idempotent() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("clean.md"), "old");
        put(&root.join("drifted.md"), "locally edited");

        let old = || {
            Some(FileState {
                bytes: b"old".to_vec(),
                executable: exec_bit(false),
            })
        };
        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("clean.md"), old());
        snap.insert(PathBuf::from("drifted.md"), old());
        snap.insert(PathBuf::from("absent.md"), None);

        let skipped = apply_to_root(
            &staging,
            &root,
            &[
                (Status::Deleted, PathBuf::from("clean.md")),
                (Status::Deleted, PathBuf::from("drifted.md")),
                (Status::Deleted, PathBuf::from("absent.md")),
            ],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert_eq!(skipped, vec![PathBuf::from("drifted.md")]);
        assert!(!root.join("clean.md").exists());
        assert_eq!(
            fs::read(root.join("drifted.md")).unwrap(),
            b"locally edited"
        );
        assert_eq!(files(&root), vec!["drifted.md".to_string()]);
        assert_eq!(
            files(&td.path().join("trash")),
            vec!["clean.md".to_string()]
        );
    }

    /// Every live file an apply deletes or overwrites is copied to the trash
    /// first, and a second copy of the same path never replaces the first.
    /// Without this a wrong merge would leave no local copy to restore.
    #[cfg(unix)]
    #[test]
    fn displaced_live_files_are_kept_in_the_trash() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let trash = td.path().join("trash");
        put(&root.join("docs/gone.md"), "old gone");
        put(&root.join("docs/edit.md"), "old edit");
        put(&root.join("run.sh"), "old run");
        chmod(&root.join("run.sh"), 0o755);
        put(&staging.join("docs/edit.md"), "new edit");
        put(&staging.join("run.sh"), "new run");
        put(&staging.join("new.md"), "new");

        let state = |b: &str, executable| {
            Some(FileState {
                bytes: b.as_bytes().to_vec(),
                executable: exec_bit(executable),
            })
        };
        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("docs/gone.md"), state("old gone", false));
        snap.insert(PathBuf::from("docs/edit.md"), state("old edit", false));
        snap.insert(PathBuf::from("run.sh"), state("old run", true));
        snap.insert(PathBuf::from("new.md"), None);

        let skipped = apply_to_root(
            &staging,
            &root,
            &[
                (Status::Deleted, PathBuf::from("docs/gone.md")),
                (Status::Modified, PathBuf::from("docs/edit.md")),
                (Status::Modified, PathBuf::from("run.sh")),
                (Status::Added, PathBuf::from("new.md")),
            ],
            &snap,
            &trash,
        )
        .unwrap();

        assert!(skipped.is_empty());
        assert!(!root.join("docs/gone.md").exists());
        assert_eq!(fs::read(root.join("docs/edit.md")).unwrap(), b"new edit");
        assert_eq!(fs::read(trash.join("docs/gone.md")).unwrap(), b"old gone");
        assert_eq!(fs::read(trash.join("docs/edit.md")).unwrap(), b"old edit");
        assert_eq!(fs::read(trash.join("run.sh")).unwrap(), b"old run");
        assert_eq!(mode_of(&trash.join("run.sh")), 0o700);
        assert_eq!(mode_of(&trash.join("docs/edit.md")), 0o600);
        // `new.md` was absent, so there was nothing to keep.
        assert_eq!(files(&trash).len(), 3);

        put(&staging.join("docs/edit.md"), "newer edit");
        snap.insert(PathBuf::from("docs/edit.md"), state("new edit", false));
        let skipped = apply_to_root(
            &staging,
            &root,
            &[(Status::Modified, PathBuf::from("docs/edit.md"))],
            &snap,
            &trash,
        )
        .unwrap();

        assert!(skipped.is_empty());
        assert_eq!(fs::read(trash.join("docs/edit.md")).unwrap(), b"old edit");
        // The second copy keeps its exact rel, in a sibling pass folder.
        assert_eq!(
            fs::read(td.path().join("trash-1/docs/edit.md")).unwrap(),
            b"new edit"
        );
        assert!(!trash.join("docs/edit.1.md").exists());
    }

    /// Each further copy of a path in one pass goes to the next free sibling
    /// pass folder, and the earlier copies are never replaced.
    #[cfg(unix)]
    #[test]
    fn a_third_copy_in_the_same_pass_goes_to_dash_two() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let trash = td.path().join("trash");
        put(&root.join("docs/edit.md"), "v0");
        let mut snap = Snapshot::new();
        for (old, new) in [("v0", "v1"), ("v1", "v2"), ("v2", "v3")] {
            put(&staging.join("docs/edit.md"), new);
            snap.insert(
                PathBuf::from("docs/edit.md"),
                Some(FileState {
                    bytes: old.as_bytes().to_vec(),
                    executable: exec_bit(false),
                }),
            );
            let skipped = apply_to_root(
                &staging,
                &root,
                &[(Status::Modified, PathBuf::from("docs/edit.md"))],
                &snap,
                &trash,
            )
            .unwrap();
            assert!(skipped.is_empty());
        }

        assert_eq!(fs::read(trash.join("docs/edit.md")).unwrap(), b"v0");
        assert_eq!(
            fs::read(td.path().join("trash-1/docs/edit.md")).unwrap(),
            b"v1"
        );
        assert_eq!(
            fs::read(td.path().join("trash-2/docs/edit.md")).unwrap(),
            b"v2"
        );
        assert_eq!(mode_of(&td.path().join("trash-2/docs/edit.md")), 0o600);
        assert_eq!(fs::read(root.join("docs/edit.md")).unwrap(), b"v3");
    }

    /// A copy that cannot be kept aborts before the live file is touched:
    /// deleting or overwriting it anyway could destroy the only local copy.
    #[test]
    fn a_failed_trash_copy_leaves_the_live_file_alone() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let trash = td.path().join("trash");
        // A regular file where the copy's parent directory belongs.
        put(&trash.join("docs"), "in the way");
        put(&root.join("docs/gone.md"), "old gone");
        put(&root.join("docs/edit.md"), "old edit");
        put(&staging.join("docs/edit.md"), "new edit");
        let state = |b: &str| {
            Some(FileState {
                bytes: b.as_bytes().to_vec(),
                executable: exec_bit(false),
            })
        };
        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("docs/gone.md"), state("old gone"));
        snap.insert(PathBuf::from("docs/edit.md"), state("old edit"));

        for change in [
            (Status::Deleted, PathBuf::from("docs/gone.md")),
            (Status::Modified, PathBuf::from("docs/edit.md")),
        ] {
            assert!(apply_to_root(&staging, &root, &[change], &snap, &trash).is_err());
        }
        assert_eq!(fs::read(root.join("docs/gone.md")).unwrap(), b"old gone");
        assert_eq!(fs::read(root.join("docs/edit.md")).unwrap(), b"old edit");
    }

    /// A drifted path is not touched, so nothing of it lands in the trash.
    #[test]
    fn a_skipped_path_leaves_nothing_in_the_trash() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("a.md"), "edited by hand");
        let mut snap = Snapshot::new();
        snap.insert(
            PathBuf::from("a.md"),
            Some(FileState {
                bytes: b"old".to_vec(),
                executable: exec_bit(false),
            }),
        );

        let skipped = apply_to_root(
            &staging,
            &root,
            &[(Status::Deleted, PathBuf::from("a.md"))],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert_eq!(skipped, vec![PathBuf::from("a.md")]);
        assert!(!td.path().join("trash").exists());
    }

    /// R1: the temp file is created with `O_EXCL`, so a symlink pre-planted at
    /// the predictable temp path is unlinked rather than written through.
    #[cfg(unix)]
    #[test]
    fn a_pre_planted_temp_symlink_is_not_followed() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&staging.join("settings.json"), "incoming");
        let victim = td.path().join("victim");
        put(&victim, "user data");
        let tmp = root.join(format!(".settings.json.{}.dotlore-tmp", std::process::id()));
        symlink(&victim, &tmp).unwrap();

        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("settings.json"), None);
        let skipped = apply_to_root(
            &staging,
            &root,
            &[(Status::Added, PathBuf::from("settings.json"))],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert!(skipped.is_empty());
        assert_eq!(fs::read(&victim).unwrap(), b"user data");
        assert_eq!(fs::read(root.join("settings.json")).unwrap(), b"incoming");
        assert!(!fs::symlink_metadata(root.join("settings.json"))
            .unwrap()
            .file_type()
            .is_symlink());
        assert!(fs::symlink_metadata(&tmp).is_err());
    }

    /// R1: a leftover temp from a crashed run of the same pid must not wedge
    /// every later apply.
    #[cfg(unix)]
    #[test]
    fn a_stale_temp_file_is_replaced() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&staging.join("a.md"), "incoming");
        let tmp = root.join(format!(".a.md.{}.dotlore-tmp", std::process::id()));
        put(&tmp, "crashed run leftover");
        // Read-only on purpose: this is what discriminates against the
        // pre-R1 `fs::write` implementation, which would have overwritten a
        // writable leftover and passed regardless.
        chmod(&tmp, 0o444);

        let mut snap = Snapshot::new();
        snap.insert(PathBuf::from("a.md"), None);
        let skipped = apply_to_root(
            &staging,
            &root,
            &[(Status::Added, PathBuf::from("a.md"))],
            &snap,
            &td.path().join("trash"),
        )
        .unwrap();

        assert!(skipped.is_empty());
        assert_eq!(fs::read(root.join("a.md")).unwrap(), b"incoming");
        assert!(fs::symlink_metadata(&tmp).is_err());
    }

    #[test]
    fn traversal_paths_are_rejected() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        assert!(apply_to_root(
            &staging,
            &root,
            &[(Status::Added, PathBuf::from("../escape.md"))],
            &Snapshot::new(),
            &td.path().join("trash"),
        )
        .is_err());
    }

    const SENTINEL: &[u8] = b"OUTSIDE-ROOT-SENTINEL";

    fn staging_holds(staging: &Path, needle: &[u8]) -> bool {
        fn go(dir: &Path, needle: &[u8]) -> bool {
            for e in fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                let md = fs::symlink_metadata(&p).unwrap();
                if md.is_dir() {
                    if go(&p, needle) {
                        return true;
                    }
                } else if md.is_file() && fs::read(&p).unwrap() == needle {
                    return true;
                }
            }
            false
        }
        go(staging, needle)
    }

    #[cfg(unix)]
    fn replace_with_symlink(path: &Path, target: &Path) {
        if fs::symlink_metadata(path)
            .map(|m| m.is_dir())
            .unwrap_or(false)
        {
            fs::remove_dir_all(path).unwrap();
        } else {
            let _ = fs::remove_file(path);
        }
        symlink(target, path).unwrap();
    }

    #[test]
    fn the_walk_visits_only_directory_entries_in_the_include_list() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/a.md"), "docs");
        put(&root.join("docs/b.md"), "docs-b");
        put(&root.join("secrets/x.md"), "secret");
        put(&root.join("CLAUDE.md"), "hi");

        to_staging(&root, &staging, &["docs/", "CLAUDE.md"], "");

        assert_eq!(
            files(&staging),
            vec![
                "CLAUDE.md".to_string(),
                "docs/a.md".to_string(),
                "docs/b.md".to_string(),
            ]
        );
        assert!(!staging.join("secrets").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_tracked_directory_replaced_by_a_symlink_is_not_read_or_pruned() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/a.md"), "keep-me");
        to_staging(&root, &staging, &["docs/"], "");
        assert_eq!(fs::read(staging.join("docs/a.md")).unwrap(), b"keep-me");

        let outside = td.path().join("outside");
        put(
            &outside.join("a.md"),
            std::str::from_utf8(SENTINEL).unwrap(),
        );
        replace_with_symlink(&root.join("docs"), &outside);

        let rep = to_staging(&root, &staging, &["docs/"], "");
        assert!(rep.skipped_symlinks.iter().any(|p| p == Path::new("docs")));
        assert_eq!(fs::read(staging.join("docs/a.md")).unwrap(), b"keep-me");
        assert!(!staging_holds(&staging, SENTINEL));

        // Replacement at the inspect/open boundary: a real dir becomes a
        // symlink after the component is classified, before it is opened.
        let td2 = TempDir::new().unwrap();
        let (root2, staging2) = dirs(&td2);
        put(&root2.join("docs/a.md"), "keep-me");
        put(&staging2.join("docs/a.md"), "keep-me");
        let outside2 = td2.path().join("outside");
        put(
            &outside2.join("a.md"),
            std::str::from_utf8(SENTINEL).unwrap(),
        );
        let docs = root2.join("docs");
        let outside2_clone = outside2.clone();
        let rep2 = with_replace_hook(
            move |p| {
                if p == docs.as_path() {
                    replace_with_symlink(&docs, &outside2_clone);
                }
            },
            || to_staging(&root2, &staging2, &["docs/"], ""),
        );
        assert!(rep2.skipped_symlinks.iter().any(|p| p == Path::new("docs")));
        assert_eq!(fs::read(staging2.join("docs/a.md")).unwrap(), b"keep-me");
        assert!(!staging_holds(&staging2, SENTINEL));

        // A middle directory swapped for a symlink after the walk opened it,
        // just before its child is opened: the child is opaque, never read
        // through, and its staging copy is not pruned.
        let td3 = TempDir::new().unwrap();
        let (root3, staging3) = dirs(&td3);
        put(&root3.join("docs/sub/deep/a.md"), "keep-me");
        put(&staging3.join("docs/sub/deep/a.md"), "keep-me");
        let outside3 = td3.path().join("outside");
        put(
            &outside3.join("deep/a.md"),
            std::str::from_utf8(SENTINEL).unwrap(),
        );
        let sub = root3.join("docs/sub");
        let deep = root3.join("docs/sub/deep");
        let rep3 = with_replace_hook(
            move |p| {
                if p == deep.as_path() {
                    replace_with_symlink(&sub, &outside3);
                }
            },
            || to_staging(&root3, &staging3, &["docs/"], ""),
        );
        assert!(
            rep3.skipped_symlinks
                .iter()
                .any(|p| p.starts_with("docs/sub")),
            "a mid-path swap must be opaque, got {rep3:?}"
        );
        assert_eq!(
            fs::read(staging3.join("docs/sub/deep/a.md")).unwrap(),
            b"keep-me"
        );
        assert!(!staging_holds(&staging3, SENTINEL));

        // The same swap by rename, so the walk's held fd stays valid and
        // still lists the moved real tree: the copy's own from-root open
        // refuses it, and nothing behind the symlink is read.
        let td4 = TempDir::new().unwrap();
        let (root4, staging4) = dirs(&td4);
        put(&root4.join("docs/sub/deep/a.md"), "live-edit");
        put(&staging4.join("docs/sub/deep/a.md"), "keep-me");
        let outside4 = td4.path().join("outside");
        put(
            &outside4.join("deep/a.md"),
            std::str::from_utf8(SENTINEL).unwrap(),
        );
        let moved = td4.path().join("moved");
        let sub = root4.join("docs/sub");
        let deep = root4.join("docs/sub/deep");
        let rep4 = with_replace_hook(
            move |p| {
                if p == deep.as_path() && fs::symlink_metadata(&sub).unwrap().is_dir() {
                    fs::rename(&sub, &moved).unwrap();
                    symlink(&outside4, &sub).unwrap();
                }
            },
            || to_staging(&root4, &staging4, &["docs/"], ""),
        );
        assert!(
            rep4.skipped_symlinks
                .iter()
                .any(|p| p.starts_with("docs/sub")),
            "a renamed-away middle directory must be skipped, got {rep4:?}"
        );
        assert_eq!(
            fs::read(staging4.join("docs/sub/deep/a.md")).unwrap(),
            b"keep-me"
        );
        assert!(!staging_holds(&staging4, SENTINEL));

        // The same rename swap under a warm stat cache. The moved file keeps
        // its ino and ctime, so the walk's key from the held fd hits: nothing
        // is opened or read, and staging is left as it was. The next pass's
        // walk from the root finds the symlink and goes opaque.
        let td5 = TempDir::new().unwrap();
        let (root5, staging5) = dirs(&td5);
        put(&root5.join("docs/sub/deep/a.md"), "keep-me");
        put(&staging5.join("docs/sub/deep/a.md"), "keep-me");
        let outside5 = td5.path().join("outside");
        put(
            &outside5.join("deep/a.md"),
            std::str::from_utf8(SENTINEL).unwrap(),
        );
        let mut cache = warm_cache();
        assert!(!cached(&root5, &staging5, &["docs/"], &mut cache).changed);
        assert!(cache.entries.contains_key(Path::new("docs/sub/deep/a.md")));
        let moved = td5.path().join("moved");
        let sub = root5.join("docs/sub");
        let deep = root5.join("docs/sub/deep");
        let rep5 = with_replace_hook(
            move |p| {
                if p == deep.as_path() && fs::symlink_metadata(&sub).unwrap().is_dir() {
                    fs::rename(&sub, &moved).unwrap();
                    symlink(&outside5, &sub).unwrap();
                }
            },
            || cached(&root5, &staging5, &["docs/"], &mut cache),
        );
        assert!(!rep5.changed);
        // A hit keeps the entry; a miss would have dropped it.
        assert!(cache.entries.contains_key(Path::new("docs/sub/deep/a.md")));
        assert_eq!(
            fs::read(staging5.join("docs/sub/deep/a.md")).unwrap(),
            b"keep-me"
        );
        assert!(!staging_holds(&staging5, SENTINEL));
        let rep6 = cached(&root5, &staging5, &["docs/"], &mut cache);
        assert!(
            rep6.skipped_symlinks
                .iter()
                .any(|p| p.starts_with("docs/sub")),
            "the pass after the swap must skip it, got {rep6:?}"
        );
        assert!(cache.entries.is_empty());
        assert_eq!(
            fs::read(staging5.join("docs/sub/deep/a.md")).unwrap(),
            b"keep-me"
        );
        assert!(!staging_holds(&staging5, SENTINEL));
    }

    /// `path` (a directory) renamed to `moved` and a junction to `target`
    /// in its place. A rename, not a delete: the walk may hold `path` open.
    #[cfg(windows)]
    fn swap_for_junction(path: &Path, moved: &Path, target: &Path) {
        fs::rename(path, moved).unwrap();
        crate::nofollow::test_links::junction(path, target);
        assert_eq!(fs::read(path.join("a.md")).unwrap(), SENTINEL);
    }

    #[cfg(windows)]
    fn sentinel_dir(td: &TempDir) -> PathBuf {
        let outside = td.path().join("outside");
        put(
            &outside.join("a.md"),
            std::str::from_utf8(SENTINEL).unwrap(),
        );
        put(
            &outside.join("deep/a.md"),
            std::str::from_utf8(SENTINEL).unwrap(),
        );
        outside
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_child_is_not_read_or_pruned_windows() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/a.md"), "keep-me");
        put(&root.join("top.md"), "top");
        to_staging(&root, &staging, &["docs/", "top.md"], "");
        assert_eq!(fs::read(staging.join("docs/a.md")).unwrap(), b"keep-me");

        let outside = sentinel_dir(&td);
        swap_for_junction(&root.join("docs"), &td.path().join("moved"), &outside);
        put(&root.join("top.md"), "top-2");

        let rep = to_staging(&root, &staging, &["docs/", "top.md"], "");
        assert!(
            rep.skipped_symlinks.iter().any(|p| p == Path::new("docs")),
            "{rep:?}"
        );
        assert_eq!(fs::read(staging.join("top.md")).unwrap(), b"top-2");
        assert_eq!(fs::read(staging.join("docs/a.md")).unwrap(), b"keep-me");
        assert!(!staging_holds(&staging, SENTINEL));
        assert_eq!(fs::read(outside.join("a.md")).unwrap(), SENTINEL);
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn a_junction_swapped_in_mid_walk_is_not_read_or_pruned_windows() {
        // Before the tracked directory itself is opened.
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/a.md"), "live");
        put(&root.join("top.md"), "top");
        put(&staging.join("docs/a.md"), "keep-me");
        let outside = sentinel_dir(&td);
        let (docs, moved, target) = (root.join("docs"), td.path().join("moved"), outside.clone());
        let rep = with_replace_hook(
            move |p| {
                if p == docs.as_path() && !moved.exists() {
                    swap_for_junction(&docs, &moved, &target);
                }
            },
            || to_staging(&root, &staging, &["docs/", "top.md"], ""),
        );
        assert!(
            rep.skipped_symlinks.iter().any(|p| p == Path::new("docs")),
            "{rep:?}"
        );
        assert_eq!(fs::read(staging.join("top.md")).unwrap(), b"top");
        assert_eq!(fs::read(staging.join("docs/a.md")).unwrap(), b"keep-me");
        assert!(!staging_holds(&staging, SENTINEL));

        // A middle directory the walk already holds open, just before a
        // child under it is opened.
        let td2 = TempDir::new().unwrap();
        let (root2, staging2) = dirs(&td2);
        put(&root2.join("docs/sub/deep/a.md"), "live-edit");
        put(&staging2.join("docs/sub/deep/a.md"), "keep-me");
        let outside2 = sentinel_dir(&td2);
        let sub = root2.join("docs/sub");
        let deep = root2.join("docs/sub/deep");
        let moved2 = td2.path().join("moved");
        let rep2 = with_replace_hook(
            move |p| {
                if p == deep.as_path() && !moved2.exists() {
                    swap_for_junction(&sub, &moved2, &outside2);
                }
            },
            || to_staging(&root2, &staging2, &["docs/"], ""),
        );
        assert!(
            rep2.skipped_symlinks
                .iter()
                .any(|p| p.starts_with("docs/sub")),
            "a mid-path swap must be opaque, got {rep2:?}"
        );
        assert_eq!(
            fs::read(staging2.join("docs/sub/deep/a.md")).unwrap(),
            b"keep-me"
        );
        assert!(!staging_holds(&staging2, SENTINEL));

        // After inspect said "directory", before the listing open.
        let td3 = TempDir::new().unwrap();
        let (root3, staging3) = dirs(&td3);
        put(&root3.join("docs/a.md"), "live");
        put(&staging3.join("docs/a.md"), "keep-me");
        let outside3 = sentinel_dir(&td3);
        let docs3 = root3.join("docs");
        let moved3 = td3.path().join("moved");
        let rep3 = with_listing_hook(
            move |p| {
                if p == docs3.as_path() && !moved3.exists() {
                    swap_for_junction(&docs3, &moved3, &outside3);
                }
            },
            || to_staging(&root3, &staging3, &["docs/"], ""),
        );
        assert!(
            rep3.skipped_symlinks.iter().any(|p| p == Path::new("docs")),
            "listing-time replacement must be opaque, got {rep3:?}"
        );
        assert_eq!(fs::read(staging3.join("docs/a.md")).unwrap(), b"keep-me");
        assert!(!staging_holds(&staging3, SENTINEL));
    }

    #[cfg(windows)]
    #[test]
    fn an_explicit_file_under_a_junction_ancestor_is_not_read_windows() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("top.md"), "top");
        put(&staging.join(".github/a.md"), "old-staged");
        let outside = sentinel_dir(&td);
        crate::nofollow::test_links::junction(&root.join(".github"), &outside);
        assert_eq!(fs::read(root.join(".github/a.md")).unwrap(), SENTINEL);

        let rep = to_staging(&root, &staging, &[".github/a.md", "top.md"], "");
        assert!(
            rep.skipped_symlinks
                .iter()
                .any(|p| p == Path::new(".github")),
            "{rep:?}"
        );
        assert_eq!(fs::read(staging.join("top.md")).unwrap(), b"top");
        assert_eq!(
            fs::read(staging.join(".github/a.md")).unwrap(),
            b"old-staged"
        );
        assert!(!staging_holds(&staging, SENTINEL));
    }

    /// A junction as the root, or on the root's own path, fails the pass:
    /// nothing is listed through it and staging is left exactly as it was.
    #[cfg(windows)]
    #[test]
    fn a_junction_root_or_root_ancestor_fails_the_pass_windows() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/a.md"), "live");
        to_staging(&root, &staging, &["docs/"], "");
        assert_eq!(fs::read(staging.join("docs/a.md")).unwrap(), b"live");

        let outside = sentinel_dir(&td);
        put(
            &outside.join("inner/docs/a.md"),
            std::str::from_utf8(SENTINEL).unwrap(),
        );
        let link = td.path().join("link");
        crate::nofollow::test_links::junction(&link, &outside);
        for bad in [link.clone(), link.join("inner")] {
            assert!(bad.join("a.md").exists() || bad.join("docs/a.md").exists());
            let got = root_to_staging(
                &bad,
                &staging,
                &tracked(&["docs/"]),
                "",
                Limits::default(),
                None,
            );
            assert!(got.is_err(), "{}: {got:?}", bad.display());
            assert_eq!(fs::read(staging.join("docs/a.md")).unwrap(), b"live");
            assert!(!staging_holds(&staging, SENTINEL));
            let m = measure_tree(&bad, Path::new(""), "", Limits::default()).unwrap();
            assert_eq!(m.bytes, 0, "{}", bad.display());
        }
        assert_eq!(fs::read(outside.join("inner/docs/a.md")).unwrap(), SENTINEL);
    }

    /// Bug regression: `<root>.` (and `<root> `) reaches the root through
    /// Win32, which drops a trailing dot or space, while the no-follow walk
    /// opens the name exactly and finds nothing. The pass fails; it never
    /// reads the root as empty and prunes staging.
    #[cfg(windows)]
    #[test]
    fn a_root_reached_only_through_a_win32_alias_fails_the_pass_windows() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/a.md"), "live");
        to_staging(&root, &staging, &["docs/"], "");
        assert_eq!(fs::read(staging.join("docs/a.md")).unwrap(), b"live");

        for alias in [".", " "] {
            let mut bad = root.clone().into_os_string();
            bad.push(alias);
            let bad = PathBuf::from(bad);
            assert!(fs::symlink_metadata(&bad).unwrap().is_dir(), "{bad:?}");
            let got = root_to_staging(
                &bad,
                &staging,
                &tracked(&["docs/"]),
                "",
                Limits::default(),
                None,
            );
            assert!(got.is_err(), "{bad:?}: {got:?}");
            assert_eq!(fs::read(staging.join("docs/a.md")).unwrap(), b"live");
        }
    }

    #[cfg(windows)]
    #[test]
    fn file_and_directory_symlinks_are_opaque_in_the_walk_windows() {
        use std::os::windows::fs::{symlink_dir, symlink_file};
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("ok.md"), "ok");
        put(&staging.join("f.md"), "old-f");
        put(&staging.join("d/a.md"), "old-d");
        let outside = sentinel_dir(&td);
        // Developer Mode is on in the test VM: a failure here is a failure.
        symlink_file(outside.join("a.md"), root.join("f.md")).unwrap();
        symlink_dir(&outside, root.join("d")).unwrap();
        assert_eq!(fs::read(root.join("f.md")).unwrap(), SENTINEL);
        assert_eq!(fs::read(root.join("d/a.md")).unwrap(), SENTINEL);

        let rep = to_staging(&root, &staging, &["ok.md", "f.md", "d/"], "");
        for p in ["f.md", "d"] {
            assert!(
                rep.skipped_symlinks.iter().any(|s| s == Path::new(p)),
                "{p}: {rep:?}"
            );
        }
        assert_eq!(fs::read(staging.join("ok.md")).unwrap(), b"ok");
        assert_eq!(fs::read(staging.join("f.md")).unwrap(), b"old-f");
        assert_eq!(fs::read(staging.join("d/a.md")).unwrap(), b"old-d");
        assert!(!staging_holds(&staging, SENTINEL));
    }

    /// `a:b.md` names the stream `b.md` of `a` on NTFS: refused, never
    /// opened, and `a` is unchanged. `measure_tree` sizes real files.
    #[cfg(windows)]
    #[test]
    fn a_stream_name_beside_its_file_is_refused_windows() {
        let td = TempDir::new().unwrap();
        let (root, _) = dirs(&td);
        put(&root.join("a"), "plain");
        let l = Limits::default();
        assert_eq!(measure_tree(&root, Path::new("a"), "", l).unwrap().bytes, 5);
        assert_eq!(measure_tree(&root, Path::new(""), "", l).unwrap().bytes, 5);
        assert!(matches!(
            inspect(&root, Path::new("a:b.md")).unwrap(),
            Node::Opaque
        ));
        assert_eq!(
            measure_tree(&root, Path::new("a:b.md"), "", l)
                .unwrap()
                .bytes,
            0
        );
        assert_eq!(fs::read(root.join("a")).unwrap(), b"plain");
        assert_eq!(
            fs::metadata(root.join("a:b.md")).unwrap_err().kind(),
            ErrorKind::NotFound
        );
    }

    /// Listing must not follow a symlink planted after `inspect` returned
    /// `Dir`. Path-based `read_dir` would list the outside directory (empty
    /// here) and `delete_stale` would publish a deletion of every staged
    /// child.
    #[cfg(unix)]
    #[test]
    fn a_directory_replaced_after_inspect_is_not_listed_or_pruned() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/a.md"), "live");
        put(&staging.join("docs/a.md"), "keep-me");
        let outside = td.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let docs = root.join("docs");
        let outside_clone = outside.clone();
        let docs_clone = docs.clone();
        let rep = with_listing_hook(
            move |p| {
                if p == docs_clone.as_path() {
                    replace_with_symlink(&docs_clone, &outside_clone);
                }
            },
            || to_staging(&root, &staging, &["docs/"], ""),
        );
        assert!(
            rep.skipped_symlinks.iter().any(|p| p == Path::new("docs")),
            "listing-time replacement must be opaque, got {rep:?}"
        );
        assert_eq!(fs::read(staging.join("docs/a.md")).unwrap(), b"keep-me");
        assert!(!staging_holds(&staging, SENTINEL));

        // A middle directory the walk already holds open is swapped for a
        // symlink just before a directory under it is listed: opaque, never
        // read through, and staging below it is not pruned.
        let td2 = TempDir::new().unwrap();
        let (root2, staging2) = dirs(&td2);
        put(&root2.join("docs/sub/deep/a.md"), "keep-me");
        put(&staging2.join("docs/sub/deep/a.md"), "keep-me");
        let outside2 = td2.path().join("outside");
        put(
            &outside2.join("deep/a.md"),
            std::str::from_utf8(SENTINEL).unwrap(),
        );
        let sub = root2.join("docs/sub");
        let deep = root2.join("docs/sub/deep");
        let rep2 = with_listing_hook(
            move |p| {
                if p == deep.as_path() {
                    replace_with_symlink(&sub, &outside2);
                }
            },
            || to_staging(&root2, &staging2, &["docs/"], ""),
        );
        assert!(
            rep2.skipped_symlinks
                .iter()
                .any(|p| p.starts_with("docs/sub")),
            "a mid-path swap must be opaque, got {rep2:?}"
        );
        assert_eq!(
            fs::read(staging2.join("docs/sub/deep/a.md")).unwrap(),
            b"keep-me"
        );
        assert!(!staging_holds(&staging2, SENTINEL));
    }

    #[cfg(unix)]
    #[test]
    fn an_explicit_file_under_a_symlink_ancestor_is_not_read_or_published() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(
            &staging.join(".github/copilot-instructions.md"),
            "old-staged",
        );

        let outside = td.path().join("outside");
        put(
            &outside.join("copilot-instructions.md"),
            std::str::from_utf8(SENTINEL).unwrap(),
        );
        symlink(&outside, root.join(".github")).unwrap();

        let rep = to_staging(&root, &staging, &[".github/copilot-instructions.md"], "");
        assert!(rep
            .skipped_symlinks
            .iter()
            .any(|p| p == Path::new(".github")));
        assert_eq!(
            fs::read(staging.join(".github/copilot-instructions.md")).unwrap(),
            b"old-staged"
        );
        assert!(!staging_holds(&staging, SENTINEL));

        let td2 = TempDir::new().unwrap();
        let (root2, staging2) = dirs(&td2);
        put(&root2.join(".github/copilot-instructions.md"), "safe");
        put(
            &staging2.join(".github/copilot-instructions.md"),
            "old-staged",
        );
        let outside2 = td2.path().join("outside");
        put(
            &outside2.join("copilot-instructions.md"),
            std::str::from_utf8(SENTINEL).unwrap(),
        );
        let github = root2.join(".github");
        let outside2_clone = outside2.clone();
        let rep2 = with_replace_hook(
            move |p| {
                if p == github.as_path() {
                    replace_with_symlink(&github, &outside2_clone);
                }
            },
            || to_staging(&root2, &staging2, &[".github/copilot-instructions.md"], ""),
        );
        assert!(rep2
            .skipped_symlinks
            .iter()
            .any(|p| p == Path::new(".github")));
        assert_eq!(
            fs::read(staging2.join(".github/copilot-instructions.md")).unwrap(),
            b"old-staged"
        );
        assert!(!staging_holds(&staging2, SENTINEL));
    }

    #[test]
    fn an_ignored_explicit_file_is_pruned() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("secret.md"), "live");
        put(&staging.join("secret.md"), "staged");

        to_staging(&root, &staging, &["secret.md"], "secret.md\n");
        assert!(!staging.join("secret.md").exists());
    }

    #[test]
    fn a_missing_tracked_directory_publishes_deletions_without_failing() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&staging.join("docs/a.md"), "gone");
        put(&root.join("keep.md"), "keep");

        to_staging(&root, &staging, &["docs/", "keep.md"], "");
        assert!(!staging.join("docs/a.md").exists());
        assert_eq!(fs::read(staging.join("keep.md")).unwrap(), b"keep");
    }

    /// macOS "Optimize Mac Storage" swaps a tracked file for `.x.md.icloud`:
    /// that is not a deletion, and the placeholder is not a file to track.
    #[cfg(unix)]
    #[test]
    fn an_evicted_file_keeps_its_staging_copy_and_its_placeholder_is_not_tracked() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/x.md"), "original");
        put(&root.join("docs/y.md"), "gone");
        to_staging(&root, &staging, &["docs/"], "");

        fs::remove_file(root.join("docs/x.md")).unwrap();
        put(&root.join("docs/.x.md.icloud"), "stub");
        let rep = to_staging(&root, &staging, &["docs/"], "");

        assert_eq!(fs::read(staging.join("docs/x.md")).unwrap(), b"original");
        assert!(!staging.join("docs/.x.md.icloud").exists());
        assert_eq!(rep.evicted, vec![PathBuf::from("docs/x.md")]);
        assert!(!rep.changed);

        // Only a regular file is a placeholder: beside a symlink of that
        // name, a missing file is an ordinary deletion.
        fs::remove_file(root.join("docs/y.md")).unwrap();
        std::os::unix::fs::symlink("x.md", root.join("docs/.y.md.icloud")).unwrap();
        let rep = to_staging(&root, &staging, &["docs/"], "");

        assert_eq!(rep.evicted, vec![PathBuf::from("docs/x.md")]);
        assert!(!staging.join("docs/y.md").exists());
        assert!(rep.changed);
    }

    #[test]
    fn a_tracked_entry_kind_change_preserves_staging() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&staging.join("docs/a.md"), "keep");
        put(&root.join("docs"), "now a file");

        to_staging(&root, &staging, &["docs/"], "");
        assert_eq!(fs::read(staging.join("docs/a.md")).unwrap(), b"keep");
    }

    #[test]
    fn deleting_a_nested_explicit_file_prunes_only_that_file() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join(".github/copilot-instructions.md"), "live");
        put(&root.join(".github/other.md"), "sibling-live");
        put(&staging.join(".github/copilot-instructions.md"), "staged");
        put(&staging.join(".github/other.md"), "sibling-staged");

        to_staging(&root, &staging, &[".github/copilot-instructions.md"], "");
        assert_eq!(
            fs::read(staging.join(".github/copilot-instructions.md")).unwrap(),
            b"live"
        );
        assert_eq!(
            fs::read(staging.join(".github/other.md")).unwrap(),
            b"sibling-staged"
        );

        fs::remove_file(root.join(".github/copilot-instructions.md")).unwrap();
        to_staging(&root, &staging, &[".github/copilot-instructions.md"], "");
        assert!(!staging.join(".github/copilot-instructions.md").exists());
        assert_eq!(
            fs::read(staging.join(".github/other.md")).unwrap(),
            b"sibling-staged"
        );
    }

    #[test]
    fn deleting_a_file_under_a_nested_directory_entry_is_synced() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join(".kiro/steering/a.md"), "a");
        put(&root.join(".kiro/steering/b.md"), "b");
        put(&root.join(".kiro/hooks/x.md"), "hook");
        put(&staging.join(".kiro/steering/a.md"), "a");
        put(&staging.join(".kiro/steering/b.md"), "b");
        put(&staging.join(".kiro/hooks/x.md"), "hook-staged");

        to_staging(&root, &staging, &[".kiro/steering/"], "");
        assert_eq!(
            files(&staging)
                .into_iter()
                .filter(|p| p.starts_with(".kiro/steering/"))
                .collect::<Vec<_>>(),
            vec![
                ".kiro/steering/a.md".to_string(),
                ".kiro/steering/b.md".to_string()
            ]
        );
        assert_eq!(
            fs::read(staging.join(".kiro/hooks/x.md")).unwrap(),
            b"hook-staged"
        );

        fs::remove_file(root.join(".kiro/steering/a.md")).unwrap();
        to_staging(&root, &staging, &[".kiro/steering/"], "");
        assert!(!staging.join(".kiro/steering/a.md").exists());
        assert_eq!(fs::read(staging.join(".kiro/steering/b.md")).unwrap(), b"b");
        assert_eq!(
            fs::read(staging.join(".kiro/hooks/x.md")).unwrap(),
            b"hook-staged"
        );
    }

    #[test]
    fn untracking_an_entry_leaves_its_blobs_in_staging() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("a.md"), "a");
        put(&root.join("b.md"), "b");

        to_staging(&root, &staging, &["a.md", "b.md"], "");
        assert_eq!(fs::read(staging.join("b.md")).unwrap(), b"b");

        to_staging(&root, &staging, &["a.md"], "");
        assert_eq!(
            fs::read(staging.join("b.md")).unwrap(),
            b"b",
            "untracking must not prune the leftover blob from staging"
        );
        assert_eq!(fs::read(staging.join("a.md")).unwrap(), b"a");
    }

    #[test]
    fn an_ignored_file_inside_a_tracked_directory_is_still_pruned() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/keep.md"), "keep");
        put(&root.join("docs/secret.log"), "leak");
        put(&staging.join("docs/keep.md"), "keep");
        put(&staging.join("docs/secret.log"), "leak");

        to_staging(&root, &staging, &["docs/"], "*.log\n");
        assert_eq!(files(&staging), vec!["docs/keep.md".to_string()]);
    }

    #[test]
    fn a_file_over_the_limit_is_not_mirrored_and_is_reported() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/small.md"), "ok");
        put(&root.join("docs/big.md"), "too-big!!");
        let rep = to_staging_with(&root, &staging, &["docs/"], "", tiny_limits(8));
        assert_eq!(files(&staging), vec!["docs/small.md".to_string()]);
        assert_eq!(
            rep.skipped_too_large,
            vec![(PathBuf::from("docs/big.md"), b"too-big!!".len() as u64)]
        );
        assert!(!staging.join("docs/big.md").exists());
    }

    #[test]
    fn a_file_exactly_at_the_limit_is_still_mirrored() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/exact.md"), "12345678");
        let rep = to_staging_with(&root, &staging, &["docs/"], "", tiny_limits(8));
        assert_eq!(files(&staging), vec!["docs/exact.md".to_string()]);
        assert!(rep.skipped_too_large.is_empty());
        assert_eq!(
            fs::read(staging.join("docs/exact.md")).unwrap(),
            b"12345678"
        );
    }

    #[test]
    fn a_tracked_file_that_grows_past_the_limit_is_not_deleted_from_staging() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("docs/grow.md"), "tiny");
        to_staging_with(&root, &staging, &["docs/"], "", tiny_limits(8));
        assert_eq!(fs::read(staging.join("docs/grow.md")).unwrap(), b"tiny");

        put(&root.join("docs/grow.md"), "now-far-too-large");
        let rep = to_staging_with(&root, &staging, &["docs/"], "", tiny_limits(8));
        assert_eq!(
            fs::read(staging.join("docs/grow.md")).unwrap(),
            b"tiny",
            "staging must keep the last-good copy when the live file grows past the limit"
        );
        assert_eq!(
            rep.skipped_too_large,
            vec![(
                PathBuf::from("docs/grow.md"),
                b"now-far-too-large".len() as u64
            )]
        );
    }

    #[test]
    fn an_explicit_file_that_grows_over_the_limit_is_opaque() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("notes.md"), "ok");
        to_staging_with(&root, &staging, &["notes.md"], "", tiny_limits(8));
        assert_eq!(fs::read(staging.join("notes.md")).unwrap(), b"ok");

        put(&root.join("notes.md"), "now-too-big");
        let rep = to_staging_with(&root, &staging, &["notes.md"], "", tiny_limits(8));
        assert_eq!(fs::read(staging.join("notes.md")).unwrap(), b"ok");
        assert_eq!(rep.skipped_too_large, vec![(PathBuf::from("notes.md"), 11)]);
        assert!(staging.join("notes.md").is_file());
    }

    #[test]
    fn an_explicit_file_obeys_ignore_and_size_checks() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        put(&root.join("ok.md"), "keep");
        put(&root.join("secret.log"), "leak");
        put(&root.join("big.md"), "too-big!!");
        put(&staging.join("secret.log"), "stale");
        put(&staging.join("big.md"), "stale-big");

        let rep = to_staging_with(
            &root,
            &staging,
            &["ok.md", "secret.log", "big.md"],
            "*.log\n",
            tiny_limits(8),
        );
        assert_eq!(
            files(&staging),
            vec!["big.md".to_string(), "ok.md".to_string()]
        );
        assert_eq!(fs::read(staging.join("ok.md")).unwrap(), b"keep");
        assert_eq!(
            fs::read(staging.join("big.md")).unwrap(),
            b"stale-big",
            "an over-limit explicit file is opaque, not pruned"
        );
        assert!(
            !staging.join("secret.log").exists(),
            "an ignored explicit file is still pruned"
        );
        assert_eq!(
            rep.skipped_too_large,
            vec![(PathBuf::from("big.md"), b"too-big!!".len() as u64)]
        );
    }

    // --- restore_to_root ----------------------------------------------------

    /// A root, a 0600 trash copy at `<td>/trash/<rel>` holding `body`, and the
    /// displaced pass folder a replaced live file is kept in.
    fn restore_dirs(td: &TempDir, rel: &str, body: &str) -> (PathBuf, PathBuf, PathBuf) {
        let (root, _) = dirs(td);
        let src = td.path().join("trash").join(rel);
        put(&src, body);
        #[cfg(unix)]
        chmod(&src, 0o600);
        (root, src, td.path().join("displaced"))
    }

    #[test]
    fn restore_writes_a_missing_file_with_parents() {
        let td = TempDir::new().unwrap();
        let (root, src, displaced) = restore_dirs(&td, "docs/deep/a.md", "kept");

        let out = restore_to_root(
            &root,
            Path::new("docs/deep/a.md"),
            &src,
            &displaced,
            OnExisting::Ask,
        )
        .unwrap();

        assert_eq!(out, Restored::Written(PathBuf::from("docs/deep/a.md")));
        assert_eq!(fs::read(root.join("docs/deep/a.md")).unwrap(), b"kept");
        assert!(!displaced.exists());
    }

    #[test]
    fn restore_asks_when_a_different_live_file_exists() {
        let td = TempDir::new().unwrap();
        let (root, src, displaced) = restore_dirs(&td, "a.md", "old");
        put(&root.join("a.md"), "live");

        let out =
            restore_to_root(&root, Path::new("a.md"), &src, &displaced, OnExisting::Ask).unwrap();

        assert_eq!(out, Restored::Exists);
        assert_eq!(fs::read(root.join("a.md")).unwrap(), b"live");
        assert_eq!(files(&root), vec!["a.md".to_string()]);
        assert!(!displaced.exists());
    }

    #[cfg(unix)]
    #[test]
    fn restore_replace_trashes_the_live_file_first_then_overwrites() {
        let td = TempDir::new().unwrap();
        let (root, src, displaced) = restore_dirs(&td, "docs/a.md", "old");
        put(&root.join("docs/a.md"), "live");

        let out = restore_to_root(
            &root,
            Path::new("docs/a.md"),
            &src,
            &displaced,
            OnExisting::Replace,
        )
        .unwrap();

        assert_eq!(out, Restored::Written(PathBuf::from("docs/a.md")));
        assert_eq!(fs::read(root.join("docs/a.md")).unwrap(), b"old");
        assert_eq!(fs::read(displaced.join("docs/a.md")).unwrap(), b"live");
        assert_eq!(mode_of(&displaced.join("docs/a.md")), 0o600);
    }

    #[test]
    fn restore_replace_aborts_before_the_live_file_when_the_trash_copy_fails() {
        let td = TempDir::new().unwrap();
        let (root, src, displaced) = restore_dirs(&td, "docs/a.md", "old");
        put(&root.join("docs/a.md"), "live");
        // A regular file where the displaced pass needs a directory.
        put(&displaced.join("docs"), "in the way");

        let res = restore_to_root(
            &root,
            Path::new("docs/a.md"),
            &src,
            &displaced,
            OnExisting::Replace,
        );

        assert!(res.is_err());
        assert_eq!(fs::read(root.join("docs/a.md")).unwrap(), b"live");
    }

    /// A Keep both copy takes the live file's permissions, so the old bytes of
    /// a 0600 `settings.json` never land in a world-readable sibling.
    #[cfg(unix)]
    #[test]
    fn restore_keep_both_keeps_the_live_files_private_mode() {
        let td = TempDir::new().unwrap();
        let (root, src, displaced) = restore_dirs(&td, "settings.json", "old");
        put(&root.join("settings.json"), "live");
        chmod(&root.join("settings.json"), 0o600);
        let out = restore_to_root(
            &root,
            Path::new("settings.json"),
            &src,
            &displaced,
            OnExisting::KeepBoth,
        )
        .unwrap();
        assert_eq!(
            out,
            Restored::Written(PathBuf::from("settings.restored.json"))
        );
        assert_eq!(mode_of(&root.join("settings.restored.json")), 0o600);

        // Only the exec bit follows the trash copy, set the way a sync
        // overwrite sets it (`write_atomic`).
        let src = td.path().join("trash/run.sh");
        put(&src, "old");
        chmod(&src, 0o700);
        put(&root.join("run.sh"), "live");
        chmod(&root.join("run.sh"), 0o640);
        restore_to_root(
            &root,
            Path::new("run.sh"),
            &src,
            &displaced,
            OnExisting::KeepBoth,
        )
        .unwrap();
        assert_eq!(mode_of(&root.join("run.restored.sh")), 0o751);
    }

    #[cfg(unix)]
    #[test]
    fn restore_keep_both_writes_a_restored_sibling_numbered_if_taken() {
        let td = TempDir::new().unwrap();
        let (root, src, displaced) = restore_dirs(&td, "docs/a.md", "old");
        put(&root.join("docs/a.md"), "live");
        let rel = Path::new("docs/a.md");

        let first = restore_to_root(&root, rel, &src, &displaced, OnExisting::KeepBoth).unwrap();
        let second = restore_to_root(&root, rel, &src, &displaced, OnExisting::KeepBoth).unwrap();

        assert_eq!(
            first,
            Restored::Written(PathBuf::from("docs/a.restored.md"))
        );
        assert_eq!(
            second,
            Restored::Written(PathBuf::from("docs/a.restored.1.md"))
        );
        assert_eq!(fs::read(root.join("docs/a.md")).unwrap(), b"live");
        assert_eq!(fs::read(root.join("docs/a.restored.md")).unwrap(), b"old");
        assert_eq!(fs::read(root.join("docs/a.restored.1.md")).unwrap(), b"old");
        assert_eq!(mode_of(&root.join("docs/a.restored.md")), 0o644);
        assert!(!displaced.exists());

        // No extension, and a dotfile: the suffix goes on the whole name.
        for (name, sibling) in [
            ("Makefile", "Makefile.restored"),
            (".envrc", ".envrc.restored"),
        ] {
            let src = td.path().join("trash").join(name);
            put(&src, "old");
            put(&root.join(name), "live");
            let out = restore_to_root(
                &root,
                Path::new(name),
                &src,
                &displaced,
                OnExisting::KeepBoth,
            )
            .unwrap();
            assert_eq!(out, Restored::Written(PathBuf::from(sibling)));
            assert_eq!(fs::read(root.join(name)).unwrap(), b"live");
        }
    }

    #[cfg(unix)]
    #[test]
    fn restore_keep_both_never_follows_a_planted_sibling_symlink() {
        let td = TempDir::new().unwrap();
        let (root, src, displaced) = restore_dirs(&td, "a.md", "old");
        put(&root.join("a.md"), "live");
        let outside = td.path().join("outside.md");
        put(&outside, "outside");
        symlink(&outside, root.join("a.restored.md")).unwrap();

        let out = restore_to_root(
            &root,
            Path::new("a.md"),
            &src,
            &displaced,
            OnExisting::KeepBoth,
        )
        .unwrap();

        assert_eq!(out, Restored::Written(PathBuf::from("a.restored.1.md")));
        assert_eq!(fs::read(&outside).unwrap(), b"outside");
    }

    #[test]
    fn restore_same_bytes_is_a_no_op() {
        let td = TempDir::new().unwrap();
        let (root, src, displaced) = restore_dirs(&td, "a.md", "same");
        put(&root.join("a.md"), "same");

        for on_existing in [OnExisting::Ask, OnExisting::Replace, OnExisting::KeepBoth] {
            let out =
                restore_to_root(&root, Path::new("a.md"), &src, &displaced, on_existing).unwrap();
            assert_eq!(out, Restored::Same);
        }
        assert_eq!(files(&root), vec!["a.md".to_string()]);
        assert!(!displaced.exists());
    }

    #[cfg(unix)]
    #[test]
    fn restore_never_follows_a_symlinked_root_or_ancestor() {
        let td = TempDir::new().unwrap();
        let (root, src, displaced) = restore_dirs(&td, "docs/a.md", "old");
        let outside = td.path().join("outside");
        put(&outside.join("keep.md"), "user data");
        symlink(&outside, root.join("docs")).unwrap();
        let link = td.path().join("link");
        symlink(&outside, &link).unwrap();

        for on_existing in [OnExisting::Ask, OnExisting::Replace, OnExisting::KeepBoth] {
            let rel = Path::new("docs/a.md");
            let out = restore_to_root(&root, rel, &src, &displaced, on_existing).unwrap();
            assert_eq!(out, Restored::Skipped);
            let out =
                restore_to_root(&link, Path::new("a.md"), &src, &displaced, on_existing).unwrap();
            assert_eq!(out, Restored::Skipped);
        }
        assert_eq!(files(&outside), vec!["keep.md".to_string()]);
        assert!(!displaced.exists());
    }

    #[test]
    fn restore_skips_protected_names() {
        let td = TempDir::new().unwrap();
        let (root, _, displaced) = restore_dirs(&td, "a.md", "old");

        for rel in [
            ".dotloreproject",
            ".dotloreignore",
            "docs/a.conflict-dev1.md",
            ".git/config",
            "a.md.dotlore-tmp",
        ] {
            let src = td.path().join("trash").join(rel);
            put(&src, "old");
            let out = restore_to_root(&root, Path::new(rel), &src, &displaced, OnExisting::Replace)
                .unwrap();
            assert_eq!(out, Restored::Skipped, "{rel}");
        }
        assert!(files(&root).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn restore_rejects_a_non_regular_source() {
        let td = TempDir::new().unwrap();
        let (root, src, displaced) = restore_dirs(&td, "a.md", "old");
        for rel in ["../a.md", "/a.md", ""] {
            let res = restore_to_root(&root, Path::new(rel), &src, &displaced, OnExisting::Ask);
            assert!(res.is_err(), "{rel}");
        }

        let link = td.path().join("trash/link.md");
        symlink(&src, &link).unwrap();
        let dir = td.path().join("trash/dir.md");
        fs::create_dir_all(&dir).unwrap();
        for bad in [&link, &dir] {
            let err = restore_to_root(&root, Path::new("a.md"), bad, &displaced, OnExisting::Ask)
                .unwrap_err();
            assert!(err.to_string().contains("not a regular file"), "{err}");
        }
        assert!(files(&root).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn restore_gives_the_written_file_a_normal_mode() {
        let td = TempDir::new().unwrap();
        let (root, src, displaced) = restore_dirs(&td, "a.md", "text");
        let run = td.path().join("trash/run.sh");
        put(&run, "#!/bin/sh");
        chmod(&run, 0o700);

        restore_to_root(&root, Path::new("a.md"), &src, &displaced, OnExisting::Ask).unwrap();
        restore_to_root(
            &root,
            Path::new("run.sh"),
            &run,
            &displaced,
            OnExisting::Ask,
        )
        .unwrap();

        assert_eq!(mode_of(&root.join("a.md")), 0o644);
        assert_eq!(mode_of(&root.join("run.sh")), 0o755);
    }

    // --- restore_state_to_root ----------------------------------------------

    fn state(body: &str, executable: bool) -> FileState {
        FileState {
            bytes: body.as_bytes().to_vec(),
            executable: exec_bit(executable),
        }
    }

    #[cfg(unix)]
    #[test]
    fn restore_state_writes_a_missing_file_with_parents_and_its_exec_bit() {
        let td = TempDir::new().unwrap();
        let (root, _) = dirs(&td);
        let displaced = td.path().join("displaced");

        for (rel, exec, mode) in [
            ("docs/deep/a.md", false, 0o644),
            ("bin/run.sh", true, 0o755),
        ] {
            let out = restore_state_to_root(
                &root,
                Path::new(rel),
                &state("kept", exec),
                &displaced,
                OnExisting::Ask,
            )
            .unwrap();
            assert_eq!(out, Restored::Written(PathBuf::from(rel)));
            assert_eq!(fs::read(root.join(rel)).unwrap(), b"kept");
            assert_eq!(mode_of(&root.join(rel)), mode, "{rel}");
        }
        assert!(!displaced.exists());
    }

    #[test]
    fn restore_state_same_bytes_is_a_no_op() {
        let td = TempDir::new().unwrap();
        let (root, _) = dirs(&td);
        let displaced = td.path().join("displaced");
        put(&root.join("a.md"), "same");

        for on_existing in [OnExisting::Ask, OnExisting::Replace, OnExisting::KeepBoth] {
            let out = restore_state_to_root(
                &root,
                Path::new("a.md"),
                &state("same", false),
                &displaced,
                on_existing,
            )
            .unwrap();
            assert_eq!(out, Restored::Same);
        }
        assert_eq!(files(&root), vec!["a.md".to_string()]);
        assert!(!displaced.exists());
    }

    #[cfg(unix)]
    #[test]
    fn restore_state_replace_trashes_the_live_file_first_then_overwrites() {
        let td = TempDir::new().unwrap();
        let (root, _) = dirs(&td);
        let displaced = td.path().join("displaced");
        put(&root.join("docs/a.md"), "live");

        let out = restore_state_to_root(
            &root,
            Path::new("docs/a.md"),
            &state("old", false),
            &displaced,
            OnExisting::Replace,
        )
        .unwrap();

        assert_eq!(out, Restored::Written(PathBuf::from("docs/a.md")));
        assert_eq!(fs::read(root.join("docs/a.md")).unwrap(), b"old");
        assert_eq!(fs::read(displaced.join("docs/a.md")).unwrap(), b"live");
        assert_eq!(mode_of(&displaced.join("docs/a.md")), 0o600);
    }

    #[test]
    fn restore_state_keep_both_writes_a_restored_sibling() {
        let td = TempDir::new().unwrap();
        let (root, _) = dirs(&td);
        let displaced = td.path().join("displaced");
        put(&root.join("docs/a.md"), "live");

        let out = restore_state_to_root(
            &root,
            Path::new("docs/a.md"),
            &state("old", false),
            &displaced,
            OnExisting::KeepBoth,
        )
        .unwrap();

        assert_eq!(out, Restored::Written(PathBuf::from("docs/a.restored.md")));
        assert_eq!(fs::read(root.join("docs/a.md")).unwrap(), b"live");
        assert_eq!(fs::read(root.join("docs/a.restored.md")).unwrap(), b"old");
        assert!(!displaced.exists());
    }

    #[cfg(unix)]
    #[test]
    fn restore_state_refuses_unsafe_rels_protected_names_and_symlinked_ancestors() {
        let td = TempDir::new().unwrap();
        let (root, _) = dirs(&td);
        let displaced = td.path().join("displaced");
        let old = state("old", false);
        let outside = td.path().join("outside");
        put(&outside.join("keep.md"), "user data");
        symlink(&outside, root.join("docs")).unwrap();

        for rel in ["../a.md", "/a.md", ""] {
            let res =
                restore_state_to_root(&root, Path::new(rel), &old, &displaced, OnExisting::Ask);
            assert!(res.is_err(), "{rel}");
        }
        for rel in [".dotloreproject", "x/a.conflict-dev1.md", "docs/a.md"] {
            let out =
                restore_state_to_root(&root, Path::new(rel), &old, &displaced, OnExisting::Replace)
                    .unwrap();
            assert_eq!(out, Restored::Skipped, "{rel}");
        }
        assert_eq!(files(&outside), vec!["keep.md".to_string()]);
        assert!(!root.join(".dotloreproject").exists());
        assert!(!displaced.exists());
    }

    /// A ciphertext must never land in a live file: both live writers refuse
    /// bytes that start with the envelope magic, and leave nothing behind.
    #[test]
    fn live_writers_refuse_envelope_bytes() {
        let td = TempDir::new().unwrap();
        let mut bytes = crate::crypt::MAGIC.to_vec();
        bytes.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 7, 7, 7]);

        let dst = td.path().join("auth.json");
        assert!(write_atomic_bytes(&bytes, exec_bit(false), &dst).is_err());

        let state = FileState {
            bytes,
            executable: exec_bit(false),
        };
        let out = write_restored_sibling(td.path(), Path::new("auth.json"), &state, false);
        assert!(!matches!(out, Ok(Restored::Written(_))), "{out:?}");

        assert_eq!(files(td.path()), Vec::<String>::new());
    }

    /// A codec sealing to a fresh unlocked identity with the builtin Secret
    /// patterns; its cache lives in `<staging>/.git`.
    fn codec_for(staging: &Path) -> (Codec, crypt::Identity) {
        fs::create_dir_all(staging.join(".git")).unwrap();
        let id = crypt::generate().unwrap();
        let handle = Arc::new(std::sync::RwLock::new(Some(id.clone())));
        let codec = Codec::new(
            Some(id.recipient()),
            handle,
            SensitiveMatcher::default_secret(),
            staging,
        );
        (codec, id)
    }

    /// A fresh codec (empty in-memory cache) over the same staging and key,
    /// with `identity` loaded and `matcher` as the user's patterns.
    fn codec_like(
        codec: &Codec,
        staging: &Path,
        identity: Option<crypt::Identity>,
        matcher: SensitiveMatcher,
    ) -> Codec {
        let handle = Arc::new(std::sync::RwLock::new(identity));
        Codec::new(codec.recipient, handle, matcher, staging)
    }

    fn codec_pass(
        root: &Path,
        staging: &Path,
        keys: &[&str],
        codec: &Codec,
    ) -> Result<MirrorReport> {
        held_pass(root, staging, keys, codec, &BTreeMap::new())
    }

    fn held_pass(
        root: &Path,
        staging: &Path,
        keys: &[&str],
        codec: &Codec,
        held: &BTreeMap<PathBuf, HeldEntry>,
    ) -> Result<MirrorReport> {
        root_to_staging_codec(
            root,
            staging,
            &tracked(keys),
            "",
            Limits::default(),
            None,
            Some(codec),
            held,
        )
    }

    fn opened(id: &crypt::Identity, path: &Path) -> Vec<u8> {
        crypt::open(id, &fs::read(path).unwrap()).unwrap()
    }

    fn locked_paths(err: &anyhow::Error) -> Vec<PathBuf> {
        err.downcast_ref::<Locked>()
            .unwrap_or_else(|| panic!("not a Locked error: {err:#}"))
            .paths
            .clone()
    }

    /// Secret files are staged sealed, others as is; a staged envelope stays
    /// sealed when the matcher no longer calls it Secret (sticky); with no
    /// recipient nothing is sealed.
    #[test]
    fn codec_seals_secret_files_and_keeps_staged_envelopes_sealed() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let (codec, id) = codec_for(&staging);
        // Secret by a custom pattern: no matcher can unmark a builtin one.
        let codec = codec_like(
            &codec,
            &staging,
            Some(id.clone()),
            SensitiveMatcher::new(&["vault.txt".into()]).unwrap(),
        );
        let keys = ["vault.txt", "notes.md"];
        put(&root.join("vault.txt"), "TOKEN=1");
        put(&root.join("notes.md"), "hi");

        assert!(codec_pass(&root, &staging, &keys, &codec).unwrap().changed);
        assert!(crypt::is_envelope(
            &fs::read(staging.join("vault.txt")).unwrap()
        ));
        assert_eq!(opened(&id, &staging.join("vault.txt")), b"TOKEN=1");
        assert_eq!(fs::read(staging.join("notes.md")).unwrap(), b"hi");

        let unmatched = codec_like(
            &codec,
            &staging,
            Some(id.clone()),
            SensitiveMatcher::new(&[]).unwrap(),
        );
        put(&root.join("vault.txt"), "TOKEN=2");
        assert!(
            codec_pass(&root, &staging, &keys, &unmatched)
                .unwrap()
                .changed
        );
        assert_eq!(opened(&id, &staging.join("vault.txt")), b"TOKEN=2");

        let mut plain = codec_like(
            &codec,
            &staging,
            Some(id),
            SensitiveMatcher::default_secret(),
        );
        plain.recipient = None;
        put(&root.join("vault.txt"), "TOKEN=3");
        assert!(codec_pass(&root, &staging, &keys, &plain).unwrap().changed);
        assert_eq!(fs::read(staging.join("vault.txt")).unwrap(), b"TOKEN=3");
    }

    /// Unchanged plaintext never produces a new envelope: a cache hit keeps
    /// it, a cache miss opens and compares. A miss while locked or under
    /// another key leaves staging alone and is reported, never an error; an
    /// edit while locked is still captured when the cache knows the staged
    /// blob.
    #[test]
    fn codec_keeps_the_staged_envelope_for_unchanged_plaintext() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let (codec, id) = codec_for(&staging);
        let cache_file = staging.join(".git").join(CODEC_CACHE);
        let keys = [".netrc"];
        put(&root.join(".netrc"), "A");
        codec_pass(&root, &staging, &keys, &codec).unwrap();
        let sealed = fs::read(staging.join(".netrc")).unwrap();

        assert!(!codec_pass(&root, &staging, &keys, &codec).unwrap().changed);
        assert_eq!(fs::read(staging.join(".netrc")).unwrap(), sealed);

        fs::remove_file(&cache_file).unwrap();
        let fresh = codec_like(
            &codec,
            &staging,
            Some(id.clone()),
            SensitiveMatcher::default_secret(),
        );
        assert!(!codec_pass(&root, &staging, &keys, &fresh).unwrap().changed);
        assert_eq!(fs::read(staging.join(".netrc")).unwrap(), sealed);
        assert!(cache_file.exists());

        let other = crypt::generate().unwrap();
        fs::remove_file(&cache_file).unwrap();
        for identity in [None, Some(other)] {
            let cold = codec_like(
                &codec,
                &staging,
                identity,
                SensitiveMatcher::default_secret(),
            );
            let report = codec_pass(&root, &staging, &keys, &cold).unwrap();
            assert!(!report.changed);
            assert_eq!(report.locked, [PathBuf::from(".netrc")]);
            assert_eq!(fs::read(staging.join(".netrc")).unwrap(), sealed);
        }

        *codec.identity.write().unwrap() = None;
        put(&root.join(".netrc"), "B");
        assert!(codec_pass(&root, &staging, &keys, &codec).unwrap().changed);
        assert_eq!(opened(&id, &staging.join(".netrc")), b"B");
    }

    /// A Secret path's staged plaintext is sealed from the staged bytes even
    /// when live equals staged behind a stat-cache hit (a "Keep both" copy,
    /// Secret by its source) or the live file is never read (over the size
    /// limit); the next pass changes nothing.
    #[test]
    fn codec_reseals_staged_plaintext_of_secret_paths() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let (codec, id) = codec_for(&staging);
        let entries = tracked(&["auth.restored.json", ".npmrc"]);
        put(&root.join("auth.restored.json"), "same");
        put(&staging.join("auth.restored.json"), "same");
        put(&root.join(".npmrc"), "much longer than the limit");
        put(&staging.join(".npmrc"), "old");
        let mut cache = warm_cache();
        cache.plant(&root, &staging, Path::new("auth.restored.json"));

        let run = |cache: &mut StatCache| {
            root_to_staging_codec_cached(
                &root,
                &staging,
                &entries,
                "",
                tiny_limits(8),
                None,
                cache,
                Some(&codec),
                &BTreeMap::new(),
            )
            .unwrap()
        };
        assert!(run(&mut cache).changed);
        assert_eq!(opened(&id, &staging.join("auth.restored.json")), b"same");
        assert_eq!(opened(&id, &staging.join(".npmrc")), b"old");

        let snapshot = || {
            (
                fs::read(staging.join("auth.restored.json")).unwrap(),
                fs::read(staging.join(".npmrc")).unwrap(),
            )
        };
        let before = snapshot();
        assert!(!run(&mut cache).changed);
        assert_eq!(snapshot(), before);
    }

    /// Apply and restore write the plaintext of an envelope, and the apply
    /// teaches the cache the pair; locked, they fail with `Locked` and write
    /// nothing to the live root or the trash.
    #[test]
    fn codec_apply_and_restore_write_plaintext_or_nothing_when_locked() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let tx = td.path().join("tx");
        let trash = td.path().join("trash");
        let (codec, id) = codec_for(&staging);
        let rec = id.recipient();
        let rel = PathBuf::from(".netrc");
        put(&tx.join(&rel), "");
        fs::write(tx.join(&rel), crypt::seal(&rec, b"NEW").unwrap()).unwrap();
        put(&root.join(&rel), "OLD");
        let mut snap = Snapshot::new();
        snap.insert(
            rel.clone(),
            Some(FileState {
                bytes: b"OLD".to_vec(),
                executable: exec_bit(false),
            }),
        );
        let changes = [(Status::Modified, rel.clone())];
        let locked_codec = codec_like(&codec, &staging, None, SensitiveMatcher::default_secret());

        let err = apply_to_root_codec(&tx, &root, &changes, &snap, &trash, Some(&locked_codec))
            .unwrap_err();
        assert_eq!(locked_paths(&err), [rel.clone()]);
        assert_eq!(fs::read(root.join(&rel)).unwrap(), b"OLD");
        assert!(!trash.exists());

        let left = apply_to_root_codec(&tx, &root, &changes, &snap, &trash, Some(&codec)).unwrap();
        assert!(left.is_empty());
        assert_eq!(fs::read(root.join(&rel)).unwrap(), b"NEW");
        assert_eq!(fs::read(trash.join(&rel)).unwrap(), b"OLD");
        // The saved cache knows the applied envelope: a locked capture of
        // the unchanged live file keeps it.
        let fresh_locked = codec_like(&codec, &staging, None, SensitiveMatcher::default_secret());
        let staged = fs::read(tx.join(&rel)).unwrap();
        assert!(
            !codec_pass(&root, &tx, &[".netrc"], &fresh_locked)
                .unwrap()
                .changed
        );
        assert_eq!(fs::read(tx.join(&rel)).unwrap(), staged);

        let hist = FileState {
            bytes: crypt::seal(&rec, b"HIST").unwrap(),
            executable: exec_bit(false),
        };
        let displaced = td.path().join("displaced");
        let restore = |codec: &Codec| {
            restore_state_to_root_codec(
                &root,
                &rel,
                &hist,
                &displaced,
                OnExisting::Replace,
                Some(codec),
            )
        };
        let err = restore(&locked_codec).unwrap_err();
        assert_eq!(locked_paths(&err), [rel.clone()]);
        assert_eq!(fs::read(root.join(&rel)).unwrap(), b"NEW");
        assert!(!displaced.exists());

        assert_eq!(restore(&codec).unwrap(), Restored::Written(rel.clone()));
        assert_eq!(fs::read(root.join(&rel)).unwrap(), b"HIST");
    }

    /// `.netrc` held on a Mac whose live file holds `OLD`: staging holds
    /// the incoming envelope of `NEW` (the codec cache does not know it, as
    /// after a held apply), and the ledger entry's hold-time hash is
    /// `live_at_hold`'s.
    fn held_netrc(
        root: &Path,
        staging: &Path,
        live_at_hold: Option<&str>,
        superseded: bool,
    ) -> (
        Codec,
        crypt::Identity,
        Vec<u8>,
        BTreeMap<PathBuf, HeldEntry>,
    ) {
        let (codec, id) = codec_for(staging);
        put(&root.join(".netrc"), "OLD");
        put(&staging.join(".netrc"), "");
        let incoming = crypt::seal(&id.recipient(), b"NEW").unwrap();
        fs::write(staging.join(".netrc"), &incoming).unwrap();
        let entry = HeldEntry {
            incoming: Some("0".repeat(40)),
            previous: None,
            live: live_at_hold.map(|b| sha_hex(b.as_bytes())),
            evicted: false,
            superseded,
            from: None,
        };
        let held = BTreeMap::from([(PathBuf::from(".netrc"), entry)]);
        (codec, id, incoming, held)
    }

    /// A held path is neither copied nor reported while its live file still
    /// hashes to the hold-time value, unlocked (which would otherwise
    /// reseal the old live bytes over the incoming envelope) or locked
    /// (which would otherwise report it locked), through the stat cache
    /// too.
    #[test]
    fn a_held_path_keeps_its_staged_blob_while_the_live_file_is_unchanged() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let (codec, id, incoming, held) = held_netrc(&root, &staging, Some("OLD"), false);
        let keys = [".netrc"];

        let report = held_pass(&root, &staging, &keys, &codec, &held).unwrap();
        assert!(!report.changed);
        assert!(report.locked.is_empty());
        assert_eq!(fs::read(staging.join(".netrc")).unwrap(), incoming);

        let mut cache = warm_cache();
        cache.plant(&root, &staging, Path::new(".netrc"));
        let report = root_to_staging_codec_cached(
            &root,
            &staging,
            &tracked(&keys),
            "",
            Limits::default(),
            None,
            &mut cache,
            Some(&codec),
            &held,
        )
        .unwrap();
        assert!(!report.changed);
        assert!(cache.entries.is_empty(), "a held path was cached");

        let locked = codec_like(&codec, &staging, None, SensitiveMatcher::default_secret());
        let report = held_pass(&root, &staging, &keys, &locked, &held).unwrap();
        assert!(!report.changed);
        assert!(report.locked.is_empty());
        assert_eq!(fs::read(staging.join(".netrc")).unwrap(), incoming);
        assert_eq!(fs::read(root.join(".netrc")).unwrap(), b"OLD");
        assert_eq!(opened(&id, &staging.join(".netrc")), b"NEW");
    }

    /// A held path whose live file was absent at hold time (a new Mac that
    /// lacks it) keeps its staged envelope while it stays absent: no
    /// deletion is staged.
    #[test]
    fn a_held_path_absent_live_keeps_its_staged_envelope() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let (codec, _id, incoming, held) = held_netrc(&root, &staging, None, false);
        fs::remove_file(root.join(".netrc")).unwrap();

        let report = held_pass(&root, &staging, &[".netrc"], &codec, &held).unwrap();
        assert!(!report.changed);
        assert_eq!(fs::read(staging.join(".netrc")).unwrap(), incoming);
    }

    /// A held file edited live is staged sealed even while locked, without
    /// opening the staged envelope; a second pass before the commit keeps
    /// that envelope. A held file deleted live is removed from staging.
    #[test]
    fn an_edited_held_file_is_sealed_without_opening_the_staged_blob() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let (codec, id, incoming, held) = held_netrc(&root, &staging, Some("OLD"), false);
        let keys = [".netrc"];
        let locked = codec_like(&codec, &staging, None, SensitiveMatcher::default_secret());
        put(&root.join(".netrc"), "EDIT");

        let report = held_pass(&root, &staging, &keys, &locked, &held).unwrap();
        assert!(report.changed);
        assert!(report.locked.is_empty());
        let sealed = fs::read(staging.join(".netrc")).unwrap();
        assert_ne!(sealed, incoming);
        assert_eq!(opened(&id, &staging.join(".netrc")), b"EDIT");

        let again = held_pass(&root, &staging, &keys, &locked, &held).unwrap();
        assert!(!again.changed);
        assert_eq!(fs::read(staging.join(".netrc")).unwrap(), sealed);

        fs::remove_file(root.join(".netrc")).unwrap();
        assert!(
            held_pass(&root, &staging, &keys, &locked, &held)
                .unwrap()
                .changed
        );
        assert!(!staging.join(".netrc").exists());
    }

    /// A superseded entry mirrors as usual: the unchanged live file is
    /// compared with the staged blob and captured over it, and an absent
    /// one is removed from staging.
    #[test]
    fn a_superseded_held_entry_mirrors_as_usual() {
        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let (codec, id, _incoming, held) = held_netrc(&root, &staging, Some("OLD"), true);
        let keys = [".netrc"];

        assert!(
            held_pass(&root, &staging, &keys, &codec, &held)
                .unwrap()
                .changed
        );
        assert_eq!(opened(&id, &staging.join(".netrc")), b"OLD");

        let td = TempDir::new().unwrap();
        let (root, staging) = dirs(&td);
        let (codec, _id, _incoming, held) = held_netrc(&root, &staging, None, true);
        fs::remove_file(root.join(".netrc")).unwrap();
        assert!(
            held_pass(&root, &staging, &keys, &codec, &held)
                .unwrap()
                .changed
        );
        assert!(!staging.join(".netrc").exists());
    }

    #[test]
    fn restored_copies_map_back_to_their_sources() {
        let srcs = |rel: &str| restored_sources(Path::new(rel));
        assert_eq!(srcs(".npmrc.restored"), [PathBuf::from(".npmrc")]);
        assert_eq!(srcs("a/auth.restored.json"), [PathBuf::from("a/auth.json")]);
        assert_eq!(srcs("auth.restored.2.json"), [PathBuf::from("auth.json")]);
        assert_eq!(
            srcs("id_rsa.restored.1"),
            [PathBuf::from("id_rsa"), PathBuf::from("id_rsa.1")]
        );
        assert!(srcs("notes.md").is_empty());
    }
}
