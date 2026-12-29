//! On-disk configuration and tracked-root definitions.
//!
//! The state directory holds `config.json` (device identity, provider folder,
//! tracked roots), a `tmp/` scratch dir and the `lock` file that keeps
//! concurrent engine entry points off the same staging repos.
//! Every entry point takes `home` explicitly; [`default_home`] is the only
//! place that decides where state lives from the environment, and only
//! `main.rs` calls it. (`git::Git::command` reads `PATH`, to forward it into an
//! otherwise cleared child environment.)

use std::collections::{BTreeMap, BTreeSet};
#[cfg(target_os = "linux")]
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// One tracked root: a real path on this device plus its cloud identity.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct Root {
    pub slug: String,
    pub path: PathBuf,
    /// Set while the first sync is still populating the root.
    #[serde(default)]
    pub initializing: bool,
}

impl Root {
    /// True when this root lives inside a dotted directory of the user's home
    /// — an agent's own config (`~/.claude`, `~/.codex`, `~/.config/opencode`)
    /// rather than a project the user works in.
    ///
    /// The rule looks at the first path component under `$HOME`, not the
    /// immediate parent, so `~/.config/opencode` is still an agent. Names are
    /// not hard-coded: any new dotted home directory matches without a code change.
    pub fn is_agent(&self, home_dir: &Path) -> bool {
        self.path
            .strip_prefix(home_dir)
            .ok()
            .and_then(|rest| rest.components().next())
            .and_then(|c| c.as_os_str().to_str())
            .is_some_and(|first| first.starts_with('.'))
    }
}

/// Contents of `<home>/config.json`.
#[derive(Serialize, Deserialize, Default, Clone, Debug)]
pub struct Config {
    pub device_id: String,
    pub device_name: String,
    pub provider_dir: Option<PathBuf>,
    pub roots: Vec<Root>,
    /// Catalog agent homes the user removed. Import skips these until that
    /// path is added again. Empty on configs written before this field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dismissed_agents: Vec<PathBuf>,
    /// Cloud slugs the user removed from the unlinked list on this device.
    /// Listing skips these until that slug is added or linked again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dismissed_slugs: Vec<String>,
    /// Project seed patterns. `None` means use `project::DEFAULT_PATTERNS`.
    /// Never applied to agent folders.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_patterns: Option<Vec<String>>,
    /// Per-agent seed-pattern overrides. A missing key means that catalog's builtin.
    /// `"other"` is the generic agent catalog. This map is never read for project folders.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub agent_patterns: BTreeMap<String, Vec<String>>,
    /// Ignore text written at add time. `None` means use `project::DEFAULT_NEVER_IGNORE`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_ignore: Option<String>,
    /// Per-file hard limit in MiB. `None` means 50. Enforced in T3.7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_file_mb: Option<u64>,
    /// Seed/add folder-total limit in MiB. `None` means 200. Enforced in T3.7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_seed_folder_mb: Option<u64>,
    /// Synced trash size cap in MB; None means `trash::DEFAULT_MAX_MB`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trash_max_mb: Option<u64>,
    /// Sensitive-path patterns. `None` means use `project::SECRET_PATTERNS`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sensitive_patterns: Option<Vec<String>>,
    /// Synced encryption decision for the cloud folder: `"plain"` or
    /// `"encrypted"`; `None` means undecided. Only records that the choice
    /// was asked; the joined epoch's format decides what is encrypted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption_choice: Option<String>,
    /// When this Mac locks the encryption key again. Local, never synced.
    #[serde(
        default,
        deserialize_with = "lenient_lock_policy",
        skip_serializing_if = "LockPolicy::is_default"
    )]
    pub lock_policy: LockPolicy,
    /// Whether onboarding finished or was skipped. A config this build
    /// creates starts at `Some(false)`; `None` is an older config, see
    /// [`Config::onboarding_pending`]. Local, never synced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub onboarding_done: Option<bool>,
    /// Set when this Mac left an encrypted epoch for a plain one, or for one
    /// with another key, that another device created ("Encryption was
    /// turned off by …"): `epoch.json` is not authenticated, so this is how
    /// the user learns of it. Kept until dismissed. Local, never synced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub encryption_notice: Option<String>,
    /// Per-key merge generations of the synced settings. A missing key means
    /// gen 1 when that field holds an override, else 0 (see `settings.rs`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub settings_gens: BTreeMap<String, u64>,
    /// Project slug → the name the user renamed it to; a missing slug keeps
    /// its default name. Synced as the `names.<slug>` settings keys.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub display_names: BTreeMap<String, String>,
    /// Last `project::BUILTIN_REV` whose additions this device merged into
    /// the global overrides. Local, never synced.
    #[serde(default)]
    pub builtin_rev: u64,
    /// Root slug → last `project::BUILTIN_REV` its staging was migrated to.
    /// A root registered now starts current; a missing slug is a root from
    /// before builtin revs (rev 0). Local, never synced.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub root_revs: BTreeMap<String, u64>,
    /// Top-folder provider key → the epoch this device joined there. A missing
    /// key means the legacy layout. Local, never synced.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub joined_epoch: BTreeMap<String, EpochRef>,
    /// Top-folder provider key → the encryption recipient (hex, as the epoch
    /// stores it) this device trusts there: the key it made when it turned
    /// encryption on or wiped, or the one its joined encrypted epoch had when
    /// this field was first missing. Never taken from an epoch's
    /// `created_by`. Local, never synced.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub trusted_recipients: BTreeMap<String, String>,
    /// Top-folder provider key → the encrypted epoch this device left when it
    /// switched to that folder before joining one there. Until it joins, no
    /// legacy-layout sync runs there, and its first join compares against it
    /// for the re-key / downgrade notice. Local, never synced.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub carried_from: BTreeMap<String, EpochRef>,
    /// Top-folder provider key → a rejoin that has not finished yet. Absent
    /// when none is pending. Local, never synced.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub rejoin_pending: BTreeMap<String, RejoinPending>,
    /// Top-folder provider key → its epoch grace and in-flight timers.
    /// Local, never synced.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub epoch_timers: BTreeMap<String, EpochTimers>,
}

