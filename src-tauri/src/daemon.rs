//! Filesystem watching and polling.
//!
//! [`run`] is the whole daemon: one thread, one event channel, one wait point.
//! Watcher callbacks and control senders ([`Cmd`]) push onto the same
//! [`Sender<Event>`], so a command wakes an idle wait as fast as a file change
//! does and there is never a second thing to select on.
//!
//! Three deadlines decide when a cycle runs, and the wait is always the
//! nearest of them:
//!
//! * [`POLL`] (30 s) since the last cycle — the floor, so a missed or
//!   unsupported watcher only costs latency;
//! * [`QUIET`] (2 s) since the *last* watch event — collapses the burst of
//!   duplicates a save produces;
//! * [`CAP`] (5 s) since the *first* pending watch event — the two timers
//!   deliberately have different anchors, so a file written continuously
//!   cannot push the cycle out forever.
//!
//! Watch events are filtered against each tracked root's own ignore set
//! before they reach the channel: `~/.claude/projects/*.jsonl` and friends
//! churn constantly during a Claude session and the mirror already excludes
//! them, so waking for them would pin the daemon at one full cycle per
//! [`CAP`] for as long as the user is working. This is not the echo table the
//! plan rules out — it is "do not wake for a path we do not track" — and it
//! fails open: anything that cannot be placed inside a filtered root, and
//! every watcher error or rescan, still counts as a change. One corner is not
//! open: a root whose staging repo cannot be opened is absent from the filter
//! map, so if an *outer* root that ignores the path is in the map while the
//! inner root that tracks it is not, the vote comes out ignored. It lasts
//! until the inner root has a staging repo, and [`POLL`] bounds it to 30 s.
//!
//! The same callback bumps a per-slug dirty generation ([`DirtyGens`])
//! before it wakes the daemon. A root whose clean mark recorded the
//! generations its cycle now reads, and that the watcher fully covers, is
//! skipped whole, mirror pass included. Every doubt dirties all roots, and
//! each root has its own staggered sweeps: every [`LIGHT_SWEEP`] its
//! watcher pair is dropped, so its mirror pass and the C1-C9 check run
//! again and a change FSEvents never reports is delayed by at most that,
//! never lost; every [`DEEP_SWEEP`] its clean mark and stat cache are
//! dropped for a full cycle.
//!
//! The engine lock is never held across a wait, nor across a whole cycle: it
//! is taken once per root. [`Engine::sync_root`] takes the one home lock
//! itself and reloads `config.json` (and with it the provider) under that
//! lock, so a cycle *is* the reload: config changed behind the
//! daemon's back, and a provider transition another process committed, are
//! both picked up by the next cycle. That is why `Reload` and `SyncNow` run
//! the same code — after every cycle the watch set is re-derived from the
//! refreshed config and the watchers are rebuilt when it moved.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use notify::event::{AccessKind, AccessMode};
use notify::{Config as WatchConfig, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::engine::{Engine, RootStatus, WatchGen};
use crate::project::{EntryList, ProjectFile};
use crate::repo::{self, Fingerprint, Repo};

/// Floor: a cycle runs at least this often even with no watch events.
pub const POLL: Duration = Duration::from_secs(30);
/// Each root's watcher pair is dropped this often (a light sweep), so a
/// change FSEvents never reports is caught by its mirror pass within it.
const LIGHT_SWEEP: Duration = Duration::from_secs(600);
/// Each root's clean mark and stat cache are dropped this often (a deep
/// sweep), so even an idle root gets a full cycle that reads every file.
const DEEP_SWEEP: Duration = Duration::from_secs(3600);
/// Quiet period since the last watch event.
pub const QUIET: Duration = Duration::from_secs(2);
/// Hard cap since the first pending watch event.
pub const CAP: Duration = Duration::from_secs(5);
/// Pause after each root's guard is dropped. `std::sync::Mutex` is not fair
/// on macOS: relocking straight away wins over a woken IPC command, which
/// would then wait out the whole cycle anyway.
const HANDOFF: Duration = Duration::from_millis(1);

/// An engine shared between the daemon thread and a UI.
pub type SharedEngine = Arc<Mutex<Engine>>;

/// Canonical tracked-root path -> ignore text plus that root's include-list.
///
/// Stored as values, not compiled matchers: [`Gitignore`] is not comparable,
/// and the daemon has to notice an edited `.dotloreignore` or include-list
/// the same way it notices a moved root, or a stale filter would keep
/// swallowing a path the user just started tracking.
#[derive(Clone, PartialEq, Eq, Debug)]
struct RootFilter {
    /// The root's slug, so its events dirty its generation.
    slug: String,
    ignore: String,
    /// `None` is unconstrained (ignore text only). `Some` is the committed
    /// include-list, even when empty — an empty list still has to rebuild
    /// and still has to drop siblings.
    tracked: Option<ProjectFile>,
}

type Filters = HashMap<PathBuf, RootFilter>;

/// Per slug, the root path and staging fingerprint a [`RootFilter`] was
/// read under, so [`watch_filters`] reads it again only once they move.
type FilterMemo = HashMap<String, (PathBuf, Fingerprint, RootFilter)>;

/// One compiled [`RootFilter`]: canonical root, slug, ignore matcher and
/// include-list.
type Matcher = (PathBuf, String, Gitignore, Option<EntryList>);

/// Everything one cycle produces: the per-root statuses, the paths to watch,
/// the filters that decide which events under them matter, and the
/// transport dir events are attributed under.
type Cycle = (
    Result<Vec<(String, RootStatus)>>,
    Vec<PathBuf>,
    Filters,
    PathBuf,
);

/// What one watch event dirtied.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Dirty {
    /// These slugs, sorted and deduplicated.
    Slugs(Vec<String>),
    /// Every root: the event could not be placed, or it touched something
    /// every root depends on.
    All,
}

/// Watcher dirty generations: one per slug plus one for every root. The
/// watcher callback bumps them before it wakes the daemon, and a root may
/// skip its cycle whole only while both of its numbers equal the ones its
/// clean mark recorded. In memory only, created once per [`run`] and never
/// reset, so a pair a mark recorded can never come back.
#[derive(Default, Debug)]
struct DirtyGens {
    slugs: HashMap<String, u64>,
    all: u64,
}

impl DirtyGens {
    fn bump(&mut self, d: &Dirty) {
        match d {
            Dirty::All => self.all += 1,
            Dirty::Slugs(slugs) => {
                for slug in slugs {
                    *self.slugs.entry(slug.clone()).or_default() += 1;
                }
            }
        }
    }

    fn pair(&self, slug: &str) -> WatchGen {
        WatchGen {
            slug: self.slugs.get(slug).copied().unwrap_or(0),
            all: self.all,
        }
    }
}

type Gens = Arc<Mutex<DirtyGens>>;

/// Bump the all-generation, so no root watcher-skips on a pair read before.
fn dirty_all(gens: &Gens) {
    gens.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .bump(&Dirty::All);
}

/// What the installed watcher covers, for the watcher skip.
#[derive(Clone, Default, Debug)]
struct Live {
    /// The wanted paths it actually watches.
    paths: Vec<PathBuf>,
    /// The slugs its callback has a compiled filter for, so their events
    /// are attributed to them.
    slugs: HashSet<String>,
    /// When it was installed; `None` before the first.
    since: Option<Instant>,
}

/// The `wanted` set a watcher was built for. Taken before the build, so a
/// path replaced during it no longer matches.
struct Built {
    paths: Vec<PathBuf>,
    #[cfg(target_os = "linux")]
    idents: Vec<Option<Ident>>,
}

impl Built {
    fn new(paths: Vec<PathBuf>) -> Self {
        Self {
            #[cfg(target_os = "linux")]
            idents: paths.iter().map(|p| ident(p)).collect(),
            paths,
        }
    }
}

/// Which directory a path names: device, inode and birth time, since a new
/// directory often gets the inode of the one just deleted.
#[cfg(target_os = "linux")]
type Ident = (u64, u64, Option<std::time::SystemTime>);

#[cfg(target_os = "linux")]
fn ident(p: &Path) -> Option<Ident> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::metadata(p).ok()?;
    Some((md.dev(), md.ino(), md.created().ok()))
}

/// Whether the watcher has to be built again for `wanted`. A path it could
/// not watch is retried every cycle.
#[cfg(not(target_os = "linux"))]
fn outdated(wanted: &[PathBuf], _built: &Built, live: &Live, _now: Instant) -> bool {
    wanted != live.paths
}

/// The same on Linux, where a build walks every tree and one unreadable
/// folder or a full quota fails a whole root: such a path is retried only
/// every [`LIGHT_SWEEP`], and [`POLL`] covers it meanwhile. And inotify
/// watches a directory rather than its path, so a root deleted or moved and
/// made again (a fresh clone) needs a new watch.
#[cfg(target_os = "linux")]
fn outdated(wanted: &[PathBuf], built: &Built, live: &Live, now: Instant) -> bool {
    let Some(since) = live.since else {
        return true;
    };
    wanted != built.paths
        || wanted
            .iter()
            .map(|p| ident(p))
            .ne(built.idents.iter().copied())
        || (wanted != live.paths && now.duration_since(since) >= LIGHT_SWEEP)
}

/// Something a UI or a signal handler asks the daemon to do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cmd {
    /// Run a cycle now.
    SyncNow,
    /// Run a cycle now and re-derive the watch set from disk config.
    Reload,
    /// Stop after the cycle in flight.
    Quit,
}

/// Everything the daemon waits on, on one channel.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// Something under a watched path changed. Carries no detail on purpose:
    /// the debounce collapses a burst into one cycle. Which roots it dirtied
    /// goes to [`DirtyGens`] before the send.
    Watch,
    Control(Cmd),
}

