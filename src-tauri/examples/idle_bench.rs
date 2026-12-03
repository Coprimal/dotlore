//! Idle benchmark helper: seeds a synthetic fixture and times engine cycles.
//!
//! ```text
//! idle_bench seed   --out DIR --shape f1|f3 --scale N [--devices D] [--receive-only]
//!                   [--choice plain]
//! idle_bench cycles --out DIR -k K [--daemon-path]
//! ```
//!
//! `seed` builds `DIR/home` (the state dir), `DIR/user` (the user home, with
//! one fake `.claude` agent root and project roots under `code/`),
//! `DIR/provider` (the cloud folder) and, per extra device, `DIR/dev<k>/home`
//! and `DIR/dev<k>/user`. Every extra device links the same slugs and
//! publishes, so device 1's cycles check its bundles with `needs_merge`.
//!
//! `--receive-only` (two devices only) swaps the roles: device 2 adds and
//! publishes every root, and the measured device 1 only links them onto empty
//! folders, so it never publishes a bundle of its own.
//!
//! `--choice plain` records device 1's encryption choice last, as the app's
//! `set_encryption_choice` command does; without it the fixture is undecided.
//!
//! `cycles` times device 1's `sync_all` (one first cycle, then K idle ones)
//! and one `tracked_files` pass over all roots, and writes `DIR/cycles.json`.
//! `--daemon-path` times the daemon's pass instead (`ensure_epoch`,
//! `sync_settings`, `root_slugs`, then `sync_root_watched` per root with no
//! watcher generations and without the daemon's hand-off sleep) and writes
//! `DIR/daemon-cycles.json`, leaving `cycles.json` to `bench-idle.sh`.
//!
//! Reads only argv: no environment, no shell. Uses only the public API.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use dotlore::config::Config;
use dotlore::engine::{configure_provider, Engine, RootStatus};
use dotlore::project;
use serde_json::{json, Value};

/// Per-root tracked-file counts of the measured install (F1 at scale 1):
/// 35 roots, min 2, median 40, max 1795, sum 9064.
const BASE_COUNTS: [usize; 35] = [
    2, 3, 4, 5, 7, 8, 10, 12, 14, 16, 19, 22, 25, 28, 31, 35, 38, 40, 45, 52, 60, 70, 85, 100, 130,
    170, 230, 310, 420, 560, 740, 960, 1250, 1768, 1795,
];

/// The entry of [`BASE_COUNTS`] that is the fake `~/.claude` agent root.
const AGENT_INDEX: usize = 26;
const AGENT_SLUG: &str = "home-claude";

/// Default-tracked top-level folders of a project root (`DEFAULT_PATTERNS`).
const PROJECT_PREFIXES: &[&str] = &[
    "docs",
    ".claude",
    ".codex",
    ".cursor",
    ".gemini",
    ".agents",
    ".opencode",
    ".continue",
    ".junie",
    ".roo",
    ".cline",
    ".devin",
    ".windsurf",
    ".coding-friend",
];

/// Tracked folders of the `claude` agent catalog. `projects/` is left out:
/// the never-list keeps only its `*/memory/` folders.
const AGENT_PREFIXES: &[&str] = &[
    "commands",
    "rules",
    "scripts",
    "workflows",
    "themes",
    "output-styles",
    "agent-memory",
];

/// Neutral directory names: none is on the never-list or a secret pattern.
const WORDS: &[&str] = &[
    "guide", "notes", "spec", "design", "api", "ref", "topic", "area", "part", "unit",
];

/// Per tracked folder; `project::seed` skips a folder over 200 MiB.
const FOLDER_BUDGET: u64 = 150 * 1024 * 1024;
const MIB: u64 = 1024 * 1024;
/// Every 1000th file is 1 MiB; the rest are 1-16 KiB.
const BIG_EVERY: usize = 1000;
/// Files per leaf directory group (same depth and parent).
const GROUP: usize = 5;
const MAX_DEVICES: usize = 9;

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("seed") => seed(&args[1..]),
        Some("cycles") => cycles(&args[1..]),
        _ => bail!(
            "usage:\n  idle_bench seed --out DIR --shape f1|f3 --scale N [--devices D] \
             [--receive-only] [--choice plain]\n  idle_bench cycles --out DIR -k K [--daemon-path]"
        ),
    }
}

