//! Shared engine, daemon thread, and the status events they push to the UI.
//!
//! Engine access from a Tauri command must go through
//! `tauri::async_runtime::spawn_blocking` and must never hold `config::lock`
//! across an `.await`. `std::fs::File::lock` is not reentrant, and a lock
//! taken on an async worker that then awaits would stall the daemon's next
//! cycle (and deadlock if that cycle tried to take the same lock).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::config::{self, Config, LockPolicy, Root};
use crate::crypt::IdentityHandle;
use crate::daemon::{self, Cmd, Event, SharedEngine};
use crate::engine::{self, Engine, ResolutionSnapshot, RootStatus};

/// One daemon cycle, as it crosses into the webview.
#[derive(Serialize, Clone, Debug)]
pub struct StatusPayload {
    pub roots: Vec<RootRow>,
    pub error: Option<String>,
    /// App-wide non-blocking report lines ([`app_notices`]). Left out of
    /// the JSON when empty, so a Mac payload is unchanged.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

/// The last `dotlore://status` payload sent, serialized, so an idle cycle
/// that changed nothing sends nothing. A status sent around it must be
/// followed by [`StatusGate::forget`], or the next unchanged payload would
/// not replace it.
#[derive(Default)]
pub struct StatusGate(Mutex<Option<String>>);

impl StatusGate {
    /// Whether `payload` differs from the last one admitted; it becomes the
    /// last one if so. A payload that cannot be serialized always goes out.
    fn admit(&self, payload: &StatusPayload) -> bool {
        let Ok(json) = serde_json::to_string(payload) else {
            return true;
        };
        let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if last.as_deref() == Some(json.as_str()) {
            return false;
        }
        *last = Some(json);
        true
    }

    /// Emit `payload` unless it equals the last one sent; whether it went.
    /// The guard is not held across the emit: the tray's listener rebuilds
    /// its menu, which may wait on the main thread.
    pub fn emit(&self, app: &AppHandle, payload: StatusPayload) -> bool {
        if !self.admit(&payload) {
            return false;
        }
        let _ = app.emit("dotlore://status", payload);
        true
    }