/// Watch, poll and sync until [`Cmd::Quit`] or a dropped channel.
///
/// `tx` must be the sender half of `rx`; the daemon clones it into every
/// watcher callback, and the caller keeps it to send commands. `on_status` is
/// called once per cycle with the per-root statuses — including the first
/// `Err`, so a config that stopped parsing or a provider that vanished is
/// reported rather than swallowed. `on_cycle` is called with `true` right
/// before each cycle and `false` right after its `on_status`, so a UI can say
/// a cycle is in flight. During the first cycle only, `on_root` is called
/// after each root with the statuses so far, so a cold start shows roots as
/// they finish rather than after all of them; later cycles report whole,
/// because a UI keeps the last full report as the roots' known statuses.
/// `on_settings` is called after a cycle's settings sync changed something
/// (a peer's project rename, say), so a UI can rediscover the roots. A
/// cycle always runs before the first wait.
pub fn run(
    engine: SharedEngine,
    tx: Sender<Event>,
    rx: Receiver<Event>,
    mut on_status: impl FnMut(Result<Vec<(String, RootStatus)>>),
    mut on_cycle: impl FnMut(bool),
    mut on_root: impl FnMut(&[(String, RootStatus)]),
    mut on_settings: impl FnMut(),
) {
    let mut watcher: Option<RecommendedWatcher> = None;
    let mut live = Live::default();
    let gens = Gens::default();
    let mut memo = FilterMemo::new();
    // Anchors of the two debounce deadlines; `None` means nothing is pending.
    let mut first: Option<Instant> = None;
    let mut last: Option<Instant> = None;

    // The `Config` the caller built the engine from may already be stale, so
    // the watch set comes from the cycle rather than the other way round.
    on_cycle(true);
    let (status, wanted, filters, base) = cycle(
        &engine,
        &mut on_root,
        &mut on_settings,
        &gens,
        &live,
        &mut memo,
    );
    // Compared below instead of `live.paths`, which leaves out unwatchable
    // paths: retrying one of those must not drop the clean marks.
    let mut built = Built::new(wanted);
    rebuild(
        &tx,
        &built.paths,
        &filters,
        &base,
        &gens,
        &mut watcher,
        &mut live,
    );
    clear_marks(&engine);
    let mut sweeps = Sweeps::new(&slugs(&engine), Instant::now());
    let mut filtering = filters;
    on_status(status);
    on_cycle(false);
    // A trash left over the cap by an older build or a lowered cap shrinks
    // once at startup; later prunes follow trash writes and cap changes.
    if let Err(e) = engine
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .prune_trash()
    {
        eprintln!("dotlore: trash prune: {e:#}");
    }
    let mut next_poll = Instant::now() + POLL;

    loop {
        let mut deadline = next_poll;
        if let Some(t) = last {
            deadline = deadline.min(t + QUIET);
        }
        if let Some(t) = first {
            deadline = deadline.min(t + CAP);
        }
        let now = Instant::now();
        // A user's Sync Now or Reload always runs a full cycle.
        let mut full = false;
        // Checked before the receive, not only through a timeout: under a
        // continuous event stream `recv_timeout` would keep returning events
        // and the cap would never come due.
        if now < deadline {
            match rx.recv_timeout(deadline - now) {
                Ok(Event::Watch) => {
                    let t = Instant::now();
                    first.get_or_insert(t);
                    last = Some(t);
                    continue;
                }
                // Quit is only ever seen between cycles, because a cycle runs
                // on this thread: the bounded operation has completed.
                Ok(Event::Control(Cmd::Quit)) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(Event::Control(Cmd::SyncNow | Cmd::Reload)) => full = true,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }

        // Checked on every cycle, not only on the poll: under a steady event
        // stream cycles run on the cap and the poll never comes due.
        sweep(&engine, &mut sweeps, Instant::now());
        if full {
            clear_marks(&engine);
        }
        on_cycle(true);
        let (status, wanted, filters, base) = cycle(
            &engine,
            &mut |_| {},
            &mut on_settings,
            &gens,
            &live,
            &mut memo,
        );
        if outdated(&wanted, &built, &live, Instant::now()) || filters != filtering {
            if wanted != built.paths || filters != filtering {
                clear_marks(&engine);
            }
            built = Built::new(wanted);
            rebuild(
                &tx,
                &built.paths,
                &filters,
                &base,
                &gens,
                &mut watcher,
                &mut live,
            );
            filtering = filters;
        }
        on_status(status);
        on_cycle(false);
        first = None;
        last = None;
        next_poll = Instant::now() + POLL;
    }
}

/// Drop every root's clean mark, so its next cycle is a full one. Its own
/// statement at each call site: the guard must be gone before a cycle locks.
fn clear_marks(engine: &SharedEngine) {
    engine
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear_marks();
}

/// One sweep tier's per-root due times, staggered so a poll sweeps about
/// `n / (every / POLL)` of the `n` roots, never all of them at once.
#[derive(Debug)]
struct Schedule {
    every: Duration,
    due: HashMap<String, Instant>,
}

impl Schedule {
    /// Root `i` of `n` is first due `(i + 1) / n` of an interval after
    /// `start`, so every root is swept within the first interval.
    fn staggered(every: Duration, slugs: &[String], start: Instant) -> Self {
        let n = u32::try_from(slugs.len()).unwrap_or(u32::MAX);
        let due = (1..=n)
            .zip(slugs)
            .map(|(i, slug)| (slug.clone(), start + every * i / n))
            .collect();
        Self { every, due }
    }

    /// Whether `slug` is due at `now`. A due root moves on by whole
    /// intervals to its first due time after `now`, so it keeps its own
    /// phase. After a cycle stalls longer than `every / n`, every overdue
    /// root fires on the same poll, but each keeps its phase, so later polls
    /// are staggered again. A root seen for the first time is
    /// due one interval from `now`; its first cycle has no mark anyway.
    fn take(&mut self, slug: &str, now: Instant) -> bool {
        let Some(due) = self.due.get_mut(slug) else {
            self.due.insert(slug.to_string(), now + self.every);
            return false;
        };
        if *due > now {
            return false;
        }
        while *due <= now {
            *due += self.every;
        }
        true
    }

    fn retain(&mut self, slugs: &[String]) {
        self.due.retain(|slug, _| slugs.contains(slug));
    }
}

/// The two sweep tiers. A light sweep drops a root's watcher pair, so its
/// next cycle runs the mirror pass and the C1-C9 check: a change FSEvents
/// missed changes the walk's stat key or the cloud listing and is caught,
/// while an idle root reads no bytes and runs no git. A deep sweep drops the
/// root's clean mark and stat cache, so it runs a full cycle that reads
/// every file, for what the stat key cannot see (an unreliable ctime).
#[derive(Debug)]
struct Sweeps {
    light: Schedule,
    deep: Schedule,
}

impl Sweeps {
    fn new(slugs: &[String], start: Instant) -> Self {
        Self {
            light: Schedule::staggered(LIGHT_SWEEP, slugs, start),
            deep: Schedule::staggered(DEEP_SWEEP, slugs, start),
        }
    }
}

/// The engine's roots, as its last reload left them.
fn slugs(engine: &SharedEngine) -> Vec<String> {
    let e = engine.lock().unwrap_or_else(PoisonError::into_inner);
    e.cfg.roots.iter().map(|r| r.slug.clone()).collect()
}

/// Apply every sweep due at `now`. What a sweep drops stays dropped until
/// that root's next cycle, even one that never reaches it because an
/// earlier root failed, so a due sweep is never lost. Removed roots leave
/// the schedules; added ones join one interval out.
fn sweep(engine: &SharedEngine, sweeps: &mut Sweeps, now: Instant) {
    let slugs = slugs(engine);
    sweeps.light.retain(&slugs);
    sweeps.deep.retain(&slugs);
    let mut e = engine.lock().unwrap_or_else(PoisonError::into_inner);
    for slug in &slugs {
        // Both are taken so a light sweep due on the same poll is consumed
        // too.
        let deep = sweeps.deep.take(slug, now);
        let light = sweeps.light.take(slug, now);
        if deep {
            e.clear_mark(slug);
        } else if light {
            e.clear_watch(slug);
        }
    }
}

/// One cycle plus the watch set and event filters the refreshed config asks
/// for.
///
/// The guard is taken per root and dropped between them, so an IPC command
/// waits for at most one root rather than the whole cycle — and the daemon
/// never waits holding the engine. The first `Err` ends the cycle and is the
/// status, as it is for [`Engine::sync_all`].
///
/// Each root's watcher generations are read right before its sync, so an
/// event that lands during it moves them past what its mark records.
fn cycle(
    engine: &SharedEngine,
    on_root: &mut impl FnMut(&[(String, RootStatus)]),
    on_settings: &mut impl FnMut(),
    gens: &Gens,
    live: &Live,
    memo: &mut FilterMemo,
) -> Cycle {
    // A panic elsewhere cannot leave the engine half-written: every entry
    // point reloads config from disk under the home lock, so there is no
    // in-memory invariant a poisoned lock would be protecting.
    let lock = || engine.lock().unwrap_or_else(PoisonError::into_inner);
    // Epoch first, once per pass: a pending rejoin finishes, and the gate
    // every root's cycle reloads is evaluated from settled state. Its own
    // statement, so the guard is dropped before the next one.
    if let Err(e) = lock().ensure_epoch() {
        eprintln!("dotlore: epoch: {e:#}");
    }
    // Its own statement, so the guard is dropped before the roots loop.
    // Settings are best-effort: a failure here must not stop root sync.
    // Changed or unknown settings may change what any root mirrors. Bound
    // first, so the guard is dropped before `on_settings` runs.
    let settings = lock().sync_settings();
    match settings {
        Ok(false) => {}
        Ok(true) => {
            dirty_all(gens);
            on_settings();
        }
        Err(e) => {
            eprintln!("dotlore: settings sync: {e:#}");
            dirty_all(gens);
        }
    }
    // Bound first: a guard temporary would live to the end of the statement
    // and deadlock the per-root `lock()` below.
    let slugs = lock().root_slugs();
    let status = slugs.and_then(|slugs| {
        let mut out = Vec::new();
        for slug in slugs {
            let mut e = lock();
            // A UI command may have removed the root between two guards.
            let Some(root) = e.cfg.roots.iter().find(|r| r.slug == slug) else {
                continue;
            };
            let watch = {
                let gens = gens.lock().unwrap_or_else(PoisonError::into_inner);
                watch_pair(&gens, live, &slug, &root.path, &e.cloud.base)
            };
            let status = e.sync_root_watched(&slug, watch)?;
            drop(e);
            out.push((slug, status));
            on_root(&out);
            std::thread::sleep(HANDOFF);
        }
        Ok(out)
    });
    let e = lock();
    let wanted = wanted_paths(&e);
    let filters = watch_filters(&e, memo);
    (status, wanted, filters, e.cloud.base.clone())
}

/// The generations to hand a root's cycle, or `None` when the watcher does
/// not fully cover it: its own path and the transport dir must both be
/// watched (a skip also skips the cloud listing), its filter compiled, and
/// the watcher past the first [`QUIET`] after its install, while a fresh
/// stream may still be dropping events.
fn watch_pair(
    gens: &DirtyGens,
    live: &Live,
    slug: &str,
    root: &Path,
    base: &Path,
) -> Option<WatchGen> {
    let covered = live.since.is_some_and(|t| t.elapsed() >= QUIET)
        && live.paths.iter().any(|p| p == root)
        && live.paths.iter().any(|p| p == base)
        && live.slugs.contains(slug);
    covered.then(|| gens.pair(slug))
}

/// The ignore text that decides which events under each tracked root matter.
///
/// Keyed by the *canonical* root: FSEvents reports `/private/var/...` where
/// the config holds `/var/...`, and a prefix that never matches would filter
/// nothing. Reuses [`Repo::ignore_text`], so the daemon and the mirror cannot
/// disagree about what a root tracks. The include-list from
/// [`Repo::project_file`] is stored beside it and is strictly narrower.
///
/// A root is simply absent from the map when anything is unavailable — no
/// staging repo yet, an unresolvable path — and an absent root is unfiltered.
/// Missing a real change costs data; an extra cycle costs a few hundred
/// milliseconds.
///
/// A root whose ignore text is empty (every project root) is still entered,
/// with that empty text: nothing stops the user tracking both `~/.claude` and
/// a directory inside it, and the inner root's answer must not be the only one
/// consulted for a path the outer root tracks whole.
///
/// A root's filter comes from `memo` while its staging fingerprint (which
/// stats every file the filter is read from) is unchanged; the stats are
/// taken before the reads, so a change during them moves the next one.
fn watch_filters(e: &Engine, memo: &mut FilterMemo) -> Filters {
    let mut out = Filters::new();
    memo.retain(|slug, _| e.cfg.roots.iter().any(|r| r.slug == *slug));
    for r in &e.cfg.roots {
        let Ok(canon) = crate::portable::canonicalize(&r.path) else {
            continue;
        };
        let print = repo::staging_print(&e.home.join("repos").join(&r.slug));
        match memo.get(&r.slug) {
            Some((path, was, filter)) if *path == r.path && *was == print => {
                out.insert(canon, filter.clone());
                continue;
            }
            _ => {
                memo.remove(&r.slug);
            }
        }
        let opened = Repo::open(
            &e.home,
            &r.slug,
            &r.path,
            &e.cfg.device_name,
            &e.cfg.device_id,
        );
        let Ok(repo) = opened else {
            continue;
        };
        let Ok(file) = repo.project_file() else {
            continue;
        };
        let filter = RootFilter {
            slug: r.slug.clone(),
            ignore: repo.ignore_text(&e.home_dir),
            tracked: Some(file),
        };
        memo.insert(r.slug.clone(), (r.path.clone(), print, filter.clone()));
        out.insert(canon, filter);
    }
    out
}

/// Every tracked root plus the transport dir, minus what is not there yet.
///
/// The transport dir is the cloud root (the joined epoch directory, which
/// [`watch_pair`] looks for) and `<provider>/dotlore` above it, so a new
/// `e-<id>` directory wakes the daemon too. Never the provider folder
/// itself: that one may be the user's whole iCloud Drive, and watching it
/// recursively would hold the daemon at one cycle per [`CAP`] forever.
///
/// Dropping paths that do not exist is also how they get picked up later: a
/// deleted root or a transport dir that no device has published into yet is
/// absent from the set, so the set differs again the moment it appears and the
/// next cycle rebuilds.
///
/// On Linux a path that is itself a symlink is dropped too: the watcher would
/// walk whatever tree it points at, yet not watch the top of it. [`POLL`]
/// still covers it, and [`watch_pair`] never lets its roots skip a cycle.
fn wanted_paths(e: &Engine) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = e.cfg.roots.iter().map(|r| r.path.clone()).collect();
    v.push(e.cloud.base.clone());
    v.extend(e.cloud_top_dir());
    v.retain(|p| p.exists() && !(cfg!(target_os = "linux") && p.is_symlink()));
    v.sort();
    v.dedup();
    v
}