// --- argv ------------------------------------------------------------------

fn flags(args: &[String], allowed: &[&str]) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        if !allowed.contains(&flag.as_str()) {
            bail!("unknown argument {flag:?}");
        }
        let value = it
            .next()
            .ok_or_else(|| anyhow!("{flag} needs a value"))?
            .clone();
        out.push((flag.clone(), value));
    }
    Ok(out)
}

/// `args` without every `name` switch (a flag with no value), and whether
/// it was there.
fn switch(args: &[String], name: &str) -> (Vec<String>, bool) {
    let rest: Vec<String> = args.iter().filter(|a| *a != name).cloned().collect();
    let on = rest.len() != args.len();
    (rest, on)
}

fn flag<'a>(flags: &'a [(String, String)], name: &str) -> Option<&'a str> {
    flags
        .iter()
        .rev()
        .find(|(f, _)| f == name)
        .map(|(_, v)| v.as_str())
}

fn required<'a>(flags: &'a [(String, String)], name: &str) -> Result<&'a str> {
    flag(flags, name).ok_or_else(|| anyhow!("{name} is required"))
}

fn positive(value: &str, name: &str) -> Result<usize> {
    match value.parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => bail!("{name} must be a positive integer, got {value:?}"),
    }
}

// --- seed ------------------------------------------------------------------

struct RootSpec {
    slug: String,
    /// Path under a device's user home.
    rel: PathBuf,
    agent: bool,
    count: usize,
}

fn root_specs(multiplier: usize) -> Vec<RootSpec> {
    let mut out = Vec::new();
    let mut project = 0;
    for (i, base) in BASE_COUNTS.iter().enumerate() {
        let count = base * multiplier;
        if i == AGENT_INDEX {
            out.push(RootSpec {
                slug: AGENT_SLUG.to_string(),
                rel: PathBuf::from(".claude"),
                agent: true,
                count,
            });
        } else {
            project += 1;
            let slug = format!("proj-{project:02}");
            out.push(RootSpec {
                rel: Path::new("code").join(&slug),
                slug,
                agent: false,
                count,
            });
        }
    }
    out
}

fn check_base_counts() -> Result<()> {
    let mut sorted = BASE_COUNTS;
    sorted.sort_unstable();
    let sum: usize = sorted.iter().sum();
    let (min, median, max) = (
        sorted[0],
        sorted[sorted.len() / 2],
        sorted[sorted.len() - 1],
    );
    if (sorted.len(), min, median, max, sum) != (35, 2, 40, 1795, 9064) {
        bail!(
            "BASE_COUNTS is off: len {}, min {min}, median {median}, max {max}, sum {sum}",
            sorted.len()
        );
    }
    Ok(())
}