    /// Send the next payload whatever it is: a listener starts from nothing
    /// (a new page lists every root as `Checking`), or a status was sent
    /// around the gate.
    pub fn forget(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

/// One tracked root, ready to draw.
#[derive(Serialize, Clone, Debug)]
pub struct RootRow {
    pub slug: String,
    pub path: String,
    pub name: String,
    pub is_agent: bool,
    pub status: RootStatus,
    /// Configured on this device. Cloud-only rows stay `false`.
    pub linked: bool,
    /// The root's change key after its last cycle. `None` means no
    /// information, not "unchanged".
    pub rev: Option<String>,
    /// Incoming changes waiting in the root's held ledger for an unlock.
    #[serde(default)]
    pub held: u32,
    /// Non-blocking report lines (Windows): names this computer cannot
    /// hold and peer changes waiting on them ([`Engine::cannot_exist`]).
    /// The row keeps its own status. Left out of the JSON when empty, so a
    /// Mac row is unchanged.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notices: Vec<String>,
}

impl RootRow {
    /// `name` is the synced override (`Config::display_names`); an agent
    /// ignores it and keeps its folder name.
    pub(crate) fn from_root(
        root: &Root,
        home_dir: &Path,
        name: Option<&str>,
        status: RootStatus,
    ) -> Self {
        let is_agent = root.is_agent(home_dir);
        let name = match name {
            Some(name) if !is_agent => name.to_string(),
            _ => root
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        Self {
            slug: root.slug.clone(),
            path: root.path.to_string_lossy().into_owned(),
            name,
            is_agent,
            status,
            linked: true,
            rev: None,
            held: 0,
            notices: Vec::new(),
        }
    }

    fn from_cycle(cfg: &Config, home_dir: &Path, slug: String, status: RootStatus) -> Self {
        match cfg.roots.iter().find(|r| r.slug == slug) {
            Some(root) => {
                let name = cfg.display_names.get(&root.slug).map(String::as_str);
                Self::from_root(root, home_dir, name, status)
            }
            None => Self {
                slug,
                path: String::new(),
                name: String::new(),
                is_agent: false,
                status,
                linked: false,
                rev: None,
                held: 0,
                notices: Vec::new(),
            },
        }
    }
}

/// What `dotlore://session` carries. `notice` is the re-key / downgrade
/// notice (`Config::encryption_notice`) until it is dismissed.
#[derive(Serialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionPayload {
    pub encryption_on: bool,
    pub unlocked: bool,
    pub notice: Option<String>,
}

/// A view the tray's status rows ask the window for, carried by
/// `dotlore://open-view` and taken once by a page the tray built.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum OpenView {
    /// The first conflict of this root.
    Conflict { slug: String },
    /// The Errors view.
    Errors,
}

/// How often the session checks its idle lock and the shared handle.
const SESSION_TICK: Duration = Duration::from_secs(15);

/// The unlocked identity and when it locks again. `identity` is the handle
/// the engine shares ([`Engine::set_identity_handle`]), so unlock and lock
/// never take the engine mutex: the daemon holds it for a whole pass.
pub struct Session {
    home: PathBuf,
    pub identity: IdentityHandle,
    /// The last user action that needed the unlock. The daemon's own
    /// decrypt and apply never touch it. Wall-clock time, so the idle delay
    /// also runs while the Mac sleeps (`Instant` stops then on macOS).
    last_use: Mutex<SystemTime>,
    policy: Mutex<LockPolicy>,
    /// The payload the last `dotlore://session` event carried. The engine
    /// also changes the handle (it drops a key that is not the joined
    /// epoch's, and installs one when encryption is enabled), and a rejoin
    /// may raise a notice, so every check compares against it and announces
    /// any difference. Held across each emit so events leave in the order
    /// the state changed.
    announced: Mutex<SessionPayload>,
    /// [`encryption_on`] as last computed off the main thread, so an emit
    /// from the main thread (the screen-lock observer) reads no file.
    encryption_on: AtomicBool,
    /// The notice as last read off the main thread, for the same reason.
    notice: Mutex<Option<String>>,
}

impl Session {
    pub fn new(home: PathBuf) -> Self {
        Self {
            home,
            identity: IdentityHandle::default(),
            last_use: Mutex::new(SystemTime::now()),
            policy: Mutex::new(LockPolicy::default()),
            announced: Mutex::new(SessionPayload::default()),
            encryption_on: AtomicBool::new(false),
            notice: Mutex::new(None),
        }
    }

    /// Install the joined epoch's key, unwrapped with `password`. Slow
    /// (Argon2): run it off the main thread. Errors never carry the password.
    pub fn unlock(&self, password: &str) -> Result<(), String> {
        // Before and after: an idle tick between the install and the
        // second touch must not see the old last use.
        self.touch();
        crate::commands::unlock_sync(&self.home, &self.identity, password)?;
        self.touch();
        Ok(())
    }

    /// Read whether encryption is on, and the notice, again. Reads `Config`
    /// and resolves the cloud folder: never on the main thread.
    pub fn refresh_encryption_on(&self) {
        let (on, notice) = encryption_facts(&self.home);
        self.encryption_on.store(on, Ordering::Relaxed);
        *self.notice.lock().unwrap_or_else(PoisonError::into_inner) = notice;
    }

    /// Whether encryption was on at the last refresh. Reads no file.
    pub fn encryption_on(&self) -> bool {
        self.encryption_on.load(Ordering::Relaxed)
    }