/// When an unlocked Mac locks its encryption key again. "Lock now" is always
/// available on top of it. JSON shape (config.json and IPC):
/// `{"kind":"until_quit"}`, `{"kind":"on_screen_lock"}`,
/// `{"kind":"idle_minutes","minutes":15}` with `minutes` in
/// [`LockPolicy::IDLE_MINUTES`].
#[derive(Serialize, Deserialize, Default, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LockPolicy {
    /// Unlocked until the app quits.
    #[default]
    UntilQuit,
    /// Also lock when the screen locks or the Mac or its screens sleep.
    OnScreenLock,
    /// Also lock `minutes` after the last action that needed the unlock.
    IdleMinutes { minutes: u32 },
}

impl LockPolicy {
    /// The accepted idle delays, in minutes (one minute to one day).
    pub const IDLE_MINUTES: std::ops::RangeInclusive<u32> = 1..=1440;

    /// `self` when valid, an error when the idle delay is out of range.
    pub fn validated(self) -> Result<Self> {
        match self {
            LockPolicy::IdleMinutes { minutes } if !Self::IDLE_MINUTES.contains(&minutes) => {
                anyhow::bail!(
                    "idle lock must be {}..={} minutes, got {minutes}",
                    Self::IDLE_MINUTES.start(),
                    Self::IDLE_MINUTES.end()
                )
            }
            _ => Ok(self),
        }
    }

    fn is_default(&self) -> bool {
        *self == LockPolicy::UntilQuit
    }
}

/// A `lock_policy` that is unknown (a newer build's kind) or out of range
/// loads as the default instead of failing the whole config.
fn lenient_lock_policy<'de, D>(de: D) -> std::result::Result<LockPolicy, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(de)?;
    Ok(serde_json::from_value::<LockPolicy>(value)
        .ok()
        .and_then(|p| p.validated().ok())
        .unwrap_or_default())
}

/// How long a suspected wipe or an in-flight epoch directory holds the cloud
/// write gate closed, in seconds.
pub const EPOCH_GRACE_SECS: u64 = 600;