fn seed(args: &[String]) -> Result<()> {
    let (args, receive_only) = switch(args, "--receive-only");
    let f = flags(
        &args,
        &["--out", "--shape", "--scale", "--devices", "--choice"],
    )?;
    let out = PathBuf::from(required(&f, "--out")?);
    let shape = required(&f, "--shape")?.to_string();
    let factor = match shape.as_str() {
        "f1" => 1,
        "f3" => 3,
        other => bail!("--shape must be f1 or f3, got {other:?}"),
    };
    let scale = positive(required(&f, "--scale")?, "--scale")?;
    let devices = positive(flag(&f, "--devices").unwrap_or("2"), "--devices")?;
    if devices > MAX_DEVICES {
        bail!("--devices must be at most {MAX_DEVICES}");
    }
    if receive_only && devices != 2 {
        bail!("--receive-only needs --devices 2");
    }
    check_base_counts()?;

    match fs::read_dir(&out) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                bail!("{} is not empty; remove it first", out.display());
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?
        }
        Err(e) => return Err(e).with_context(|| format!("reading {}", out.display())),
    }
    // `$TMPDIR` is under `/var`, a symlink to `/private/var`. Roots are stored
    // canonical, so the user home must be too or the agent root reads as a
    // project (`Root::is_agent` strips the home prefix).
    let out = out
        .canonicalize()
        .with_context(|| format!("resolving {}", out.display()))?;

    let specs = root_specs(factor * scale);
    let expected: usize = specs.iter().map(|s| s.count).sum();
    println!(
        "seeding {shape} scale {scale}: {} roots, {expected} files, {devices} device(s){}",
        specs.len(),
        if receive_only { ", receive-only" } else { "" }
    );

    let provider = out.join("provider");
    fs::create_dir_all(&provider)?;
    let mut dev1 = if receive_only {
        seed_receive_only(&out, &provider, &specs)?
    } else {
        seed_shared(&out, &provider, &specs, devices)?
    };

    let tracked = tracked_total(&mut dev1)?;
    if tracked != expected {
        bail!("device 1 tracks {tracked} files, expected {expected}");
    }
    let choice = flag(&f, "--choice");
    if let Some(choice) = choice {
        dev1.set_encryption_choice(choice, None)?;
        let info = dev1.encryption_status()?;
        if info.choice.as_deref() != Some(choice) {
            bail!("device 1 choice is {:?}, expected {choice:?}", info.choice);
        }
        println!("  dev1 encryption choice {choice}");
    }

    let fixture = json!({
        "shape": shape,
        "scale": scale,
        "devices": devices,
        "receive_only": receive_only,
        "choice": choice,
    });
    fs::write(
        out.join("fixture.json"),
        serde_json::to_string_pretty(&fixture)? + "\n",
    )?;
    println!("seeded {} ({tracked} tracked files)", out.display());
    Ok(())
}

/// Adds every root on `engine`'s device and checks the seed skipped nothing
/// and the manifest's agent flag.
fn add_all(engine: &mut Engine, user: &Path, specs: &[RootSpec], k: usize) -> Result<()> {
    for spec in specs {
        let t = Instant::now();
        let report = engine.add_root(&user.join(&spec.rel), Some(&spec.slug))?;
        if !report.skipped_folders.is_empty() || !report.skipped_too_large.is_empty() {
            bail!(
                "{}: seed skipped folders {:?} and files {:?}",
                spec.slug,
                report.skipped_folders,
                report.skipped_too_large
            );
        }
        let agent = engine
            .cloud
            .read_manifest(&spec.slug)
            .ok_or_else(|| anyhow!("{}: no manifest", spec.slug))?
            .is_agent;
        if agent != spec.agent {
            bail!("{}: manifest is_agent is {agent}", spec.slug);
        }
        println!(
            "  dev{k} add {} ({} files) {:.0} ms",
            spec.slug,
            spec.count,
            ms(t)
        );
    }
    Ok(())
}

/// Device 2 adds and publishes every root; device 1 only links them, and
/// must end with no bundle of its own.
fn seed_receive_only(out: &Path, provider: &Path, specs: &[RootSpec]) -> Result<Engine> {
    let user2 = out.join("dev2").join("user");
    for (r, spec) in specs.iter().enumerate() {
        write_root(&user2.join(&spec.rel), r, spec)?;
    }
    let mut author = device_engine(&out.join("dev2").join("home"), &user2, provider, 2)?;
    add_all(&mut author, &user2, specs, 2)?;

    let user1 = out.join("user");
    for spec in specs {
        fs::create_dir_all(user1.join(&spec.rel))?;
    }
    let mut dev1 = device_engine(&out.join("home"), &user1, provider, 1)?;
    let t = Instant::now();
    for spec in specs {
        dev1.link_root(&spec.slug, &user1.join(&spec.rel))?;
    }
    println!("  dev1 linked {} roots {:.0} ms", specs.len(), ms(t));

    // Device 1 last; everything must be Synced.
    let st = sync_logged(&mut dev1, 1)?;
    require_synced(&st).context("dev1 did not settle")?;
    let st = sync_logged(&mut author, 2)?;
    require_synced(&st).context("dev2 did not settle")?;
    let st = sync_logged(&mut dev1, 1)?;
    require_synced(&st).context("dev1 did not settle")?;

    for spec in specs {
        if !dev1.cloud.has_bundles(&spec.slug, &device_id(2))? {
            bail!("dev2 published no bundle for {}", spec.slug);
        }
        if dev1.cloud.has_bundles(&spec.slug, &device_id(1))? {
            bail!(
                "dev1 published a bundle for {}; not receive-only",
                spec.slug
            );
        }
    }
    Ok(dev1)
}