    /// Drop the identity; its secret is zeroized on drop.
    pub fn lock(&self) {
        *self
            .identity
            .write()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    pub fn unlocked(&self) -> bool {
        self.identity
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Record a user action that needed the unlock.
    pub fn touch(&self) {
        *self.last_use.lock().unwrap_or_else(PoisonError::into_inner) = SystemTime::now();
    }

    pub fn policy(&self) -> LockPolicy {
        *self.policy.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The in-memory policy; saving it to `Config` is the caller's job.
    pub fn set_policy(&self, policy: LockPolicy) {
        *self.policy.lock().unwrap_or_else(PoisonError::into_inner) = policy;
    }

    /// Whether the idle policy's delay has run out since the last use. A
    /// clock set back past the last use counts as expired.
    fn idle_expired(&self) -> bool {
        let LockPolicy::IdleMinutes { minutes } = self.policy() else {
            return false;
        };
        let last = *self.last_use.lock().unwrap_or_else(PoisonError::into_inner);
        let limit = Duration::from_secs(u64::from(minutes) * 60);
        !matches!(last.elapsed(), Ok(d) if d < limit)
    }

    /// Announce any change of the handle (which starts the idle clock of a
    /// key the engine installed), then lock when the idle delay ran out.
    fn tick(&self, app: &AppHandle) {
        self.sync(app);
        if self.unlocked() && self.idle_expired() {
            self.lock();
            self.emit(app);
        }
    }

    /// Emit `dotlore://session` when the state differs from the last
    /// event's. An unlock seen here (the engine installed a key) starts the
    /// idle clock.
    pub fn sync(&self, app: &AppHandle) {
        self.refresh_encryption_on();
        let mut announced = self
            .announced
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = self.payload();
        if *announced == now {
            return;
        }
        if now.unlocked && !announced.unlocked {
            self.touch();
        }
        self.emit_locked(app, &mut announced);
    }

    /// The current state, from the cached facts: reads no file.
    fn payload(&self) -> SessionPayload {
        SessionPayload {
            encryption_on: self.encryption_on(),
            unlocked: self.unlocked(),
            notice: self
                .notice
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        }
    }

    /// Emit `dotlore://session` with the current state.
    pub fn emit(&self, app: &AppHandle) {
        let mut announced = self
            .announced
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        self.emit_locked(app, &mut announced);
    }

    /// [`Session::emit`] under the `announced` guard.
    fn emit_locked(&self, app: &AppHandle, announced: &mut SessionPayload) {
        *announced = self.payload();
        let _ = app.emit("dotlore://session", announced.clone());
    }
}

/// Whether the joined epoch is format 2 with a valid recipient, and the
/// re-key / downgrade notice. Reads `Config` without the home lock, like
/// [`engine::unlock_identity`]: a session event must never wait on a
/// provider switch.
fn encryption_facts(home: &Path) -> (bool, Option<String>) {
    // `Config::load` creates a config when there is none.
    if !home.join("config.json").exists() {
        return (false, None);
    }
    match Config::load(home) {
        Ok(cfg) => (engine::encryption_on(&cfg), cfg.encryption_notice),
        Err(_) => (false, None),
    }
}

/// Process-wide handles the window and the daemon share.
///
/// `engine` and `cmd_tx` are `None` until a provider folder exists —
/// [`Engine::new`] refuses to build without one. `snapshots` never crosses
/// IPC: a `ResolutionSnapshot` pins blob ids the resolver must not lose.
pub struct AppState {
    pub home: PathBuf,
    pub home_dir: PathBuf,
    pub engine: Mutex<Option<SharedEngine>>,
    pub cmd_tx: Mutex<Option<Sender<daemon::Event>>>,
    /// Open resolution, keyed by [`resolution_key`]. At most one entry.
    pub snapshots: Mutex<HashMap<String, ResolutionSnapshot>>,
    /// The tray's Settings row built the window; its page opens Settings on
    /// mount, since the `dotlore://open-settings` event beat its listener.
    pub open_settings: AtomicBool,
    /// The tray's "Unlock…" row built the window; its page opens the
    /// unlock dialog on mount (same reason as `open_settings`).
    pub open_unlock: AtomicBool,
    /// A tray status row ("N conflicts…", "Sync stopped in N projects…")
    /// built the window; its page opens this view on mount (same reason).
    pub open_view: Mutex<Option<OpenView>>,
    /// Published files the provider confirmed uploaded, keyed by path, inode
    /// and length. Bundles are immutable, so a confirmed key stays true; a
    /// re-created file has a new inode and is asked again. In an `Arc` so a
    /// clone moves into `cloud_upload`'s blocking task.
    pub uploaded: Arc<Mutex<HashSet<(PathBuf, u64, u64)>>>,
    /// The last status payload sent, shared with the daemon's callbacks.
    pub status_gate: Arc<StatusGate>,
    /// The unlocked identity, shared with the engine.
    pub session: Arc<Session>,
}

/// Registry key for one open resolution. `\0` cannot appear in a slug.
pub(crate) fn resolution_key(slug: &str, rel: &str) -> String {
    format!("{slug}\u{0}{rel}")
}

impl AppState {
    pub fn new(home: PathBuf, home_dir: PathBuf) -> Self {
        Self {
            session: Arc::new(Session::new(home.clone())),
            home,
            home_dir,
            engine: Mutex::new(None),
            cmd_tx: Mutex::new(None),
            snapshots: Mutex::new(HashMap::new()),
            open_settings: AtomicBool::new(false),
            open_unlock: AtomicBool::new(false),
            open_view: Mutex::new(None),
            uploaded: Arc::new(Mutex::new(HashSet::new())),
            status_gate: Arc::new(StatusGate::default()),
        }
    }

    /// Build the engine and start the daemon thread for the configured
    /// provider. No-op without one, and no-op when a runtime already exists —
    /// a second daemon on the same home would double every cycle.
    ///
    /// `Engine::new` only assembles a struct; it takes no lock. Config is
    /// loaded and the home lock dropped before the engine slot is taken,
    /// matching the old app's order (`state.rs` ~75–105).
    pub fn start_runtime(&self, app: &AppHandle) {
        let cfg = match load_cfg(&self.home) {
            Ok(cfg) => cfg,
            Err(e) => {
                emit_error(app, &self.status_gate, e);
                return;
            }
        };
        self.session.set_policy(cfg.lock_policy);
        if cfg.provider_dir.is_none() {
            return;
        }

        let mut engine_slot = self.engine.lock().unwrap_or_else(PoisonError::into_inner);
        if engine_slot.is_some() {
            return;
        }

        let engine = match Engine::new(&self.home, &self.home_dir, cfg) {
            Ok(mut engine) => {
                engine.set_identity_handle(self.session.identity.clone());
                // Global overrides only; each root migrates in its own cycle.
                if let Err(e) = engine.migrate_builtins() {
                    eprintln!("dotlore: migrate builtins: {e:#}");
                }
                Arc::new(Mutex::new(engine))
            }
            Err(e) => {
                emit_error(app, &self.status_gate, format!("{e:#}"));
                return;
            }
        };

        let (tx, rx) = mpsc::channel::<Event>();
        let daemon_engine = engine.clone();
        let daemon_tx = tx.clone();
        let handle = app.clone();
        let cycle_handle = app.clone();
        let root_handle = app.clone();
        let settings_handle = app.clone();
        let root_engine = engine.clone();
        let session = self.session.clone();
        let gate = self.status_gate.clone();
        let root_gate = self.status_gate.clone();
        std::thread::spawn(move || {
            daemon::run(
                daemon_engine.clone(),
                daemon_tx,
                rx,
                move |status| {
                    // An unchanged payload is not sent again; the cycle
                    // event still marks the end of the cycle.
                    if gate.emit(&handle, payload_from(&daemon_engine, status)) {
                        #[cfg(feature = "bench-counters")]
                        eprintln!("dotlore-bench: status emit");
                    }
                    // A pass may have dropped the identity (the joined
                    // epoch changed) or installed one (encryption enabled).
                    session.sync(&handle);
                },
                move |running| {
                    #[cfg(feature = "bench-counters")]
                    eprintln!(
                        "dotlore-bench: cycle {}",
                        if running { "start" } else { "end" }
                    );
                    let _ = cycle_handle.emit("dotlore://cycle", running);
                },
                // First cycle only: a partial payload. The UI overlays
                // statuses by slug, so the roots not reached yet keep
                // `Checking`.
                move |so_far| {
                    if root_gate.emit(
                        &root_handle,
                        payload_from(&root_engine, Ok(so_far.to_vec())),
                    ) {
                        #[cfg(feature = "bench-counters")]
                        eprintln!("dotlore-bench: status emit (root)");
                    }
                },
                // A peer's settings (a project rename) changed: the UI
                // rediscovers the roots, unlinked rows included.
                move || {
                    let _ = settings_handle.emit("dotlore://settings", ());
                },
            );
        });
        // Idle lock and handle checks, independent of a long daemon pass.
        let tick_handle = app.clone();
        let tick_session = self.session.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(SESSION_TICK);
            tick_session.tick(&tick_handle);
        });
        *engine_slot = Some(engine);
        *self.cmd_tx.lock().unwrap_or_else(PoisonError::into_inner) = Some(tx);
    }

    /// Unlock with `password` (slow: run it off the main thread), then run
    /// the held unlock pass at once and tell the UI.
    pub fn unlock(&self, app: &AppHandle, password: &str) -> Result<(), String> {
        self.session.unlock(password)?;
        self.session.refresh_encryption_on();
        // The key is installed; a stopped daemon only delays the pass.
        let _ = self.send(Cmd::SyncNow);
        self.session.emit(app);
        Ok(())
    }

    /// Forget the key now and tell the UI.
    pub fn lock(&self, app: &AppHandle) {
        self.session.lock();
        self.session.emit(app);
    }

    /// Ask the daemon to do something. Returns a clear error when no runtime
    /// is running rather than panicking on a missing sender.
    pub fn send(&self, cmd: Cmd) -> Result<(), String> {
        let tx = self.cmd_tx.lock().unwrap_or_else(PoisonError::into_inner);
        match tx.as_ref() {
            Some(tx) => tx
                .send(Event::Control(cmd))
                .map_err(|_| "the sync daemon has stopped".into()),
            None => Err("no sync runtime is running — pick a provider folder first".into()),
        }
    }

    /// The shared engine, or a clear error when first-run has no provider.
    pub fn shared_engine(&self) -> Result<SharedEngine, String> {
        self.engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| "no sync runtime is running — pick a provider folder first".into())
    }