/// How far ahead of this Mac's clock an `epoch.json` may be dated and still
/// be joined, in seconds: a peer's clock may run fast. Any finite bound keeps
/// a forged far-future date from outranking every later wipe.
pub const EPOCH_MAX_SKEW_SECS: u64 = 86_400;

/// The full identity of a joined epoch, kept locally so recovery can rewrite
/// `epoch.json` with its original values (never a new `created_at`).
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct EpochRef {
    pub id: String,
    pub format: u32,
    pub created_at: u64,
    pub created_by: String,
    #[serde(default)]
    pub recipient: Option<String>,
}

impl From<&crate::cloud::Epoch> for EpochRef {
    fn from(e: &crate::cloud::Epoch) -> Self {
        EpochRef {
            id: e.id.clone(),
            format: e.format,
            created_at: e.created_at,
            created_by: e.created_by.clone(),
            recipient: e.recipient.clone(),
        }
    }
}

impl EpochRef {
    /// The `epoch.json` recovery recreates: original identity, no slugs.
    pub fn to_epoch(&self) -> crate::cloud::Epoch {
        crate::cloud::Epoch {
            id: self.id.clone(),
            format: self.format,
            created_at: self.created_at,
            created_by: self.created_by.clone(),
            recipient: self.recipient.clone(),
            slugs: Vec::new(),
        }
    }
}

/// A rejoin persisted before it starts, so a crash or quit resumes it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct RejoinPending {
    pub epoch: EpochRef,
    /// Root slugs not yet linked or seeded into the new epoch.
    #[serde(default)]
    pub roots_left: Vec<String>,
    /// Unix seconds when the epoch was first read; starts the listed slugs' grace.
    #[serde(default)]
    pub first_read_at: u64,
}

/// Persisted epoch timers of one cloud folder. Every number here is a Unix
/// second a timer started at; nothing else numeric belongs here.
#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Eq, Debug)]
#[serde(default)]
pub struct EpochTimers {
    /// When this device first suspected the folder was wiped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suspected_wipe_since: Option<u64>,
    /// `e-<id>` directory name → when it was first seen without a readable
    /// `epoch.json`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub in_flight: BTreeMap<String, u64>,
    /// `e-<id>` directories whose in-flight wait expired; they no longer
    /// close the gate.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub ignored: BTreeSet<String>,
}

/// One epoch's password-wrapped key as this Mac last saw or wrote it: the
/// local copy of `e-<id>/_keys/<seq>-<device>.json`, kept so a key whose
/// recipient is published is never only in memory. In `<home>/key-wrap.json`,
/// never in `config.json`: saving `Config` needs the home lock that every
/// root cycle holds, and unlocking must never wait on it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq, Debug)]
pub struct CachedWrap {
    pub seq: u64,
    /// Lowercase hex of the recipient's fingerprint.
    pub fingerprint: String,
    pub wrap: crate::crypt::KeyWrap,
}

/// `<home>/key-wrap.json`: cached wraps keyed by epoch id.
#[derive(Serialize, Deserialize, Default)]
struct CachedWraps {
    #[serde(default)]
    entries: BTreeMap<String, CachedWrap>,
}

const CACHED_WRAP_FILE: &str = "key-wrap.json";