/// Device 1 adds and publishes every root; every other device links them
/// and publishes one edit per root.
fn seed_shared(out: &Path, provider: &Path, specs: &[RootSpec], devices: usize) -> Result<Engine> {
    let user1 = out.join("user");
    for (r, spec) in specs.iter().enumerate() {
        write_root(&user1.join(&spec.rel), r, spec)?;
    }
    let mut engines = vec![device_engine(&out.join("home"), &user1, provider, 1)?];
    add_all(&mut engines[0], &user1, specs, 1)?;

    // Every other device links the same slugs onto empty folders. A linked
    // device has nothing new to publish, so it edits one file per root; its
    // bundle then gives device 1 a remote ref for `needs_merge` to check.
    // One device at a time, each merged by device 1 before the next links,
    // so no two edits race into a conflict.
    for k in 2..=devices {
        let dev = out.join(format!("dev{k}"));
        let user = dev.join("user");
        for spec in specs {
            fs::create_dir_all(user.join(&spec.rel))?;
        }
        let mut engine = device_engine(&dev.join("home"), &user, provider, k)?;
        let t = Instant::now();
        for spec in specs {
            engine.add_root(&user.join(&spec.rel), Some(&spec.slug))?;
        }
        println!("  dev{k} linked {} roots {:.0} ms", specs.len(), ms(t));
        for (r, spec) in specs.iter().enumerate() {
            let files = layout(r, spec)?;
            let (rel, _) = &files[(k - 2) % files.len()];
            let path = user.join(&spec.rel).join(rel);
            let mut bytes =
                fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
            bytes.extend_from_slice(format!("\nedited on dev{k}\n").as_bytes());
            fs::write(&path, bytes)?;
        }
        sync_logged(&mut engine, k)?;
        sync_logged(&mut engines[0], 1)?;
        engines.push(engine);
    }

    // One last round, device 1 last; everything must be Synced.
    for i in (0..engines.len()).rev() {
        let st = sync_logged(&mut engines[i], i + 1)?;
        require_synced(&st).with_context(|| format!("dev{} did not settle", i + 1))?;
    }

    for k in 2..=devices {
        let id = device_id(k);
        for spec in specs {
            if !engines[0].cloud.has_bundles(&spec.slug, &id)? {
                bail!("dev{k} published no bundle for {}", spec.slug);
            }
        }
    }
    Ok(engines.swap_remove(0))
}

fn sync_logged(engine: &mut Engine, k: usize) -> Result<Vec<(String, RootStatus)>> {
    let t = Instant::now();
    let st = engine.sync_all()?;
    println!("  dev{k} sync_all {:.0} ms", ms(t));
    Ok(st)
}

fn device_id(k: usize) -> String {
    format!("{k:x}").repeat(32)
}

/// Saves a fixed identity first: `Config::load` on a missing file would mint
/// a random one and run `hostname`.
fn device_engine(home: &Path, user: &Path, provider: &Path, k: usize) -> Result<Engine> {
    fs::create_dir_all(user)?;
    let cfg = Config {
        device_id: device_id(k),
        device_name: format!("Bench Mac {k}"),
        builtin_rev: project::BUILTIN_REV,
        ..Default::default()
    };
    cfg.save(home)?;
    configure_provider(home, user, provider)?;
    let cfg = Config::load(home)?;
    Engine::new(home, user, cfg)
}