/// Free every inotify watch of the previous watcher before a new one is built.
///
/// The kernel counts watches per user, so with both installed a tree over half
/// of `max_user_watches` would fail every rebuild. notify frees them on its own
/// thread, which drops the callback, and the callback's `gens`, last: wait for
/// that, but never hang the daemon on it.
#[cfg(target_os = "linux")]
fn release(watcher: &mut Option<RecommendedWatcher>, gens: &Gens) {
    drop(watcher.take());
    let deadline = Instant::now() + QUIET;
    while Arc::strong_count(gens) > 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Install a watcher for `wanted`, then drop the previous one.
///
/// In that order: the two overlap for an instant, which costs duplicate events
/// the debounce collapses, where the reverse would leave a window with nothing
/// watching. Linux takes the reverse, for its quota (see [`release`]). A change
/// in that window wakes nothing, but the rebuild dirties all, so the next cycle,
/// at most [`POLL`] away, runs every root's mirror pass. A path that cannot be watched is left out of `live.paths` rather
/// than reported — the root's own `RootMissing` status already says it — and
/// is retried later (see [`outdated`]).
///
/// The callback bumps `gens` for every event it lets through. Every rebuild
/// also dirties all: a fresh stream drops events for a moment, so no pair
/// read before it may still be trusted.
fn rebuild(
    tx: &Sender<Event>,
    wanted: &[PathBuf],
    filters: &Filters,
    base: &Path,
    gens: &Gens,
    watcher: &mut Option<RecommendedWatcher>,
    live: &mut Live,
) {
    let matchers = build_matchers(filters);
    let slugs: HashSet<String> = matchers.iter().map(|m| m.1.clone()).collect();
    // FSEvents reports `/private/var/...` where the config may hold `/var/...`.
    let mut bases = vec![base.to_path_buf()];
    bases.extend(
        crate::portable::canonicalize(base)
            .ok()
            .filter(|c| c != base),
    );
    #[cfg(target_os = "linux")]
    release(watcher, gens);
    let sender = tx.clone();
    let dirty = Arc::clone(gens);
    let on_event = move |res: notify::Result<notify::Event>| {
        let Some(d) = dirty_for(&matchers, &bases, &res) else {
            return;
        };
        dirty
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .bump(&d);
        let _ = sender.send(Event::Watch);
    };
    // Symlinks are never followed: one to `/` in a project or the cloud folder
    // would have inotify watch the whole disk. FSEvents and the Windows
    // watcher ignore the option.
    let config = WatchConfig::default().with_follow_symlinks(false);
    let Ok(mut w) = RecommendedWatcher::new(on_event, config) else {
        // No new watcher: the old one (if any, never on Linux) keeps waking
        // the daemon, but its filters are stale, so nothing counts as covered
        // and the next cycle tries again.
        *live = Live::default();
        dirty_all(gens);
        return;
    };
    let mut ok = Vec::new();
    for p in wanted {
        if w.watch(p, RecursiveMode::Recursive).is_ok() {
            ok.push(p.clone());
        }
    }
    *watcher = Some(w);
    *live = Live {
        paths: ok,
        slugs,
        since: Some(Instant::now()),
    };
    dirty_all(gens);
}

/// Compile each root's ignore text once per watcher, not once per event.
///
/// A text the matcher rejects drops that root from the list, which leaves it
/// unfiltered.
fn build_matchers(filters: &Filters) -> Vec<Matcher> {
    let mut out = Vec::new();
    for (root, filter) in filters {
        let mut b = GitignoreBuilder::new(root);
        if !filter.ignore.lines().all(|l| b.add_line(None, l).is_ok()) {
            continue;
        }
        let Ok(gi) = b.build() else {
            continue;
        };
        out.push((
            root.clone(),
            filter.slug.clone(),
            gi,
            filter.tracked.as_ref().map(ProjectFile::tracked),
        ));
    }
    out
}

/// Whether an event is worth a cycle (`Some`), and which roots it dirties.
///
/// A read is not a change. inotify reports every open, the daemon's own
/// included, so counting them would make each cycle wake the next one.
/// Closing a file that was open for writing does count. FSEvents and the
/// Windows watcher never report an access, so this drops nothing there.
///
/// Every failure mode answers yes, for every root: a watcher error, a rescan,
/// an event with no paths, a path under no tracked root and outside the
/// transport dir. Only an event whose paths are *all* ignored by every
/// tracked root that contains them is dropped. A path that counts dirties
/// every root containing it (a nested root marks both) and, under
/// `<base>/<slug>/`, that slug; `<base>/_settings/`, an `e-<id>` epoch
/// directory, anything else the transport dir holds and anything under
/// `<provider>/dotlore` outside the joined epoch directory dirty all.
fn dirty_for(
    matchers: &[Matcher],
    bases: &[PathBuf],
    res: &notify::Result<notify::Event>,
) -> Option<Dirty> {
    let Ok(ev) = res else {
        // Errors and overflows are events too: something changed, or the
        // watcher lost track of what did. Either way, cycle.
        return Some(Dirty::All);
    };
    if ev.need_rescan() || ev.paths.is_empty() {
        return Some(Dirty::All);
    }
    if matches!(ev.kind, EventKind::Access(kind) if kind != AccessKind::Close(AccessMode::Write)) {
        return None;
    }
    let mut slugs = Vec::new();
    let mut counts = false;
    for p in &ev.paths {
        if ignored(matchers, p) {
            continue;
        }
        counts = true;
        let Some(owners) = owners(matchers, bases, p) else {
            return Some(Dirty::All);
        };
        slugs.extend(owners);
    }
    slugs.sort();
    slugs.dedup();
    counts.then_some(Dirty::Slugs(slugs))
}

/// The slugs a counted path belongs to, or `None` when it cannot be placed
/// on a slug at all.
fn owners(matchers: &[Matcher], bases: &[PathBuf], p: &Path) -> Option<Vec<String>> {
    let mut out: Vec<String> = matchers
        .iter()
        .filter(|(root, ..)| rel_under(p, root).is_some())
        .map(|(_, slug, ..)| slug.clone())
        .collect();
    for base in bases {
        let Some(rel) = rel_under(p, base) else {
            continue;
        };
        // The dir itself, `_settings`, and any name no slug can have (a
        // provider that changed its case would otherwise dirty nothing).
        let Some(Component::Normal(name)) = rel.components().next() else {
            return None;
        };
        let name = name.to_str().filter(|n| crate::repo::valid_slug(n))?;
        // A new epoch directory beside a legacy layout, never a slug.
        if crate::cloud::epoch_dir_id(name).is_some() {
            return None;
        }
        out.push(name.to_string());
    }
    (!out.is_empty()).then_some(out)
}

/// Whether *every* tracked root containing `p` ignores it.
///
/// Every containing root gets a vote, not just the first: nothing forbids
/// tracking a directory inside another tracked root, and one root ignoring a
/// path says nothing about whether the other mirrors it. A path no root
/// contains is not ignored — the transport dir reaches this and must always
/// count.
fn ignored(matchers: &[Matcher], p: &Path) -> bool {
    // A deleted path has no type left to read, and the answer can differ by
    // type (`!/agents/` re-includes a directory but not a file), so an unknown
    // type is ignored only when both answers agree.
    let dir = fs::symlink_metadata(p).map(|md| md.is_dir());
    let mut contained = false;
    for (root, _, gi, include) in matchers {
        let Some(rel) = rel_under(p, root) else {
            continue;
        };
        let rel = rel.as_path();
        contained = true;
        // The root itself.
        if rel.as_os_str().is_empty() {
            return false;
        }
        // Outside the include-list: this root does not track it. Ancestors of
        // a nested entry still vote "wake" so creating or deleting the parent
        // directory of a tracked file is seen.
        if let Some(include) = include {
            if !include.contains_rel(rel) && !include.has_tracked_descendant(rel) {
                continue;
            }
        }
        // Relative paths only: the matcher panics on an absolute path it
        // cannot strip its own root from.
        let hit = staging_private(rel)
            || match dir {
                Ok(d) => gi.matched_path_or_any_parents(rel, d).is_ignore(),
                Err(_) => {
                    gi.matched_path_or_any_parents(rel, true).is_ignore()
                        && gi.matched_path_or_any_parents(rel, false).is_ignore()
                }
            };
        if !hit {
            return false;
        }
    }
    contained
}

/// `path` relative to `root`, comparing without a `\\?\` prefix on either:
/// a watcher reports paths in the form it was given, which need not be the
/// form a root or the provider was stored in.
fn rel_under(path: &Path, root: &Path) -> Option<PathBuf> {
    let path = crate::portable::without_verbatim(path);
    let root = crate::portable::without_verbatim(root);
    path.strip_prefix(root.as_ref()).ok().map(Path::to_path_buf)
}

/// A name the mirror never carries either way, for any root.
///
/// [`crate::project::staging_private`] plus `.DS_Store`, which the shared
/// predicate deliberately omits so `delete_stale` can still prune a stray
/// Finder file from the worktree. The ignore text alone does not cover
/// these: a project root's text is empty, so without this a `git` operation
/// anywhere in a tracked project directory, and dotlore's own
/// `.dotlore-tmp` and `.conflict-` writes, each buy a no-op cycle.
fn staging_private(rel: &Path) -> bool {
    rel.components().any(|c| {
        matches!(c, std::path::Component::Normal(n) if {
            let n = n.to_string_lossy();
            crate::project::staging_private(&n) || n == ".DS_Store"
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::thread::JoinHandle;

    use tempfile::TempDir;

    use crate::config::{Config, Root};

    type Status = Result<Vec<(String, RootStatus)>>;

    fn engine_at(home: &Path, provider: &Path) -> SharedEngine {
        let mut cfg = Config::load(home).unwrap();
        cfg.provider_dir = Some(provider.to_path_buf());
        cfg.save(home).unwrap();
        Arc::new(Mutex::new(Engine::new(home, home, cfg).unwrap()))
    }

    /// Start the daemon and wait for its initial cycle: once that status is
    /// in, the loop is at the wait point, which is the handshake every timing
    /// assertion below needs.
    fn start(engine: &SharedEngine) -> (Sender<Event>, Receiver<Status>, JoinHandle<()>) {
        let (tx, rx) = mpsc::channel();
        let (stx, srx) = mpsc::channel();
        let e = Arc::clone(engine);
        let t = tx.clone();
        let h = thread::spawn(move || {
            run(
                e,
                t,
                rx,
                move |s| {
                    let _ = stx.send(s);
                },
                |_| {},
                |_| {},
                || {},
            )
        });
        srx.recv_timeout(Duration::from_secs(30))
            .expect("initial cycle")
            .expect("initial cycle failed");
        (tx, srx, h)
    }

    /// Wait until the daemon has been quiet for `QUIET + 1 s`, then swallow
    /// whatever it produced getting there.
    ///
    /// Two things need this. A cycle that publishes a bundle writes under the
    /// watched transport dir, so the first cycle echoes into one or two more;
    /// and a freshly installed FSEvents stream drops events for a few hundred
    /// milliseconds, so a write has to come well after the last `rebuild`.
    /// Returning only after a silent window covers both. `POLL` is 30 s, so
    /// the window always exists.
    fn settle(srx: &Receiver<Status>) {
        while srx.recv_timeout(QUIET + Duration::from_secs(1)).is_ok() {}
    }

    fn quit(tx: &Sender<Event>, h: JoinHandle<()>) {
        let _ = tx.send(Event::Control(Cmd::Quit));
        h.join().unwrap();
    }

    #[test]
    fn idle_sync_now_wakes_within_250ms() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let engine = engine_at(home.path(), provider.path());
        let (tx, srx, h) = start(&engine);

        let t0 = Instant::now();
        tx.send(Event::Control(Cmd::SyncNow)).unwrap();
        srx.recv_timeout(Duration::from_millis(250))
            .expect("SyncNow did not wake the wait")
            .unwrap();
        assert!(t0.elapsed() < Duration::from_millis(250));

        quit(&tx, h);
    }

    #[test]
    fn idle_quit_exits_within_250ms() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let engine = engine_at(home.path(), provider.path());
        let (tx, _srx, h) = start(&engine);

        let t0 = Instant::now();
        tx.send(Event::Control(Cmd::Quit)).unwrap();
        while !h.is_finished() && t0.elapsed() < Duration::from_millis(250) {
            thread::sleep(Duration::from_millis(2));
        }
        assert!(h.is_finished(), "Quit did not wake the wait");
        h.join().unwrap();
    }

    #[test]
    fn one_watch_event_cycles_after_the_quiet_period() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let engine = engine_at(home.path(), provider.path());
        let (tx, srx, h) = start(&engine);

        let t0 = Instant::now();
        tx.send(Event::Watch).unwrap();
        srx.recv_timeout(Duration::from_secs(4))
            .expect("no cycle within the quiet period")
            .unwrap();
        let waited = t0.elapsed();
        assert!(
            waited >= Duration::from_millis(1500),
            "cycled per event, after {waited:?}"
        );
        assert!(waited < Duration::from_millis(3500), "cycled at {waited:?}");

        quit(&tx, h);
    }

    #[test]
    fn a_continuous_event_stream_still_cycles_at_the_cap() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let engine = engine_at(home.path(), provider.path());
        let (tx, srx, h) = start(&engine);

        // 8 s of events, one every 100 ms: the quiet period never comes due,
        // so only the cap anchored on the *first* event can fire. Anchored on
        // the last one it would be 8 s + QUIET, past the bound below.
        let stream = tx.clone();
        let t0 = Instant::now();
        let feeder = thread::spawn(move || {
            for _ in 0..80 {
                if stream.send(Event::Watch).is_err() {
                    return;
                }
                thread::sleep(Duration::from_millis(100));
            }
        });

        srx.recv_timeout(Duration::from_secs(9))
            .expect("no cycle within the 5 s cap")
            .unwrap();
        let waited = t0.elapsed();
        assert!(
            waited >= Duration::from_secs(4),
            "cycled before the cap, after {waited:?}"
        );

        quit(&tx, h);
        feeder.join().unwrap();
    }

    /// A cold start syncs every root before the one `on_status`; each root's
    /// status is reported as it lands, so the UI is not stuck on `Checking`
    /// for roots that finished long ago.
    #[test]
    fn each_root_is_reported_as_soon_as_it_is_synced() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let a = TempDir::new().unwrap();
        let b = TempDir::new().unwrap();
        fs::write(a.path().join("CLAUDE.md"), b"a\n").unwrap();
        fs::write(b.path().join("CLAUDE.md"), b"b\n").unwrap();
        let engine = engine_at(home.path(), provider.path());
        {
            let mut e = engine.lock().unwrap();
            e.add_root(a.path(), Some("a")).unwrap();
            e.add_root(b.path(), Some("b")).unwrap();
        }

        let (tx, rx) = mpsc::channel();
        let (ptx, prx) = mpsc::channel();
        let ptx_status = ptx.clone();
        let e = Arc::clone(&engine);
        let t = tx.clone();
        let h = thread::spawn(move || {
            run(
                e,
                t,
                rx,
                move |s| {
                    let _ = ptx_status.send(("status", s.unwrap()));
                },
                |_| {},
                move |so_far| {
                    let _ = ptx.send(("root", so_far.to_vec()));
                },
                || {},
            )
        });

        let next_status = || {
            let mut seen = Vec::new();
            loop {
                let got = prx
                    .recv_timeout(Duration::from_secs(30))
                    .expect("no report");
                let done = got.0 == "status";
                seen.push(got);
                if done {
                    return seen;
                }
            }
        };
        let first = next_status();
        // Later cycles report whole: the UI keeps the last full payload as
        // its known statuses, and a partial one would reset the rest to
        // `Checking` mid-cycle.
        tx.send(Event::Control(Cmd::SyncNow)).unwrap();
        let later = next_status();
        quit(&tx, h);

        let synced = |s: &str| (s.to_string(), RootStatus::Synced);
        assert_eq!(
            first,
            vec![
                ("root", vec![synced("a")]),
                ("root", vec![synced("a"), synced("b")]),
                ("status", vec![synced("a"), synced("b")]),
            ]
        );
        assert_eq!(later, vec![("status", vec![synced("a"), synced("b")])]);
    }

    #[test]
    fn a_cycle_imports_peer_settings() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let engine = engine_at(home.path(), provider.path());
        let peer = Config {
            max_file_mb: Some(7),
            ..Default::default()
        };
        let cloud = crate::cloud::Cloud::new_open(provider.path().join("dotlore"));
        cloud
            .publish_settings(
                &"b".repeat(32),
                1,
                &crate::settings::local(&peer).to_bytes(),
            )
            .unwrap();

        let gens = Gens::default();
        cycle(
            &engine,
            &mut |_| {},
            &mut || {},
            &gens,
            &Live::default(),
            &mut FilterMemo::new(),
        )
        .0
        .unwrap();
        assert_eq!(Config::load(home.path()).unwrap().max_file_mb, Some(7));
        // Imported settings change what every root mirrors.
        assert_eq!(gens.lock().unwrap().all, 1, "no root may watcher-skip");

        // A settings sync that fails may have missed a change: same answer.
        let mut cfg = Config::load(home.path()).unwrap();
        cfg.provider_dir = None;
        cfg.save(home.path()).unwrap();
        let _ = cycle(
            &engine,
            &mut |_| {},
            &mut || {},
            &gens,
            &Live::default(),
            &mut FilterMemo::new(),
        );
        assert_eq!(gens.lock().unwrap().all, 2, "an Err also dirties all");
    }

    #[test]
    fn run_prunes_the_trash_at_startup() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let mut cfg = Config::load(home.path()).unwrap();
        cfg.trash_max_mb = Some(100);
        cfg.save(home.path()).unwrap();
        let engine = engine_at(home.path(), provider.path());
        let days = ["2026-01-01", "2026-01-02", "2026-01-03"];
        for day in days {
            let dir = home.path().join("trash/a").join(day).join("120000");
            fs::create_dir_all(&dir).unwrap();
            // Sparse: 3 x 60 MiB is over the 100 MB cap without the disk cost.
            fs::File::create(dir.join("big"))
                .unwrap()
                .set_len(60 * 1024 * 1024)
                .unwrap();
        }

        let (tx, rx) = mpsc::channel();
        tx.send(Event::Control(Cmd::Quit)).unwrap();
        run(engine, tx, rx, |_| {}, |_| {}, |_| {}, || {});

        let left: Vec<bool> = days
            .iter()
            .map(|day| home.path().join("trash/a").join(day).exists())
            .collect();
        assert_eq!(left, [false, false, true]);
    }

    #[test]
    fn a_settings_failure_does_not_stop_root_sync() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        fs::write(root.path().join("CLAUDE.md"), b"a\n").unwrap();
        let engine = engine_at(home.path(), provider.path());
        {
            let mut e = engine.lock().unwrap();
            e.add_root(root.path(), Some("a")).unwrap();
            e.set_max_file_mb(7).unwrap();
        }
        let settings = provider.path().join("dotlore/_settings");
        fs::remove_dir_all(&settings).unwrap();
        fs::write(&settings, b"").unwrap();
        // The failure is real: the republish cannot create its dir.
        assert!(engine.lock().unwrap().sync_settings().is_err());

        let status = cycle(
            &engine,
            &mut |_| {},
            &mut || {},
            &Gens::default(),
            &Live::default(),
            &mut FilterMemo::new(),
        )
        .0
        .unwrap();
        assert_eq!(status, vec![("a".to_string(), RootStatus::Synced)]);
    }

    #[test]
    fn a_config_change_behind_the_daemon_is_picked_up_next_cycle() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        fs::write(root.path().join("CLAUDE.md"), b"hi\n").unwrap();
        // Created up front, so the event asserted at the end of the test is
        // the write *inside* it and nothing about the directory itself: it is
        // `RecursiveMode::Recursive` that has to carry it.
        fs::create_dir_all(root.path().join("docs")).unwrap();
        let engine = engine_at(home.path(), provider.path());
        let (tx, srx, h) = start(&engine);

        // A second Engine on the same home takes the lock itself, and the
        // daemon's in-memory config knows nothing about the root it registered.
        let mut cli = {
            let cfg = Config::load(home.path()).unwrap();
            Engine::new(home.path(), home.path(), cfg).unwrap()
        };
        cli.add_root(root.path(), Some("live")).unwrap();

        tx.send(Event::Control(Cmd::SyncNow)).unwrap();
        let status = srx
            .recv_timeout(Duration::from_secs(30))
            .expect("no cycle after SyncNow")
            .unwrap();
        assert_eq!(
            status,
            vec![("live".to_string(), RootStatus::Synced)],
            "the cycle did not reload the config the second engine wrote"
        );

        // Same again for the provider: `configure_provider` commits the
        // transition under the home lock, and the daemon's next cycle must
        // pick up the new runtime rather than keep publishing to the old
        // folder. Reload needs no separate path because of this.
        let moved = TempDir::new().unwrap();
        crate::engine::configure_provider(home.path(), home.path(), moved.path()).unwrap();
        tx.send(Event::Control(Cmd::Reload)).unwrap();
        let status = srx
            .recv_timeout(Duration::from_secs(30))
            .expect("no cycle after Reload")
            .unwrap();
        assert_eq!(
            status,
            vec![("live".to_string(), RootStatus::Synced)],
            "the cycle did not survive the provider switch"
        );

        // The watcher clause of the same regression bullet: `live` is
        // local to `run`, so the only way to observe that the rebuild after
        // the transition actually installed a watcher on the newly registered
        // root is to make the filesystem produce the event. A subdirectory,
        // because `RecursiveMode::Recursive` is what is under test.
        settle(&srx);
        fs::write(root.path().join("docs/new.md"), b"real\n").unwrap();
        srx.recv_timeout(Duration::from_secs(6))
            .expect("a real filesystem event did not reach the daemon")
            .unwrap();

        quit(&tx, h);
        let e = engine.lock().unwrap();
        assert_eq!(e.cfg.roots.len(), 1, "the reload lost a root");
        assert_eq!(e.cfg.roots[0].slug, "live");
        assert_eq!(
            e.cloud.base,
            crate::portable::canonicalize(moved.path())
                .unwrap()
                .join("dotlore"),
            "the daemon kept the old provider runtime"
        );
    }

    #[test]
    fn the_watch_set_is_the_existing_roots_plus_the_transport_dir() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let here = home.path().join("here");
        fs::create_dir_all(&here).unwrap();
        let engine = engine_at(home.path(), provider.path());
        let (transport, paths) = {
            let mut e = engine.lock().unwrap();
            for (slug, path) in [("here", here.clone()), ("gone", home.path().join("gone"))] {
                e.cfg.roots.push(Root {
                    slug: slug.into(),
                    path,
                    initializing: false,
                });
            }
            fs::create_dir_all(&e.cloud.base).unwrap();
            (e.cloud.base.clone(), wanted_paths(&e))
        };

        assert!(paths.contains(&here), "a tracked root is not watched");
        assert!(
            paths.contains(&transport),
            "{} is not watched",
            transport.display()
        );
        assert!(
            !paths.contains(&home.path().join("gone")),
            "a missing root must not be watched"
        );
        assert!(
            !paths.contains(&provider.path().to_path_buf()),
            "the provider folder itself must not be watched"
        );
    }

    /// A project root's ignore text is empty, but it still has to be in the
    /// map: the map is also how [`ignored`] learns which roots contain a path,
    /// and a root that mirrors everything must be able to say so.
    #[test]
    fn watch_filters_holds_every_tracked_directory_root() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        fs::write(root.path().join("CLAUDE.md"), b"hi\n").unwrap();
        let engine = engine_at(home.path(), provider.path());
        {
            let cfg = Config::load(home.path()).unwrap();
            let mut cli = Engine::new(home.path(), home.path(), cfg).unwrap();
            cli.add_root(root.path(), Some("proj")).unwrap();
        }

        let mut e = engine.lock().unwrap();
        e.sync_all().unwrap();
        let mut memo = FilterMemo::new();
        let canon = crate::portable::canonicalize(root.path()).unwrap();
        let filters = watch_filters(&e, &mut memo);
        assert_eq!(
            filters.get(&canon).map(|f| f.ignore.as_str()),
            Some(crate::project::DEFAULT_NEVER_IGNORE),
            "a project root is missing from the filter map: {filters:?}"
        );

        // A remembered filter follows a change to the staged never-list.
        let ignore = home
            .path()
            .join("repos/proj")
            .join(crate::project::IGNORE_FILE);
        fs::write(&ignore, "/other/\n").unwrap();
        let filters = watch_filters(&e, &mut memo);
        assert_eq!(
            filters.get(&canon).map(|f| f.ignore.clone()),
            Some(repo::join_ignore("/other/\n", ""))
        );
    }

    /// The same skip under a real watcher: `rebuild` must produce a coverage
    /// the engine accepts, and a real FSEvents event for a tracked file must
    /// end it. `Event::Watch` sent by hand wakes a cycle but bumps nothing.
    #[test]
    fn a_real_watcher_lets_an_idle_root_skip_and_its_edit_ends_the_skip() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let live_file = root.path().join("CLAUDE.md");
        fs::write(&live_file, b"one\n").unwrap();
        let engine = engine_at(home.path(), provider.path());
        engine
            .lock()
            .unwrap()
            .add_root(root.path(), Some("a"))
            .unwrap();
        let (tx, srx, h) = start(&engine);
        settle(&srx);
        let nudge_until_skipped = || {
            (0..4).any(|_| {
                tx.send(Event::Watch).unwrap();
                srx.recv_timeout(Duration::from_secs(10))
                    .expect("no cycle after a nudge")
                    .unwrap();
                engine.lock().unwrap().last_cycle_watch_skipped("a")
            })
        };

        assert!(nudge_until_skipped(), "an idle covered root never skipped");
        fs::write(&live_file, b"two\n").unwrap();
        srx.recv_timeout(Duration::from_secs(6))
            .expect("a tracked edit did not wake the daemon")
            .unwrap();
        settle(&srx);
        assert_eq!(
            fs::read(home.path().join("repos/a/CLAUDE.md")).unwrap(),
            b"two\n",
            "the edit's cycle was skipped"
        );
        // The publish echo moved the generation once more; the cycle that
        // ran on it records it, so the skip comes back.
        assert!(nudge_until_skipped(), "the skip did not come back");

        quit(&tx, h);
    }

    fn matcher(root: &str, text: &str) -> Vec<Matcher> {
        build_matchers(&Filters::from([(
            PathBuf::from(root),
            RootFilter {
                slug: root.to_string(),
                ignore: text.to_string(),
                tracked: None,
            },
        )]))
    }

    /// Only accesses that cannot have changed the file are dropped; a rescan
    /// flag still wins.
    #[test]
    fn a_read_is_not_a_change_but_a_close_after_write_is() {
        let m = matcher("/r", "");
        let dirty = |kind: EventKind| {
            let ev = notify::Event::new(kind).add_path(PathBuf::from("/r/a.md"));
            dirty_for(&m, &[], &Ok(ev))
        };
        for kind in [
            AccessKind::Open(AccessMode::Any),
            AccessKind::Close(AccessMode::Read),
            AccessKind::Read,
        ] {
            assert_eq!(dirty(EventKind::Access(kind)), None, "{kind:?}");
        }
        let changed = Some(Dirty::Slugs(vec!["/r".to_string()]));
        for kind in [
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
            EventKind::Modify(notify::event::ModifyKind::Any),
            EventKind::Any,
        ] {
            assert_eq!(dirty(kind), changed, "{kind:?}");
        }
        let rescan = notify::Event::new(EventKind::Access(AccessKind::Read))
            .add_path(PathBuf::from("/r/a.md"))
            .set_flag(notify::event::Flag::Rescan);
        assert_eq!(dirty_for(&m, &[], &Ok(rescan)), Some(Dirty::All));
    }

    /// The same under a real inotify watcher: reading a watched tree, as every
    /// cycle does, must not wake the daemon, and a write must.
    #[cfg(target_os = "linux")]
    #[test]
    fn reading_a_watched_file_wakes_nothing_and_writing_it_does() {
        let td = TempDir::new().unwrap();
        let root = crate::portable::canonicalize(td.path()).unwrap();
        let file = root.join("sub/a.md");
        fs::create_dir(root.join("sub")).unwrap();
        fs::write(&file, b"one").unwrap();
        let filters = Filters::from([(
            root.clone(),
            RootFilter {
                slug: "a".into(),
                ignore: String::new(),
                tracked: None,
            },
        )]);
        let (tx, rx) = mpsc::channel();
        let gens = Gens::default();
        let (mut watcher, mut live) = (None, Live::default());
        rebuild(
            &tx,
            std::slice::from_ref(&root),
            &filters,
            Path::new("/nonexistent-dotlore-base"),
            &gens,
            &mut watcher,
            &mut live,
        );
        assert_eq!(live.paths, [root.clone()]);

        assert_eq!(fs::read(&file).unwrap(), b"one");
        assert_eq!(fs::read_dir(root.join("sub")).unwrap().count(), 1);
        assert!(
            rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "a read woke the daemon"
        );
        assert!(gens.lock().unwrap().slugs.is_empty());

        fs::write(&file, b"two").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("a write did not wake the daemon");
        assert!(gens.lock().unwrap().slugs.contains_key("a"));
    }

    /// `rebuild` for one unfiltered root with slug `a`.
    #[cfg(target_os = "linux")]
    fn rebuild_for(
        root: &Path,
        tx: &Sender<Event>,
        gens: &Gens,
        watcher: &mut Option<RecommendedWatcher>,
    ) {
        let filter = RootFilter {
            slug: "a".into(),
            ignore: String::new(),
            tracked: None,
        };
        let mut live = Live::default();
        rebuild(
            tx,
            &[root.to_path_buf()],
            &Filters::from([(root.to_path_buf(), filter)]),
            Path::new("/nonexistent-dotlore-base"),
            gens,
            watcher,
            &mut live,
        );
        assert_eq!(live.paths, [root]);
    }

    /// Watch `paths` unfiltered, as `run` does.
    #[cfg(target_os = "linux")]
    fn watch_all(paths: &[&Path]) -> (Built, Live, Option<RecommendedWatcher>) {
        let built = Built::new(paths.iter().map(|p| p.to_path_buf()).collect());
        let (tx, _rx) = mpsc::channel();
        let (mut watcher, mut live) = (None, Live::default());
        rebuild(
            &tx,
            &built.paths,
            &Filters::new(),
            Path::new("/nonexistent-dotlore-base"),
            &Gens::default(),
            &mut watcher,
            &mut live,
        );
        (built, live, watcher)
    }

    /// One folder inotify may not read, or a full quota, fails a whole root.
    /// Each rebuild walks every root and stops every watcher skip.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_path_that_cannot_be_watched_is_not_retried_every_cycle() {
        let td = TempDir::new().unwrap();
        let missing = td.path().join("missing");
        let (built, live, _watcher) = watch_all(&[td.path(), &missing]);
        assert_eq!(live.paths, [td.path()]);

        let since = live.since.unwrap();
        let retry = |after| outdated(&built.paths, &built, &live, since + after);
        assert!(!retry(POLL));
        assert!(retry(LIGHT_SWEEP));
    }

    /// inotify watches the directory, not its path: after a re-clone between
    /// two cycles the watcher still holds the deleted one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_recreated_root_is_watched_again() {
        let td = TempDir::new().unwrap();
        let (gone, moved) = (td.path().join("gone"), td.path().join("moved"));
        for (root, replace) in [
            (&gone, (|p| fs::remove_dir(p).unwrap()) as fn(&Path)),
            (&moved, |p| fs::rename(p, p.with_extension("old")).unwrap()),
        ] {
            fs::create_dir(root).unwrap();
            let (built, live, _watcher) = watch_all(&[root]);
            let now = live.since.unwrap();
            assert!(!outdated(&built.paths, &built, &live, now));
            // Birth times come from a clock that moves every few ms.
            thread::sleep(Duration::from_millis(50));
            replace(root);
            fs::create_dir(root).unwrap();
            assert!(outdated(&built.paths, &built, &live, now), "{root:?}");
        }
    }

    /// A symlink in a project or the cloud folder may point at `/`.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_symlink_in_a_watched_root_is_not_followed() {
        let (td, other) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let root = crate::portable::canonicalize(td.path()).unwrap();
        fs::create_dir(other.path().join("sub")).unwrap();
        std::os::unix::fs::symlink(other.path(), root.join("link")).unwrap();
        let (tx, rx) = mpsc::channel();
        let (gens, mut watcher) = (Gens::default(), None);
        rebuild_for(&root, &tx, &gens, &mut watcher);

        fs::write(other.path().join("a.md"), b"one").unwrap();
        fs::write(other.path().join("sub/a.md"), b"one").unwrap();
        assert!(
            rx.recv_timeout(Duration::from_millis(500)).is_err(),
            "a change behind a symlink woke the daemon"
        );

        fs::write(root.join("a.md"), b"one").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("a write in the root did not wake the daemon");
    }

    /// A cloud folder that is itself a symlink is polled, not watched; one
    /// reached through a symlinked provider is stored resolved and watched.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_wanted_path_that_is_a_symlink_is_not_watched() {
        let (home, td) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let real = crate::portable::canonicalize(td.path()).unwrap();
        fs::create_dir_all(real.join("provider/dotlore")).unwrap();
        fs::create_dir(real.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(real.join("provider"), real.join("alias")).unwrap();
        let engine = engine_at(home.path(), &real.join("alias"));
        let base = real.join("provider/dotlore");
        assert_eq!(wanted_paths(&engine.lock().unwrap()), [base.clone()]);

        fs::remove_dir(&base).unwrap();
        std::os::unix::fs::symlink(real.join("elsewhere"), &base).unwrap();
        assert!(wanted_paths(&engine.lock().unwrap()).is_empty());
    }

    /// inotify watches count per user, so two watchers at once need twice the
    /// quota.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_rebuild_frees_the_old_watches_before_it_adds_new_ones() {
        use std::os::unix::fs::MetadataExt;

        /// How many inotify instances of this process watch `inode`.
        fn watching(inode: u64) -> usize {
            let field = format!(" ino:{inode:x} ");
            fs::read_dir("/proc/self/fdinfo")
                .unwrap()
                .flatten()
                .filter_map(|e| fs::read_to_string(e.path()).ok())
                .filter(|t| {
                    t.lines()
                        .any(|l| l.starts_with("inotify") && l.contains(&field))
                })
                .count()
        }

        /// The old watcher's callback. notify drops it once the old watches
        /// are gone, so whatever it counts then is the new watcher's.
        struct Old {
            inode: u64,
            seen: Sender<usize>,
            _gens: Gens,
        }
        impl Drop for Old {
            fn drop(&mut self) {
                // Time for a rebuild that does not wait to get ahead.
                thread::sleep(Duration::from_millis(200));
                let _ = self.seen.send(watching(self.inode));
            }
        }

        let td = TempDir::new().unwrap();
        let root = crate::portable::canonicalize(td.path()).unwrap();
        let inode = fs::metadata(&root).unwrap().ino();
        let gens = Gens::default();
        let (seen, counted) = mpsc::channel();
        let old = Old {
            inode,
            seen,
            _gens: Arc::clone(&gens),
        };
        let mut w = notify::recommended_watcher(move |_| {
            let _ = &old;
        })
        .unwrap();
        w.watch(&root, RecursiveMode::Recursive).unwrap();
        assert_eq!(watching(inode), 1);

        let (tx, _rx) = mpsc::channel();
        let mut watcher = Some(w);
        rebuild_for(&root, &tx, &gens, &mut watcher);
        let during = counted.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(during, 0, "both watchers were installed at once");
        assert_eq!(watching(inode), 1);
    }

    /// The watcher skip trusts these generations, so every event the
    /// mapping cannot place on a slug must dirty every root.
    #[test]
    fn a_watch_event_dirties_its_slugs_and_any_doubt_dirties_all() {
        let m = build_matchers(&Filters::from([
            (
                PathBuf::from("/r"),
                RootFilter {
                    slug: "outer".into(),
                    ignore: String::new(),
                    tracked: None,
                },
            ),
            (
                PathBuf::from("/r/in"),
                RootFilter {
                    slug: "inner".into(),
                    ignore: String::new(),
                    tracked: None,
                },
            ),
        ]));
        let bases = [PathBuf::from("/cloud/dotlore")];
        let ev = |paths: &[&str]| -> notify::Result<notify::Event> {
            Ok(paths
                .iter()
                .fold(notify::Event::new(notify::EventKind::Any), |e, p| {
                    e.add_path(PathBuf::from(p))
                }))
        };
        let slugs = |s: &[&str]| Some(Dirty::Slugs(s.iter().map(|s| s.to_string()).collect()));
        let rescan = Ok(notify::Event::new(notify::EventKind::Any)
            .add_path(PathBuf::from("/r/a.md"))
            .set_flag(notify::event::Flag::Rescan));
        let table = [
            ("root path", ev(&["/r/CLAUDE.md"]), slugs(&["outer"])),
            (
                "nested root",
                ev(&["/r/in/a.md"]),
                slugs(&["inner", "outer"]),
            ),
            (
                "cloud slug path",
                ev(&["/cloud/dotlore/s/devices/d/1.bundle"]),
                slugs(&["s"]),
            ),
            (
                "settings",
                ev(&["/cloud/dotlore/_settings/d/1.json"]),
                Some(Dirty::All),
            ),
            (
                "the transport dir",
                ev(&["/cloud/dotlore"]),
                Some(Dirty::All),
            ),
            (
                "not a slug name",
                ev(&["/cloud/dotlore/Proj/devices/d/1.bundle"]),
                Some(Dirty::All),
            ),
            ("rescan", rescan, Some(Dirty::All)),
            (
                "watcher error",
                Err(notify::Error::generic("lost")),
                Some(Dirty::All),
            ),
            ("empty paths", ev(&[]), Some(Dirty::All)),
            ("unknown path", ev(&["/elsewhere/x.md"]), Some(Dirty::All)),
            (
                "unknown beside a root path",
                ev(&["/r/a.md", "/elsewhere/x.md"]),
                Some(Dirty::All),
            ),
            ("ignored", ev(&["/r/.git/index"]), None),
            (
                "ignored beside a cloud path",
                ev(&["/r/.git/index", "/cloud/dotlore/s/x"]),
                slugs(&["s"]),
            ),
        ];
        for (what, res, want) in table {
            assert_eq!(dirty_for(&m, &bases, &res), want, "{what}");
        }
    }

    /// Missed-change guards for the watcher skip, through the daemon's own
    /// cycle with a hand-built watch state, so no FSEvents timing is
    /// involved: a covered idle root is skipped whole, a moved generation
    /// (including one bumped after the read, mid-cycle) runs it fully and
    /// captures the edit, and a root the watcher does not fully cover is
    /// never watcher-skipped.
    #[test]
    fn a_watcher_skip_trusts_the_generations_until_one_moves() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let live_file = root.path().join("CLAUDE.md");
        fs::write(&live_file, b"one\n").unwrap();
        let engine = engine_at(home.path(), provider.path());
        engine
            .lock()
            .unwrap()
            .add_root(root.path(), Some("a"))
            .unwrap();
        // As `wanted_paths` lists them: the config's forms.
        let (root_path, base) = {
            let e = engine.lock().unwrap();
            (e.cfg.roots[0].path.clone(), e.cloud.base.clone())
        };
        let gens = Gens::default();
        let covered = Live {
            paths: vec![root_path.clone(), base.clone()],
            slugs: HashSet::from(["a".to_string()]),
            since: Instant::now().checked_sub(QUIET),
        };
        let run = |live: &Live, on_root: &mut dyn FnMut()| {
            let status = cycle(
                &engine,
                &mut |_| on_root(),
                &mut || {},
                &gens,
                live,
                &mut FilterMemo::new(),
            )
            .0
            .unwrap();
            assert_eq!(status, vec![("a".to_string(), RootStatus::Synced)]);
            engine.lock().unwrap().last_cycle_watch_skipped("a")
        };
        let staged = || fs::read(home.path().join("repos/a/CLAUDE.md")).unwrap();
        let bump = |d: Dirty| gens.lock().unwrap().bump(&d);

        assert!(!run(&covered, &mut || {}), "no mark yet");
        assert!(run(&covered, &mut || {}), "a covered idle root skips");

        // An edit whose event has not come in yet is not seen: the skip
        // really does trust the generations.
        fs::write(&live_file, b"two\n").unwrap();
        assert!(run(&covered, &mut || {}));
        assert_eq!(staged(), b"one\n");
        bump(Dirty::Slugs(vec!["a".into()]));
        assert!(!run(&covered, &mut || {}), "a moved generation");
        assert_eq!(staged(), b"two\n", "the full cycle captured the edit");

        // An edit and its event landing during a cycle, after the read: that
        // cycle recorded the generation it read, so the next one runs fully.
        assert!(run(&covered, &mut || {
            fs::write(&live_file, b"three\n").unwrap();
            bump(Dirty::Slugs(vec!["a".into()]));
        }));
        assert_eq!(staged(), b"two\n");
        assert!(!run(&covered, &mut || {}), "bumped after the read");
        assert_eq!(staged(), b"three\n");

        assert!(run(&covered, &mut || {}));
        bump(Dirty::All);
        assert!(!run(&covered, &mut || {}), "the all-generation moved");

        let uncovered = [
            (
                "root not watched",
                Live {
                    paths: vec![base.clone()],
                    ..covered.clone()
                },
            ),
            (
                "transport dir not watched",
                Live {
                    paths: vec![root_path.clone()],
                    ..covered.clone()
                },
            ),
            (
                "no filter compiled for the slug",
                Live {
                    slugs: HashSet::new(),
                    ..covered.clone()
                },
            ),
            (
                // Far ahead, so it stays inside the settle window however
                // long the cycles before it take.
                "watcher just installed",
                Live {
                    since: Some(Instant::now() + Duration::from_secs(3600)),
                    ..covered.clone()
                },
            ),
            (
                "no watcher yet",
                Live {
                    since: None,
                    ..covered.clone()
                },
            ),
        ];
        for (i, (what, live)) in uncovered.into_iter().enumerate() {
            assert!(run(&covered, &mut || {}), "{what}: idle and covered");
            for _ in 0..2 {
                assert!(!run(&live, &mut || {}), "{what} was watcher-skipped");
            }
            let body = format!("edit {i}\n");
            fs::write(&live_file, &body).unwrap();
            assert!(!run(&live, &mut || {}), "{what} was watcher-skipped");
            assert_eq!(staged(), body.as_bytes(), "{what} missed the edit");
            // The mark it left holds no pair, so covered again is a full
            // cycle before any skip.
            assert!(!run(&covered, &mut || {}), "{what}: left a pair");
        }
    }

    /// Each sweep tier is due for every root once per interval, staggered so
    /// one poll sweeps only its share of the roots, and a root first seen
    /// later is due a whole interval after that.
    #[test]
    fn sweeps_are_staggered_and_each_root_is_due_once_per_interval() {
        let slugs: Vec<String> = (0..35).map(|i| format!("r{i}")).collect();
        let start = Instant::now();
        for every in [LIGHT_SWEEP, DEEP_SWEEP] {
            let mut s = Schedule::staggered(every, &slugs, start);
            let polls = u32::try_from(every.as_secs() / POLL.as_secs()).unwrap();
            let cap = slugs.len().div_ceil(polls as usize) + 1;
            let mut seen: HashMap<&str, u32> = HashMap::new();
            for k in 1..=2 * polls {
                let now = start + POLL * k;
                let due: Vec<&String> = slugs.iter().filter(|x| s.take(x, now)).collect();
                assert!(due.len() <= cap, "{every:?} poll {k}: {} due", due.len());
                for x in due {
                    *seen.entry(x).or_default() += 1;
                }
                if k % polls == 0 {
                    for x in &slugs {
                        let n = seen.get(x.as_str()).copied().unwrap_or(0);
                        assert_eq!(n, k / polls, "{every:?} {x} after poll {k}");
                    }
                }
            }
            assert!(!s.take("added", start));
            assert!(!s.take("added", start + every - Duration::from_millis(1)));
            assert!(s.take("added", start + every));
        }
    }

    /// The two sweep tiers on a hand-built watch state, one root at a time.
    /// A light sweep ends that root's watcher skip for one cycle: an edit
    /// FSEvents never reported is captured, and an idle root still takes the
    /// C1-C9 skip. A deep sweep runs that root fully. The root not due keeps
    /// its watcher skip.
    #[test]
    fn a_light_sweep_ends_one_roots_watcher_skip_and_a_deep_sweep_runs_it_fully() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let (ra, rb) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        let a_file = ra.path().join("CLAUDE.md");
        fs::write(&a_file, b"one\n").unwrap();
        fs::write(rb.path().join("CLAUDE.md"), b"b\n").unwrap();
        let engine = engine_at(home.path(), provider.path());
        {
            let mut e = engine.lock().unwrap();
            e.add_root(ra.path(), Some("a")).unwrap();
            e.add_root(rb.path(), Some("b")).unwrap();
        }
        let live = {
            let e = engine.lock().unwrap();
            let mut paths: Vec<PathBuf> = e.cfg.roots.iter().map(|r| r.path.clone()).collect();
            paths.push(e.cloud.base.clone());
            Live {
                paths,
                slugs: HashSet::from(["a".to_string(), "b".to_string()]),
                since: Instant::now().checked_sub(QUIET),
            }
        };
        let gens = Gens::default();
        // (last cycle skipped, last cycle watcher-skipped) for "a" and "b".
        const FULL: (bool, bool) = (false, false);
        const SKIP: (bool, bool) = (true, false);
        const WATCH: (bool, bool) = (true, true);
        let run = || {
            let status = cycle(
                &engine,
                &mut |_| {},
                &mut || {},
                &gens,
                &live,
                &mut FilterMemo::new(),
            )
            .0
            .unwrap();
            assert!(status.iter().all(|(_, s)| *s == RootStatus::Synced));
            assert_eq!(status.len(), 2);
            let e = engine.lock().unwrap();
            ["a", "b"].map(|s| (e.last_cycle_skipped(s), e.last_cycle_watch_skipped(s)))
        };
        let staged_a = || fs::read(home.path().join("repos/a/CLAUDE.md")).unwrap();

        assert_eq!(run(), [FULL, FULL]);
        assert_eq!(run(), [WATCH, WATCH]);
        let start = Instant::now();
        // "a" is first due half an interval in, "b" a whole one.
        let mut sweeps = Sweeps::new(&["a".to_string(), "b".to_string()], start);

        // An edit whose event FSEvents never delivered: trusted away until
        // the light sweep, whose mirror pass then captures it.
        fs::write(&a_file, b"two\n").unwrap();
        assert_eq!(run(), [WATCH, WATCH]);
        assert_eq!(staged_a(), b"one\n");
        sweep(&engine, &mut sweeps, start + LIGHT_SWEEP / 2);
        assert_eq!(run(), [FULL, WATCH], "light sweep of a after an edit");
        assert_eq!(staged_a(), b"two\n", "the missed edit was not captured");
        assert_eq!(run(), [WATCH, WATCH]);

        // An idle root: the light sweep costs a mirror pass, not git.
        sweep(&engine, &mut sweeps, start + LIGHT_SWEEP);
        assert_eq!(run(), [WATCH, SKIP], "light sweep of an idle b");
        assert_eq!(run(), [WATCH, WATCH], "the C1-C9 skip re-records the pair");

        // Half a deep interval in: "a" is deep-swept, "b" only light-swept.
        sweep(&engine, &mut sweeps, start + DEEP_SWEEP / 2);
        assert_eq!(run(), [FULL, SKIP], "deep sweep of a");
    }

    /// Nothing refuses a tracked root inside another tracked root — only
    /// overlap with the state directory and the provider folder is rejected —
    /// so one root's ignore set must never speak for another's. The order here
    /// is the one a first-match-wins filter gets wrong.
    #[test]
    fn a_nested_root_that_tracks_a_path_outvotes_an_outer_root_that_ignores_it() {
        let churn = Path::new("/r/projects/session.jsonl");
        let outer = matcher("/r", crate::project::DEFAULT_NEVER_IGNORE);
        let inner = matcher("/r/projects", "");

        assert!(ignored(&outer, churn), "the outer root does ignore it");
        assert!(!ignored(&inner, churn), "the inner root mirrors it whole");

        let outer_first: Vec<_> = outer.iter().chain(&inner).cloned().collect();
        let inner_first: Vec<_> = inner.iter().chain(&outer).cloned().collect();
        for both in [outer_first, inner_first] {
            assert!(
                !ignored(&both, churn),
                "a root that tracks the path lost its vote"
            );
        }

        // The transport dir is under no tracked root and must always count.
        assert!(!ignored(
            &outer,
            Path::new("/cloud/dotlore/s/devices/d/1.bundle")
        ));

        // A path that no longer exists has no type to read, and here the two
        // answers disagree: `/*` ignores the file, `!/agents/` re-includes the
        // directory. The root tracks it, so it must wake the daemon.
        assert!(
            !ignored(&outer, Path::new("/r/agents")),
            "a deleted tracked directory lost its vote to the file answer"
        );
    }

    /// The names the mirror refuses to carry in either direction. A project
    /// root's ignore text is empty, so nothing else filters them: every `git`
    /// command in a tracked project directory, and every `.dotlore-tmp` or
    /// `.conflict-` file dotlore itself writes into a live root, would
    /// otherwise buy a no-op cycle per `CAP`.
    #[test]
    fn dotlore_and_git_private_names_do_not_wake_the_daemon() {
        let m = matcher("/r", "");
        for p in [
            "/r/.git",
            "/r/.git/index.lock",
            "/r/sub/.git/refs/heads/main",
            "/r/.dotloreignore",
            "/r/.dotloreproject",
            "/r/.DS_Store",
            "/r/CLAUDE.conflict-1234abcd.md",
            "/r/CLAUDE.md.dotlore-tmp",
        ] {
            assert!(ignored(&m, Path::new(p)), "{p} woke the daemon");
        }
        assert!(!ignored(&m, Path::new("/r/CLAUDE.md")));
        assert!(!ignored(&m, Path::new("/r/sub/notes.md")));
    }

    /// `projects/` is tracked for its `*/memory/` folders only: transcripts
    /// beside them, written all session long, must still not wake the daemon.
    #[test]
    fn claude_project_memory_wakes_the_daemon_but_transcripts_do_not() {
        let m = matcher("/r", crate::project::DEFAULT_NEVER_IGNORE);
        for p in [
            "/r/projects/-Users-a-p/s1.jsonl",
            "/r/projects/-Users-a-p/s1/subagents/a.jsonl",
            "/r/projects/top.json",
        ] {
            assert!(ignored(&m, Path::new(p)), "{p} woke the daemon");
        }
        assert!(!ignored(
            &m,
            Path::new("/r/projects/-Users-a-p/memory/MEMORY.md")
        ));
    }

    /// `~/.claude` is the headline tracked root and the mirror excludes
    /// `projects/*.jsonl`, `history.jsonl` and `todos/`, which Claude writes
    /// continuously. Waking for them would hold the daemon at one full
    /// ignore-filtered walk plus git per `CAP` for as long as a session runs.
    #[test]
    fn an_ignored_path_does_not_wake_the_daemon_but_a_tracked_one_does() {
        let home = TempDir::new().unwrap();
        // A separate `$HOME`: a tracked root may not sit inside the state
        // directory. `add_root` writes `DEFAULT_NEVER_IGNORE`, which ignores
        // everything under `/projects/` but `*/memory/`, and `/history.jsonl`.
        let home_dir = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let root = home_dir.path().join(".claude");
        fs::create_dir_all(root.join("projects")).unwrap();
        fs::write(root.join("CLAUDE.md"), b"hi\n").unwrap();

        let engine = {
            let mut cfg = Config::load(home.path()).unwrap();
            cfg.provider_dir = Some(provider.path().to_path_buf());
            cfg.save(home.path()).unwrap();
            Arc::new(Mutex::new(
                Engine::new(home.path(), home_dir.path(), cfg).unwrap(),
            ))
        };
        {
            let cfg = Config::load(home.path()).unwrap();
            let mut cli = Engine::new(home.path(), home_dir.path(), cfg).unwrap();
            cli.add_root(&root, Some("hc")).unwrap();
        }

        let (tx, srx, h) = start(&engine);
        settle(&srx);

        fs::write(root.join("projects/a.jsonl"), b"{}\n").unwrap();
        fs::write(root.join("history.jsonl"), b"{}\n").unwrap();
        assert!(
            srx.recv_timeout(Duration::from_secs(7)).is_err(),
            "a session log woke the daemon; CAP is 5 s, so this is one full \
             sync every 5 s for as long as Claude is running"
        );

        // Same root, same watcher, a path the mirror does track.
        fs::write(root.join("CLAUDE.md"), b"hi there\n").unwrap();
        srx.recv_timeout(Duration::from_secs(6))
            .expect("a tracked file did not wake the daemon")
            .unwrap();

        quit(&tx, h);
    }

    /// An include-list is a stricter filter than ignore text: a sibling the
    /// project does not track must not buy a cycle. The matcher is built from
    /// a real `add_root` so `.dotloreproject` is the source of the keys.
    #[test]
    fn an_edit_outside_the_include_list_does_not_wake_the_daemon() {
        let home = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        fs::write(root.path().join("CLAUDE.md"), b"hi\n").unwrap();
        fs::create_dir_all(root.path().join("other")).unwrap();
        fs::write(root.path().join("other/notes.md"), b"nope\n").unwrap();

        let engine = engine_at(home.path(), provider.path());
        {
            let mut cfg = Config::load(home.path()).unwrap();
            cfg.default_patterns = Some(vec!["CLAUDE.md".into()]);
            cfg.save(home.path()).unwrap();
            let mut cli = Engine::new(home.path(), home.path(), cfg).unwrap();
            cli.add_root(root.path(), Some("proj")).unwrap();
        }

        let mut e = engine.lock().unwrap();
        e.sync_all().unwrap();
        let filters = watch_filters(&e, &mut FilterMemo::new());
        let m = build_matchers(&filters);
        let canon = crate::portable::canonicalize(root.path()).unwrap();
        assert!(
            ignored(&m, &canon.join("other/notes.md")),
            "an untracked sibling woke the daemon"
        );
        assert!(
            !ignored(&m, &canon.join("CLAUDE.md")),
            "a tracked file was filtered out"
        );
    }
}