/// The cached wraps by epoch id; empty when the file is missing or
/// unreadable.
pub fn load_cached_wrap(home: &Path) -> BTreeMap<String, CachedWrap> {
    fs::read(home.join(CACHED_WRAP_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<CachedWraps>(&b).ok())
        .unwrap_or_default()
        .entries
}

/// Add or replace the cached wrap of `epoch_id`, and drop the entries of
/// every epoch other than it and `joined` (the currently joined one, so a
/// wipe that fails before publishing keeps it). Durable before it returns:
/// temp file, `sync_all`, rename, then (unix) an fsync of `home`.
pub fn save_cached_wrap(
    home: &Path,
    epoch_id: &str,
    wrap: &CachedWrap,
    joined: Option<&str>,
) -> Result<()> {
    secure_home(home)?;
    let mut entries = load_cached_wrap(home);
    entries.retain(|id, _| Some(id.as_str()) == joined);
    entries.insert(epoch_id.to_string(), wrap.clone());
    let bytes = serde_json::to_vec_pretty(&CachedWraps { entries })?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = home.join(format!(
        "{CACHED_WRAP_FILE}.{}.{nanos}.tmp",
        std::process::id()
    ));
    let res = (|| -> Result<()> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        // Elsewhere the default per-user ACLs of the state dir apply.
        #[cfg(unix)]
        opts.mode(0o600);
        let mut f = opts.open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, home.join(CACHED_WRAP_FILE))?;
        // std cannot open a directory on Windows (that needs
        // FILE_FLAG_BACKUP_SEMANTICS); there the file's own `sync_all` and
        // the rename are what this gets.
        #[cfg(unix)]
        File::open(home)?.sync_all()?;
        Ok(())
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.with_context(|| format!("saving {}", home.join(CACHED_WRAP_FILE).display()))
}

impl Config {
    /// Read `<home>/config.json`, creating `home`, `home/tmp` and — when the
    /// file is missing — a fresh device identity that is saved before return.
    pub fn load(home: &Path) -> Result<Config> {
        secure_home(home)?;
        fs::create_dir_all(home.join("tmp"))?;
        let path = home.join("config.json");
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let cfg = Config {
                    device_id: random_id()?,
                    device_name: hostname(),
                    // A new device has no pre-rev overrides to migrate; the
                    // ones it imports from peers are already current.
                    builtin_rev: crate::project::BUILTIN_REV,
                    // Only a config created here starts with onboarding to do.
                    onboarding_done: Some(false),
                    ..Default::default()
                };
                cfg.save(home)?;
                Ok(cfg)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Write `<home>/config.json` atomically (temp file + rename).
    pub fn save(&self, home: &Path) -> Result<()> {
        secure_home(home)?;
        // Pid alone collides between two threads sharing one home.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let tmp = home.join(format!("config.json.{}.{nanos}.tmp", std::process::id()));
        let res = (|| -> Result<()> {
            fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
            fs::rename(&tmp, home.join("config.json"))?;
            Ok(())
        })();
        if res.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        res
    }

    /// Whether onboarding still has to run: `Some(done)` says so directly;
    /// an older config without the field is done once a provider is set.
    pub fn onboarding_pending(&self) -> bool {
        match self.onboarding_done {
            Some(done) => !done,
            None => self.provider_dir.is_none(),
        }
    }

    /// Short device id, for log lines and conflict file names.
    pub fn id8(&self) -> &str {
        self.device_id.get(..8).unwrap_or(&self.device_id)
    }
}

/// `$DOTLORE_HOME`, else `~/Library/Application Support/dotlore`; on Windows
/// `%LOCALAPPDATA%\dev.dinhanhthi.dotlore` (Tauri's identifier, where
/// WebView2 keeps its data too), else `%USERPROFILE%\AppData\Local\…`; on
/// Linux `$XDG_DATA_HOME/dotlore`, else `~/.local/share/dotlore`.
///
/// The only environment read that affects state location; call it from
/// binaries only. (`git::Git::command` also reads `PATH`, to forward it into
/// an otherwise cleared child environment.)
///
/// # Panics
///
/// On Windows, when neither `LOCALAPPDATA` nor `USERPROFILE` is set: there is
/// no per-user folder to keep state in, and a relative path would scatter it
/// into whatever the working directory is.
pub fn default_home() -> PathBuf {
    match std::env::var_os("DOTLORE_HOME") {
        Some(h) if !h.is_empty() => PathBuf::from(h),
        #[cfg(target_os = "macos")]
        _ => PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
            .join("Library/Application Support/dotlore"),
        #[cfg(target_os = "linux")]
        _ => linux_data_dir(
            std::env::var_os("XDG_DATA_HOME"),
            std::env::var_os("HOME").unwrap_or_default(),
        ),
        #[cfg(windows)]
        _ => {
            let set = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
            set("LOCALAPPDATA")
                .map(PathBuf::from)
                .or_else(|| set("USERPROFILE").map(|p| PathBuf::from(p).join(r"AppData\Local")))
                .expect("neither LOCALAPPDATA nor USERPROFILE is set")
                .join("dev.dinhanhthi.dotlore")
        }
    }
}

/// Where Linux keeps the state. The XDG spec says to ignore a relative
/// `XDG_DATA_HOME`, which also covers an empty one.
#[cfg(target_os = "linux")]
fn linux_data_dir(xdg_data_home: Option<OsString>, home: OsString) -> PathBuf {
    xdg_data_home
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(home).join(".local/share"))
        .join("dotlore")
}

/// Lowercase `[a-z0-9-]`, with runs of `-` collapsed and the ends trimmed.
pub fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let c = c.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// `<parent>-<name without leading dots>`, sanitized; a root directly in
/// `home_dir` gets the literal parent `home` (`~/.claude` → `home-claude`).
pub fn default_slug(path: &Path, home_dir: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .trim_start_matches('.');
    let parent = if path.parent() == Some(home_dir) {
        "home"
    } else {
        path.parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("")
    };
    let slug = sanitize(&format!("{parent}-{name}"));
    if slug.is_empty() {
        "root".to_string()
    } else {
        slug
    }
}

/// Exclusive cross-process lock on the state directory; released on drop.
pub struct HomeLock(File);

impl Drop for HomeLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Take the `<home>/lock` file lock, blocking until it is free.
pub fn lock(home: &Path) -> Result<HomeLock> {
    secure_home(home)?;
    let f = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(home.join("lock"))?;
    f.lock()?;
    Ok(HomeLock(f))
}

/// Create `home` if missing and keep it 0700 on every use.
///
/// Everything at rest lives under it: `repos/<slug>` holds a full copy of every
/// tracked byte — `settings.json` and friends, API keys included — and `tmp/`
/// the outgoing bundle. 0700 here denies traversal to every other local
/// account, so no descendant is reachable whatever its own mode is. Repaired,
/// not merely set at creation: a `home` left umask-derived by an older build is
/// tightened by the next operation, which is the first thing every entry point
/// does.
fn secure_home(home: &Path) -> Result<()> {
    fs::create_dir_all(home)?;
    // Elsewhere there are no mode bits: the default per-user ACLs of the
    // state dir apply.
    #[cfg(unix)]
    fs::set_permissions(home, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("securing {}", home.display()))?;
    Ok(())
}

/// 16 bytes from the OS CSPRNG (`getrandom`) as 32 lowercase hex chars.
fn random_id() -> Result<String> {
    let mut buf = [0u8; 16];
    getrandom::getrandom(&mut buf).map_err(|e| anyhow::anyhow!("reading random bytes: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Trimmed output of `hostname`, `"mac"` on any failure or empty result.
#[cfg(target_os = "macos")]
fn hostname() -> String {
    let name = Command::new("hostname")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    if name.is_empty() {
        "mac".to_string()
    } else {
        name
    }
}

/// The kernel's host name, else `/etc/hostname` (no child process),
/// `"device"` when neither holds one.
#[cfg(target_os = "linux")]
fn hostname() -> String {
    hostname_from(&["/proc/sys/kernel/hostname", "/etc/hostname"].map(Path::new))
}

/// The first usable name in `files`. `(none)` is what the kernel reports
/// before anything sets a name.
#[cfg(target_os = "linux")]
fn hostname_from(files: &[&Path]) -> String {
    files
        .iter()
        .filter_map(|f| fs::read(f).ok())
        .map(|b| String::from_utf8_lossy(&b).trim().to_string())
        .find(|name| !name.is_empty() && name != "(none)")
        .unwrap_or_else(|| "device".to_string())
}

/// The DNS host name from `GetComputerNameExW` (no child process, no
/// environment read), `"device"` on any failure or empty result.
#[cfg(windows)]
fn hostname() -> String {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNamePhysicalDnsHostname, GetComputerNameExW,
    };
    // A DNS host label is at most 63 characters; 256 leaves room to spare.
    let mut buf = [0u16; 256];
    let mut len = buf.len() as u32;
    // SAFETY: `buf` is `len` UTF-16 units long and outlives the call; on
    // success `len` is the name's length without the trailing NUL.
    let ok =
        unsafe { GetComputerNameExW(ComputerNamePhysicalDnsHostname, buf.as_mut_ptr(), &mut len) };
    let name = if ok != 0 {
        String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())])
            .trim()
            .to_string()
    } else {
        String::new()
    };
    if name.is_empty() {
        "device".to_string()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;
    use tempfile::TempDir;

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_state_lives_in_the_xdg_data_dir() {
        let dir = |xdg: Option<&str>| linux_data_dir(xdg.map(Into::into), "/home/ada".into());
        assert_eq!(dir(Some("/data")), Path::new("/data/dotlore"));
        let default = Path::new("/home/ada/.local/share/dotlore");
        assert_eq!(dir(None), default);
        assert_eq!(dir(Some("")), default);
        assert_eq!(dir(Some("relative/data")), default);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_hostname_is_the_first_usable_name() {
        let td = TempDir::new().unwrap();
        let file = |name: &str, text: &str| {
            let p = td.path().join(name);
            fs::write(&p, text).unwrap();
            p
        };
        let missing = td.path().join("missing");
        let unset = file("unset", "(none)\n");
        let blank = file("blank", " \n");
        let named = file("named", "ada-laptop\n");
        assert_eq!(hostname_from(&[&named, &unset]), "ada-laptop");
        assert_eq!(
            hostname_from(&[&missing, &unset, &blank, &named]),
            "ada-laptop"
        );
        assert_eq!(hostname_from(&[&missing, &blank]), "device");
    }

    #[test]
    fn load_creates_identity_and_roundtrips() {
        let td = TempDir::new().unwrap();
        let home = td.path();

        let mut cfg = Config::load(home).unwrap();
        assert_eq!(cfg.device_id.len(), 32);
        assert!(cfg.device_id.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(!cfg.device_name.is_empty());
        assert_eq!(cfg.id8(), &cfg.device_id[..8]);
        assert!(home.join("tmp").is_dir());
        assert!(home.join("config.json").is_file());

        cfg.provider_dir = Some(PathBuf::from("/cloud"));
        cfg.roots.push(Root {
            slug: "myproj-claude".into(),
            path: PathBuf::from("/a/myproj/.claude"),
            initializing: false,
        });
        cfg.save(home).unwrap();

        let again = Config::load(home).unwrap();
        assert_eq!(again.device_id, cfg.device_id);
        assert_eq!(again.provider_dir, cfg.provider_dir);
        assert_eq!(again.roots, cfg.roots);

        let other = TempDir::new().unwrap();
        assert_ne!(Config::load(other.path()).unwrap().device_id, cfg.device_id);
    }

    #[test]
    fn default_slug_uses_parent_and_undotted_name() {
        let home = Path::new("/Users/x");
        assert_eq!(
            default_slug(Path::new("/a/myproj/.claude"), home),
            "myproj-claude"
        );
        assert_eq!(
            default_slug(Path::new("/a/myproj/CLAUDE.md"), home),
            "myproj-claude-md"
        );
        assert_eq!(default_slug(&home.join(".claude"), home), "home-claude");
        // A slug must never be empty: it becomes a cloud path component.
        assert_eq!(default_slug(Path::new("/"), home), "root");
    }

    /// `initializing` was added after the first configs were written; an older
    /// `config.json` without the key must still load.
    #[test]
    fn a_root_without_initializing_still_loads() {
        let td = TempDir::new().unwrap();
        let home = td.path();
        Config::load(home).unwrap();
        fs::write(
            home.join("config.json"),
            br#"{"device_id":"ab","device_name":"m","provider_dir":null,
                 "roots":[{"slug":"s","path":"/a/.claude"}]}"#,
        )
        .unwrap();

        let cfg = Config::load(home).unwrap();
        assert_eq!(cfg.roots.len(), 1);
        assert!(!cfg.roots[0].initializing);
    }

    #[test]
    fn a_config_without_default_patterns_still_loads() {
        let td = TempDir::new().unwrap();
        let home = td.path();
        Config::load(home).unwrap();
        fs::write(
            home.join("config.json"),
            br#"{"device_id":"ab","device_name":"m","provider_dir":null,"roots":[]}"#,
        )
        .unwrap();

        let cfg = Config::load(home).unwrap();
        assert!(cfg.default_patterns.is_none());
        assert!(cfg.agent_patterns.is_empty());
        assert!(cfg.default_ignore.is_none());
        assert!(cfg.max_file_mb.is_none());
        assert!(cfg.max_seed_folder_mb.is_none());
        assert!(cfg.sensitive_patterns.is_none());
    }

    #[test]
    fn a_new_config_starts_at_the_current_builtin_rev() {
        let td = TempDir::new().unwrap();
        let home = td.path();
        let cfg = Config::load(home).unwrap();
        assert_eq!(cfg.builtin_rev, crate::project::BUILTIN_REV);
        assert_eq!(
            Config::load(home).unwrap().builtin_rev,
            crate::project::BUILTIN_REV
        );

        // A config from before builtin revs still migrates.
        fs::write(
            home.join("config.json"),
            br#"{"device_id":"ab","device_name":"m","provider_dir":null,"roots":[]}"#,
        )
        .unwrap();
        assert_eq!(Config::load(home).unwrap().builtin_rev, 0);
    }

    #[test]
    fn a_config_without_settings_gens_still_loads() {
        let td = TempDir::new().unwrap();
        let home = td.path();
        Config::load(home).unwrap();
        fs::write(
            home.join("config.json"),
            br#"{"device_id":"ab","device_name":"m","provider_dir":null,"roots":[]}"#,
        )
        .unwrap();

        let cfg = Config::load(home).unwrap();
        assert!(cfg.settings_gens.is_empty());
    }

    #[test]
    fn settings_gens_roundtrip() {
        let td = TempDir::new().unwrap();
        let home = td.path();

        let mut cfg = Config::load(home).unwrap();
        let body = fs::read_to_string(home.join("config.json")).unwrap();
        assert!(!body.contains("settings_gens"), "{body}");

        cfg.settings_gens.insert("default_patterns".into(), 3);
        cfg.settings_gens.insert("max_file_mb".into(), 1);
        cfg.save(home).unwrap();

        let again = Config::load(home).unwrap();
        assert_eq!(again.settings_gens, cfg.settings_gens);
    }

    #[test]
    fn epoch_state_loads_from_old_and_hand_written_configs() {
        let td = TempDir::new().unwrap();
        let home = td.path();
        Config::load(home).unwrap();
        fs::write(
            home.join("config.json"),
            br#"{"device_id":"ab","device_name":"m","provider_dir":null,"roots":[]}"#,
        )
        .unwrap();
        let cfg = Config::load(home).unwrap();
        assert!(cfg.joined_epoch.is_empty());
        assert!(cfg.rejoin_pending.is_empty());
        assert!(cfg.epoch_timers.is_empty());

        fs::write(
            home.join("config.json"),
            br#"{"device_id":"ab","device_name":"m","provider_dir":null,"roots":[],
                 "rejoin_pending":{"k":{"epoch":{"id":"0123456789abcdef","format":1,
                   "created_at":5,"created_by":"ab","recipient":null},
                   "roots_left":["s"],"first_read_at":7}},
                 "epoch_timers":{"k":{"in_flight":{"e-x":3}}}}"#,
        )
        .unwrap();
        let cfg = Config::load(home).unwrap();
        let p = &cfg.rejoin_pending["k"];
        assert_eq!(p.epoch.created_at, 5);
        assert_eq!(p.epoch.recipient, None);
        assert_eq!(p.roots_left, ["s"]);
        assert_eq!(p.first_read_at, 7);
        assert_eq!(cfg.epoch_timers["k"].in_flight["e-x"], 3);
        assert!(cfg.epoch_timers["k"].suspected_wipe_since.is_none());

        cfg.save(home).unwrap();
        let again = Config::load(home).unwrap();
        assert_eq!(again.rejoin_pending, cfg.rejoin_pending);
        assert_eq!(again.epoch_timers, cfg.epoch_timers);
    }

    #[test]
    fn trash_max_mb_roundtrips_and_an_old_config_loads() {
        let td = TempDir::new().unwrap();
        let home = td.path();

        let mut cfg = Config::load(home).unwrap();
        let body = fs::read_to_string(home.join("config.json")).unwrap();
        assert!(!body.contains("trash_max_mb"), "{body}");

        cfg.trash_max_mb = Some(800);
        cfg.save(home).unwrap();
        assert_eq!(Config::load(home).unwrap().trash_max_mb, Some(800));

        fs::write(
            home.join("config.json"),
            br#"{"device_id":"ab","device_name":"m","provider_dir":null,"roots":[]}"#,
        )
        .unwrap();
        assert_eq!(Config::load(home).unwrap().trash_max_mb, None);
    }

    #[test]
    fn a_config_without_size_limits_still_loads() {
        let td = TempDir::new().unwrap();
        let home = td.path();
        Config::load(home).unwrap();
        fs::write(
            home.join("config.json"),
            br#"{"device_id":"ab","device_name":"m","provider_dir":null,"roots":[]}"#,
        )
        .unwrap();

        let cfg = Config::load(home).unwrap();
        assert!(
            cfg.max_file_mb.is_none(),
            "absent max_file_mb must stay None so Limits uses the 50 MiB default"
        );
        assert!(
            cfg.max_seed_folder_mb.is_none(),
            "absent max_seed_folder_mb must stay None so Limits uses the 200 MiB default"
        );
        let limits = crate::project::Limits::from_config(&cfg);
        assert_eq!(
            limits.max_file_bytes,
            crate::project::Limits::DEFAULT_MAX_FILE_MB * 1024 * 1024
        );
        assert_eq!(
            limits.max_seed_folder_bytes,
            crate::project::Limits::DEFAULT_MAX_SEED_FOLDER_MB * 1024 * 1024
        );
    }

    /// `<home>` is the whole perimeter: `repos/<slug>` under it is a full copy
    /// of every tracked byte. 0700 must hold after any entry point, and be
    /// repaired — not merely set at creation — when an older build or a stray
    /// chmod left it loose. `home` is a path that does not exist yet, so
    /// `create_dir_all` really creates it (a `TempDir` is already 0700).
    #[cfg(unix)]
    #[test]
    fn the_home_directory_is_kept_private() {
        let td = TempDir::new().unwrap();
        let home = td.path().join("state");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;

        let cfg = Config::load(&home).unwrap();
        assert_eq!(mode(&home), 0o700, "load left {:o}", mode(&home));

        let loosen = || fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();

        loosen();
        drop(lock(&home).unwrap());
        assert_eq!(mode(&home), 0o700, "lock left {:o}", mode(&home));

        loosen();
        cfg.save(&home).unwrap();
        assert_eq!(mode(&home), 0o700, "save left {:o}", mode(&home));

        // config.json exists by now, so this exercises `load`'s own call
        // rather than the `save` it makes for a fresh identity.
        loosen();
        Config::load(&home).unwrap();
        assert_eq!(mode(&home), 0o700, "reload left {:o}", mode(&home));
    }

    #[test]
    fn sanitize_collapses_and_trims() {
        assert_eq!(sanitize("Thi's MacBook.local"), "thi-s-macbook-local");
    }

    #[test]
    fn is_agent_matches_anything_under_a_dotted_home_directory() {
        let home = Path::new("/Users/x");
        let root = |path: PathBuf| Root {
            slug: "t".into(),
            path,
            initializing: false,
        };

        assert!(root(home.join(".claude")).is_agent(home));
        assert!(root(home.join(".codex")).is_agent(home));
        assert!(root(home.join(".config").join("opencode")).is_agent(home));
        assert!(!root(home.join("projects").join("site")).is_agent(home));
        assert!(!root(home.join("Downloads")).is_agent(home));
        assert!(!root(PathBuf::from("/opt/thing")).is_agent(home));
    }

    #[test]
    fn second_lock_waits_for_the_first() {
        let td = TempDir::new().unwrap();
        let home = td.path().to_path_buf();

        let held = lock(&home).unwrap();
        let (tx, rx) = mpsc::channel();
        let h = thread::spawn(move || {
            let guard = lock(&home).unwrap();
            tx.send(()).unwrap();
            drop(guard);
        });

        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "second lock must block while the first is held"
        );
        drop(held);
        rx.recv_timeout(Duration::from_secs(2))
            .expect("second lock must be granted after the first is dropped");
        h.join().unwrap();
    }
}