/// Deterministic 64-bit mix (splitmix64 finalizer).
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn key(root: usize, a: usize, b: usize) -> u64 {
    mix(((root as u64) << 48) ^ ((a as u64) << 20) ^ b as u64)
}

fn file_size(root: usize, i: usize) -> u64 {
    if i % BIG_EVERY == BIG_EVERY - 1 {
        MIB
    } else {
        1024 + key(root, i, 1) % (15 * 1024 + 1)
    }
}

/// `prefix/<depth-2 dirs>/note-NNNNN.md`, 6-10 components in all.
fn file_rel(root: usize, i: usize, prefix: &str) -> PathBuf {
    let group = i / GROUP;
    let depth = 6 + (key(root, group, 2) % 5) as usize;
    let dirs = depth - 2;
    let mut rel = PathBuf::from(prefix);
    for j in 0..dirs {
        // Coarse buckets near the top, finer ones near the leaf.
        let bucket = (group >> (2 * (dirs - 1 - j))) % 4;
        rel.push(format!("{}-{bucket}", WORDS[(j + root) % WORDS.len()]));
    }
    rel.push(format!("note-{i:05}.md"));
    rel
}

fn text_pool() -> Vec<u8> {
    let mut pool = Vec::with_capacity(64 * 1024);
    let mut n = 0;
    while pool.len() < 64 * 1024 {
        let w = WORDS[(mix(n) % WORDS.len() as u64) as usize];
        pool.extend_from_slice(w.as_bytes());
        pool.push(if mix(n + 1) % 12 == 0 { b'\n' } else { b' ' });
        n += 2;
    }
    pool
}

/// Every file of root `root` as (path under the root, size), in index order.
fn layout(root: usize, spec: &RootSpec) -> Result<Vec<(PathBuf, u64)>> {
    let prefixes = if spec.agent {
        AGENT_PREFIXES
    } else {
        PROJECT_PREFIXES
    };
    let total: u64 = (0..spec.count).map(|i| file_size(root, i)).sum();
    let folders = (total.div_ceil(FOLDER_BUDGET) as usize).max(2);
    if folders > prefixes.len() {
        bail!(
            "{}: {total} bytes need {folders} folders, only {} exist",
            spec.slug,
            prefixes.len()
        );
    }
    let mut used = vec![0u64; folders];
    let mut out = Vec::with_capacity(spec.count);
    for i in 0..spec.count {
        let size = file_size(root, i);
        // Least-filled folder first: each stays near total/folders + 1 MiB.
        let slot = (0..folders).min_by_key(|&s| (used[s], s)).unwrap_or(0);
        used[slot] += size;
        out.push((file_rel(root, i, prefixes[slot]), size));
    }
    Ok(out)
}

fn write_root(dir: &Path, root: usize, spec: &RootSpec) -> Result<()> {
    let pool = text_pool();
    for (i, (rel, size)) in layout(root, spec)?.into_iter().enumerate() {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, content(&pool, root, i, size))
            .with_context(|| format!("writing {}", path.display()))?;
    }
    Ok(())
}

fn content(pool: &[u8], root: usize, i: usize, size: u64) -> Vec<u8> {
    let size = size as usize;
    let mut buf = format!("# root {root} file {i}\n\n").into_bytes();
    let mut at = (key(root, i, 3) % pool.len() as u64) as usize;
    while buf.len() < size {
        let take = (size - buf.len()).min(pool.len() - at);
        buf.extend_from_slice(&pool[at..at + take]);
        at = (at + take) % pool.len();
    }
    buf.truncate(size);
    buf
}

// --- cycles ----------------------------------------------------------------