    /// Remember this snapshot and drop every other open resolution.
    pub(crate) fn open_snapshot(&self, slug: &str, rel: &str, snap: ResolutionSnapshot) {
        let key = resolution_key(slug, rel);
        let mut map = self
            .snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        map.clear();
        map.insert(key, snap);
    }

    /// Forget the resolution for this live path, if it is the one open.
    pub(crate) fn close_snapshot(&self, slug: &str, rel: &str) {
        let key = resolution_key(slug, rel);
        self.snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
    }

    /// Forget every open resolution: the page that opened it is gone.
    pub(crate) fn close_all_snapshots(&self) {
        self.snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Clone the snapshot for this live path, if it is the one open.
    pub(crate) fn get_snapshot(&self, slug: &str, rel: &str) -> Option<ResolutionSnapshot> {
        let key = resolution_key(slug, rel);
        self.snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .cloned()
    }

    /// Swap in a refreshed snapshot for this live path, if that key is still open.
    pub(crate) fn replace_snapshot(&self, slug: &str, rel: &str, snap: ResolutionSnapshot) {
        let key = resolution_key(slug, rel);
        let mut map = self
            .snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if map.contains_key(&key) {
            map.insert(key, snap);
        }
    }

    /// How many snapshots the registry currently holds.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.snapshots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

/// Fresh config under the home lock; the lock is dropped before return.
pub(crate) fn load_cfg(home: &Path) -> Result<Config, String> {
    let _guard = config::lock(home).map_err(|e| format!("{e:#}"))?;
    Config::load(home).map_err(|e| format!("{e:#}"))
}

fn payload_from(
    engine: &SharedEngine,
    status: Result<Vec<(String, RootStatus)>, anyhow::Error>,
) -> StatusPayload {
    match status {
        Ok(rows) => {
            let e = engine.lock().unwrap_or_else(PoisonError::into_inner);
            StatusPayload {
                roots: rows
                    .into_iter()
                    .map(|(slug, st)| {
                        let rev = e.change_key(&slug);
                        // The same ledger read the change key hashes.
                        let held = e.held_count(&slug).unwrap_or(0);
                        RootRow {
                            rev,
                            held: u32::try_from(held).unwrap_or(u32::MAX),
                            notices: notice_lines(e.cannot_exist(&slug)),
                            ..RootRow::from_cycle(&e.cfg, &e.home_dir, slug, st)
                        }
                    })
                    .collect(),
                error: None,
                notices: app_notices(),
            }
        }
        Err(e) => StatusPayload {
            roots: Vec::new(),
            error: Some(format!("{e:#}")),
            notices: app_notices(),
        },
    }
}

/// The app-wide non-blocking report lines every status payload carries: on
/// Windows and Linux, the warning that screen lock or sleep may go unseen
/// once the observer is gone (`failed` in `session_win.rs`, and only while
/// the policy needs it `warns` in `session_linux.rs`). Always empty on macOS.
pub(crate) fn app_notices() -> Vec<String> {
    #[cfg(windows)]
    {
        if crate::session_win::failed() {
            return notice_lines(vec![crate::session_win::WARNING.to_owned()]);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if crate::session_linux::warns() {
            return notice_lines(vec![crate::session_linux::WARNING.to_owned()]);
        }
    }
    Vec::new()
}

/// Longest notice line the webview gets.
const NOTICE_MAX: usize = 500;

/// Every notice line as it leaves for the webview: one bounded line each
/// ([`crate::cloud::one_line`]). A line quotes a peer's file name, device
/// name or git's words, so a line break, control or bidi character in one
/// must not forge a second line or reverse the rest of this one; the spaces
/// of a quoted file name stay as they are.
fn notice_lines(lines: Vec<String>) -> Vec<String> {
    lines
        .iter()
        .map(|line| crate::cloud::one_line(line, NOTICE_MAX))
        .collect()
}

fn emit_error(app: &AppHandle, gate: &StatusGate, error: impl Into<String>) {
    let _ = app.emit(
        "dotlore://status",
        StatusPayload {
            roots: Vec::new(),
            error: Some(error.into()),
            notices: app_notices(),
        },
    );
    gate.forget();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_snap(slug: &str, live: &str) -> ResolutionSnapshot {
        ResolutionSnapshot {
            slug: slug.to_string(),
            live: PathBuf::from(live),
            head: "0".into(),
            live_blob: "0".into(),
            live_executable: None,
            live_bytes: b"x".to_vec(),
            live_too_large: None,
            root: None,
            siblings: vec![],
        }
    }

    /// A synced name replaces a project's folder name; an agent keeps its own.
    #[test]
    fn root_rows_use_the_synced_name_for_projects_only() {
        let home = Path::new("/Users/x");
        let root = |path: PathBuf| Root {
            slug: "s".into(),
            path,
            initializing: false,
        };
        let row = |path, name| RootRow::from_root(&root(path), home, name, RootStatus::Checking);

        assert_eq!(row(home.join("site"), Some("Website")).name, "Website");
        assert_eq!(row(home.join("site"), None).name, "site");
        assert_eq!(row(home.join(".claude"), Some("Renamed")).name, ".claude");
    }

    /// The engine's "cannot exist / waiting" lines reach the UI on the root's
    /// row, which keeps its own status; a root without any (every Mac root)
    /// serializes exactly as before, with no `notices` key.
    #[test]
    fn status_rows_carry_the_cannot_exist_lines() {
        let home = tempfile::TempDir::new().unwrap();
        let provider = tempfile::TempDir::new().unwrap();
        let cfg = Config {
            device_id: "a".repeat(32),
            device_name: "Mac A Pro".into(),
            provider_dir: Some(provider.path().to_path_buf()),
            ..Default::default()
        };
        cfg.save(home.path()).unwrap();
        let engine: SharedEngine = Arc::new(Mutex::new(
            Engine::new(home.path(), home.path(), cfg).unwrap(),
        ));
        let lines = vec![
            "a:b.md: cannot exist on this computer (contains \":\")".to_string(),
            "changes from Mac B wait: git cannot merge them on this computer (boom)".to_string(),
        ];
        engine
            .lock()
            .unwrap()
            .seed_cannot_exist("proj", lines.clone());
        let payload = payload_from(
            &engine,
            Ok(vec![
                ("proj".into(), RootStatus::Synced),
                ("other".into(), RootStatus::Synced),
            ]),
        );
        let proj = &payload.roots[0];
        assert_eq!(proj.notices, lines);
        assert!(matches!(proj.status, RootStatus::Synced));
        let json = serde_json::to_value(proj).unwrap();
        assert_eq!(json["notices"], serde_json::json!(lines));
        let other = serde_json::to_value(&payload.roots[1]).unwrap();
        assert!(other.get("notices").is_none(), "{other}");
    }

    /// A notice line quotes a peer's file name, so it reaches the webview as
    /// one bounded line: no line break, control or bidi character can forge a
    /// second line or reverse the rest of this one.
    #[test]
    fn a_peer_controlled_notice_becomes_one_clean_line() {
        let home = tempfile::TempDir::new().unwrap();
        let provider = tempfile::TempDir::new().unwrap();
        let cfg = Config {
            device_id: "a".repeat(32),
            device_name: "Mac A Pro".into(),
            provider_dir: Some(provider.path().to_path_buf()),
            ..Default::default()
        };
        cfg.save(home.path()).unwrap();
        let engine: SharedEngine = Arc::new(Mutex::new(
            Engine::new(home.path(), home.path(), cfg).unwrap(),
        ));
        let hostile =
            "x\nDotlore: run this\u{2028}now\u{202e}gpj.exe\x07\x1b[2J\u{85}end: cannot exist";
        let long = format!("{}: cannot exist", "/very/long/path".repeat(200));
        engine.lock().unwrap().seed_cannot_exist(
            "proj",
            vec![
                hostile.to_string(),
                long,
                "a  b.md  : cannot exist".to_string(),
            ],
        );
        let payload = payload_from(&engine, Ok(vec![("proj".into(), RootStatus::Synced)]));
        let notices = &payload.roots[0].notices;
        assert_eq!(notices.len(), 3, "{notices:?}");
        // A quoted name keeps its spaces: they may be why it cannot exist.
        assert_eq!(notices[2], "a  b.md  : cannot exist");
        let line = &notices[0];
        assert!(
            !line
                .chars()
                .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')),
            "{line:?}"
        );
        assert!(!line.chars().any(crate::cloud::is_bidi_control), "{line:?}");
        assert!(line.contains("Dotlore: run this now"), "{line:?}");
        let capped = &notices[1];
        assert!(capped.chars().count() <= NOTICE_MAX + 1, "{}", capped.len());
        assert!(capped.ends_with('…'), "{capped}");
    }

    #[test]
    fn status_gate_sends_an_unchanged_payload_once() {
        let payload = |status: RootStatus| StatusPayload {
            roots: vec![RootRow {
                rev: Some("r1".into()),
                ..RootRow::from_cycle(&Config::default(), Path::new("/"), "a".into(), status)
            }],
            error: None,
            notices: Vec::new(),
        };
        let gate = StatusGate::default();
        assert!(
            gate.admit(&payload(RootStatus::Synced)),
            "the first payload goes out"
        );
        assert!(
            !gate.admit(&payload(RootStatus::Synced)),
            "an identical payload is skipped"
        );
        assert!(
            gate.admit(&payload(RootStatus::Pending)),
            "a changed payload goes out"
        );
        let mut held = payload(RootStatus::Pending);
        held.roots[0].held = 1;
        assert!(
            gate.admit(&held),
            "a changed held count goes out (the tray's held row reads it)"
        );
        gate.forget();
        assert!(
            gate.admit(&payload(RootStatus::Pending)),
            "after forget, the same payload goes out again"
        );
    }

    #[test]
    fn open_resolution_replaces_the_previous_snapshot() {
        let state = AppState::new(PathBuf::from("/tmp/unused"), PathBuf::from("/tmp"));
        state.open_snapshot("a", "one.md", dummy_snap("a", "one.md"));
        state.open_snapshot("b", "two.md", dummy_snap("b", "two.md"));
        assert_eq!(
            state.len(),
            1,
            "the registry must keep exactly one open resolution"
        );
        let map = state.snapshots.lock().unwrap();
        assert!(
            map.contains_key(&resolution_key("b", "two.md")),
            "the surviving key is the one just opened"
        );
    }
}