fn cycles(args: &[String]) -> Result<()> {
    let (args, daemon_path) = switch(args, "--daemon-path");
    let f = flags(&args, &["--out", "-k"])?;
    let out = PathBuf::from(required(&f, "--out")?);
    let k = positive(required(&f, "-k")?, "-k")?;
    let fixture_path = out.join("fixture.json");
    let fixture: Value = serde_json::from_slice(
        &fs::read(&fixture_path)
            .with_context(|| format!("{} is missing; run seed first", fixture_path.display()))?,
    )
    .with_context(|| format!("parsing {}", fixture_path.display()))?;
    let out = out.canonicalize()?;
    let home = out.join("home");
    let user = out.join("user");
    let cfg = Config::load(&home)?;
    let mut engine = Engine::new(&home, &user, cfg)?;
    let pass = |engine: &mut Engine| {
        if daemon_path {
            daemon_pass(engine)
        } else {
            engine.sync_all()
        }
    };

    let t = Instant::now();
    let st = pass(&mut engine)?;
    let first_ms = ms(t);
    require_synced(&st).context("first cycle")?;
    println!("first cycle: {first_ms:.1} ms ({} roots)", st.len());

    let mut idle = Vec::with_capacity(k);
    for i in 1..=k {
        let t = Instant::now();
        let st = pass(&mut engine)?;
        let elapsed = ms(t);
        require_synced(&st).with_context(|| format!("idle cycle {i}"))?;
        println!("idle cycle {i}: {elapsed:.1} ms");
        idle.push(elapsed);
    }
    idle.sort_by(f64::total_cmp);
    let median = if k % 2 == 1 {
        idle[k / 2]
    } else {
        (idle[k / 2 - 1] + idle[k / 2]) / 2.0
    };
    let max = idle[k - 1];

    let t = Instant::now();
    let tracked = tracked_total(&mut engine)?;
    let tracked_ms = ms(t);

    println!("tracked files: {tracked}");
    println!("first_ms: {first_ms:.1}");
    println!("idle_ms_median: {median:.1}");
    println!("idle_ms_max: {max:.1}");
    println!("tracked_files_ms: {tracked_ms:.1}");

    let report = json!({
        "mode": if daemon_path { "daemon-path" } else { "sync_all" },
        "shape": fixture["shape"],
        "scale": fixture["scale"],
        "devices": fixture["devices"],
        "receive_only": fixture["receive_only"],
        "tracked_total": tracked,
        "first_ms": round1(first_ms),
        "idle_ms_median": round1(median),
        "idle_ms_max": round1(max),
        "tracked_files_ms": round1(tracked_ms),
    });
    // Its own file: bench-idle.sh reads cycles.json's idle_ms_median for the
    // sample length, which must stay the sync_all figure.
    let name = if daemon_path {
        "daemon-cycles.json"
    } else {
        "cycles.json"
    };
    fs::write(
        out.join(name),
        serde_json::to_string_pretty(&report)? + "\n",
    )?;
    Ok(())
}

/// One daemon pass as `daemon::cycle` runs it, minus the watcher (no
/// generations, so no root is skipped) and the hand-off sleep between roots:
/// epoch, settings, then each root on its own.
fn daemon_pass(engine: &mut Engine) -> Result<Vec<(String, RootStatus)>> {
    if let Err(e) = engine.ensure_epoch() {
        eprintln!("idle_bench: epoch: {e:#}");
    }
    if let Err(e) = engine.sync_settings() {
        eprintln!("idle_bench: settings sync: {e:#}");
    }
    let mut out = Vec::new();
    for slug in engine.root_slugs()? {
        let status = engine.sync_root_watched(&slug, None)?;
        out.push((slug, status));
    }
    Ok(out)
}

// --- shared ----------------------------------------------------------------

fn require_synced(statuses: &[(String, RootStatus)]) -> Result<()> {
    let bad: Vec<_> = statuses
        .iter()
        .filter(|(_, s)| *s != RootStatus::Synced)
        .collect();
    if bad.is_empty() {
        Ok(())
    } else {
        bail!("roots not Synced: {bad:?}")
    }
}

fn tracked_total(engine: &mut Engine) -> Result<usize> {
    let mut total = 0;
    for slug in engine.root_slugs()? {
        total += engine.tracked_files(&slug)?.len();
    }
    Ok(total)
}

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}
