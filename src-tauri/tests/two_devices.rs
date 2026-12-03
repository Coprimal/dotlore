//! Two-device (and three-device) integration harness.
//!
//! Every test drives real `Engine` instances over real temp directories and a
//! real `git`. Each device owns its own provider TempDir — its private view of
//! the shared cloud folder — and [`sync_cloud`] copies files between views, so
//! a test controls exactly when another device's bundles become visible.
//!
//! The load-bearing assertion in almost every test is not a return value: it
//! is that two roots end up byte-identical, that no version of the user's
//! bytes was dropped, and that [`dance`] reaches a fixpoint. A `dance` that
//! hits its round cap means the devices are merging each other forever, which
//! is the failure mode the whole design exists to prevent.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use dotlore::cloud::Cloud;
use dotlore::config::Config;
use dotlore::conflict::PRESENCE_TIE_SECS;
use dotlore::crypt::{IdentityHandle, KdfParams};
use dotlore::engine::{
    configure_provider, configure_provider_with, Engine, FileSync, ResolveOutcome, RestoreChoice,
    RestoreResult, RestoredFile, RootStatus,
};
use dotlore::git::Git;
use dotlore::project::{self, PROJECT_FILE};
use dotlore::repo::{provider_key, remote_ref, FetchMode, Repo, Transaction};
use serde_json::{json, Value};
use tempfile::TempDir;

const SLUG: &str = "proj-claude";

/// Arbitrary filenames the harness writes. Production defaults would leave
/// most of these untracked; each test that adds a file after `add_root`
/// must also `track_entry` it.
const TEST_PATTERNS: &[&str] = &[
    "CLAUDE.md",
    "agents/",
    "icon.png",
    "docs/",
    "from-a.md",
    "from-b.md",
    ".gitattributes",
    "crlf.md",
    "extra.md",
    "fresh.md",
    "sub/",
    "hooks/",
    ".gitignore",
    "unrelated.md",
    "notes.md",
    "settings.json",
    "settings.md",
];

// --- harness ---------------------------------------------------------------

struct Device {
    home: TempDir,
    root: TempDir,
    provider: TempDir,
    engine: Engine,
}

impl Device {
    fn new(letter: char) -> Device {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let provider = TempDir::new().unwrap();
        let cfg = Config {
            device_id: letter.to_ascii_lowercase().to_string().repeat(32),
            // Deliberately not derived from the id, and not slug-shaped: any
            // code that confuses the display name with the identity shows up.
            device_name: format!("Mac {letter} Pro"),
            provider_dir: Some(provider.path().to_path_buf()),
            roots: Vec::new(),
            default_patterns: Some(TEST_PATTERNS.iter().map(|s| (*s).to_string()).collect()),
            ..Default::default()
        };
        // Must hit disk before the Engine exists: every public method reloads
        // config under the home lock, and `Config::load` on a missing file
        // mints a *random* identity and saves it over this one.
        cfg.save(home.path()).unwrap();
        let cfg = Config::load(home.path()).unwrap();
        let engine = Engine::new(home.path(), home.path(), cfg).unwrap();
        Device {
            home,
            root,
            provider,
            engine,
        }
    }

    fn id(&self) -> String {
        self.engine.cfg.device_id.clone()
    }

    fn id8(&self) -> String {
        self.engine.cfg.device_id[..8].to_string()
    }

    /// This device's private view of the shared cloud folder.
    fn cloud_dir(&self) -> PathBuf {
        self.provider.path().join("dotlore")
    }

    fn staging(&self, slug: &str) -> PathBuf {
        self.home.path().join("repos").join(slug)
    }

    fn git(&self, slug: &str) -> Git {
        Git::new(
            self.staging(slug),
            &self.engine.cfg.device_name,
            &self.engine.cfg.device_id,
        )
    }

    /// `refs/remotes/<provider-key>/<device>/main` as this device records it.
    ///
    /// The key comes from the canonicalized provider path (`/private/var/...`
    /// on macOS, not `/var/...`); building it from the raw config path yields
    /// a ref name that silently never matches.
    fn remote_head(&self, slug: &str, device: &str) -> Option<String> {
        let r = remote_ref(&provider_key(&self.engine.cloud), device);
        self.git(slug).rev(&r)
    }
}

/// Copy every file one device's cloud view has and another's does not.
///
/// Never overwrites: the cloud is immutable, and a test that renames a bundle
/// aside must be able to rely on it staying aside until it says otherwise.
fn sync_cloud(devs: &[&Device]) {
    for (i, from) in devs.iter().enumerate() {
        let files = cloud_files(&from.cloud_dir());
        for (j, to) in devs.iter().enumerate() {
            if i == j {
                continue;
            }
            for rel in &files {
                let dst = to.cloud_dir().join(rel);
                if dst.exists() {
                    continue;
                }
                fs::create_dir_all(dst.parent().unwrap()).unwrap();
                fs::copy(from.cloud_dir().join(rel), &dst).unwrap();
            }
        }
    }
}

/// Relative paths of every non-dot regular file under a cloud view.
///
/// Dot names are skipped on purpose: `.NNNNNN.bundle.icloud` eviction stubs
/// are per-view state a test installs, never something to propagate.
fn cloud_files(base: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    collect_cloud(base, Path::new(""), &mut out);
    out
}

fn collect_cloud(dir: &Path, prefix: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') {
            continue;
        }
        let rel = prefix.join(&name);
        if e.path().is_dir() {
            collect_cloud(&e.path(), &rel, out);
        } else {
            out.push(rel);
        }
    }
}

fn write(dev: &Device, rel: &str, bytes: &[u8]) {
    let p = dev.root.path().join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, bytes).unwrap();
}

fn read(dev: &Device, rel: &str) -> Vec<u8> {
    fs::read(dev.root.path().join(rel))
        .unwrap_or_else(|e| panic!("reading {rel} in {}: {e}", dev.root.path().display()))
}

fn text(dev: &Device, rel: &str) -> String {
    String::from_utf8(read(dev, rel)).unwrap()
}

#[derive(PartialEq, Eq, Debug)]
enum Entry {
    File(Vec<u8>),
    Link(PathBuf),
}

fn collect(dir: &Path) -> BTreeMap<PathBuf, Entry> {
    let mut out = BTreeMap::new();
    walk(dir, Path::new(""), &mut out);
    out
}

fn walk(dir: &Path, prefix: &Path, out: &mut BTreeMap<PathBuf, Entry>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        if name == ".DS_Store" {
            continue;
        }
        let rel = prefix.join(&name);
        let p = e.path();
        let md = fs::symlink_metadata(&p).unwrap();
        if md.file_type().is_symlink() {
            out.insert(rel, Entry::Link(fs::read_link(&p).unwrap()));
        } else if md.is_dir() {
            walk(&p, &rel, out);
        } else {
            out.insert(rel, Entry::File(fs::read(&p).unwrap()));
        }
    }
}

/// Recursive byte comparison of two live roots, ignoring `.DS_Store`.
fn assert_dir_eq(a: &Path, b: &Path) {
    let (ma, mb) = (collect(a), collect(b));
    let ka: Vec<_> = ma.keys().collect();
    let kb: Vec<_> = mb.keys().collect();
    assert_eq!(
        ka,
        kb,
        "different file sets:\n  {} -> {ka:?}\n  {} -> {kb:?}",
        a.display(),
        b.display()
    );
    for (rel, va) in &ma {
        let vb = &mb[rel];
        assert!(
            va == vb,
            "{} differs between {} and {}: {} vs {}",
            rel.display(),
            a.display(),
            b.display(),
            describe(va),
            describe(vb)
        );
    }
}

fn describe(e: &Entry) -> String {
    match e {
        Entry::Link(t) => format!("symlink -> {}", t.display()),
        Entry::File(b) => match std::str::from_utf8(b) {
            Ok(s) if s.len() < 200 => format!("{s:?}"),
            _ => format!("{} bytes", b.len()),
        },
    }
}

/// A git conflict marker or a `.conflict-` sibling in a live root is data
/// corruption, not cosmetics.
fn no_markers(root: &Path) {
    for (rel, e) in collect(root) {
        assert!(
            !rel.to_string_lossy().contains(".conflict-"),
            "conflict sibling leaked into the live root: {}",
            rel.display()
        );
        if let Entry::File(bytes) = e {
            assert!(
                !bytes.windows(7).any(|w| w == b"<<<<<<<"),
                "conflict marker in live file {}",
                rel.display()
            );
        }
    }
}

fn bundle_count(dev: &Device) -> usize {
    cloud_files(&dev.cloud_dir())
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "bundle"))
        .count()
}

fn head_opt(dev: &Device, slug: &str) -> Option<String> {
    dev.git(slug).rev("refs/heads/main")
}

fn head(dev: &Device, slug: &str) -> String {
    head_opt(dev, slug).unwrap_or_else(|| panic!("{} has no main for {slug}", dev.id8()))
}

type Snap = (usize, Vec<(String, Option<String>)>);

fn snap(dev: &Device) -> Snap {
    let heads = dev
        .engine
        .cfg
        .roots
        .iter()
        .map(|r| (r.slug.clone(), head_opt(dev, &r.slug)))
        .collect();
    (bundle_count(dev), heads)
}

/// Sync every device, propagate the cloud, repeat until nothing moves.
///
/// Reaching the fixpoint *is* the convergence assertion. An `Error` status is
/// itself a fixpoint, so it panics rather than quietly "converging".
fn dance(devs: &mut [&mut Device]) {
    let mut prev: Option<Vec<Snap>> = None;
    for round in 0..8 {
        for d in devs.iter_mut() {
            for (slug, st) in d.engine.sync_all().unwrap() {
                if let RootStatus::Error(e) = st {
                    panic!("round {round}: {slug} errored: {e}");
                }
            }
        }
        let views: Vec<&Device> = devs.iter().map(|d| &**d).collect();
        sync_cloud(&views);
        let now: Vec<Snap> = views.iter().map(|d| snap(d)).collect();
        if prev.as_ref() == Some(&now) {
            return;
        }
        prev = Some(now);
    }
    panic!("dance did not converge in 8 rounds; last state: {prev:?}");
}

fn statuses(dev: &mut Device) -> Vec<(String, RootStatus)> {
    dev.engine.sync_all().unwrap()
}

fn assert_synced(dev: &mut Device) {
    assert_eq!(
        statuses(dev),
        vec![(SLUG.to_string(), RootStatus::Synced)],
        "device {} is not Synced",
        dev.id8()
    );
}

// --- seed content ----------------------------------------------------------

fn numbered(n: usize) -> String {
    (1..=n).map(|i| format!("line {i}\n")).collect()
}

fn with_line(base: &str, n: usize, replacement: &str) -> String {
    let mut lines: Vec<String> = base.lines().map(String::from).collect();
    lines[n - 1] = replacement.to_string();
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn edit_line(dev: &Device, rel: &str, n: usize, replacement: &str) {
    let updated = with_line(&text(dev, rel), n, replacement);
    write(dev, rel, updated.as_bytes());
}

fn append(dev: &Device, rel: &str, line: &str) {
    let mut s = text(dev, rel);
    s.push_str(line);
    write(dev, rel, s.as_bytes());
}

/// NUL-containing bytes, so git and `mirror::is_binary` both call it binary.
fn binary(tag: u8) -> Vec<u8> {
    let mut v = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    v.extend_from_slice(&[0, 0, 0, tag, 0, tag, 0, 255, tag, 0]);
    v
}

fn seed(dev: &Device) {
    write(dev, "CLAUDE.md", numbered(30).as_bytes());
    write(dev, "agents/x.md", b"agent x\n");
    write(dev, "icon.png", &binary(1));
}

/// A: seeded root added as `proj-claude`; B: linked onto an empty root.
fn standard_start() -> (Device, Device) {
    let mut a = Device::new('a');
    let mut b = Device::new('b');
    seed(&a);
    assert_eq!(a.engine.add_root(a.root.path(), Some(SLUG)).unwrap(), SLUG);
    sync_cloud(&[&a, &b]);
    assert_eq!(
        b.engine.link_root(SLUG, b.root.path()).unwrap(),
        RootStatus::Synced
    );
    assert_dir_eq(a.root.path(), b.root.path());
    (a, b)
}

/// The converged state of `non_overlapping_edits_merge_silently`.
fn non_overlapping() -> (Device, Device) {
    let (mut a, mut b) = standard_start();
    edit_line(&a, "CLAUDE.md", 1, "line 1 from A");
    edit_line(&b, "CLAUDE.md", 20, "line 20 from B");
    dance(&mut [&mut a, &mut b]);
    (a, b)
}

struct Overlap {
    a: Device,
    b: Device,
    a_version: Vec<u8>,
    b_version: Vec<u8>,
}

/// Both devices change line 5 of `CLAUDE.md`; B's commit is the newer one.
fn overlapping() -> Overlap {
    let (mut a, mut b) = standard_start();
    edit_line(&a, "CLAUDE.md", 5, "line 5 from A");
    edit_line(&b, "CLAUDE.md", 5, "line 5 from B");
    let a_version = read(&a, "CLAUDE.md");
    let b_version = read(&b, "CLAUDE.md");
    // The winner is decided by commit timestamp (1s resolution) and the commit
    // happens inside `sync_all`, not at write time.
    a.engine.sync_all().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    b.engine.sync_all().unwrap();
    dance(&mut [&mut a, &mut b]);
    Overlap {
        a,
        b,
        a_version,
        b_version,
    }
}

// --- tests -----------------------------------------------------------------

/// One tracked edit on A reaches B and both roots report Synced.
#[test]
fn two_devices_smoke_syncs_one_file() {
    let (mut a, mut b) = standard_start();
    edit_line(&a, "CLAUDE.md", 1, "line 1 from A");
    dance(&mut [&mut a, &mut b]);

    assert_eq!(read(&a, "CLAUDE.md"), read(&b, "CLAUDE.md"));
    assert_dir_eq(a.root.path(), b.root.path());
    assert_synced(&mut a);
    assert_synced(&mut b);
}

#[test]
fn non_overlapping_edits_merge_silently() {
    let (mut a, mut b) = non_overlapping();

    assert_dir_eq(a.root.path(), b.root.path());
    let merged = text(&a, "CLAUDE.md");
    assert!(merged.contains("line 1 from A"), "{merged}");
    assert!(merged.contains("line 20 from B"), "{merged}");
    no_markers(a.root.path());
    no_markers(b.root.path());
    assert_synced(&mut a);
    assert_synced(&mut b);

    let before = (
        bundle_count(&a),
        bundle_count(&b),
        head(&a, SLUG),
        head(&b, SLUG),
    );
    dance(&mut [&mut a, &mut b]);
    let after = (
        bundle_count(&a),
        bundle_count(&b),
        head(&a, SLUG),
        head(&b, SLUG),
    );
    assert_eq!(before, after, "converged state is not quiescent");
}

#[test]
fn edits_after_adoption_propagate_both_ways() {
    // One of the two devices has adopted the other's merge commit here; a
    // publish from the adopting side has to reach the other across the forced
    // refspec, or this hangs at the `dance` cap.
    let (mut a, mut b) = non_overlapping();

    append(&a, "CLAUDE.md", "from A after adoption\n");
    dance(&mut [&mut a, &mut b]);
    assert!(text(&b, "CLAUDE.md").contains("from A after adoption"));

    append(&b, "CLAUDE.md", "from B after adoption\n");
    dance(&mut [&mut a, &mut b]);
    assert!(text(&a, "CLAUDE.md").contains("from B after adoption"));

    assert_eq!(head(&a, SLUG), head(&b, SLUG));
    assert_dir_eq(a.root.path(), b.root.path());

    let before = (bundle_count(&a), bundle_count(&b), head(&a, SLUG));
    dance(&mut [&mut a, &mut b]);
    assert_eq!(before, (bundle_count(&a), bundle_count(&b), head(&a, SLUG)));
}

#[test]
fn overlapping_edits_winner_live_loser_sibling_no_data_loss() {
    let Overlap {
        mut a,
        mut b,
        a_version,
        b_version,
    } = overlapping();

    // B committed later, so B's bytes are live on both devices.
    assert_eq!(read(&a, "CLAUDE.md"), b_version);
    assert_eq!(read(&b, "CLAUDE.md"), b_version);
    assert_eq!(
        statuses(&mut a),
        vec![(SLUG.to_string(), RootStatus::Conflicts(1))]
    );
    assert_eq!(
        statuses(&mut b),
        vec![(SLUG.to_string(), RootStatus::Conflicts(1))]
    );

    for (dev, is_me) in [(&mut a, true), (&mut b, false)] {
        let cs = dev.engine.conflicts(SLUG).unwrap();
        assert_eq!(cs.len(), 1, "{cs:?}");
        assert_eq!(cs[0].live, Path::new("CLAUDE.md"));
        assert_eq!(cs[0].loser_id8, "aaaaaaaa");
        assert_eq!(cs[0].loser_name, "Mac a Pro");
        assert_eq!(cs[0].loser_is_me, is_me);
        let (live, sibling) = dev
            .engine
            .conflict_sides(SLUG, &cs[0].live, &cs[0].sibling)
            .unwrap();
        assert_eq!(live, b_version);
        assert_eq!(sibling, a_version, "the losing version was lost");
    }

    assert_eq!(head(&a, SLUG), head(&b, SLUG));
    no_markers(a.root.path());
    no_markers(b.root.path());
    assert_dir_eq(a.root.path(), b.root.path());
}

#[test]
fn converged_state_is_quiescent() {
    let Overlap { mut a, mut b, .. } = overlapping();

    let before = (
        bundle_count(&a),
        bundle_count(&b),
        head(&a, SLUG),
        head(&b, SLUG),
    );
    dance(&mut [&mut a, &mut b]);
    let after = (
        bundle_count(&a),
        bundle_count(&b),
        head(&a, SLUG),
        head(&b, SLUG),
    );
    assert_eq!(before, after);
}

#[test]
fn repeated_conflict_keeps_both_siblings() {
    let Overlap {
        mut a,
        mut b,
        a_version,
        ..
    } = overlapping();

    edit_line(&a, "CLAUDE.md", 5, "line 5 from A again");
    edit_line(&b, "CLAUDE.md", 5, "line 5 from B again");
    let second_a = read(&a, "CLAUDE.md");
    let second_b = read(&b, "CLAUDE.md");
    // No pinned ordering here: the two commits can land in the same second, so
    // this is the one conflict in the file whose winner may be decided by the
    // commit-hash tie-break.
    dance(&mut [&mut a, &mut b]);

    for dev in [&mut a, &mut b] {
        let cs = dev.engine.conflicts(SLUG).unwrap();
        assert_eq!(cs.len(), 2, "expected two siblings, got {cs:?}");
        assert!(cs.iter().all(|c| c.live == Path::new("CLAUDE.md")));
        assert_ne!(cs[0].sibling, cs[1].sibling, "sibling names collided");
        let mut preserved = Vec::new();
        for c in &cs {
            let (_, sibling) = dev
                .engine
                .conflict_sides(SLUG, &c.live, &c.sibling)
                .unwrap();
            preserved.push(sibling);
        }
        assert!(
            preserved.contains(&a_version),
            "the first conflict's losing bytes were overwritten"
        );
        assert!(
            preserved.contains(&second_a) || preserved.contains(&second_b),
            "the second conflict's losing bytes are missing"
        );
    }
    no_markers(a.root.path());
    no_markers(b.root.path());
}

#[test]
fn delete_vs_modify_keeps_modification() {
    let (mut a, mut b) = standard_start();

    fs::remove_file(a.root.path().join("agents/x.md")).unwrap();
    write(&b, "agents/x.md", b"agent x, edited by B\n");
    dance(&mut [&mut a, &mut b]);

    assert_eq!(read(&a, "agents/x.md"), b"agent x, edited by B\n");
    assert_eq!(read(&b, "agents/x.md"), b"agent x, edited by B\n");
    assert_synced(&mut a);
    assert_synced(&mut b);
    assert_dir_eq(a.root.path(), b.root.path());
}

/// C is offline while A deletes `agents/x.md` and B restores it from its
/// Dotlore trash, so C missed both the delete and the restore. B's restore
/// head descends from C's `main` with the same tree; before the
/// `needs_merge` ancestor guard C settled that head as identical and then
/// merged the delete on its own, losing the file on about half the runs
/// (it depended on hash order).
#[test]
fn restore_survives_a_mac_offline_across_delete_and_restore() {
    let (mut a, mut b) = standard_start();
    let mut c = Device::new('c');
    sync_cloud(&[&a, &b, &c]);
    assert_eq!(
        c.engine.link_root(SLUG, c.root.path()).unwrap(),
        RootStatus::Synced
    );
    dance(&mut [&mut a, &mut b, &mut c]);

    // C goes offline: it keeps cycling but sees no cloud traffic.
    fs::remove_file(a.root.path().join("agents/x.md")).unwrap();
    dance(&mut [&mut a, &mut b]);
    assert!(!b.root.path().join("agents/x.md").exists());
    c.engine.sync_all().unwrap();

    let trash = dotlore::trash::list(b.home.path(), &b.engine.cfg.roots, u64::MAX).unwrap();
    let pass = trash
        .iter()
        .filter(|p| p.slug == SLUG)
        .flat_map(|p| &p.passes)
        .find(|p| p.files.iter().any(|f| f.rel == "agents/x.md"))
        .expect("B kept no trash copy of agents/x.md");
    let got = b
        .engine
        .restore_from_trash(
            SLUG,
            &pass.day,
            &pass.pass,
            Some("agents/x.md"),
            RestoreChoice::Ask,
        )
        .unwrap();
    let RestoreResult::Done { restored, .. } = got else {
        panic!("restore did not run: {got:?}");
    };
    assert_eq!(
        restored,
        vec![RestoredFile {
            from: "agents/x.md".into(),
            to: "agents/x.md".into(),
        }]
    );
    dance(&mut [&mut a, &mut b]);
    c.engine.sync_all().unwrap();

    // C reconnects.
    dance(&mut [&mut a, &mut b, &mut c]);
    dance(&mut [&mut a, &mut b, &mut c]);

    for dev in [&a, &b, &c] {
        assert_eq!(read(dev, "agents/x.md"), b"agent x\n");
    }
    assert_synced(&mut a);
    assert_synced(&mut b);
    assert_synced(&mut c);
    assert_dir_eq(a.root.path(), b.root.path());
    assert_dir_eq(a.root.path(), c.root.path());
}

/// Puts two capture commits further apart than the presence tie window
/// (commit times have one-second resolution).
const TIE_GAP: Duration = Duration::from_secs(PRESENCE_TIE_SECS as u64 + 1);

/// `standard_start` plus C linked and converged with A and B.
fn three_linked() -> (Device, Device, Device) {
    let (mut a, mut b) = standard_start();
    let mut c = Device::new('c');
    sync_cloud(&[&a, &b, &c]);
    assert_eq!(
        c.engine.link_root(SLUG, c.root.path()).unwrap(),
        RootStatus::Synced
    );
    dance(&mut [&mut a, &mut b, &mut c]);
    (a, b, c)
}

/// Restore `agents/x.md` from `dev`'s Dotlore trash.
fn restore_x_from_trash(dev: &mut Device) {
    let trash = dotlore::trash::list(dev.home.path(), &dev.engine.cfg.roots, u64::MAX).unwrap();
    let pass = trash
        .iter()
        .filter(|p| p.slug == SLUG)
        .flat_map(|p| &p.passes)
        .find(|p| p.files.iter().any(|f| f.rel == "agents/x.md"))
        .expect("no trash copy of agents/x.md");
    let got = dev
        .engine
        .restore_from_trash(
            SLUG,
            &pass.day,
            &pass.pass,
            Some("agents/x.md"),
            RestoreChoice::Ask,
        )
        .unwrap();
    let RestoreResult::Done { restored, .. } = got else {
        panic!("restore did not run: {got:?}");
    };
    assert_eq!(
        restored,
        vec![RestoredFile {
            from: "agents/x.md".into(),
            to: "agents/x.md".into(),
        }]
    );
}

/// Case 4: C deletes offline (oldest event), A deletes later, B restores
/// last. The restore is the newest event, so it wins on every Mac, whatever
/// the hash order of the reconnect merges.
#[test]
fn case4_a_later_restore_beats_an_earlier_offline_delete() {
    let (mut a, mut b, mut c) = three_linked();

    // C goes offline and deletes first.
    fs::remove_file(c.root.path().join("agents/x.md")).unwrap();
    c.engine.sync_all().unwrap();
    std::thread::sleep(TIE_GAP);

    fs::remove_file(a.root.path().join("agents/x.md")).unwrap();
    dance(&mut [&mut a, &mut b]);
    assert!(!b.root.path().join("agents/x.md").exists());
    std::thread::sleep(TIE_GAP);

    restore_x_from_trash(&mut b);
    dance(&mut [&mut a, &mut b]);
    assert_eq!(read(&a, "agents/x.md"), b"agent x\n");
    c.engine.sync_all().unwrap();

    // C reconnects.
    dance(&mut [&mut a, &mut b, &mut c]);
    dance(&mut [&mut a, &mut b, &mut c]);

    for dev in [&a, &b, &c] {
        assert_eq!(read(dev, "agents/x.md"), b"agent x\n");
    }
    assert_synced(&mut a);
    assert_synced(&mut b);
    assert_synced(&mut c);
    assert_dir_eq(a.root.path(), b.root.path());
    assert_dir_eq(a.root.path(), c.root.path());
}

/// The mirror of case 4: A deletes, B restores, and only then does the
/// offline C delete. C's delete is the newest event, so it wins everywhere.
#[test]
fn a_delete_after_the_restore_wins() {
    let (mut a, mut b, mut c) = three_linked();

    // C is offline throughout.
    fs::remove_file(a.root.path().join("agents/x.md")).unwrap();
    dance(&mut [&mut a, &mut b]);
    assert!(!b.root.path().join("agents/x.md").exists());
    c.engine.sync_all().unwrap();

    restore_x_from_trash(&mut b);
    dance(&mut [&mut a, &mut b]);
    assert_eq!(read(&a, "agents/x.md"), b"agent x\n");
    c.engine.sync_all().unwrap();
    std::thread::sleep(TIE_GAP);

    // C deletes the bytes the restore brought back.
    assert_eq!(read(&c, "agents/x.md"), b"agent x\n");
    fs::remove_file(c.root.path().join("agents/x.md")).unwrap();
    c.engine.sync_all().unwrap();

    // C reconnects.
    dance(&mut [&mut a, &mut b, &mut c]);
    dance(&mut [&mut a, &mut b, &mut c]);

    for dev in [&a, &b, &c] {
        assert!(
            !dev.root.path().join("agents/x.md").exists(),
            "agents/x.md survived on {}",
            dev.id8()
        );
    }
    assert_synced(&mut a);
    assert_synced(&mut b);
    assert_synced(&mut c);
    assert_dir_eq(a.root.path(), b.root.path());
    assert_dir_eq(a.root.path(), c.root.path());
}

/// Case 4 where the offline C's delete commit also carries an edit to
/// another file: the restore still wins and C's edit still propagates.
#[test]
fn case4_with_an_extra_edit_on_the_offline_mac_converges() {
    let (mut a, mut b, mut c) = three_linked();

    fs::remove_file(c.root.path().join("agents/x.md")).unwrap();
    append(&c, "CLAUDE.md", "edited offline on C\n");
    c.engine.sync_all().unwrap();
    let c_claude = read(&c, "CLAUDE.md");
    std::thread::sleep(TIE_GAP);

    fs::remove_file(a.root.path().join("agents/x.md")).unwrap();
    dance(&mut [&mut a, &mut b]);
    assert!(!b.root.path().join("agents/x.md").exists());
    std::thread::sleep(TIE_GAP);

    restore_x_from_trash(&mut b);
    dance(&mut [&mut a, &mut b]);
    c.engine.sync_all().unwrap();

    // C reconnects.
    dance(&mut [&mut a, &mut b, &mut c]);
    dance(&mut [&mut a, &mut b, &mut c]);

    for dev in [&a, &b, &c] {
        assert_eq!(read(dev, "agents/x.md"), b"agent x\n");
        assert_eq!(read(dev, "CLAUDE.md"), c_claude);
        no_markers(dev.root.path());
    }
    assert_synced(&mut a);
    assert_synced(&mut b);
    assert_synced(&mut c);
    assert_dir_eq(a.root.path(), b.root.path());
    assert_dir_eq(a.root.path(), c.root.path());
}

/// Both Macs delete the same file before seeing each other's delete. The
/// histories differ in user events but not in trees; the devices must still
/// settle on one head and stop publishing.
#[test]
fn twin_offline_deletes_converge() {
    let (mut a, mut b) = standard_start();

    fs::remove_file(a.root.path().join("agents/x.md")).unwrap();
    fs::remove_file(b.root.path().join("agents/x.md")).unwrap();
    a.engine.sync_all().unwrap();
    b.engine.sync_all().unwrap();

    dance(&mut [&mut a, &mut b]);

    assert!(!a.root.path().join("agents/x.md").exists());
    assert!(!b.root.path().join("agents/x.md").exists());
    assert_eq!(head(&a, SLUG), head(&b, SLUG));
    let before = (snap(&a), snap(&b));
    dance(&mut [&mut a, &mut b]);
    assert_eq!(before, (snap(&a), snap(&b)));
    assert_synced(&mut a);
    assert_synced(&mut b);
    assert_dir_eq(a.root.path(), b.root.path());
}

#[test]
fn binary_conflict_newer_wins_loser_preserved() {
    let (mut a, mut b) = standard_start();

    write(&a, "icon.png", &binary(7));
    write(&b, "icon.png", &binary(9));
    a.engine.sync_all().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    b.engine.sync_all().unwrap();
    dance(&mut [&mut a, &mut b]);

    assert_eq!(read(&a, "icon.png"), binary(9));
    assert_eq!(read(&b, "icon.png"), binary(9));
    for dev in [&mut a, &mut b] {
        let cs = dev.engine.conflicts(SLUG).unwrap();
        assert_eq!(cs.len(), 1, "{cs:?}");
        assert_eq!(cs[0].live, Path::new("icon.png"));
        let (live, sibling) = dev
            .engine
            .conflict_sides(SLUG, &cs[0].live, &cs[0].sibling)
            .unwrap();
        assert_eq!(live, binary(9));
        assert_eq!(sibling, binary(7));
    }
    no_markers(a.root.path());
    assert_dir_eq(a.root.path(), b.root.path());
}

#[test]
fn third_device_links_byte_for_byte() {
    let (mut a, mut b) = non_overlapping();
    let mut c = Device::new('c');

    sync_cloud(&[&a, &b, &c]);
    assert_eq!(
        c.engine.link_root(SLUG, c.root.path()).unwrap(),
        RootStatus::Synced
    );
    assert_dir_eq(c.root.path(), a.root.path());

    dance(&mut [&mut a, &mut b, &mut c]);
    assert_dir_eq(c.root.path(), a.root.path());
    let before = (
        bundle_count(&a),
        bundle_count(&b),
        bundle_count(&c),
        head(&a, SLUG),
        head(&c, SLUG),
    );
    dance(&mut [&mut a, &mut b, &mut c]);
    assert_eq!(
        before,
        (
            bundle_count(&a),
            bundle_count(&b),
            bundle_count(&c),
            head(&a, SLUG),
            head(&c, SLUG),
        )
    );
}

#[test]
fn link_onto_non_empty_root_merges() {
    let (mut a, mut b) = non_overlapping();
    let mut c = Device::new('c');
    write(&c, "extra.md", b"only on C\n");
    let c_version = with_line(&numbered(30), 5, "line 5 written only on C");
    write(&c, "CLAUDE.md", c_version.as_bytes());
    let merged_ab = read(&a, "CLAUDE.md");

    sync_cloud(&[&a, &b, &c]);
    c.engine.link_root(SLUG, c.root.path()).unwrap();
    c.engine
        .track_entry(SLUG, Path::new("extra.md"), None)
        .unwrap();
    dance(&mut [&mut a, &mut b, &mut c]);

    for dev in [&a, &b, &c] {
        assert_eq!(read(dev, "extra.md"), b"only on C\n");
        no_markers(dev.root.path());
    }
    assert_dir_eq(a.root.path(), b.root.path());
    assert_dir_eq(a.root.path(), c.root.path());

    for dev in [&mut a, &mut b, &mut c] {
        let cs = dev.engine.conflicts(SLUG).unwrap();
        assert_eq!(cs.len(), 1, "{cs:?}");
        assert_eq!(cs[0].live, Path::new("CLAUDE.md"));
        let (live, sibling) = dev
            .engine
            .conflict_sides(SLUG, &cs[0].live, &cs[0].sibling)
            .unwrap();
        let mut both = [live, sibling];
        both.sort();
        let mut want = [merged_ab.clone(), c_version.clone().into_bytes()];
        want.sort();
        assert_eq!(both, want, "a version went missing on {}", dev.id8());
    }
}

#[test]
fn link_onto_empty_root_creates_no_local_commit() {
    let (a, b) = non_overlapping();
    let mut c = Device::new('c');

    sync_cloud(&[&a, &b, &c]);
    assert_eq!(
        c.engine.link_root(SLUG, c.root.path()).unwrap(),
        RootStatus::Synced
    );

    let log = c.git(SLUG).ok(&["log", "--format=%s"]).unwrap();
    // The adopted history legitimately contains A's and B's `local` commits;
    // what must be absent is one minted by C.
    assert!(
        !log.contains(&format!("local {}", c.id8())),
        "C committed its empty root:\n{log}"
    );
    assert_eq!(head(&c, SLUG), head(&a, SLUG));
    assert!(
        c.staging(SLUG).join(".dotloreignore").is_file(),
        ".dotloreignore did not arrive with the history"
    );
    assert_dir_eq(c.root.path(), a.root.path());
}

fn tracked_rels(dev: &mut Device) -> Vec<String> {
    dev.engine
        .tracked_files(SLUG)
        .unwrap()
        .into_iter()
        .map(|f| f.rel)
        .collect()
}

fn listed_keys(dev: &mut Device) -> Vec<String> {
    dev.engine
        .list_entries(SLUG)
        .unwrap()
        .into_iter()
        .map(|e| e.key)
        .collect()
}

/// Blob ids of user files in `HEAD`, excluding staging-private names.
fn content_blobs(dev: &Device) -> BTreeMap<String, String> {
    let out = dev.git(SLUG).ok(&["ls-tree", "-r", "HEAD"]).unwrap();
    let mut map = BTreeMap::new();
    for line in out.lines() {
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        if path == PROJECT_FILE || path == project::IGNORE_FILE {
            continue;
        }
        let Some(hash) = meta.split_whitespace().nth(2) else {
            continue;
        };
        map.insert(path.to_string(), hash.to_string());
    }
    map
}

fn name_status(dev: &Device, before: &str, after: &str) -> String {
    dev.git(SLUG)
        .ok(&["diff", "--name-status", before, after])
        .unwrap()
}

fn assert_only_project_file_changed(dev: &Device, before: &str, after: &str) {
    let diff = name_status(dev, before, after);
    let changed: Vec<&str> = diff.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(
        changed.len(),
        1,
        "untrack must publish only {PROJECT_FILE}, got:\n{diff}"
    );
    assert!(
        changed[0].ends_with(PROJECT_FILE),
        "untrack changed something besides {PROJECT_FILE}:\n{diff}"
    );
    assert!(
        !diff.lines().any(|l| l.starts_with('D')),
        "untrack committed a content deletion:\n{diff}"
    );
}

fn assert_no_project_in_live(dev: &Device) {
    let live = collect(dev.root.path());
    assert!(
        !live.keys().any(|p| p.as_os_str() == PROJECT_FILE
            || p.components().any(|c| c.as_os_str() == PROJECT_FILE)),
        "{PROJECT_FILE} leaked into the live root: {:?}",
        live.keys().collect::<Vec<_>>()
    );
    assert!(
        !live.keys().any(|p| p.as_os_str() == project::IGNORE_FILE
            || p.components()
                .any(|c| c.as_os_str() == project::IGNORE_FILE)),
        ".dotloreignore leaked into the live root: {:?}",
        live.keys().collect::<Vec<_>>()
    );
}

/// The include-list is a committed staging-private file: it arrives with the
/// history on link, never appears in a live folder, and a later `track_entry`
/// of a directory that seed missed travels to the peer.
#[test]
fn the_include_list_travels_with_the_history() {
    let (mut a, mut b) = standard_start();

    assert!(
        b.staging(SLUG).join(PROJECT_FILE).is_file(),
        "{PROJECT_FILE} did not arrive with the history"
    );
    assert_no_project_in_live(&a);
    assert_no_project_in_live(&b);

    // `docs/` is in TEST_PATTERNS but was not on disk at add/seed time.
    write(&a, "docs/guide.md", b"guide from A\n");
    write(&a, "docs/deep/x.md", b"deep from A\n");
    a.engine.track_entry(SLUG, Path::new("docs"), None).unwrap();

    dance(&mut [&mut a, &mut b]);

    assert_no_project_in_live(&a);
    assert_no_project_in_live(&b);
    no_markers(a.root.path());
    no_markers(b.root.path());

    let files = b.engine.tracked_files(SLUG).unwrap();
    let rels: Vec<&str> = files.iter().map(|f| f.rel.as_str()).collect();
    assert!(
        rels.contains(&"docs/guide.md") && rels.contains(&"docs/deep/x.md"),
        "B is missing the travelled docs/** paths: {rels:?}"
    );
    for f in &files {
        if f.rel.starts_with("docs/") {
            assert_eq!(f.state, FileSync::Synced, "{}", f.rel);
            let bytes = read(&b, &f.rel);
            assert_eq!(f.bytes, bytes.len() as u64, "{}", f.rel);
        }
    }
    assert_eq!(read(&b, "docs/guide.md"), b"guide from A\n");
    assert_eq!(read(&b, "docs/deep/x.md"), b"deep from A\n");
    assert_eq!(read(&a, "docs/guide.md"), read(&b, "docs/guide.md"));
    assert_eq!(read(&a, "docs/deep/x.md"), read(&b, "docs/deep/x.md"));
    assert!(listed_keys(&mut b).iter().any(|k| k == "docs/"));
}

/// A's tombstone wins a race where B commits a cycle that still carries the
/// older include-list. After `dance` both devices agree `Removed`.
#[test]
fn an_untracked_entry_is_not_resurrected_by_a_peer() {
    let (mut a, mut b) = standard_start();
    write(&a, "notes/one.md", b"notes from A\n");
    a.engine
        .track_entry(SLUG, Path::new("notes"), None)
        .unwrap();
    dance(&mut [&mut a, &mut b]);
    assert!(listed_keys(&mut a).iter().any(|k| k == "notes/"));
    assert!(listed_keys(&mut b).iter().any(|k| k == "notes/"));
    assert_eq!(read(&b, "notes/one.md"), b"notes from A\n");

    assert_eq!(
        a.engine.untrack_entry(SLUG, Path::new("notes")).unwrap(),
        RootStatus::Synced
    );
    assert_eq!(
        project::read(&a.staging(SLUG)).unwrap().entries["notes/"].state,
        project::State::Removed
    );

    // B has not seen A's bundle. A local edit forces B to publish a cycle
    // whose tree still lists `notes/` as Tracked.
    append(&b, "CLAUDE.md", "B raced with the old include-list\n");
    assert_synced(&mut b);
    assert_eq!(
        project::read(&b.staging(SLUG)).unwrap().entries["notes/"].state,
        project::State::Tracked,
        "B must still be on the pre-tombstone include-list before dance"
    );

    dance(&mut [&mut a, &mut b]);

    for (label, dev) in [("A", &mut a), ("B", &mut b)] {
        let file = project::read(&dev.staging(SLUG)).unwrap();
        assert_eq!(
            file.entries["notes/"].state,
            project::State::Removed,
            "{label} did not converge on Removed"
        );
        let keys = listed_keys(dev);
        assert!(
            !keys.iter().any(|k| k == "notes/"),
            "{label} still lists notes/ as tracked: {keys:?}"
        );
        let rels = tracked_rels(dev);
        assert!(
            !rels
                .iter()
                .any(|r| r == "notes/one.md" || r.starts_with("notes/")),
            "{label} still reports notes/** as tracked: {rels:?}"
        );
    }
    assert_eq!(read(&a, "notes/one.md"), b"notes from A\n");
    assert_eq!(read(&b, "notes/one.md"), b"notes from A\n");
    no_markers(a.root.path());
    no_markers(b.root.path());
}

/// A deletes `notes/one.md` and then untracks `notes/`. B, which saw
/// neither, deletes and re-adds the file later: its re-add is the newest
/// presence event, but the presence rule only acts on tracked paths, so the
/// merge neither re-tracks it nor brings it back into staging.
#[test]
fn an_untracked_path_is_not_resurrected_by_a_newer_peer_re_add() {
    let (mut a, mut b) = standard_start();
    write(&a, "notes/one.md", b"notes from A\n");
    a.engine
        .track_entry(SLUG, Path::new("notes"), None)
        .unwrap();
    dance(&mut [&mut a, &mut b]);
    assert_eq!(read(&b, "notes/one.md"), b"notes from A\n");

    fs::remove_file(a.root.path().join("notes/one.md")).unwrap();
    assert_synced(&mut a);
    assert_eq!(
        a.engine.untrack_entry(SLUG, Path::new("notes")).unwrap(),
        RootStatus::Synced
    );
    std::thread::sleep(TIE_GAP);

    // B has seen neither the delete nor the untrack.
    fs::remove_file(b.root.path().join("notes/one.md")).unwrap();
    assert_synced(&mut b);
    write(&b, "notes/one.md", b"notes from A\n");
    assert_synced(&mut b);

    dance(&mut [&mut a, &mut b]);

    for (label, dev) in [("A", &mut a), ("B", &mut b)] {
        let file = project::read(&dev.staging(SLUG)).unwrap();
        assert_eq!(
            file.entries["notes/"].state,
            project::State::Removed,
            "{label} did not converge on Removed"
        );
        let keys = listed_keys(dev);
        assert!(
            !keys.iter().any(|k| k == "notes/"),
            "{label} still lists notes/ as tracked: {keys:?}"
        );
        let rels = tracked_rels(dev);
        assert!(
            !rels.iter().any(|r| r.starts_with("notes/")),
            "{label} still reports notes/** as tracked: {rels:?}"
        );
        let staged = dev
            .git(SLUG)
            .ok(&["ls-tree", "-r", "--name-only", "HEAD", "--", "notes"])
            .unwrap();
        assert!(
            staged.trim().is_empty(),
            "{label} brought notes/** back into staging: {staged}"
        );
    }
    assert_eq!(head(&a, SLUG), head(&b, SLUG));
    assert!(!a.root.path().join("notes/one.md").exists());
    no_markers(a.root.path());
    no_markers(b.root.path());
}

/// A ignores `notes.md`, which untracks it (a tombstone; the blob stays in
/// staging), while B, unaware, has a delete and a re-add of `notes.md` in
/// its history. The two histories differ in user events but agree on the
/// tree, so this is exactly the shape that must not merge forever.
#[test]
fn ignore_churn_against_a_peer_re_add_converges() {
    let (mut a, mut b) = standard_start();
    write(&a, "notes.md", b"notes\n");
    a.engine
        .track_entry(SLUG, Path::new("notes.md"), None)
        .unwrap();
    dance(&mut [&mut a, &mut b]);
    assert_eq!(read(&b, "notes.md"), b"notes\n");

    fs::remove_file(b.root.path().join("notes.md")).unwrap();
    assert_synced(&mut b);
    write(&b, "notes.md", b"notes\n");
    assert_synced(&mut b);
    std::thread::sleep(TIE_GAP);

    assert_eq!(
        a.engine
            .set_project_ignore(SLUG, "notes.md\n".into())
            .unwrap(),
        RootStatus::Synced
    );

    dance(&mut [&mut a, &mut b]);

    for (label, dev) in [("A", &mut a), ("B", &mut b)] {
        let file = project::read(&dev.staging(SLUG)).unwrap();
        assert_eq!(
            file.entries["notes.md"].state,
            project::State::Removed,
            "{label} did not converge on Removed"
        );
        assert!(
            !tracked_rels(dev).iter().any(|r| r == "notes.md"),
            "{label} still tracks notes.md"
        );
        assert_eq!(read(dev, "notes.md"), b"notes\n", "{label} lost notes.md");
    }
    assert_eq!(head(&a, SLUG), head(&b, SLUG));
    let before = (snap(&a), snap(&b));
    dance(&mut [&mut a, &mut b]);
    assert_eq!(before, (snap(&a), snap(&b)));
    assert_synced(&mut a);
    assert_synced(&mut b);
    assert_dir_eq(a.root.path(), b.root.path());
}

/// Untrack commits a tombstone only: live bytes and content blob ids stay put
/// on both homes. Missing live files and parent/child overlap are separate.
#[test]
fn untrack_preserves_bytes_and_publishes_only_manifest_changes() {
    let (mut a, mut b) = standard_start();
    write(&a, "notes.md", b"keep these bytes\n");
    a.engine
        .track_entry(SLUG, Path::new("notes.md"), None)
        .unwrap();
    dance(&mut [&mut a, &mut b]);

    let live_a = read(&a, "notes.md");
    let live_b = read(&b, "notes.md");
    let blobs_a = content_blobs(&a);
    let blobs_b = content_blobs(&b);
    let notes_blob = a.git(SLUG).ok(&["rev-parse", "HEAD:notes.md"]).unwrap();
    let before = head(&a, SLUG);

    assert_eq!(
        a.engine.untrack_entry(SLUG, Path::new("notes.md")).unwrap(),
        RootStatus::Synced
    );
    let after = head(&a, SLUG);
    assert_ne!(before, after, "untrack must commit the tombstone");
    assert_only_project_file_changed(&a, &before, &after);
    assert_eq!(read(&a, "notes.md"), live_a);
    assert_eq!(
        a.git(SLUG).ok(&["rev-parse", "HEAD:notes.md"]).unwrap(),
        notes_blob
    );
    assert_eq!(content_blobs(&a), blobs_a);

    dance(&mut [&mut a, &mut b]);
    assert_eq!(read(&a, "notes.md"), live_a);
    assert_eq!(read(&b, "notes.md"), live_b);
    assert_eq!(content_blobs(&a), blobs_a);
    assert_eq!(content_blobs(&b), blobs_b);
    assert_eq!(
        a.git(SLUG).ok(&["rev-parse", "HEAD:notes.md"]).unwrap(),
        notes_blob
    );
    assert_eq!(
        b.git(SLUG).ok(&["rev-parse", "HEAD:notes.md"]).unwrap(),
        notes_blob
    );
    assert!(!listed_keys(&mut a).iter().any(|k| k == "notes.md"));
    assert!(!listed_keys(&mut b).iter().any(|k| k == "notes.md"));

    // Missing explicit entry: the live file is already gone; untrack is lexical.
    write(&a, "gone.md", b"was here\n");
    a.engine
        .track_entry(SLUG, Path::new("gone.md"), None)
        .unwrap();
    dance(&mut [&mut a, &mut b]);
    let gone_blob = a.git(SLUG).ok(&["rev-parse", "HEAD:gone.md"]).unwrap();
    let gone_on_b = read(&b, "gone.md");
    fs::remove_file(a.root.path().join("gone.md")).unwrap();

    let before = head(&a, SLUG);
    assert_eq!(
        a.engine.untrack_entry(SLUG, Path::new("gone.md")).unwrap(),
        RootStatus::Synced
    );
    let after = head(&a, SLUG);
    assert_only_project_file_changed(&a, &before, &after);
    assert!(!a.root.path().join("gone.md").exists());
    assert_eq!(
        a.git(SLUG).ok(&["rev-parse", "HEAD:gone.md"]).unwrap(),
        gone_blob
    );

    dance(&mut [&mut a, &mut b]);
    assert!(!a.root.path().join("gone.md").exists());
    assert_eq!(read(&b, "gone.md"), gone_on_b);
    assert_eq!(
        a.git(SLUG).ok(&["rev-parse", "HEAD:gone.md"]).unwrap(),
        gone_blob
    );
    assert_eq!(
        b.git(SLUG).ok(&["rev-parse", "HEAD:gone.md"]).unwrap(),
        gone_blob
    );
    assert!(!listed_keys(&mut a).iter().any(|k| k == "gone.md"));
    assert!(!listed_keys(&mut b).iter().any(|k| k == "gone.md"));

    // Parent + child: untracking the child punches a hole; siblings stay.
    write(&a, "notes/readme.md", b"child\n");
    write(&a, "notes/other.md", b"sibling\n");
    a.engine
        .track_entry(SLUG, Path::new("notes"), None)
        .unwrap();
    a.engine
        .track_entry(SLUG, Path::new("notes/readme.md"), None)
        .unwrap();
    dance(&mut [&mut a, &mut b]);
    let readme_live = read(&a, "notes/readme.md");
    let other_live = read(&a, "notes/other.md");
    let notes_blobs = content_blobs(&a);

    let before = head(&a, SLUG);
    a.engine
        .untrack_entry(SLUG, Path::new("notes/readme.md"))
        .unwrap();
    assert_only_project_file_changed(&a, &before, &head(&a, SLUG));
    assert!(listed_keys(&mut a).iter().any(|k| k == "notes/"));
    assert!(!listed_keys(&mut a).iter().any(|k| k == "notes/readme.md"));
    let rels = tracked_rels(&mut a);
    assert!(
        !rels.iter().any(|r| r == "notes/readme.md"),
        "untracking the child must punch a hole: {rels:?}"
    );
    assert!(rels.iter().any(|r| r == "notes/other.md"));

    dance(&mut [&mut a, &mut b]);
    assert_eq!(read(&a, "notes/readme.md"), readme_live);
    assert_eq!(read(&b, "notes/readme.md"), readme_live);
    assert_eq!(read(&a, "notes/other.md"), other_live);
    assert_eq!(read(&b, "notes/other.md"), other_live);
    assert_eq!(content_blobs(&a), notes_blobs);
    assert_eq!(content_blobs(&b), notes_blobs);
    assert!(listed_keys(&mut b).iter().any(|k| k == "notes/"));
    assert!(!listed_keys(&mut b).iter().any(|k| k == "notes/readme.md"));
    assert!(!tracked_rels(&mut b).iter().any(|r| r == "notes/readme.md"));
    assert!(tracked_rels(&mut b).iter().any(|r| r == "notes/other.md"));

    // Untracking the parent leaves the child entry.
    a.engine
        .track_entry(SLUG, Path::new("notes/readme.md"), None)
        .unwrap();
    dance(&mut [&mut a, &mut b]);
    let notes_blobs = content_blobs(&a);
    let before = head(&a, SLUG);
    a.engine.untrack_entry(SLUG, Path::new("notes")).unwrap();
    assert_only_project_file_changed(&a, &before, &head(&a, SLUG));
    assert!(listed_keys(&mut a).iter().any(|k| k == "notes/readme.md"));
    assert!(!listed_keys(&mut a).iter().any(|k| k == "notes/"));
    let rels = tracked_rels(&mut a);
    assert!(rels.iter().any(|r| r == "notes/readme.md"));
    assert!(
        !rels.iter().any(|r| r == "notes/other.md"),
        "untracking the parent must drop sibling coverage: {rels:?}"
    );

    dance(&mut [&mut a, &mut b]);
    assert_eq!(read(&a, "notes/readme.md"), readme_live);
    assert_eq!(read(&b, "notes/readme.md"), readme_live);
    assert_eq!(read(&a, "notes/other.md"), other_live);
    assert_eq!(read(&b, "notes/other.md"), other_live);
    assert_eq!(content_blobs(&a), notes_blobs);
    assert_eq!(content_blobs(&b), notes_blobs);
    assert!(listed_keys(&mut b).iter().any(|k| k == "notes/readme.md"));
    assert!(!listed_keys(&mut b).iter().any(|k| k == "notes/"));
    assert!(tracked_rels(&mut b).iter().any(|r| r == "notes/readme.md"));
    assert!(!tracked_rels(&mut b).iter().any(|r| r == "notes/other.md"));
    no_markers(a.root.path());
    no_markers(b.root.path());
}

/// A link writes the include-list and nothing else. Extra local files stay;
/// out-of-list peer files — including ones still sitting in the peer's tree
/// after an untrack — must not appear.
#[test]
fn a_fresh_link_writes_only_include_list_entries() {
    let mut a = Device::new('a');
    let mut b = Device::new('b');
    seed(&a);
    write(&a, "secret-on-a.md", b"never tracked\n");
    write(&a, "leftover.md", b"tracked then untracked\n");
    assert_eq!(a.engine.add_root(a.root.path(), Some(SLUG)).unwrap(), SLUG);
    a.engine
        .track_entry(SLUG, Path::new("leftover.md"), None)
        .unwrap();
    a.engine
        .untrack_entry(SLUG, Path::new("leftover.md"))
        .unwrap();
    assert!(
        a.git(SLUG).rev("HEAD:leftover.md").is_some(),
        "untracked leftover.md must remain in the tree so a naive link would resurrect it"
    );

    write(&b, "local-only.md", b"B's extra\n");
    write(&b, "keep-me/private.md", b"B's private\n");
    sync_cloud(&[&a, &b]);
    assert_eq!(
        b.engine.link_root(SLUG, b.root.path()).unwrap(),
        RootStatus::Synced
    );

    dance(&mut [&mut a, &mut b]);

    let a_files = collect(a.root.path());
    let b_files = collect(b.root.path());
    let a_keys: Vec<_> = a_files.keys().cloned().collect();
    let b_keys: Vec<_> = b_files.keys().cloned().collect();
    assert_ne!(a_keys, b_keys, "roots must differ outside the include-list");

    for rel in ["CLAUDE.md", "agents/x.md", "icon.png"] {
        assert!(
            b_files.contains_key(Path::new(rel)),
            "B is missing include-list path {rel}: {b_keys:?}"
        );
        assert_eq!(read(&a, rel), read(&b, rel), "{rel} diverged");
    }

    assert_eq!(read(&b, "local-only.md"), b"B's extra\n");
    assert_eq!(read(&b, "keep-me/private.md"), b"B's private\n");
    assert!(a_files.contains_key(Path::new("secret-on-a.md")));
    assert!(a_files.contains_key(Path::new("leftover.md")));

    for rel in ["secret-on-a.md", "leftover.md"] {
        assert!(
            !b_files.contains_key(Path::new(rel)),
            "out-of-list peer file {rel} appeared on B: {b_keys:?}"
        );
    }
    assert!(!a_files.contains_key(Path::new("local-only.md")));
    assert!(!a_files.contains_key(Path::new("keep-me/private.md")));
    assert_no_project_in_live(&a);
    assert_no_project_in_live(&b);
    no_markers(a.root.path());
    no_markers(b.root.path());
}

/// A `.gitattributes` in the tracked root is mirrored into staging like any
/// other user file, but it must not get a vote on how our blobs are stored.
/// With `* text=auto` acting, `git add` normalises CRLF on check-in: A keeps
/// its own CRLF bytes (its next mirror re-normalises to the same blob, so it
/// never sees a diff) while B writes LF into its live root — two roots that
/// can never converge, and a silent line-ending rewrite on B's side.
#[test]
fn a_root_with_gitattributes_round_trips_crlf_bytes_unchanged() {
    let mut a = Device::new('a');
    let mut b = Device::new('b');
    seed(&a);
    write(&a, ".gitattributes", b"* text=auto\n");
    write(&a, "crlf.md", b"a\r\nb\r\n");
    a.engine.add_root(a.root.path(), Some(SLUG)).unwrap();
    sync_cloud(&[&a, &b]);

    assert_eq!(
        b.engine.link_root(SLUG, b.root.path()).unwrap(),
        RootStatus::Synced
    );
    assert_eq!(
        read(&b, "crlf.md"),
        b"a\r\nb\r\n",
        "the linking device rewrote the line endings"
    );
    assert_dir_eq(a.root.path(), b.root.path());

    // And it stays byte-identical once both sides have edited around it.
    append(&b, "crlf.md", "c\r\n");
    edit_line(&a, "CLAUDE.md", 1, "line 1 from A");
    dance(&mut [&mut a, &mut b]);
    assert_eq!(read(&a, "crlf.md"), b"a\r\nb\r\nc\r\n");
    assert_dir_eq(a.root.path(), b.root.path());
}

/// The attributes guard has to be repaired, not just written once.
///
/// `Repo::init` runs at add/link time and in the recovery branch; every
/// ordinary cycle goes through `Repo::open`. So a staging repo built by a
/// build that predates the guard, or one whose `info` directory an external
/// `git gc`, a manual cleanup or a filesystem repair removed, would keep the
/// CRLF-rewrite hazard open forever unless the open path restores the file.
#[test]
fn a_deleted_info_attributes_is_restored_by_an_ordinary_cycle() {
    let mut a = Device::new('a');
    let mut b = Device::new('b');
    seed(&a);
    write(&a, ".gitattributes", b"* text=auto\n");
    write(&a, "crlf.md", b"a\r\nb\r\n");
    a.engine.add_root(a.root.path(), Some(SLUG)).unwrap();
    sync_cloud(&[&a, &b]);
    assert_eq!(
        b.engine.link_root(SLUG, b.root.path()).unwrap(),
        RootStatus::Synced
    );

    let attrs = |d: &Device| d.staging(SLUG).join(".git").join("info").join("attributes");
    for d in [&a, &b] {
        fs::remove_file(attrs(d)).unwrap();
    }

    // One ordinary cycle each — no add/link/recover, so nothing here reaches
    // `Repo::init`.
    assert_synced(&mut a);
    assert_synced(&mut b);
    for d in [&a, &b] {
        assert!(
            attrs(d).is_file(),
            "{}: the attributes file was not restored",
            d.id8()
        );
    }

    // Restored in substance, not just in name. It has to be a file whose
    // *first* check-in happens after the deletion: git leaves a path the index
    // already holds with CRLF alone even under `text=auto`, so an existing
    // file would round-trip either way and prove nothing. A fresh one is
    // exactly the case a pre-guard staging repo is in.
    write(&b, "fresh.md", b"x\r\ny\r\n");
    b.engine
        .track_entry(SLUG, Path::new("fresh.md"), None)
        .unwrap();
    edit_line(&a, "CLAUDE.md", 1, "line 1 from A");
    dance(&mut [&mut a, &mut b]);
    assert_eq!(
        read(&a, "fresh.md"),
        b"x\r\ny\r\n",
        "the line endings of a newly tracked file were rewritten"
    );
    assert_eq!(read(&b, "fresh.md"), b"x\r\ny\r\n");
    assert_eq!(read(&a, "crlf.md"), b"a\r\nb\r\n");
    assert_dir_eq(a.root.path(), b.root.path());
}

/// A live path the user has symlinked elsewhere is never written through, and
/// never silently retried forever either.
///
/// Symlinking a config file into a personal dotfiles repo is exactly this
/// product's audience. The apply is fail-closed, which is right; the danger is
/// that the skip is reported as `Pending` — the same status the UI shows for
/// "the bundles have not arrived yet" — so the whole root stops committing and
/// publishing with nothing to act on. It must name the path, and clearing the
/// path must let the next sync finish.
#[test]
fn a_symlinked_live_path_is_reported_instead_of_freezing_the_root() {
    let (mut a, mut b) = standard_start();

    // A points a not-yet-existing tracked path at a file of their own.
    let elsewhere = a.home.path().join("elsewhere.md");
    fs::write(&elsewhere, b"a's own copy\n").unwrap();
    std::os::unix::fs::symlink(&elsewhere, a.root.path().join("agents/new.md")).unwrap();

    // B creates that very file and publishes it.
    write(&b, "agents/new.md", b"new from B\n");
    b.engine.sync_all().unwrap();
    sync_cloud(&[&a, &b]);

    for round in 0..2 {
        match &statuses(&mut a)[0].1 {
            RootStatus::Error(m) => assert!(
                m.contains("agents/new.md"),
                "round {round}: the status must name the offending path: {m}"
            ),
            other => panic!("round {round}: expected Error, got {other:?}"),
        }
    }
    // Fail closed: neither the symlink nor what it points at was touched.
    assert_eq!(
        fs::read_link(a.root.path().join("agents/new.md")).unwrap(),
        elsewhere
    );
    assert_eq!(fs::read(&elsewhere).unwrap(), b"a's own copy\n");

    // Clearing the path un-freezes the root; the transaction was waiting.
    fs::remove_file(a.root.path().join("agents/new.md")).unwrap();
    dance(&mut [&mut a, &mut b]);
    assert_eq!(read(&a, "agents/new.md"), b"new from B\n");
    assert_dir_eq(a.root.path(), b.root.path());
    no_markers(a.root.path());
}

#[test]
fn link_before_any_bundle_is_pending_then_syncs() {
    let mut a = Device::new('a');
    let mut b = Device::new('b');
    seed(&a);
    a.engine.add_root(a.root.path(), Some(SLUG)).unwrap();

    // Only the manifest reaches B: the provider has not delivered the bundles.
    let rel = Path::new(SLUG).join("manifest.json");
    fs::create_dir_all(b.cloud_dir().join(SLUG)).unwrap();
    fs::copy(a.cloud_dir().join(&rel), b.cloud_dir().join(&rel)).unwrap();

    assert_eq!(
        b.engine.link_root(SLUG, b.root.path()).unwrap(),
        RootStatus::Pending
    );
    assert!(
        collect(b.root.path()).is_empty(),
        "a Pending link touched the root"
    );

    sync_cloud(&[&a, &b]);
    assert_eq!(
        statuses(&mut b),
        vec![(SLUG.to_string(), RootStatus::Synced)]
    );
    assert_dir_eq(b.root.path(), a.root.path());
}

/// Unlink a root, wipe its folder, link it again on the same device: the
/// only bundles in the cloud are this device's own, and they are the history.
#[test]
fn relinking_a_root_only_this_device_published_restores_it() {
    let mut a = Device::new('a');
    seed(&a);
    a.engine.add_root(a.root.path(), Some(SLUG)).unwrap();
    let before = collect(a.root.path());
    a.engine.remove_root(SLUG).unwrap();
    for e in fs::read_dir(a.root.path()).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            fs::remove_dir_all(&p).unwrap();
        } else {
            fs::remove_file(&p).unwrap();
        }
    }

    assert_eq!(
        a.engine.link_root(SLUG, a.root.path()).unwrap(),
        RootStatus::Synced
    );
    assert_eq!(collect(a.root.path()), before);

    // It keeps publishing, and a second device gets the edit.
    write(&a, "agents/x.md", b"edited after relink\n");
    assert_synced(&mut a);
    let mut b = Device::new('b');
    sync_cloud(&[&a, &b]);
    assert_eq!(
        b.engine.link_root(SLUG, b.root.path()).unwrap(),
        RootStatus::Synced
    );
    assert_eq!(read(&b, "agents/x.md"), b"edited after relink\n");
}

#[test]
fn evicted_stub_is_tolerated() {
    let (mut a, mut b) = standard_start();
    edit_line(&a, "CLAUDE.md", 1, "line 1 from A");
    a.engine.sync_all().unwrap();
    sync_cloud(&[&a, &b]);

    let bundle = b
        .cloud_dir()
        .join(SLUG)
        .join("devices")
        .join(a.id())
        .join("000002.bundle");
    assert!(bundle.is_file(), "expected A seq 2 at {}", bundle.display());
    let stub = bundle.with_file_name(".000002.bundle.icloud");
    fs::rename(&bundle, &stub).unwrap();

    let before = b.remote_head(SLUG, &a.id());
    assert_eq!(
        b.engine.sync_root(SLUG).unwrap(),
        RootStatus::Synced,
        "an evicted bundle must not fail the cycle"
    );
    assert_eq!(
        b.remote_head(SLUG, &a.id()),
        before,
        "the remote ref moved despite an unreadable bundle"
    );
    assert_ne!(read(&b, "CLAUDE.md"), read(&a, "CLAUDE.md"));

    fs::rename(&stub, &bundle).unwrap();
    assert_eq!(b.engine.sync_root(SLUG).unwrap(), RootStatus::Synced);
    assert_eq!(read(&b, "CLAUDE.md"), read(&a, "CLAUDE.md"));
    assert_ne!(b.remote_head(SLUG, &a.id()), before);
}

#[test]
fn fetch_reaches_fixpoint_across_devices() {
    // A's seq 2 needs B's commit, and B's seq 1 needs A's: a single pass over
    // one device's chain cannot deliver either.
    let (mut a, mut b) = standard_start();
    edit_line(&b, "CLAUDE.md", 20, "line 20 from B");
    b.engine.sync_all().unwrap();
    sync_cloud(&[&a, &b]);
    a.engine.sync_all().unwrap();
    edit_line(&a, "CLAUDE.md", 1, "line 1 from A");
    a.engine.sync_all().unwrap();
    dance(&mut [&mut a, &mut b]);

    // Without this the test would pass on a single fetch pass and prove
    // nothing: A's chain has to *need* a commit only B's chain carries.
    let (a_pre, a_heads) = bundle_graph(&a, &a.id());
    let (_, b_heads) = bundle_graph(&a, &b.id());
    assert!(
        a_pre
            .iter()
            .any(|p| !a_heads.contains(p) && b_heads.contains(p)),
        "no cross-device prerequisite: one fetch pass would have sufficed\n\
         A prereqs {a_pre:?}\n A heads {a_heads:?}\n B heads {b_heads:?}"
    );

    let mut z = Device::new('z');
    sync_cloud(&[&a, &b, &z]);
    assert_eq!(
        z.engine.link_root(SLUG, z.root.path()).unwrap(),
        RootStatus::Synced
    );

    assert_eq!(head(&z, SLUG), head(&a, SLUG));
    assert!(
        z.remote_head(SLUG, &a.id()).is_some(),
        "A's remote ref is missing in Z's staging"
    );
    assert!(
        z.remote_head(SLUG, &b.id()).is_some(),
        "B's remote ref is missing in Z's staging"
    );
    assert_dir_eq(z.root.path(), a.root.path());
}

#[test]
fn nested_git_repo_inside_root_is_skipped() {
    let (mut a, mut b) = standard_start();

    write(&a, "sub/file.txt", b"nested content\n");
    a.engine.track_entry(SLUG, Path::new("sub"), None).unwrap();
    Git::new(a.root.path().join("sub"), "t", "t")
        .ok(&["init", "-b", "main"])
        .unwrap();
    assert!(a.root.path().join("sub/.git").is_dir());

    dance(&mut [&mut a, &mut b]);

    assert_eq!(read(&b, "sub/file.txt"), b"nested content\n");
    assert!(
        !b.root.path().join("sub/.git").exists(),
        "a nested git repo was mirrored"
    );
}

#[test]
fn executable_bit_and_symlinks() {
    let (mut a, mut b) = standard_start();

    write(&a, "hooks/run.sh", b"#!/bin/sh\necho hi\n");
    a.engine
        .track_entry(SLUG, Path::new("hooks"), None)
        .unwrap();
    let script = a.root.path().join("hooks/run.sh");
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(a.root.path().join("skills")).unwrap();
    std::os::unix::fs::symlink("../agents", a.root.path().join("skills/link")).unwrap();

    dance(&mut [&mut a, &mut b]);

    let copied = b.root.path().join("hooks/run.sh");
    let mode = fs::symlink_metadata(&copied).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755, "executable bit was not carried across");
    assert_eq!(read(&b, "hooks/run.sh"), b"#!/bin/sh\necho hi\n");
    assert!(
        fs::symlink_metadata(b.root.path().join("skills/link")).is_err(),
        "a symlink was synced"
    );
}

#[test]
fn missing_root_does_not_commit_deletion() {
    let (mut a, mut b) = standard_start();
    let before = collect(b.root.path());

    let published = bundle_count(&a);
    fs::remove_dir_all(a.root.path()).unwrap();
    assert_eq!(a.engine.sync_root(SLUG).unwrap(), RootStatus::RootMissing);
    assert_eq!(
        bundle_count(&a),
        published,
        "a missing root was published as a mass deletion"
    );

    sync_cloud(&[&a, &b]);
    b.engine.sync_all().unwrap();
    assert_eq!(collect(b.root.path()), before, "B lost files to a deletion");
}

#[test]
fn own_seq_survives_evicted_own_bundle() {
    let (mut a, _b) = standard_start();
    edit_line(&a, "CLAUDE.md", 1, "line 1 from A");
    a.engine.sync_all().unwrap();

    let dir = a.cloud_dir().join(SLUG).join("devices").join(a.id());
    let two = dir.join("000002.bundle");
    assert!(two.is_file());
    fs::rename(&two, dir.join(".000002.bundle.icloud")).unwrap();

    edit_line(&a, "CLAUDE.md", 2, "line 2 from A");
    a.engine.sync_all().unwrap();

    assert!(
        dir.join("000003.bundle").is_file(),
        "expected 000003.bundle in {:?}",
        fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect::<Vec<_>>()
    );
    assert!(!two.exists(), "an evicted bundle name was reused");
}

#[test]
fn same_slug_added_on_both_devices_merges() {
    let mut a = Device::new('a');
    let mut b = Device::new('b');
    write(&a, "from-a.md", b"only A had this\n");
    write(&b, "from-b.md", b"only B had this\n");

    a.engine.add_root(a.root.path(), Some(SLUG)).unwrap();
    b.engine.add_root(b.root.path(), Some(SLUG)).unwrap();
    dance(&mut [&mut a, &mut b]);

    for dev in [&a, &b] {
        assert_eq!(read(dev, "from-a.md"), b"only A had this\n");
        assert_eq!(read(dev, "from-b.md"), b"only B had this\n");
        no_markers(dev.root.path());
    }
    assert_eq!(head(&a, SLUG), head(&b, SLUG));
    assert_dir_eq(a.root.path(), b.root.path());
}

#[test]
fn resolve_conflict_clears_badge_on_both_devices() {
    // Resolving only once the dance has reached quiescence is the point: a
    // resolution published into a still-converging pair is a different (and
    // easier) test.
    let Overlap { mut a, mut b, .. } = overlapping();

    let snapshot = a
        .engine
        .open_resolution(SLUG, Path::new("CLAUDE.md"))
        .unwrap();
    assert_eq!(snapshot.siblings.len(), 1);
    let selected: Vec<PathBuf> = snapshot.siblings.iter().map(|s| s.path.clone()).collect();
    let merged = with_line(&numbered(30), 5, "line 5 merged by hand");

    match a
        .engine
        .resolve_conflict(SLUG, &snapshot, &selected, merged.as_bytes())
        .unwrap()
    {
        ResolveOutcome::Applied(RootStatus::Synced) => {}
        other => panic!("expected Applied(Synced), got {other:?}"),
    }

    dance(&mut [&mut a, &mut b]);

    for dev in [&mut a, &mut b] {
        assert_eq!(
            dev.engine.conflicts(SLUG).unwrap(),
            Vec::new(),
            "the badge is still set on {}",
            dev.id8()
        );
    }
    assert_eq!(text(&a, "CLAUDE.md"), merged);
    assert_eq!(text(&b, "CLAUDE.md"), merged);
    assert_synced(&mut a);
    assert_synced(&mut b);
    no_markers(a.root.path());
    no_markers(b.root.path());
    assert_dir_eq(a.root.path(), b.root.path());

    let before = (bundle_count(&a), bundle_count(&b), head(&a, SLUG));
    dance(&mut [&mut a, &mut b]);
    assert_eq!(before, (bundle_count(&a), bundle_count(&b), head(&a, SLUG)));
}

// --- regression coverage ---------------------------------------------------
//
// The labels are the ones from `docs/plans/.../README.md` (C1/C2, I1–I10).

fn journal_path(dev: &Device, slug: &str) -> PathBuf {
    dev.staging(slug).join(".git").join("dotlore-apply.json")
}

/// (I5) Every rejection happens before a single byte is written.
#[test]
fn invalid_input_is_rejected_before_any_mutation() {
    let mut a = Device::new('a');
    seed(&a);

    for bad in [
        "", "Bad", "a--b", "-a", "a-", "../x", "a/b", "a b", "a_b", ".",
    ] {
        assert!(
            a.engine.add_root(a.root.path(), Some(bad)).is_err(),
            "slug {bad:?} was accepted"
        );
    }
    assert!(a.engine.cfg.roots.is_empty());
    assert!(!a.home.path().join("repos").exists(), "staging was created");
    assert!(!a.cloud_dir().exists(), "the cloud folder was touched");

    // Containment, root -> state home / provider.
    assert!(a
        .engine
        .add_root(a.home.path(), Some("state-home"))
        .is_err());
    assert!(a.engine.add_root(a.provider.path(), Some("prov")).is_err());
    let inside = a.home.path().join("nested");
    fs::create_dir_all(&inside).unwrap();
    assert!(a.engine.add_root(&inside, Some("nested")).is_err());

    // Containment the other way round: the state home inside the root.
    let outer = TempDir::new().unwrap();
    let inner_home = outer.path().join("state");
    let prov = TempDir::new().unwrap();
    let cfg = Config {
        device_id: "d".repeat(32),
        device_name: "Mac D Pro".to_string(),
        provider_dir: Some(prov.path().to_path_buf()),
        roots: Vec::new(),
        ..Default::default()
    };
    cfg.save(&inner_home).unwrap();
    let mut e = Engine::new(&inner_home, &inner_home, Config::load(&inner_home).unwrap()).unwrap();
    assert!(e.add_root(outer.path(), Some("outer")).is_err());

    // A symlinked root is never adopted.
    let link = a.root.path().join("agents-link");
    std::os::unix::fs::symlink("agents", &link).unwrap();
    assert!(a.engine.add_root(&link, Some("linked")).is_err());
    fs::remove_file(&link).unwrap();

    // A file path is refused as a project.
    let file = a.root.path().join("CLAUDE.md");
    assert!(
        a.engine.add_root(&file, Some("as-a-file")).is_err(),
        "a file path was accepted as a project"
    );
    assert!(a.engine.cfg.roots.is_empty());
    assert!(!a.home.path().join("repos").exists(), "staging was created");
    assert!(!a.cloud_dir().exists(), "the cloud folder was touched");

    let mut b = Device::new('b');
    a.engine.add_root(a.root.path(), Some(SLUG)).unwrap();
    sync_cloud(&[&a, &b]);
    let b_file = b.root.path().join("CLAUDE.md");
    fs::write(&b_file, b"local\n").unwrap();
    assert!(
        b.engine.link_root(SLUG, &b_file).is_err(),
        "a file path was accepted as a link target"
    );
    assert!(b.engine.cfg.roots.is_empty());
    assert!(!b.home.path().join("repos").exists());
    assert_eq!(fs::read(&b_file).unwrap(), b"local\n");
}

/// (I6) A copied `.gitignore`, nested ones included, cannot hide a file the
/// mirror selected.
#[test]
fn gitignore_cannot_exclude_mirror_selected_files() {
    let (mut a, mut b) = standard_start();

    write(&a, ".gitignore", b"docs/\n*.png\nagents/\n");
    a.engine
        .track_entry(SLUG, Path::new(".gitignore"), None)
        .unwrap();
    write(&a, "docs/x.md", b"doc x\n");
    a.engine.track_entry(SLUG, Path::new("docs"), None).unwrap();
    write(&a, "docs/.gitignore", b"*\n");
    write(&a, "docs/deep/y.md", b"deep y\n");
    write(&a, "docs/deep/.gitignore", b"**\n");
    dance(&mut [&mut a, &mut b]);

    assert_eq!(read(&b, "docs/x.md"), b"doc x\n");
    assert_eq!(read(&b, "docs/deep/y.md"), b"deep y\n");
    assert_eq!(read(&b, ".gitignore"), b"docs/\n*.png\nagents/\n");
    assert_eq!(read(&b, "icon.png"), binary(1));
    assert_eq!(read(&b, "agents/x.md"), b"agent x\n");
    assert_dir_eq(a.root.path(), b.root.path());
}

/// (C2) Resolving one live file leaves the siblings of a same-stem file with a
/// different extension, and of the same name in another directory, alone.
#[test]
fn resolution_is_isolated_per_exact_live_path() {
    let paths = ["settings.json", "settings.md", "sub/settings.json"];
    let (mut a, mut b) = standard_start();
    for p in paths {
        write(&a, p, b"base\n");
        a.engine.track_entry(SLUG, Path::new(p), None).unwrap();
    }
    dance(&mut [&mut a, &mut b]);

    for p in paths {
        write(&a, p, format!("from A: {p}\n").as_bytes());
        write(&b, p, format!("from B: {p}\n").as_bytes());
    }
    a.engine.sync_all().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    b.engine.sync_all().unwrap();
    dance(&mut [&mut a, &mut b]);
    assert_eq!(a.engine.conflicts(SLUG).unwrap().len(), 3);

    let snapshot = a
        .engine
        .open_resolution(SLUG, Path::new("settings.json"))
        .unwrap();
    assert_eq!(snapshot.siblings.len(), 1);
    let selected: Vec<PathBuf> = snapshot.siblings.iter().map(|s| s.path.clone()).collect();
    match a
        .engine
        .resolve_conflict(SLUG, &snapshot, &selected, b"merged settings.json\n")
        .unwrap()
    {
        ResolveOutcome::Applied(RootStatus::Conflicts(2)) => {}
        other => panic!("expected Applied(Conflicts(2)), got {other:?}"),
    }

    let left: Vec<PathBuf> = a
        .engine
        .conflicts(SLUG)
        .unwrap()
        .into_iter()
        .map(|c| c.live)
        .collect();
    assert_eq!(
        left,
        vec![
            PathBuf::from("settings.md"),
            PathBuf::from("sub/settings.json")
        ]
    );

    dance(&mut [&mut a, &mut b]);
    for dev in [&mut a, &mut b] {
        assert_eq!(dev.engine.conflicts(SLUG).unwrap().len(), 2);
    }
    assert_eq!(read(&b, "settings.json"), b"merged settings.json\n");
    assert_dir_eq(a.root.path(), b.root.path());
}

/// (I1) A public entry point that took the home lock twice would deadlock
/// forever, not fail; the deadline is the only way to see it.
#[test]
fn public_entry_points_finish_under_a_deadline() {
    let (tx, rx) = std::sync::mpsc::channel();
    let h = std::thread::spawn(move || {
        let (mut a, mut b) = standard_start();
        a.engine.sync_all().unwrap();
        b.engine.sync_all().unwrap();
        a.engine.conflicts(SLUG).unwrap();
        a.engine.remove_root(SLUG).unwrap();
        let _ = tx.send(());
    });
    rx.recv_timeout(Duration::from_secs(120))
        .expect("add_root / link_root / sync_all deadlocked on the home lock");
    h.join().unwrap();
}

/// (I4) Two live Engines over one home: the second must not save from the
/// config it was constructed with.
#[test]
fn a_second_engine_does_not_overwrite_fresh_config() {
    let a = Device::new('a');
    seed(&a);
    let other = TempDir::new().unwrap();
    fs::write(other.path().join("notes.md"), b"other root\n").unwrap();

    let load = || Config::load(a.home.path()).unwrap();
    let mut e1 = Engine::new(a.home.path(), a.home.path(), load()).unwrap();
    let mut e2 = Engine::new(a.home.path(), a.home.path(), load()).unwrap();

    e1.add_root(a.root.path(), Some(SLUG)).unwrap();
    // e2 still holds the empty root list it was built with.
    e2.add_root(other.path(), Some("other-root")).unwrap();

    let mut slugs: Vec<String> = load().roots.iter().map(|r| r.slug.clone()).collect();
    slugs.sort();
    assert_eq!(slugs, vec!["other-root".to_string(), SLUG.to_string()]);

    e1.remove_root("other-root").unwrap();
    let slugs: Vec<String> = load().roots.iter().map(|r| r.slug.clone()).collect();
    assert_eq!(slugs, vec![SLUG.to_string()]);
}

/// (I7) A live edit between Open and Save is `Stale`, and deletes nothing.
#[test]
fn a_local_edit_between_open_and_save_is_stale() {
    let Overlap { mut a, .. } = overlapping();
    let snapshot = a
        .engine
        .open_resolution(SLUG, Path::new("CLAUDE.md"))
        .unwrap();
    let selected: Vec<PathBuf> = snapshot.siblings.iter().map(|s| s.path.clone()).collect();

    append(&a, "CLAUDE.md", "typed while the resolver was open\n");

    match a
        .engine
        .resolve_conflict(SLUG, &snapshot, &selected, b"merged\n")
        .unwrap()
    {
        ResolveOutcome::Stale(fresh) => assert_eq!(fresh.siblings.len(), 1),
        other => panic!("expected Stale, got {other:?}"),
    }
    assert_eq!(a.engine.conflicts(SLUG).unwrap().len(), 1);
    assert!(text(&a, "CLAUDE.md").contains("typed while the resolver was open"));
}

/// (I7) HEAD moving between Open and Save is `Stale`, and deletes nothing.
#[test]
fn a_head_change_between_open_and_save_is_stale() {
    let Overlap { mut a, .. } = overlapping();
    let snapshot = a
        .engine
        .open_resolution(SLUG, Path::new("CLAUDE.md"))
        .unwrap();
    let selected: Vec<PathBuf> = snapshot.siblings.iter().map(|s| s.path.clone()).collect();

    write(&a, "unrelated.md", b"a commit that moves HEAD\n");
    a.engine
        .track_entry(SLUG, Path::new("unrelated.md"), None)
        .unwrap();
    assert_ne!(head(&a, SLUG), snapshot.head);

    match a
        .engine
        .resolve_conflict(SLUG, &snapshot, &selected, b"merged\n")
        .unwrap()
    {
        ResolveOutcome::Stale(fresh) => assert_eq!(fresh.siblings.len(), 1),
        other => panic!("expected Stale, got {other:?}"),
    }
    assert_eq!(a.engine.conflicts(SLUG).unwrap().len(), 1);
}

/// (C1) An edit landing after the merge tree was computed but before it was
/// applied: both changes have to survive.
#[test]
fn an_edit_racing_the_merge_keeps_both_changes() {
    let (mut a, mut b) = standard_start();
    edit_line(&b, "CLAUDE.md", 20, "line 20 from B");
    b.engine.sync_all().unwrap();
    sync_cloud(&[&a, &b]);

    // `Transaction::apply` reconciles internally, so an empty skip list is the
    // success case here: what must never happen is the racing edit being
    // silently replaced by the merged tree.
    hand_driven_merge(&a, |a| {
        edit_line(a, "CLAUDE.md", 1, "line 1 from A");
    });
    let raced = text(&a, "CLAUDE.md");
    assert!(
        raced.contains("line 1 from A"),
        "the racing edit was overwritten:\n{raced}"
    );

    dance(&mut [&mut a, &mut b]);
    for dev in [&a, &b] {
        let t = text(dev, "CLAUDE.md");
        assert!(t.contains("line 1 from A"), "lost the local edit:\n{t}");
        assert!(t.contains("line 20 from B"), "lost the remote edit:\n{t}");
    }
    assert_dir_eq(a.root.path(), b.root.path());
    no_markers(a.root.path());
}

/// (C1) A journal left behind by a crash between merge and apply is replayed,
/// not restarted from a fresh mirror.
#[test]
fn an_unfinalized_journal_is_finished_by_the_next_cycle() {
    let (mut a, mut b) = standard_start();
    edit_line(&b, "CLAUDE.md", 20, "line 20 from B");
    b.engine.sync_all().unwrap();
    sync_cloud(&[&a, &b]);
    edit_line(&a, "CLAUDE.md", 1, "line 1 from A");

    // Compute the merge, then stop dead: the journal is the crash.
    crash_after_merge(&a);
    let journal = journal_path(&a, SLUG);
    assert!(journal.is_file(), "no journal was written");
    let head_after_crash = head(&a, SLUG);

    dance(&mut [&mut a, &mut b]);
    assert!(!journal.exists(), "the journal outlived the recovery");
    assert_ne!(head(&a, SLUG), head_after_crash);
    for dev in [&a, &b] {
        let t = text(dev, "CLAUDE.md");
        assert!(t.contains("line 1 from A"), "{t}");
        assert!(t.contains("line 20 from B"), "{t}");
    }
    assert_dir_eq(a.root.path(), b.root.path());
}

/// (I9) Recovery keeps the backup and the config registration.
#[test]
fn recover_root_keeps_backup_and_registration() {
    let (mut a, mut b) = non_overlapping();
    let before = head(&a, SLUG);
    let files = collect(a.root.path());

    assert_eq!(a.engine.recover_root(SLUG).unwrap(), RootStatus::Synced);
    assert_eq!(head(&a, SLUG), before);
    assert_eq!(collect(a.root.path()), files);
    assert_eq!(a.engine.cfg.roots.len(), 1);
    assert_eq!(a.engine.cfg.roots[0].slug, SLUG);
    let backups = fs::read_dir(a.home.path().join("recovery"))
        .unwrap()
        .count();
    assert_eq!(backups, 1, "the verified backup was not kept");

    dance(&mut [&mut a, &mut b]);
    assert_dir_eq(a.root.path(), b.root.path());
}

/// (I9) With the staging repo gone, recovery must import this device's own
/// bundles — normal fetch skips them, and here they are the only history.
#[test]
fn recover_root_imports_own_bundles() {
    let mut a = Device::new('a');
    seed(&a);
    a.engine.add_root(a.root.path(), Some(SLUG)).unwrap();
    edit_line(&a, "CLAUDE.md", 1, "line 1 from A");
    a.engine.sync_all().unwrap();
    let before = head(&a, SLUG);
    let files = collect(a.root.path());

    fs::remove_dir_all(a.staging(SLUG)).unwrap();
    let status = a.engine.recover_root(SLUG).unwrap();
    assert!(
        matches!(status, RootStatus::Synced | RootStatus::Conflicts(_)),
        "{status:?}"
    );
    assert!(
        a.git(SLUG).is_ancestor(&before, "refs/heads/main"),
        "this device's own published history was not recovered"
    );
    assert_eq!(collect(a.root.path()), files, "recovery changed the root");
    assert_eq!(a.engine.cfg.roots.len(), 1);
}

/// (I9) Unreadable local transaction state fails closed: nothing is rebuilt,
/// the backup is kept and the root is untouched.
#[test]
fn recover_root_fails_closed_on_unreadable_journal() {
    let (mut a, _b) = standard_start();
    let files = collect(a.root.path());
    let head_before = head(&a, SLUG);
    fs::write(journal_path(&a, SLUG), b"{ not json").unwrap();

    let err = a.engine.recover_root(SLUG).unwrap_err();
    assert!(
        format!("{err:#}").contains("dotlore-apply.json"),
        "unexpected error: {err:#}"
    );
    assert_eq!(collect(a.root.path()), files);
    assert_eq!(head(&a, SLUG), head_before);
    assert_eq!(a.engine.cfg.roots.len(), 1);
    assert_eq!(
        fs::read_dir(a.home.path().join("recovery"))
            .unwrap()
            .count(),
        1,
        "the backup was not retained"
    );
}

/// (I3) Switching provider leaves HEAD alone, bootstraps the destination
/// completely, keeps each provider's delivery state separate, and merges an
/// already-populated destination.
///
/// A and C both point their config at the same `dest` directory, so that one
/// is genuinely shared and needs no `sync_cloud`; A's own provider TempDir
/// stays the original destination it switches back to.
#[test]
fn provider_switch_bootstraps_and_switches_back() {
    let (mut a, b) = non_overlapping();
    let head_before = head(&a, SLUG);
    let origin = a.provider.path().canonicalize().unwrap();
    let dest = TempDir::new().unwrap();

    // 1. An empty destination: HEAD must not move, and the bootstrap must be
    //    complete enough to link from.
    let out = configure_provider(a.home.path(), a.home.path(), dest.path()).unwrap();
    assert_eq!(out, vec![(SLUG.to_string(), RootStatus::Synced)]);
    assert_eq!(head(&a, SLUG), head_before, "the switch moved HEAD");

    let mut c = Device::new('c');
    configure_provider(c.home.path(), c.home.path(), dest.path()).unwrap();
    assert_eq!(
        c.engine.link_root(SLUG, c.root.path()).unwrap(),
        RootStatus::Synced
    );
    assert_eq!(head(&c, SLUG), head_before);
    assert_dir_eq(c.root.path(), a.root.path());

    // 2. Back to the original provider: HEAD still still where it was, its own
    //    acknowledgement state intact, and the two namespaces separate.
    let out = configure_provider(a.home.path(), a.home.path(), &origin).unwrap();
    assert_eq!(out, vec![(SLUG.to_string(), RootStatus::Synced)]);
    assert_eq!(head(&a, SLUG), head_before, "switching back moved HEAD");
    a.engine.sync_all().unwrap();
    assert_eq!(a.engine.cfg.provider_dir, Some(origin.clone()));
    assert_eq!(head(&a, SLUG), head_before);

    let dest_key = provider_key(&Cloud::new_open(
        dest.path().canonicalize().unwrap().join("dotlore"),
    ));
    let origin_key = provider_key(&Cloud::new_open(origin.join("dotlore")));
    assert!(
        sent_ref(&a, &origin_key).is_some() && sent_ref(&a, &dest_key).is_some(),
        "each provider keeps its own acknowledgement state"
    );
    assert!(
        a.remote_head(SLUG, &b.id()).is_some(),
        "the original provider's remote refs were discarded"
    );
    assert!(
        a.git(SLUG).rev(&remote_ref(&dest_key, &b.id())).is_none(),
        "B's head leaked into the destination namespace"
    );

    // 3. A nonempty destination, now carrying history A has never seen.
    edit_line(&c, "CLAUDE.md", 30, "line 30 from C");
    c.engine.sync_all().unwrap();
    configure_provider(a.home.path(), a.home.path(), dest.path()).unwrap();
    for _ in 0..6 {
        a.engine.sync_all().unwrap();
        c.engine.sync_all().unwrap();
        if head(&a, SLUG) == head(&c, SLUG) {
            break;
        }
    }
    assert_eq!(head(&a, SLUG), head(&c, SLUG));
    assert!(text(&a, "CLAUDE.md").contains("line 30 from C"));
    assert_dir_eq(a.root.path(), c.root.path());
    no_markers(a.root.path());

    // Now that C has actually published, the same device id is recorded in one
    // namespace only, and the two providers have diverged sent refs.
    assert!(
        a.git(SLUG).rev(&remote_ref(&dest_key, &c.id())).is_some(),
        "C's head was not recorded in the destination namespace"
    );
    assert!(
        a.git(SLUG).rev(&remote_ref(&origin_key, &c.id())).is_none(),
        "the destination's head leaked into the original provider's namespace"
    );
    assert_ne!(
        sent_ref(&a, &origin_key),
        sent_ref(&a, &dest_key),
        "the two providers share one acknowledgement state"
    );

    // 4. The spec's actual claim, which "each id appears in one namespace" is
    //    weaker than: the *same* device id carries a different head at each
    //    destination. C publishes into the original provider too, having moved
    //    on since the head the destination namespace recorded for it.
    let c_at_dest = a.git(SLUG).rev(&remote_ref(&dest_key, &c.id())).unwrap();
    configure_provider(c.home.path(), c.home.path(), &origin).unwrap();
    edit_line(&c, "CLAUDE.md", 2, "line 2 from C");
    c.engine.sync_all().unwrap();
    configure_provider(a.home.path(), a.home.path(), &origin).unwrap();
    for _ in 0..6 {
        a.engine.sync_all().unwrap();
        c.engine.sync_all().unwrap();
        if head(&a, SLUG) == head(&c, SLUG) {
            break;
        }
    }
    assert_eq!(head(&a, SLUG), head(&c, SLUG));
    let c_at_origin = a
        .git(SLUG)
        .rev(&remote_ref(&origin_key, &c.id()))
        .expect("C's head was not recorded in the original provider's namespace");
    assert_eq!(
        a.git(SLUG).rev(&remote_ref(&dest_key, &c.id())),
        Some(c_at_dest.clone()),
        "publishing to one provider moved the other's record of the same device"
    );
    assert_ne!(
        c_at_origin, c_at_dest,
        "one device id must keep a separate head per provider namespace"
    );
}

/// `(prerequisites, heads)` over every bundle one device published, read from
/// the plain-text header git writes before the pack.
fn bundle_graph(view: &Device, device: &str) -> (Vec<String>, Vec<String>) {
    let (mut pre, mut heads) = (Vec::new(), Vec::new());
    for rel in cloud_files(&view.cloud_dir()) {
        if rel.extension().is_none_or(|e| e != "bundle") || !rel.to_string_lossy().contains(device)
        {
            continue;
        }
        let raw = fs::read(view.cloud_dir().join(&rel)).unwrap();
        let end = raw.windows(2).position(|w| w == b"\n\n").unwrap();
        for line in String::from_utf8_lossy(&raw[..end]).lines().skip(1) {
            let (target, rest) = match line.strip_prefix('-') {
                Some(rest) => (&mut pre, rest),
                None => (&mut heads, line),
            };
            target.push(rest.split(' ').next().unwrap_or_default().to_string());
        }
    }
    (pre, heads)
}

fn sent_ref(dev: &Device, key: &str) -> Option<String> {
    dev.git(SLUG).rev(&format!("refs/dotlore/sent/{key}"))
}

// --- raw transaction driving (C1) ------------------------------------------

/// Run one cycle by hand up to `set_target`, invoke `between` (an edit that
/// races the apply), then apply.
fn hand_driven_merge(dev: &Device, between: impl FnOnce(&Device)) {
    let (repo, mut tx) = merge_to_target(dev);
    between(dev);
    tx.apply(&repo, dev.home.path()).unwrap();
}

/// Stop right after the merge target is pinned: the journal left on disk is
/// exactly what a crash at that moment leaves behind.
fn crash_after_merge(dev: &Device) {
    let _ = merge_to_target(dev);
}

fn merge_to_target(dev: &Device) -> (Repo, Transaction) {
    let root = dev.engine.cfg.roots[0].clone();
    let repo = Repo::open(
        dev.home.path(),
        &root.slug,
        &root.path,
        &dev.engine.cfg.device_name,
        &dev.engine.cfg.device_id,
    )
    .unwrap();
    let key = provider_key(&dev.engine.cloud);
    repo.commit_local(false, dev.home.path()).unwrap();
    let devices = repo
        .fetch_bundles(&dev.engine.cloud, FetchMode::Normal)
        .unwrap();
    let mut tx = repo
        .begin_tx(&key, "HEAD", dotlore::conflict::resolve_index)
        .unwrap();
    for d in &devices {
        repo.merge_remote(&tx, d).unwrap();
    }
    tx.set_target(&repo).unwrap();
    (repo, tx)
}

/// Global settings edited on one device reach the other through the cloud,
/// a reset back to builtin travels the same way, and neither import rewrites
/// an existing root's include-list.
#[test]
fn settings_sync_between_two_devices() {
    let (mut a, mut b) = standard_start();
    let b_project = fs::read(b.staging(SLUG).join(PROJECT_FILE)).unwrap();
    let custom: Vec<String> = vec!["custom-a.md".into(), "custom-dir/".into()];

    a.engine
        .set_pattern_catalog("projects", custom.clone())
        .unwrap();
    a.engine.set_max_file_mb(7).unwrap();
    sync_cloud(&[&a, &b]);
    assert!(b.engine.sync_settings().unwrap(), "B imported nothing");

    assert_eq!(b.engine.default_patterns(), custom);
    let projects = b.engine.pattern_catalogs();
    let projects = projects.iter().find(|c| c.id == "projects").unwrap();
    assert_eq!(projects.lines, custom);
    assert_eq!(b.engine.max_file_mb(), 7);

    let builtin: Vec<String> = project::builtin_lines("projects")
        .unwrap()
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    b.engine
        .set_pattern_catalog("projects", builtin.clone())
        .unwrap();
    b.engine.sync_all().unwrap();
    sync_cloud(&[&a, &b]);
    a.engine.sync_all().unwrap();

    assert_eq!(a.engine.default_patterns(), builtin);
    assert_eq!(a.engine.max_file_mb(), 7);
    assert_eq!(
        fs::read(b.staging(SLUG).join(PROJECT_FILE)).unwrap(),
        b_project,
        "settings import rewrote B's existing include-list"
    );
}

// --- idle skip (phase 3): no missed change ----------------------------------

/// Run two idle cycles: the first sets each root's clean mark, the second
/// must skip on it. Every missed-change test starts here, so its "not
/// skipped" assertion means the change broke a mark that was in use.
fn idle_until_skipping(dev: &mut Device) {
    for _ in 0..2 {
        for (slug, st) in statuses(dev) {
            assert_eq!(st, RootStatus::Synced, "{slug} on {}", dev.id8());
        }
    }
    for root in &dev.engine.cfg.roots {
        assert!(
            dev.engine.last_cycle_skipped(&root.slug),
            "{} did not skip an idle cycle on {}",
            root.slug,
            dev.id8()
        );
    }
}

/// A device's own `*.bundle` files for `SLUG` in its own cloud view.
fn own_bundles(dev: &Device) -> Vec<PathBuf> {
    let dir = dev.cloud_dir().join(SLUG).join("devices").join(dev.id());
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    rd.flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "bundle"))
        .collect()
}

/// Makes a file unreadable until dropped, so a failing assertion never
/// leaves a mode-000 file behind.
struct Unreadable(PathBuf, fs::Permissions);

impl Unreadable {
    fn new(path: PathBuf) -> Unreadable {
        let original = fs::metadata(&path).unwrap().permissions();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        Unreadable(path, original)
    }
}

impl Drop for Unreadable {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, self.1.clone());
    }
}

#[test]
fn an_idle_device_skips_git_work() {
    let (_a, mut b) = standard_start();
    idle_until_skipping(&mut b);
}

#[test]
fn a_peer_edit_is_applied_by_an_idle_device_without_sync_now() {
    let (mut a, mut b) = standard_start();
    idle_until_skipping(&mut b);

    edit_line(&a, "CLAUDE.md", 1, "line 1 from A");
    a.engine.sync_all().unwrap();
    sync_cloud(&[&a, &b]);

    assert_synced(&mut b);
    assert!(
        !b.engine.last_cycle_skipped(SLUG),
        "a new peer bundle was skipped"
    );
    assert_eq!(read(&b, "CLAUDE.md"), read(&a, "CLAUDE.md"));
}

#[test]
fn a_peer_bundle_unreadable_at_first_is_fetched_once_readable() {
    let (mut a, mut b) = standard_start();
    idle_until_skipping(&mut b);

    edit_line(&a, "CLAUDE.md", 1, "line 1 from A");
    a.engine.sync_all().unwrap();
    sync_cloud(&[&a, &b]);
    let bundle = b
        .cloud_dir()
        .join(SLUG)
        .join("devices")
        .join(a.id())
        .join("000002.bundle");
    assert!(bundle.is_file(), "expected A seq 2 at {}", bundle.display());

    // Two cycles: the second has a mark whose listing already names the
    // unreadable bundle, so only the unconsumed seq stops it skipping.
    let guard = Unreadable::new(bundle);
    for _ in 0..2 {
        assert_synced(&mut b);
        assert_ne!(read(&b, "CLAUDE.md"), read(&a, "CLAUDE.md"));
    }

    drop(guard);
    assert_synced(&mut b);
    assert!(
        !b.engine.last_cycle_skipped(SLUG),
        "a bundle that became readable was skipped"
    );
    assert_eq!(read(&b, "CLAUDE.md"), read(&a, "CLAUDE.md"));
}

/// The journal is produced by a real merge, which also rewrites staging
/// state, so this guards the journal path end to end rather than C7 alone.
#[test]
fn an_apply_journal_forces_a_full_cycle() {
    let (mut a, mut b) = standard_start();
    idle_until_skipping(&mut b);

    edit_line(&a, "CLAUDE.md", 1, "line 1 from A");
    a.engine.sync_all().unwrap();
    sync_cloud(&[&a, &b]);
    edit_line(&b, "CLAUDE.md", 20, "line 20 from B");
    crash_after_merge(&b);
    let journal = journal_path(&b, SLUG);
    assert!(journal.is_file(), "no journal was written");

    assert_synced(&mut b);
    assert!(
        !b.engine.last_cycle_skipped(SLUG),
        "a cycle skipped over a pending journal"
    );
    assert!(!journal.exists(), "the journal outlived the cycle");
    let t = text(&b, "CLAUDE.md");
    assert!(t.contains("line 1 from A"), "{t}");
    assert!(t.contains("line 20 from B"), "{t}");
}

#[test]
fn a_local_edit_after_a_skipped_cycle_is_published() {
    let (mut a, mut b) = standard_start();
    idle_until_skipping(&mut b);
    let published = bundle_count(&b);

    edit_line(&b, "CLAUDE.md", 20, "line 20 from B");
    assert_synced(&mut b);
    assert!(
        !b.engine.last_cycle_skipped(SLUG),
        "a local edit was skipped"
    );
    assert!(bundle_count(&b) > published, "B published nothing");

    sync_cloud(&[&a, &b]);
    a.engine.sync_all().unwrap();
    assert_eq!(read(&a, "CLAUDE.md"), read(&b, "CLAUDE.md"));
    assert!(text(&a, "CLAUDE.md").contains("line 20 from B"));
}

#[test]
fn lost_own_bundles_are_republished_by_an_idle_device() {
    let (_a, mut b) = standard_start();
    edit_line(&b, "CLAUDE.md", 20, "line 20 from B");
    assert_synced(&mut b);
    assert!(!own_bundles(&b).is_empty(), "B published nothing");
    idle_until_skipping(&mut b);

    // No `sync_cloud` from here on: A's view would copy B's bundles back.
    for p in own_bundles(&b) {
        fs::remove_file(p).unwrap();
    }
    // A suspected wipe: B writes nothing until the grace ends.
    assert_eq!(
        statuses(&mut b),
        vec![(SLUG.to_string(), RootStatus::Pending)]
    );
    assert!(own_bundles(&b).is_empty(), "B republished during the grace");
    backdate_timers(&b);
    assert_synced(&mut b);
    assert!(
        !b.engine.last_cycle_skipped(SLUG),
        "a cycle skipped with this device's bundles gone"
    );
    assert!(
        !own_bundles(&b).is_empty(),
        "B did not republish its bundles"
    );
}

// --- iCloud eviction --------------------------------------------------------

/// macOS "Optimize Mac Storage" swaps a live file for an iCloud placeholder
/// `.<name>.icloud` beside it.
fn evict(dev: &Device, dir: &str, name: &str) {
    fs::remove_file(dev.root.path().join(dir).join(name)).unwrap();
    write(dev, &format!("{dir}/.{name}.icloud"), b"stub");
}

/// iCloud brings an evicted file back and drops its placeholder.
fn materialise(dev: &Device, dir: &str, name: &str, bytes: &[u8]) {
    write(dev, &format!("{dir}/{name}"), bytes);
    fs::remove_file(dev.root.path().join(dir).join(format!(".{name}.icloud"))).unwrap();
}

fn head_blob(dev: &Device, rel: &str) -> Option<String> {
    let o = dev
        .git(SLUG)
        .run(&["show", &format!("refs/heads/main:{rel}")])
        .unwrap();
    o.status
        .success()
        .then(|| String::from_utf8(o.stdout).unwrap())
}

/// An evicted file is not a deletion: A keeps it, publishes nothing, and
/// neither the deletion nor the placeholder ever reaches B.
#[test]
fn an_evicted_file_is_neither_deleted_nor_published() {
    let (mut a, mut b) = standard_start();
    let published = bundle_count(&a);

    evict(&a, "agents", "x.md");
    assert_synced(&mut a);

    assert_eq!(head_blob(&a, "agents/x.md").as_deref(), Some("agent x\n"));
    assert_eq!(head_blob(&a, "agents/.x.md.icloud"), None);
    assert_eq!(bundle_count(&a), published, "A published the eviction");

    sync_cloud(&[&a, &b]);
    assert_synced(&mut b);
    assert_eq!(read(&b, "agents/x.md"), b"agent x\n");
    assert!(!b.root.path().join("agents/.x.md.icloud").exists());
}

/// A peer edit to an evicted file waits: A writes nothing beside the
/// placeholder, and applies the edit once iCloud brings the file back.
#[test]
fn a_peer_edit_waits_for_an_evicted_file() {
    let (mut a, mut b) = standard_start();
    evict(&a, "agents", "x.md");
    assert_synced(&mut a);
    write(&b, "agents/x.md", b"agent x, edited by B\n");
    assert_synced(&mut b);

    sync_cloud(&[&a, &b]);
    a.engine.sync_all().unwrap();
    assert!(!a.root.path().join("agents/x.md").exists());
    assert_eq!(read(&a, "agents/.x.md.icloud"), b"stub");

    materialise(&a, "agents", "x.md", b"agent x\n");
    dance(&mut [&mut a, &mut b]);
    assert_eq!(read(&a, "agents/x.md"), b"agent x, edited by B\n");
    assert_dir_eq(a.root.path(), b.root.path());
    assert_synced(&mut a);
    assert_synced(&mut b);
}

/// A peer delete of an evicted file waits too: acknowledging it while the
/// file is away would bring it back as a re-add once iCloud restores it.
#[test]
fn a_peer_delete_waits_for_an_evicted_file() {
    let (mut a, mut b) = standard_start();
    evict(&a, "agents", "x.md");
    assert_synced(&mut a);
    fs::remove_file(b.root.path().join("agents/x.md")).unwrap();
    assert_synced(&mut b);

    sync_cloud(&[&a, &b]);
    a.engine.sync_all().unwrap();
    assert_eq!(read(&a, "agents/.x.md.icloud"), b"stub");

    materialise(&a, "agents", "x.md", b"agent x\n");
    dance(&mut [&mut a, &mut b]);
    assert!(!a.root.path().join("agents/x.md").exists());
    assert!(!b.root.path().join("agents/x.md").exists());
    assert_dir_eq(a.root.path(), b.root.path());
    assert_synced(&mut a);
    assert_synced(&mut b);
}

/// A placeholder iCloud never resolves (left by an older Dotlore that
/// published it as a plain file, or iCloud offline) stalls the apply of a
/// peer's add, edit or delete. The status names the file and the way out,
/// and deleting the leftover lets the next sync apply the peer's change.
#[test]
fn a_placeholder_that_never_resolves_is_named_and_clears_once_removed() {
    for (name, bytes) in [
        ("new.md", Some(b"new from A\n".as_slice())),
        ("x.md", Some(b"agent x, edited by A\n".as_slice())),
        ("x.md", None),
    ] {
        let (mut a, mut b) = standard_start();
        let rel = format!("agents/{name}");
        let stub = format!("agents/.{name}.icloud");
        let _ = fs::remove_file(b.root.path().join(&rel));
        write(&b, &stub, b"stub");
        b.engine.sync_all().unwrap();
        match bytes {
            Some(bytes) => write(&a, &rel, bytes),
            None => fs::remove_file(a.root.path().join(&rel)).unwrap(),
        }
        assert_synced(&mut a);
        sync_cloud(&[&a, &b]);

        // The fresh apply, then the resumed journal: both name the file.
        for _ in 0..2 {
            match statuses(&mut b).as_slice() {
                [(_, RootStatus::Error(m))] => {
                    assert!(m.contains(&rel) && m.contains(&stub), "{rel}: {m}")
                }
                other => panic!("{rel}: status does not name the file: {other:?}"),
            }
        }
        assert!(!b.root.path().join(&rel).exists());

        fs::remove_file(b.root.path().join(&stub)).unwrap();
        dance(&mut [&mut a, &mut b]);
        match bytes {
            Some(bytes) => assert_eq!(read(&b, &rel), bytes, "{rel}"),
            None => assert!(!b.root.path().join(&rel).exists()),
        }
        assert_dir_eq(a.root.path(), b.root.path());
        assert_synced(&mut a);
        assert_synced(&mut b);
    }
}

// --- epochs: a wipe that sticks ---------------------------------------------
//
// After a wipe every cloud file lives under `<provider>/dotlore/e-<id>/`,
// beside `e-<id>/epoch.json`. `sync_cloud` only ever adds files, so it cannot
// show another device a wipe: [`mirror_cloud_with`] replaces one device's view
// with another's, deletions included, and lets a test hold back or stub
// chosen paths, as a provider that delivers a folder file by file does.

/// What one device's view shows of a path in the other's, mid-propagation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Lag {
    /// Up to date: present when the source has it, gone when it does not.
    Now,
    /// Not propagated yet: whatever the view had there stays, nothing new
    /// arrives. Holds a new file back or keeps a deleted one stale.
    Hold,
    /// Arrived as an iCloud placeholder `.<name>.icloud` only.
    Stub,
}

/// Replace `to`'s cloud view with `from`'s, deletions included.
fn mirror_cloud(from: &Device, to: &Device) {
    mirror_cloud_with(from, to, |_| Lag::Now);
}

/// [`mirror_cloud`], with `lag` deciding per relative path (a placeholder
/// in `to` is asked about the file it stands for). Directories a deletion
/// emptied are removed too: an `e-*` directory without `epoch.json` means
/// "epoch change in flight", so a leftover empty one would change the test.
fn mirror_cloud_with(from: &Device, to: &Device, lag: impl Fn(&Path) -> Lag) {
    let (src, dst) = (from.cloud_dir(), to.cloud_dir());
    let mut want = BTreeSet::new();
    for rel in cloud_files(&src) {
        match lag(&rel) {
            Lag::Now => {
                want.insert(rel);
            }
            Lag::Stub => {
                want.insert(stub_of(&rel));
            }
            Lag::Hold => {}
        }
    }
    for rel in all_files(&dst) {
        if !want.contains(&rel) && lag(&plain_of(&rel)) != Lag::Hold {
            fs::remove_file(dst.join(&rel)).unwrap();
        }
    }
    for rel in &want {
        let out = dst.join(rel);
        if out.exists() {
            continue;
        }
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        if rel
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with(".icloud")
        {
            fs::write(&out, b"stub").unwrap();
        } else {
            fs::copy(src.join(rel), &out).unwrap();
        }
    }
    prune_empty(&dst);
}

/// Copy every file under `from`'s `<under>/` that `to` lacks: one device's
/// own writes reaching the shared cloud, without its stale leftovers.
fn push_new(from: &Device, to: &Device, under: &str) {
    for rel in cloud_files(&from.cloud_dir().join(under)) {
        let dst = to.cloud_dir().join(under).join(&rel);
        if dst.exists() {
            continue;
        }
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::copy(from.cloud_dir().join(under).join(&rel), &dst).unwrap();
    }
}

fn stub_of(rel: &Path) -> PathBuf {
    let name = rel.file_name().unwrap().to_string_lossy();
    rel.with_file_name(format!(".{name}.icloud"))
}

fn plain_of(rel: &Path) -> PathBuf {
    let name = rel.file_name().unwrap().to_string_lossy();
    match name
        .strip_prefix('.')
        .and_then(|n| n.strip_suffix(".icloud"))
    {
        Some(inner) => rel.with_file_name(inner),
        None => rel.to_path_buf(),
    }
}

/// Every regular file under `base`, dot names (placeholders) included.
fn all_files(base: &Path) -> Vec<PathBuf> {
    cloud_tree_of(base)
        .into_iter()
        .filter_map(|(rel, bytes)| bytes.map(|_| rel))
        .collect()
}

/// Remove every empty directory below `dir`, deepest first; `dir` stays.
fn prune_empty(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if fs::symlink_metadata(&p).unwrap().is_dir() {
            prune_empty(&p);
            if fs::read_dir(&p).unwrap().next().is_none() {
                fs::remove_dir(&p).unwrap();
            }
        }
    }
}

/// Every file (`Some(bytes)`) and directory (`None`) under `base`. Two equal
/// snapshots of a provider folder mean nothing was written into it.
fn cloud_tree_of(base: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn go(dir: &Path, prefix: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let rel = prefix.join(e.file_name());
            let p = e.path();
            if fs::symlink_metadata(&p).unwrap().is_dir() {
                out.insert(rel.clone(), None);
                go(&p, &rel, out);
            } else {
                out.insert(rel, Some(fs::read(&p).unwrap()));
            }
        }
    }
    let mut out = BTreeMap::new();
    go(base, Path::new(""), &mut out);
    out
}

/// The whole provider folder of one device, not only `dotlore/`.
fn cloud_tree(dev: &Device) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    cloud_tree_of(dev.provider.path())
}

/// The legacy layout of a view: everything outside the `e-*` directories.
fn legacy_tree(dev: &Device) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    cloud_tree_of(&dev.cloud_dir())
        .into_iter()
        .filter(|(rel, _)| !is_epoch_path(rel))
        .collect()
}

/// `e-` followed by 16 lowercase alphanumerics.
fn is_epoch_name(name: &str) -> bool {
    name.strip_prefix("e-").is_some_and(|id| {
        id.len() == 16
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
    })
}

fn is_epoch_path(rel: &Path) -> bool {
    rel.components()
        .next()
        .is_some_and(|c| is_epoch_name(&c.as_os_str().to_string_lossy()))
}

/// Top-level entry names of a view, sorted.
fn top_level(dev: &Device) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dev.cloud_dir())
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n != ".DS_Store")
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn epoch_dirs(dev: &Device) -> Vec<String> {
    top_level(dev)
        .into_iter()
        .filter(|n| is_epoch_name(n) && dev.cloud_dir().join(n).is_dir())
        .collect()
}

/// The single epoch directory of a view.
fn the_epoch(dev: &Device) -> String {
    match epoch_dirs(dev).as_slice() {
        [e] => e.clone(),
        _ => panic!(
            "expected exactly one e-<16 alnum> directory in {}'s view, found {:?}",
            dev.id8(),
            top_level(dev)
        ),
    }
}

fn epoch_json(dev: &Device, epoch: &str) -> Value {
    let p = dev.cloud_dir().join(epoch).join("epoch.json");
    let bytes = fs::read(&p).unwrap_or_else(|e| panic!("reading {}: {e}", p.display()));
    serde_json::from_slice(&bytes).unwrap()
}

fn cfg_json(dev: &Device) -> Value {
    serde_json::from_slice(&fs::read(dev.home.path().join("config.json")).unwrap()).unwrap()
}

fn write_cfg_json(dev: &Device, v: &Value) {
    fs::write(
        dev.home.path().join("config.json"),
        serde_json::to_vec_pretty(v).unwrap(),
    )
    .unwrap();
}

/// The key the epoch state is stored under: the provider key of the *top*
/// `<provider>/dotlore`, never of an epoch directory.
fn top_key(dev: &Device) -> String {
    provider_key(&Cloud::new_open(
        dev.provider.path().canonicalize().unwrap().join("dotlore"),
    ))
}

/// The epoch id this device joined for its provider folder, from its config.
fn joined_id(dev: &Device) -> Option<String> {
    cfg_json(dev)["joined_epoch"][top_key(dev)]["id"]
        .as_str()
        .map(String::from)
}

fn rejoin_cleared(dev: &Device) -> bool {
    match &cfg_json(dev)["rejoin_pending"] {
        Value::Null => true,
        Value::Object(m) => m.is_empty(),
        _ => false,
    }
}

/// Backdate every persisted epoch timer to the Unix epoch's first second, so
/// any grace or in-flight wait it holds has run out. Fails if none was
/// persisted: then there is nothing a restart could have resumed either.
fn backdate_timers(dev: &Device) {
    fn zero(v: &mut Value) -> usize {
        match v {
            Value::Number(_) => {
                *v = json!(1);
                1
            }
            Value::Array(a) => a.iter_mut().map(zero).sum(),
            Value::Object(m) => m.values_mut().map(zero).sum(),
            _ => 0,
        }
    }
    let mut cfg = cfg_json(dev);
    let n = zero(&mut cfg["epoch_timers"]);
    assert!(n > 0, "{} persisted no epoch timer: {cfg:#}", dev.id8());
    write_cfg_json(dev, &cfg);
}

/// Every non-root commit in a device's staging for `slug`. Root commits are
/// left out: a re-seed could mint an identical one.
fn history(dev: &Device, slug: &str) -> Vec<String> {
    dev.git(slug)
        .ok(&["rev-list", "--all", "--min-parents=1"])
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

/// No commit of `pre` is in `dev`'s staging for `slug`. A device that
/// consumed everything under the epoch directory holds every commit
/// published there, so this proves none of them was pre-wipe history.
fn assert_no_pre_wipe(dev: &Device, slug: &str, pre: &[String]) {
    for c in pre {
        assert!(
            !has_commit(dev, slug, c),
            "pre-wipe commit {c} reached {}'s post-wipe staging for {slug}",
            dev.id8()
        );
    }
}

fn has_commit(dev: &Device, slug: &str, sha: &str) -> bool {
    dev.git(slug)
        .run(&["cat-file", "-e", &format!("{sha}^{{commit}}")])
        .is_ok_and(|o| o.status.success())
}

fn root_commits(dev: &Device, slug: &str) -> Vec<String> {
    dev.git(slug)
        .ok(&["rev-list", "--max-parents=0", "refs/heads/main"])
        .unwrap()
        .lines()
        .map(String::from)
        .collect()
}

fn assert_all(dev: &mut Device, want: &RootStatus, ctx: &str) {
    let st = statuses(dev);
    assert!(!st.is_empty(), "{ctx}: no roots");
    assert!(st.iter().all(|(_, s)| s == want), "{ctx}: {st:?}");
}

/// `standard_start`, then A wipes and B joins the new epoch; both end up
/// publishing into it. Returns the epoch directory name.
fn joined_pair() -> (Device, Device, String) {
    let (mut a, mut b) = standard_start();
    a.engine.wipe_cloud_data().unwrap();
    let e = the_epoch(&a);
    mirror_cloud(&a, &b);
    // Both views hold only `e-<id>/` from here on, so copying is enough.
    dance(&mut [&mut a, &mut b]);
    edit_line(&b, "CLAUDE.md", 20, "line 20 from B");
    dance(&mut [&mut a, &mut b]);
    let own = b
        .cloud_dir()
        .join(&e)
        .join(SLUG)
        .join("devices")
        .join(b.id());
    assert!(
        cloud_files(&own)
            .iter()
            .any(|p| p.extension().is_some_and(|x| x == "bundle")),
        "B published nothing into {e}"
    );
    let id = &e["e-".len()..];
    assert_eq!(joined_id(&a).as_deref(), Some(id), "A did not join {e}");
    assert_eq!(joined_id(&b).as_deref(), Some(id), "B did not join {e}");
    (a, b, e)
}

/// B's own bundles vanish between the pass's epoch check and the root's
/// cycle (a provider deleting file by file while the daemon walks roots):
/// the cycle itself must refuse, not republish the whole history.
#[test]
fn epoch_own_bundles_vanishing_mid_pass_write_nothing() {
    let (_a, mut b) = non_overlapping();
    assert!(!own_bundles(&b).is_empty(), "B published nothing");

    b.engine.ensure_epoch().unwrap();
    let slug_dir = b.cloud_dir().join(SLUG);
    fs::remove_dir_all(slug_dir.join("devices").join(b.id())).unwrap();
    fs::remove_file(slug_dir.join("manifest.json")).unwrap();
    edit_line(&b, "CLAUDE.md", 25, "line 25 from B");

    let before = cloud_tree(&b);
    assert_eq!(b.engine.sync_root(SLUG).unwrap(), RootStatus::Pending);
    assert_eq!(
        cloud_tree(&b),
        before,
        "B wrote a manifest, device name or bundle while its own data was vanishing"
    );
}

/// The bug: a Mac whose staging repo survived the other's wipe skipped the
/// restarted bundles and republished its whole pre-wipe history.
#[test]
fn epoch_a_wipe_is_not_undone_by_the_other() {
    let (mut a, mut b) = non_overlapping();
    assert!(!own_bundles(&b).is_empty(), "B published nothing");
    let pre = history(&b, SLUG);
    assert!(!pre.is_empty());
    let b_live = collect(b.root.path());

    let report = a.engine.wipe_cloud_data().unwrap();
    assert_eq!(report.readded, vec![SLUG.to_string()]);
    let e = the_epoch(&a);
    let epoch = epoch_json(&a, &e);
    assert_eq!(epoch["id"], json!(&e["e-".len()..]));
    assert_eq!(epoch["format"], json!(1));
    assert_eq!(epoch["slugs"], json!([SLUG]));
    assert_eq!(
        top_level(&a),
        vec![e.clone()],
        "the wipe left a legacy entry"
    );
    let a_head = head(&a, SLUG);

    // B sees the new epoch next to every pre-wipe legacy file (its own and
    // A's bundles): the legacy deletion has not reached it.
    let stale = |rel: &Path| {
        if is_epoch_path(rel) {
            Lag::Now
        } else {
            Lag::Hold
        }
    };
    mirror_cloud_with(&a, &b, stale);
    assert!(
        !own_bundles(&b).is_empty(),
        "the stale legacy view is missing"
    );
    let legacy = legacy_tree(&b);
    for _ in 0..3 {
        b.engine.sync_all().unwrap();
        push_new(&b, &a, &e);
        a.engine.sync_all().unwrap();
        mirror_cloud_with(&a, &b, stale);
    }
    assert_synced(&mut a);
    assert_synced(&mut b);

    assert_eq!(legacy_tree(&b), legacy, "B wrote into the legacy layout");
    assert_no_pre_wipe(&a, SLUG, &pre);
    assert_no_pre_wipe(&b, SLUG, &pre);
    assert_eq!(collect(b.root.path()), b_live, "B's live files changed");
    assert!(
        b.git(SLUG).is_ancestor(&a_head, "refs/heads/main"),
        "B does not carry A's post-wipe head"
    );
    no_markers(b.root.path());

    // Variant: a second wipe reaches B file by file, B's own bundles first,
    // while the epoch.json of the epoch B joined is still there and the new
    // epoch is not.
    edit_line(&b, "CLAUDE.md", 25, "line 25 from B");
    assert_synced(&mut b);
    push_new(&b, &a, &e);
    assert_synced(&mut a);
    let own = format!("{e}/{SLUG}/devices/{}", b.id());
    assert!(
        cloud_files(&b.cloud_dir().join(&own))
            .iter()
            .any(|p| p.extension().is_some_and(|x| x == "bundle")),
        "B published nothing into {e}"
    );
    a.engine.wipe_cloud_data().unwrap();
    let e2 = the_epoch(&a);
    assert_ne!(e2, e, "a second wipe reused the epoch");
    mirror_cloud_with(&a, &b, |rel| {
        let own_bundle = rel.starts_with(&own) && rel.extension().is_some_and(|x| x == "bundle");
        if own_bundle {
            Lag::Now
        } else {
            Lag::Hold
        }
    });
    assert!(b.cloud_dir().join(&e).join("epoch.json").is_file());
    let before = cloud_tree(&b);
    assert_all(
        &mut b,
        &RootStatus::Pending,
        "own bundles gone, epoch.json still there",
    );
    assert_eq!(cloud_tree(&b), before, "B republished during a wipe");
}

/// The wipe reaches B before the new epoch's `epoch.json` does.
#[test]
fn epoch_a_late_epoch_file_writes_nothing() {
    let (mut a, mut b) = non_overlapping();
    let b_head = head(&b, SLUG);
    a.engine.wipe_cloud_data().unwrap();
    let e = the_epoch(&a);
    let a_head = head(&a, SLUG);

    // (a) Everything is gone and no `e-*` directory has arrived yet.
    mirror_cloud_with(&a, &b, |rel| {
        if is_epoch_path(rel) {
            Lag::Hold
        } else {
            Lag::Now
        }
    });
    assert!(own_bundles(&b).is_empty());
    let before = cloud_tree(&b);
    assert_all(&mut b, &RootStatus::Pending, "(a) bundles gone, no epoch");
    assert_eq!(cloud_tree(&b), before, "(a) B wrote during the grace");
    assert!(!b.cloud_dir().join(SLUG).join("manifest.json").exists());

    // (b) The epoch directory arrived, its epoch.json only as a placeholder.
    mirror_cloud_with(&a, &b, |rel| {
        if rel.file_name().is_some_and(|n| n == "epoch.json") {
            Lag::Stub
        } else {
            Lag::Now
        }
    });
    assert!(b.cloud_dir().join(&e).join(".epoch.json.icloud").is_file());
    let before = cloud_tree(&b);
    assert_all(&mut b, &RootStatus::Pending, "(b) epoch.json is a stub");
    assert_eq!(cloud_tree(&b), before, "(b) B wrote during an epoch change");
    assert_eq!(
        head_opt(&b, SLUG),
        Some(b_head.clone()),
        "(b) B fetched or rejoined before epoch.json was readable"
    );
    assert!(
        !has_commit(&b, SLUG, &a_head),
        "(b) B fetched from an epoch it could not read yet"
    );

    // (c) Readable: B rejoins and drops its pre-wipe history.
    mirror_cloud(&a, &b);
    for _ in 0..3 {
        b.engine.sync_all().unwrap();
        push_new(&b, &a, &e);
        a.engine.sync_all().unwrap();
        mirror_cloud(&a, &b);
    }
    assert_synced(&mut b);
    assert!(
        b.git(SLUG).is_ancestor(&head(&a, SLUG), "refs/heads/main"),
        "(c) B does not carry A's post-wipe head"
    );
    assert!(
        !b.git(SLUG).is_ancestor(&b_head, "refs/heads/main"),
        "(c) B kept its pre-wipe history"
    );
    assert_eq!(top_level(&b), vec![e], "(c) B wrote outside the epoch");
    assert_dir_eq(a.root.path(), b.root.path());
    // The pre-wipe staging repo was moved aside, never deleted: it may
    // hold commits B never published.
    let kept = fs::read_dir(b.home.path().join("recovery"))
        .map(|rd| rd.flatten().map(|e| e.path()).collect::<Vec<_>>())
        .unwrap_or_default();
    assert!(
        kept.iter().any(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(&format!("{SLUG}-")))
                && Git::new(p.clone(), "b", &b.id())
                    .run(&["cat-file", "-e", &format!("{b_head}^{{commit}}")])
                    .is_ok_and(|o| o.status.success())
        }),
        "(c) the rejoin deleted B's pre-wipe staging repo: {kept:?}"
    );
}

/// A cloud writer plants an `epoch.json` dated far in the future, which
/// would outrank every real wipe for good. No Mac joins it or drops its
/// staging repo, and a later real wipe is still joined.
#[test]
fn epoch_a_future_epoch_is_never_joined() {
    const BOGUS: &str = "e-zzzzzzzzzzzzzzzz";
    let (mut a, mut b) = non_overlapping();
    let b_head = head(&b, SLUG);
    for dev in [&a, &b] {
        let dir = dev.cloud_dir().join(BOGUS);
        fs::create_dir_all(&dir).unwrap();
        let planted = json!({
            "id": &BOGUS["e-".len()..],
            "format": 1,
            "created_at": u64::MAX,
            "created_by": "f".repeat(32),
            "recipient": null,
            "slugs": [],
        });
        fs::write(
            dir.join("epoch.json"),
            serde_json::to_vec(&planted).unwrap(),
        )
        .unwrap();
    }
    for dev in [&mut a, &mut b] {
        dev.engine.sync_all().unwrap();
        assert!(
            rejoin_cleared(dev),
            "{} recorded a rejoin onto {BOGUS}",
            dev.id8()
        );
        assert_eq!(joined_id(dev), None, "{} joined {BOGUS}", dev.id8());
    }
    assert_eq!(head(&b, SLUG), b_head, "B's staging repo was replaced");
    // Like an unreadable epoch.json, it holds writes for one grace only.
    backdate_timers(&b);
    assert_synced(&mut b);

    // A real wipe is dated now, not after the plant, and B joins it with
    // the plant still in its view.
    a.engine.wipe_cloud_data().unwrap();
    let e = the_epoch(&a);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let created = epoch_json(&a, &e)["created_at"].as_u64().unwrap();
    assert!(
        created <= now + dotlore::config::EPOCH_GRACE_SECS + 1,
        "the wipe was dated {created}, after the plant"
    );
    let keep = |rel: &Path| {
        if rel.starts_with(BOGUS) {
            Lag::Hold
        } else {
            Lag::Now
        }
    };
    mirror_cloud_with(&a, &b, keep);
    assert!(b.cloud_dir().join(BOGUS).join("epoch.json").is_file());
    for _ in 0..3 {
        b.engine.sync_all().unwrap();
        push_new(&b, &a, &e);
        a.engine.sync_all().unwrap();
        mirror_cloud_with(&a, &b, keep);
    }
    assert!(rejoin_cleared(&b), "B's rejoin never completed");
    assert_eq!(joined_id(&b).as_deref(), Some(&e["e-".len()..]));
    assert!(
        b.git(SLUG).is_ancestor(&head(&a, SLUG), "refs/heads/main"),
        "B does not carry A's post-wipe head"
    );
}

/// The wiping Mac's clock runs an hour fast, so its epoch is dated an hour
/// ahead of B's clock: an honest skew, well within a day. B joins it at
/// once, with its pre-wipe legacy view still in place, and writes nothing
/// into the legacy layout.
#[test]
fn epoch_a_wipe_from_a_fast_clock_is_joined_at_once() {
    let (mut a, mut b) = non_overlapping();
    a.engine.wipe_cloud_data().unwrap();
    let e = the_epoch(&a);
    // A's clock: its epoch.json and its joined record both carry the date.
    let ahead = epoch_json(&a, &e)["created_at"].as_u64().unwrap() + 3600;
    let mut fast = epoch_json(&a, &e);
    fast["created_at"] = json!(ahead);
    let path = a.cloud_dir().join(&e).join("epoch.json");
    fs::remove_file(&path).unwrap();
    fs::write(&path, serde_json::to_vec(&fast).unwrap()).unwrap();
    let mut cfg = cfg_json(&a);
    cfg["joined_epoch"][top_key(&a)]["created_at"] = json!(ahead);
    write_cfg_json(&a, &cfg);

    let stale = |rel: &Path| {
        if is_epoch_path(rel) {
            Lag::Now
        } else {
            Lag::Hold
        }
    };
    mirror_cloud_with(&a, &b, stale);
    let legacy = legacy_tree(&b);
    for _ in 0..3 {
        b.engine.sync_all().unwrap();
        push_new(&b, &a, &e);
        a.engine.sync_all().unwrap();
        mirror_cloud_with(&a, &b, stale);
    }
    assert!(rejoin_cleared(&b), "B's rejoin never completed");
    assert_eq!(joined_id(&b).as_deref(), Some(&e["e-".len()..]));
    assert_synced(&mut b);
    assert_eq!(legacy_tree(&b), legacy, "B wrote into the legacy layout");
    assert!(
        b.git(SLUG).is_ancestor(&head(&a, SLUG), "refs/heads/main"),
        "B does not carry A's post-wipe head"
    );
}

/// A cloud writer rewrites the joined epoch's own `epoch.json` with a
/// future `created_at`: the same epoch is not "newer", so B neither
/// rejoins it nor takes the forged date into its config.
#[test]
fn epoch_a_rewritten_joined_epoch_is_not_rejoined() {
    let (_a, mut b, e) = joined_pair();
    let b_head = head(&b, SLUG);
    let joined = cfg_json(&b)["joined_epoch"][top_key(&b)].clone();
    let mut forged = epoch_json(&b, &e);
    forged["created_at"] = json!(u64::MAX);
    let path = b.cloud_dir().join(&e).join("epoch.json");
    fs::remove_file(&path).unwrap();
    fs::write(&path, serde_json::to_vec(&forged).unwrap()).unwrap();

    assert_all(
        &mut b,
        &RootStatus::Synced,
        "the joined epoch was rewritten",
    );
    assert!(rejoin_cleared(&b), "B recorded a rejoin onto its own epoch");
    assert_eq!(cfg_json(&b)["joined_epoch"][top_key(&b)], joined);
    assert_eq!(head(&b, SLUG), b_head, "B's staging repo was replaced");
}

/// Rejoin waits for a project the wiping Mac listed, seeds one it did not,
/// and is not held up by a root whose folder is gone.
#[test]
fn epoch_rejoin_waits_for_listed_slugs_and_seeds_the_rest() {
    const Q: &str = "proj-q";
    const R: &str = "proj-r";
    let (mut a, mut b) = standard_start();
    let (q, r) = (TempDir::new().unwrap(), TempDir::new().unwrap());
    fs::write(q.path().join("CLAUDE.md"), b"only B tracks Q\n").unwrap();
    fs::write(r.path().join("CLAUDE.md"), b"only B tracks R\n").unwrap();
    b.engine.add_root(q.path(), Some(Q)).unwrap();
    b.engine.add_root(r.path(), Some(R)).unwrap();
    edit_line(&b, "CLAUDE.md", 20, "line 20 from B");
    fs::write(q.path().join("CLAUDE.md"), b"only B tracks Q, edited\n").unwrap();
    dance(&mut [&mut a, &mut b]);
    let (pre_p, pre_q) = (history(&b, SLUG), history(&b, Q));
    assert!(
        !pre_p.is_empty() && !pre_q.is_empty(),
        "nothing pre-wipe to guard"
    );
    let q_live = collect(q.path());

    fs::remove_dir_all(r.path()).unwrap();
    a.engine.wipe_cloud_data().unwrap();
    let e = the_epoch(&a);
    assert_eq!(epoch_json(&a, &e)["slugs"], json!([SLUG]));
    let a_roots = root_commits(&a, SLUG);

    // P's data has not arrived yet: B must wait for it, not seed P.
    let p_dir = format!("{e}/{SLUG}");
    mirror_cloud_with(&a, &b, |rel| {
        if rel.starts_with(&p_dir) {
            Lag::Hold
        } else {
            Lag::Now
        }
    });
    let st: BTreeMap<String, RootStatus> = statuses(&mut b).into_iter().collect();
    assert_eq!(st[SLUG], RootStatus::Pending, "{st:?}");
    assert_eq!(
        head_opt(&b, SLUG),
        None,
        "B seeded P before its data arrived"
    );
    assert!(
        !b.cloud_dir().join(&p_dir).exists(),
        "B published P before its data arrived"
    );

    // P arrives.
    push_new(&b, &a, &e);
    mirror_cloud(&a, &b);
    for _ in 0..3 {
        b.engine.sync_all().unwrap();
        push_new(&b, &a, &e);
        a.engine.sync_all().unwrap();
        mirror_cloud(&a, &b);
    }
    let st: BTreeMap<String, RootStatus> = statuses(&mut b).into_iter().collect();
    assert_eq!(st[SLUG], RootStatus::Synced, "{st:?}");
    assert_eq!(st[Q], RootStatus::Synced, "{st:?}");
    assert!(matches!(st[R], RootStatus::Error(_)), "{st:?}");
    assert!(rejoin_cleared(&b), "the rejoin never completed");
    assert_eq!(b.engine.cfg.roots.len(), 3, "a root lost its registration");

    // P was linked onto A's post-wipe history, never seeded beside it.
    assert_eq!(
        root_commits(&b, SLUG),
        a_roots,
        "B seeded P beside A's history"
    );
    assert_eq!(
        root_commits(&a, SLUG),
        a_roots,
        "A merged a second root into P"
    );
    assert_no_pre_wipe(&a, SLUG, &pre_p);
    assert_no_pre_wipe(&b, SLUG, &pre_p);
    // Q was seeded from live into the new epoch.
    assert!(b
        .cloud_dir()
        .join(&e)
        .join(Q)
        .join("manifest.json")
        .is_file());
    assert_no_pre_wipe(&b, Q, &pre_q);
    assert_eq!(collect(q.path()), q_live);
    for root in [a.root.path(), b.root.path(), q.path()] {
        no_markers(root);
    }
    assert_dir_eq(a.root.path(), b.root.path());
}

/// A project only B tracks keeps B's hand-added entries, holes and own
/// ignore list when B rejoins another Mac's wipe and seeds it again.
#[test]
fn epoch_rejoin_seeds_a_peer_only_root_from_its_own_lists() {
    const Q: &str = "proj-q";
    let (mut a, mut b) = standard_start();
    let q = TempDir::new().unwrap();
    for (rel, body) in [
        ("CLAUDE.md", "q\n"),
        ("notes.txt", "notes\n"),
        ("docs/a.md", "a\n"),
        ("docs/drafts/b.md", "b\n"),
    ] {
        let p = q.path().join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }
    b.engine.add_root(q.path(), Some(Q)).unwrap();
    b.engine
        .track_entry(Q, Path::new("notes.txt"), None)
        .unwrap();
    b.engine.untrack_entry(Q, Path::new("docs/drafts")).unwrap();
    b.engine.set_project_ignore(Q, "*.tmp\n".into()).unwrap();
    dance(&mut [&mut a, &mut b]);
    let before = project::read(&b.staging(Q)).unwrap();
    assert!(before.entries.contains_key("notes.txt"));

    a.engine.wipe_cloud_data().unwrap();
    mirror_cloud(&a, &b);
    b.engine.sync_all().unwrap();
    assert!(rejoin_cleared(&b), "the rejoin never completed");
    assert_eq!(project::read(&b.staging(Q)).unwrap(), before);
    assert_eq!(b.engine.project_ignore(Q).unwrap(), "*.tmp\n");
}

/// A rejoin left waiting for a listed project (the Mac quit or slept long
/// ago), then a second wipe: the epoch being rejoined is gone and the new
/// one's `epoch.json` is still a placeholder. B must not recreate the dead
/// epoch or seed into it, and once the new epoch reads it rejoins that one.
#[test]
fn epoch_a_vanished_rejoin_target_writes_nothing() {
    let (mut a, mut b) = non_overlapping();
    a.engine.wipe_cloud_data().unwrap();
    let e1 = the_epoch(&a);
    let p_dir = format!("{e1}/{SLUG}");
    mirror_cloud_with(&a, &b, |rel| {
        if rel.starts_with(&p_dir) {
            Lag::Hold
        } else {
            Lag::Now
        }
    });
    assert_all(&mut b, &RootStatus::Pending, "waiting for the listed slug");
    assert!(!rejoin_cleared(&b), "the rejoin finished without P");
    assert_eq!(joined_id(&b).as_deref(), Some(&e1["e-".len()..]));
    let mut cfg = cfg_json(&b);
    cfg["rejoin_pending"][top_key(&b)]["first_read_at"] = json!(1);
    write_cfg_json(&b, &cfg);

    a.engine.wipe_cloud_data().unwrap();
    let e2 = the_epoch(&a);
    assert_ne!(e2, e1, "a second wipe reused the epoch");
    mirror_cloud_with(&a, &b, |rel| {
        if !rel.starts_with(&e2) {
            Lag::Now
        } else if rel.file_name().is_some_and(|n| n == "epoch.json") {
            Lag::Stub
        } else {
            Lag::Hold
        }
    });
    assert!(b.cloud_dir().join(&e2).join(".epoch.json.icloud").is_file());
    assert!(!b.cloud_dir().join(&e1).exists());
    let before = cloud_tree(&b);
    assert_all(&mut b, &RootStatus::Pending, "rejoin target gone");
    assert_eq!(
        cloud_tree(&b),
        before,
        "B wrote while its rejoin target was gone"
    );

    mirror_cloud(&a, &b);
    for _ in 0..3 {
        b.engine.sync_all().unwrap();
        push_new(&b, &a, &e2);
        a.engine.sync_all().unwrap();
        mirror_cloud(&a, &b);
    }
    assert_synced(&mut b);
    assert!(
        rejoin_cleared(&b),
        "the rejoin to the new epoch never completed"
    );
    assert_eq!(joined_id(&b).as_deref(), Some(&e2["e-".len()..]));
    assert!(b.git(SLUG).is_ancestor(&head(&a, SLUG), "refs/heads/main"));
    assert_eq!(top_level(&b), vec![e2]);
}

/// A rejoin interrupted right after it was recorded: the pre-wipe staging
/// repo is still there, and the first thing the restarted app runs is a UI
/// entry point. Nothing pre-wipe may be published, and the rejoin finishes.
#[test]
fn epoch_a_crashed_rejoin_finishes_before_anything_is_published() {
    let (mut a, mut b) = non_overlapping();
    let pre = history(&b, SLUG);
    a.engine.wipe_cloud_data().unwrap();
    let e = the_epoch(&a);
    mirror_cloud(&a, &b);

    let epoch = epoch_json(&a, &e);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut cfg = cfg_json(&b);
    cfg["rejoin_pending"] = json!({
        top_key(&b): {
            "epoch": {
                "id": epoch["id"],
                "format": epoch["format"],
                "created_at": epoch["created_at"],
                "created_by": epoch["created_by"],
                "recipient": epoch["recipient"],
            },
            "roots_left": [SLUG],
            "first_read_at": now,
        }
    });
    write_cfg_json(&b, &cfg);
    assert!(
        b.staging(SLUG).is_dir(),
        "the pre-wipe staging repo is gone"
    );
    let home = b.home.path().to_path_buf();
    b.engine = Engine::new(&home, &home, Config::load(&home).unwrap()).unwrap();

    let before = cloud_tree(&b);
    let _ = b.engine.recover_root(SLUG);
    assert_eq!(
        cloud_tree(&b),
        before,
        "a UI entry point published before the pending rejoin finished"
    );

    for _ in 0..3 {
        b.engine.sync_all().unwrap();
        push_new(&b, &a, &e);
        a.engine.sync_all().unwrap();
        mirror_cloud(&a, &b);
    }
    assert_synced(&mut b);
    assert!(rejoin_cleared(&b), "the pending rejoin never completed");
    assert_eq!(joined_id(&b).as_deref(), Some(&e["e-".len()..]));
    assert_no_pre_wipe(&a, SLUG, &pre);
    assert_no_pre_wipe(&b, SLUG, &pre);
    assert!(b.git(SLUG).is_ancestor(&head(&a, SLUG), "refs/heads/main"));
    assert_eq!(top_level(&b), vec![e]);
}

/// The whole cloud folder vanishes with nothing newer in sight: after the
/// grace, the joined epoch is recreated with its original identity, so it
/// can never outrank a newer one, and both Macs keep syncing in it.
#[test]
fn epoch_recovery_recreates_the_joined_epoch_after_the_grace() {
    let (mut a, mut b, e) = joined_pair();
    let original = epoch_json(&a, &e);

    for dev in [&a, &b] {
        for entry in fs::read_dir(dev.cloud_dir()).unwrap().flatten() {
            fs::remove_dir_all(entry.path()).unwrap();
        }
    }
    for dev in [&mut a, &mut b] {
        let before = cloud_tree(dev);
        assert_all(dev, &RootStatus::Pending, "cloud emptied, grace running");
        assert_eq!(cloud_tree(dev), before, "a write during the grace");
        backdate_timers(dev);
    }

    assert_all(&mut b, &RootStatus::Synced, "B after the grace");
    let again = epoch_json(&b, &e);
    for field in ["id", "format", "created_at", "created_by", "recipient"] {
        assert_eq!(
            again[field], original[field],
            "recreated epoch.json {field}"
        );
    }
    assert!(
        !cloud_files(&b.cloud_dir().join(&e).join(SLUG)).is_empty(),
        "B did not republish"
    );

    // A follows in the same epoch: no rejoin, no new epoch directory.
    mirror_cloud(&b, &a);
    assert_all(&mut a, &RootStatus::Synced, "A after the grace");
    edit_line(&b, "CLAUDE.md", 30, "line 30 from B");
    dance(&mut [&mut a, &mut b]);
    assert!(text(&a, "CLAUDE.md").contains("line 30 from B"));
    assert_dir_eq(a.root.path(), b.root.path());
    let id = &e["e-".len()..];
    for dev in [&a, &b] {
        assert_eq!(epoch_dirs(dev), vec![e.clone()], "{}", dev.id8());
        assert_eq!(joined_id(dev).as_deref(), Some(id), "{}", dev.id8());
        assert!(rejoin_cleared(dev), "{}", dev.id8());
    }
}

/// A listed project whose `manifest.json` is there but never parses must not
/// keep the rejoin, and so the write gate, closed: after the grace its
/// re-add fails like a missing folder's.
#[test]
fn epoch_an_unreadable_manifest_fails_its_rejoin_after_the_grace() {
    let (mut a, mut b) = non_overlapping();
    a.engine.wipe_cloud_data().unwrap();
    let e = the_epoch(&a);
    mirror_cloud(&a, &b);
    let manifest = b.cloud_dir().join(&e).join(SLUG).join("manifest.json");
    assert!(manifest.is_file(), "the manifest did not arrive");
    fs::write(&manifest, b"not json").unwrap();

    assert_all(&mut b, &RootStatus::Pending, "manifest unreadable");
    assert!(!rejoin_cleared(&b), "the rejoin finished without the grace");

    let mut cfg = cfg_json(&b);
    cfg["rejoin_pending"][top_key(&b)]["first_read_at"] = json!(1);
    write_cfg_json(&b, &cfg);
    let st = statuses(&mut b);
    assert!(
        matches!(&st[..], [(_, RootStatus::Error(m))] if m.contains("re-link")),
        "{st:?}"
    );
    assert!(
        rejoin_cleared(&b),
        "an unreadable manifest kept the rejoin pending"
    );
}

/// A readable `epoch.json` of a newer format: every root reports the update
/// and nothing is written into the provider folder.
#[test]
fn epoch_a_newer_format_writes_nothing() {
    let (a, mut b) = non_overlapping();
    let id = "z".repeat(16);
    let dir = b.cloud_dir().join(format!("e-{id}"));
    fs::create_dir_all(&dir).unwrap();
    let epoch = json!({
        "id": id,
        "format": 3,
        "created_at": 1,
        "created_by": a.id(),
        "recipient": null,
        "slugs": [SLUG],
    });
    fs::write(dir.join("epoch.json"), serde_json::to_vec(&epoch).unwrap()).unwrap();
    edit_line(&b, "CLAUDE.md", 25, "line 25 from B");

    let before = cloud_tree(&b);
    let st = statuses(&mut b);
    assert!(
        !st.is_empty()
            && st
                .iter()
                .all(|(_, s)| matches!(s, RootStatus::Error(m) if m.contains("Update Dotlore"))),
        "{st:?}"
    );
    assert_eq!(cloud_tree(&b), before, "B wrote beside a newer format");
}

/// A Mac that only linked (no bundle of its own) and sees every bundle it
/// adopted vanish waits out the grace, then publishes its history again.
#[test]
fn a_link_only_device_republishes_after_the_grace() {
    let (_a, mut b) = standard_start();
    assert!(own_bundles(&b).is_empty(), "B is not link-only");

    // No `sync_cloud` from here on: A's view would copy the bundles back.
    fs::remove_dir_all(b.cloud_dir().join(SLUG).join("devices")).unwrap();
    let before = cloud_tree(&b);
    assert_all(&mut b, &RootStatus::Pending, "bundles gone, grace running");
    assert_eq!(cloud_tree(&b), before, "B wrote during the grace");
    backdate_timers(&b);
    assert_synced(&mut b);
    assert!(!own_bundles(&b).is_empty(), "B did not publish its history");
}

// --- encryption: Secret files sealed in the cloud ---------------------------
//
// Every `secret_` test runs on the epoch harness: encryption starts with a
// wipe, so the pre-wipe legacy bundles (plaintext by design) never enter a
// scan, which covers only `<view>/e-<id>/**/*.bundle`. Each Secret content is
// fake and carries its own `FAKE-DOTLORE-TEST-<tag>-END` marker.

const PASSWORD: &str = "fake test password one";
const NEW_PASSWORD: &str = "fake test password two";
/// Secret by the builtin sensitive patterns. Under the tracked `sub/`, so a
/// "Keep both" copy is inside the include-list (and `auth.json` is not the
/// root-anchored `/auth.json` of the default ignore).
const NPMRC: &str = "sub/.npmrc";
const AUTH: &str = "sub/auth.json";
/// A tracked file that is not Secret: the plain control every scan must find.
const NOTES: &str = "notes.md";
const NOTES_TEXT: &str = "plain notes, the scan control line\n";
const CONTROL: &str = "plain notes, the scan control line";
/// The envelope's first bytes, as the file format defines them.
const MAGIC: &[u8] = b"DOTLORE\0";

fn marker(tag: &str) -> String {
    format!("FAKE-DOTLORE-TEST-{tag}-END")
}

fn fake_secret(tag: &str) -> Vec<u8> {
    format!("//registry.example.invalid/:_authToken={}\n", marker(tag)).into_bytes()
}

/// Give `dev` an identity handle of its own and return it; `None` in it
/// means locked.
fn key_handle(dev: &mut Device) -> IdentityHandle {
    let handle = IdentityHandle::default();
    dev.engine.set_identity_handle(handle.clone());
    handle
}

fn unlocked(handle: &IdentityHandle) -> bool {
    handle.read().unwrap().is_some()
}

/// The recipient (hex, as in `epoch.json`) of the key installed in
/// `handle`; `Null` when locked.
fn key_recipient(handle: &IdentityHandle) -> Value {
    handle
        .read()
        .unwrap()
        .as_ref()
        .map_or(Value::Null, |i| json!(i.recipient().to_hex()))
}

/// The new epoch reaches a view; everything outside it stays as it was.
fn stale(rel: &Path) -> Lag {
    if is_epoch_path(rel) {
        Lag::Now
    } else {
        Lag::Hold
    }
}

/// Every `*.bundle` under `<view>/<epoch>/`, relative to the view.
fn epoch_bundles(dev: &Device, epoch: &str) -> Vec<PathBuf> {
    cloud_files(&dev.cloud_dir().join(epoch))
        .into_iter()
        .filter(|p| p.extension().is_some_and(|x| x == "bundle"))
        .map(|p| Path::new(epoch).join(p))
        .collect()
}

/// Every `*.bundle` of a view outside the `e-*` directories.
fn legacy_bundles(dev: &Device) -> Vec<PathBuf> {
    legacy_tree(dev)
        .into_iter()
        .filter(|(rel, bytes)| bytes.is_some() && rel.extension().is_some_and(|x| x == "bundle"))
        .map(|(rel, _)| rel)
        .collect()
}

/// The `markers` found in any object of any bundle under `<view>/<epoch>/`
/// of `views`. The bundles go into one scratch repo until none is left (an
/// incremental bundle needs its prerequisites first), then `cat-file` reads
/// every object back whole, so no delta or zlib stream hides a byte.
fn markers_in_epoch(views: &[&Device], epoch: &str, markers: &[String]) -> Vec<String> {
    let scratch = TempDir::new().unwrap();
    let git = Git::new(scratch.path().to_path_buf(), "scan", &"0".repeat(32));
    git.ok(&["init", "-q", "--bare"]).unwrap();
    let mut left: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    for dev in views {
        for rel in epoch_bundles(dev, epoch) {
            let path = dev.cloud_dir().join(&rel);
            left.entry(rel).or_insert(path);
        }
    }
    assert!(!left.is_empty(), "no bundle under {epoch} to scan");
    let mut n = 0;
    while !left.is_empty() {
        let before = left.len();
        left.retain(|_, path| {
            n += 1;
            let refspec = format!("+refs/*:refs/scan/{n}/*");
            let out = git
                .run(&["fetch", "-q", path.to_str().unwrap(), &refspec])
                .unwrap();
            !out.status.success()
        });
        assert!(
            left.len() < before,
            "bundles whose prerequisites no other bundle holds: {:?}",
            left.keys()
        );
    }
    let out = git
        .run(&["cat-file", "--batch-all-objects", "--batch"])
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    markers
        .iter()
        .filter(|m| out.stdout.windows(m.len()).any(|w| w == m.as_bytes()))
        .cloned()
        .collect()
}

/// No `secrets` marker in any object of the epoch's bundles, while the plain
/// `control` is found: the scan read real content.
fn assert_no_plaintext(views: &[&Device], epoch: &str, control: &str, secrets: &[String]) {
    let mut wanted = vec![control.to_string()];
    wanted.extend(secrets.iter().cloned());
    let found = markers_in_epoch(views, epoch, &wanted);
    assert!(
        found.iter().any(|m| m == control),
        "the scan of {epoch} did not find the plain control {control:?}"
    );
    let leaked: Vec<&String> = found.iter().filter(|m| *m != control).collect();
    assert!(
        leaked.is_empty(),
        "Secret plaintext in {epoch}'s bundles: {leaked:?}"
    );
}

/// The blob at `rel` on `main` of `dev`'s staging repo for `slug`.
fn main_blob(dev: &Device, slug: &str, rel: impl AsRef<Path>) -> Vec<u8> {
    let rel = rel.as_ref().display().to_string();
    let out = dev
        .git(slug)
        .run(&["cat-file", "blob", &format!("refs/heads/main:{rel}")])
        .unwrap();
    assert!(
        out.status.success(),
        "{} has no {rel} on main for {slug}",
        dev.id8()
    );
    out.stdout
}

fn assert_sealed(dev: &Device, slug: &str, rel: impl AsRef<Path>) {
    let rel = rel.as_ref();
    assert!(
        main_blob(dev, slug, rel).starts_with(MAGIC),
        "{} is not an envelope on {}'s main for {slug}",
        rel.display(),
        dev.id8()
    );
}

/// [`dance`] inside one epoch: only new files under `epoch` travel between
/// the views, so a stale legacy layout stays as it was. `Error` panics.
fn dance_in(a: &mut Device, b: &mut Device, epoch: &str) {
    let mut prev: Option<(Snap, Snap)> = None;
    for round in 0..8 {
        sync_or_panic(a, round);
        push_new(a, b, epoch);
        sync_or_panic(b, round);
        push_new(b, a, epoch);
        let now = (snap(a), snap(b));
        if prev.as_ref() == Some(&now) {
            return;
        }
        prev = Some(now);
    }
    panic!("dance in {epoch} did not converge in 8 rounds; last state: {prev:?}");
}

fn sync_or_panic(dev: &mut Device, round: usize) {
    for (slug, st) in dev.engine.sync_all().unwrap() {
        if let RootStatus::Error(e) = st {
            panic!("round {round}: {slug} on {} errored: {e}", dev.id8());
        }
    }
}

/// The oldest version of `rel` in `dev`'s history of `main`.
fn oldest_version(dev: &mut Device, rel: &str) -> String {
    let versions = dev.engine.file_history(SLUG, rel).unwrap();
    let oldest = versions
        .last()
        .unwrap_or_else(|| panic!("no history for {rel}"));
    assert!(!oldest.deleted, "{oldest:?}");
    oldest.commit.clone()
}

/// `standard_start`, plus two Secret files and a plain one synced to B in
/// plaintext before any encryption (the legacy layout), each Mac with its
/// own identity handle and allowed to join a format-2 epoch.
fn secret_start() -> (Device, Device, IdentityHandle, IdentityHandle) {
    let (mut a, mut b) = standard_start();
    write(&a, NPMRC, &fake_secret("npmrc-v1"));
    write(&a, AUTH, &fake_secret("auth-v1"));
    write(&a, NOTES, NOTES_TEXT.as_bytes());
    for rel in ["sub", NOTES] {
        a.engine.track_entry(SLUG, Path::new(rel), None).unwrap();
    }
    dance(&mut [&mut a, &mut b]);
    assert_eq!(read(&b, NPMRC), fake_secret("npmrc-v1"));
    for dev in [&mut a, &mut b] {
        dev.engine.set_supported_format(2);
        // Cheap Argon2: the production cost would make eight tests in
        // parallel need gigabytes.
        dev.engine.set_kdf_params(KdfParams {
            m_kib: 64,
            t: 1,
            p: 1,
        });
    }
    let (a_key, b_key) = (key_handle(&mut a), key_handle(&mut b));
    (a, b, a_key, b_key)
}

/// A turns encryption on through the real path (enable, wipe, re-add);
/// returns the new epoch directory.
fn enable(a: &mut Device, a_key: &IdentityHandle, password: &str) -> String {
    let report = a.engine.enable_encryption(password, None).unwrap();
    assert_eq!(report.readded, vec![SLUG.to_string()], "{report:?}");
    let e = the_epoch(a);
    let epoch = epoch_json(a, &e);
    assert_eq!(epoch["format"], json!(2), "{epoch}");
    assert!(epoch["recipient"].is_string(), "{epoch}");
    assert!(unlocked(a_key), "enabling left A locked");
    e
}

struct Sealed {
    a: Device,
    b: Device,
    a_key: IdentityHandle,
    b_key: IdentityHandle,
    e: String,
    /// B's pre-wipe legacy bundles, kept stale in its view.
    b_legacy: Vec<PathBuf>,
}

impl Sealed {
    /// No bundle reached the legacy layout after the wipe.
    fn assert_legacy_untouched(&self) {
        assert!(
            legacy_bundles(&self.a).is_empty(),
            "A wrote a bundle into the legacy layout"
        );
        assert_eq!(
            legacy_bundles(&self.b),
            self.b_legacy,
            "B wrote a bundle into the legacy layout"
        );
    }
}

/// [`secret_start`], then A turns encryption on and `after_enable` sees A's
/// view. B sees the new epoch beside its stale legacy layout, rejoins it
/// while locked, unlocks, and both converge.
fn sealed_pair_with(after_enable: impl FnOnce(&Device, &str)) -> Sealed {
    let (mut a, mut b, a_key, b_key) = secret_start();
    let e = enable(&mut a, &a_key, PASSWORD);
    after_enable(&a, &e);
    mirror_cloud_with(&a, &b, stale);
    let b_legacy = legacy_bundles(&b);
    assert!(!b_legacy.is_empty(), "the stale legacy view is missing");
    // The rejoin. Locked, a Secret apply fails cleanly and waits.
    b.engine.sync_all().unwrap();
    assert_eq!(
        joined_id(&b).as_deref(),
        Some(&e["e-".len()..]),
        "B did not join {e}"
    );
    b.engine.unlock(PASSWORD).unwrap();
    assert!(unlocked(&b_key), "unlocking left B locked");
    dance_in(&mut a, &mut b, &e);
    assert_dir_eq(a.root.path(), b.root.path());
    Sealed {
        a,
        b,
        a_key,
        b_key,
        e,
        b_legacy,
    }
}

fn sealed_pair() -> Sealed {
    sealed_pair_with(|_, _| {})
}

/// Turned on through the real enable path, A's re-add seed included, no
/// object of any epoch bundle holds Secret plaintext; the peer's live file
/// still receives it.
#[test]
fn secret_file_never_reaches_the_cloud_in_plaintext() {
    let mut s = sealed_pair_with(|a, e| {
        assert_no_plaintext(&[a], e, CONTROL, &[marker("npmrc-v1"), marker("auth-v1")]);
    });
    write(&s.a, NPMRC, &fake_secret("npmrc-v2"));
    dance_in(&mut s.a, &mut s.b, &s.e);

    assert_eq!(
        read(&s.b, NPMRC),
        fake_secret("npmrc-v2"),
        "B's live file did not receive the plaintext"
    );
    assert_eq!(read(&s.b, AUTH), fake_secret("auth-v1"));
    for dev in [&s.a, &s.b] {
        assert_sealed(dev, SLUG, NPMRC);
        assert_sealed(dev, SLUG, AUTH);
    }
    assert_no_plaintext(
        &[&s.a, &s.b],
        &s.e,
        CONTROL,
        &[marker("npmrc-v1"), marker("npmrc-v2"), marker("auth-v1")],
    );
    s.assert_legacy_untouched();
}

/// Only B tracks Q, which holds a Secret file. B's rejoin seeds Q from live
/// (`readd_root_locked` → `prepare_seed`) sealed, like A's re-add.
#[test]
fn secret_a_rejoining_peer_seeds_only_ciphertext() {
    const Q: &str = "proj-q";
    const Q_CONTROL: &str = "only B tracks Q, a plain control line";
    let (mut a, mut b, a_key, b_key) = secret_start();
    let q = TempDir::new().unwrap();
    fs::write(q.path().join("CLAUDE.md"), format!("{Q_CONTROL}\n")).unwrap();
    fs::create_dir_all(q.path().join("sub")).unwrap();
    fs::write(q.path().join(NPMRC), fake_secret("q-npmrc")).unwrap();
    b.engine.add_root(q.path(), Some(Q)).unwrap();
    dance(&mut [&mut a, &mut b]);

    let e = enable(&mut a, &a_key, PASSWORD);
    assert_eq!(epoch_json(&a, &e)["slugs"], json!([SLUG]));
    mirror_cloud_with(&a, &b, stale);
    let b_legacy = legacy_bundles(&b);
    b.engine.sync_all().unwrap();
    b.engine.unlock(PASSWORD).unwrap();
    assert!(unlocked(&b_key), "unlocking left B locked");
    dance_in(&mut a, &mut b, &e);

    assert!(
        b.cloud_dir()
            .join(&e)
            .join(Q)
            .join("manifest.json")
            .is_file(),
        "B did not seed Q into {e}"
    );
    assert_sealed(&b, Q, NPMRC);
    assert_eq!(
        fs::read(q.path().join(NPMRC)).unwrap(),
        fake_secret("q-npmrc")
    );
    assert_no_plaintext(
        &[&b],
        &e,
        Q_CONTROL,
        &[marker("q-npmrc"), marker("npmrc-v1"), marker("auth-v1")],
    );
    assert_eq!(
        legacy_bundles(&b),
        b_legacy,
        "B wrote a bundle into the legacy layout"
    );
}

/// No re-encrypt loop: from A's seed on, idle cycles on both Macs publish no
/// bundle. That includes B's first cycles after its rejoin, when its live
/// copy predates the wipe and its fresh staging has no plaintext-hash cache.
#[test]
fn secret_unchanged_file_publishes_nothing() {
    let mut seeded = Vec::new();
    let mut s = sealed_pair_with(|a, e| seeded = epoch_bundles(a, e));
    assert!(!seeded.is_empty(), "A's re-add published nothing");
    for dev in [&s.a, &s.b] {
        assert_eq!(
            epoch_bundles(dev, &s.e),
            seeded,
            "a bundle after A's seed in {}'s view",
            dev.id8()
        );
    }
    for _ in 0..3 {
        assert_all(&mut s.a, &RootStatus::Synced, "A idle");
        push_new(&s.a, &s.b, &s.e);
        assert_all(&mut s.b, &RootStatus::Synced, "B idle");
        push_new(&s.b, &s.a, &s.e);
    }
    for dev in [&s.a, &s.b] {
        assert_eq!(
            epoch_bundles(dev, &s.e),
            seeded,
            "an idle cycle published in {}'s view",
            dev.id8()
        );
    }
    assert_eq!(read(&s.b, NPMRC), fake_secret("npmrc-v1"));
}

/// Two envelopes of one path go through git's binary merge (the NUL in the
/// magic): the newer edit wins, the older one is a sibling, both decrypt.
#[test]
fn secret_concurrent_edits_give_a_winner_and_a_sibling() {
    let mut s = sealed_pair();
    let (on_a, on_b) = (fake_secret("edit-on-a"), fake_secret("edit-on-b"));
    write(&s.a, NPMRC, &on_a);
    write(&s.b, NPMRC, &on_b);
    // The winner is decided by commit time (1 s resolution).
    s.a.engine.sync_all().unwrap();
    std::thread::sleep(Duration::from_secs(2));
    s.b.engine.sync_all().unwrap();
    dance_in(&mut s.a, &mut s.b, &s.e);

    for dev in [&mut s.a, &mut s.b] {
        assert_eq!(read(dev, NPMRC), on_b, "B's newer edit is not live");
        let cs = dev.engine.conflicts(SLUG).unwrap();
        assert_eq!(cs.len(), 1, "{cs:?}");
        assert_eq!(cs[0].live, Path::new(NPMRC));
        let (live, sibling) = dev
            .engine
            .conflict_sides(SLUG, &cs[0].live, &cs[0].sibling)
            .unwrap();
        assert_eq!(live, on_b);
        assert_eq!(sibling, on_a, "the losing version was lost");
        assert_sealed(dev, SLUG, NPMRC);
        assert_sealed(dev, SLUG, &cs[0].sibling);
        no_markers(dev.root.path());
    }
    assert_dir_eq(s.a.root.path(), s.b.root.path());
    assert_no_plaintext(
        &[&s.a, &s.b],
        &s.e,
        CONTROL,
        &[marker("edit-on-a"), marker("edit-on-b")],
    );
    s.assert_legacy_untouched();
}

/// A tracked, unchanged file becomes Secret by a new pattern while encryption
/// is on: the next cycle commits it sealed, and publishing goes on.
#[test]
fn secret_a_pattern_added_while_encrypted_reseals_and_keeps_syncing() {
    let mut s = sealed_pair();
    assert!(
        !main_blob(&s.a, SLUG, NOTES).starts_with(MAGIC),
        "{NOTES} was sealed before it was Secret"
    );
    let mut patterns = s.a.engine.sensitive_patterns();
    patterns.push(NOTES.to_string());
    s.a.engine.set_sensitive_patterns(patterns).unwrap();

    for (slug, st) in s.a.engine.sync_all().unwrap() {
        assert!(!matches!(st, RootStatus::Error(_)), "{slug}: {st:?}");
    }
    assert_sealed(&s.a, SLUG, NOTES);

    edit_line(&s.a, "CLAUDE.md", 1, "line 1 after the new pattern");
    dance_in(&mut s.a, &mut s.b, &s.e);
    assert!(
        text(&s.b, "CLAUDE.md").contains("line 1 after the new pattern"),
        "A stopped publishing after the reseal"
    );
    assert_sealed(&s.b, SLUG, NOTES);
    for dev in [&s.a, &s.b] {
        assert_eq!(read(dev, NOTES), NOTES_TEXT.as_bytes(), "{}", dev.id8());
    }
}

/// A wipes again with "Encrypt" and a new password: B stays on the old
/// epoch and publishes nothing until it approves with the new password (the
/// old one does not approve), the approval swaps in the new key, the old
/// password no longer unlocks, nothing new is applied while locked, and the
/// new password brings B back.
#[test]
fn secret_a_rewipe_with_a_new_password_relocks_the_peer() {
    let mut s = sealed_pair();
    assert!(unlocked(&s.b_key));
    let old_recipient = epoch_json(&s.a, &s.e)["recipient"].clone();
    let e2 = enable(&mut s.a, &s.a_key, NEW_PASSWORD);
    assert_ne!(e2, s.e, "the rewipe reused the epoch");
    assert_ne!(
        epoch_json(&s.a, &e2)["recipient"],
        old_recipient,
        "the rewipe kept the old key"
    );

    mirror_cloud(&s.a, &s.b);
    // R1: until approved, B stays on the old epoch and publishes nothing.
    let old_id = joined_id(&s.b);
    assert_eq!(old_id.as_deref(), Some(&s.e["e-".len()..]));
    let view = cloud_tree(&s.b);
    s.b.engine.sync_all().unwrap();
    assert_eq!(joined_id(&s.b), old_id, "B joined before approving");
    assert_eq!(cloud_tree(&s.b), view, "B published before approving");
    assert_eq!(key_recipient(&s.b_key), old_recipient, "B swapped keys");
    // The notice names the Mac the new epoch claims to come from.
    let from =
        s.b.engine
            .encryption_status()
            .unwrap()
            .pending_from
            .unwrap();
    assert_eq!(
        from.name.as_deref(),
        Some(s.a.engine.cfg.device_name.as_str())
    );
    // The old password does not approve, and changes nothing.
    let cfg = fs::read(s.b.home.path().join("config.json")).unwrap();
    assert!(
        s.b.engine.approve_rekey(PASSWORD).is_err(),
        "the old password approved the new epoch"
    );
    assert_eq!(joined_id(&s.b), old_id, "a refused approval joined");
    assert_eq!(cloud_tree(&s.b), view, "a refused approval published");
    assert_eq!(
        fs::read(s.b.home.path().join("config.json")).unwrap(),
        cfg,
        "a refused approval changed the config"
    );
    assert_eq!(key_recipient(&s.b_key), old_recipient, "B swapped keys");
    // The new password joins and installs the new key; B then locks.
    s.b.engine.approve_rekey(NEW_PASSWORD).unwrap();
    assert_eq!(joined_id(&s.b).as_deref(), Some(&e2["e-".len()..]));
    assert_eq!(
        key_recipient(&s.b_key),
        epoch_json(&s.a, &e2)["recipient"],
        "B kept the old epoch's key"
    );
    s.b.engine.lock();
    assert_eq!(joined_id(&s.b).as_deref(), Some(&e2["e-".len()..]));
    assert!(!unlocked(&s.b_key), "lock() did not lock");
    assert!(
        s.b.engine.unlock(PASSWORD).is_err(),
        "the old password unlocked the new epoch"
    );

    write(&s.a, NPMRC, &fake_secret("npmrc-after-rewipe"));
    s.a.engine.sync_all().unwrap();
    push_new(&s.a, &s.b, &e2);
    s.b.engine.sync_all().unwrap();
    assert_eq!(
        read(&s.b, NPMRC),
        fake_secret("npmrc-v1"),
        "locked B wrote a new version"
    );

    s.b.engine.unlock(NEW_PASSWORD).unwrap();
    assert!(unlocked(&s.b_key), "unlocking left B locked");
    dance_in(&mut s.a, &mut s.b, &e2);
    assert_eq!(read(&s.b, NPMRC), fake_secret("npmrc-after-rewipe"));
    assert_no_plaintext(
        &[&s.a, &s.b],
        &e2,
        CONTROL,
        &[marker("npmrc-v1"), marker("npmrc-after-rewipe")],
    );
}

/// A plain wipe after encryption: a format-1 epoch with no recipient, B
/// publishes nothing until it confirms the downgrade, then both Macs join it
/// and keep syncing, and the Secret file is plaintext again.
#[test]
fn secret_a_plain_wipe_turns_encryption_off() {
    let mut s = sealed_pair();
    s.a.engine.wipe_cloud_data().unwrap();
    let e2 = the_epoch(&s.a);
    assert_ne!(e2, s.e, "the wipe reused the epoch");
    let epoch = epoch_json(&s.a, &e2);
    assert_eq!(epoch["format"], json!(1), "{epoch}");
    assert_eq!(epoch["recipient"], Value::Null, "{epoch}");
    assert!(!unlocked(&s.a_key), "A kept a key for a plain epoch");

    mirror_cloud(&s.a, &s.b);
    // R1: until confirmed, B stays on the encrypted epoch, keeps its key
    // and publishes nothing, plaintext least of all.
    let old_id = joined_id(&s.b);
    assert_eq!(old_id.as_deref(), Some(&s.e["e-".len()..]));
    let view = cloud_tree(&s.b);
    s.b.engine.sync_all().unwrap();
    assert_eq!(joined_id(&s.b), old_id, "B joined before confirming");
    assert_eq!(cloud_tree(&s.b), view, "B published before confirming");
    assert!(unlocked(&s.b_key), "B dropped its key before confirming");
    assert_sealed(&s.b, SLUG, NPMRC);
    // R1: B joins the plain epoch only once it confirms the downgrade.
    s.b.engine.confirm_downgrade().unwrap();
    dance_in(&mut s.a, &mut s.b, &e2);
    // `epoch.json` is not authenticated: B learns who turned it off, and
    // keeps the notice across a restart. A did it itself.
    let notice = format!(
        "Encryption was turned off by {}",
        s.a.engine.cfg.device_name
    );
    assert_eq!(cfg_json(&s.b)["encryption_notice"], json!(notice));
    assert_eq!(cfg_json(&s.a)["encryption_notice"], Value::Null);
    let cfg = Config::load(s.b.home.path()).unwrap();
    let mut fresh = Engine::new(s.b.home.path(), s.b.home.path(), cfg).unwrap();
    assert_eq!(fresh.encryption_status().unwrap().notice, Some(notice));
    write(&s.a, NPMRC, &fake_secret("npmrc-plain-again"));
    dance_in(&mut s.a, &mut s.b, &e2);

    assert_eq!(read(&s.b, NPMRC), fake_secret("npmrc-plain-again"));
    assert!(!unlocked(&s.b_key), "B kept a key for a plain epoch");
    let id = &e2["e-".len()..];
    for dev in [&mut s.a, &mut s.b] {
        assert_all(dev, &RootStatus::Synced, "after the plain wipe");
        assert_eq!(joined_id(dev).as_deref(), Some(id), "{}", dev.id8());
        assert!(rejoin_cleared(dev), "{}", dev.id8());
        assert_eq!(epoch_dirs(dev), vec![e2.clone()], "{}", dev.id8());
        assert!(
            !main_blob(dev, SLUG, NPMRC).starts_with(MAGIC),
            "{} still seals",
            dev.id8()
        );
    }
    assert_eq!(
        markers_in_epoch(&[&s.a, &s.b], &e2, &[marker("npmrc-plain-again")]),
        vec![marker("npmrc-plain-again")],
        "the Secret file does not publish as plaintext again"
    );
}

/// A failed or lost `_keys/` write: A's next pass writes its cached wrap
/// back, so a Mac that never saw the key unlocks with the password.
#[test]
fn secret_a_lost_key_wrap_is_repaired() {
    let (mut a, mut b, a_key, b_key) = secret_start();
    let e = enable(&mut a, &a_key, PASSWORD);
    let keys = a.cloud_dir().join(&e).join("_keys");
    fs::remove_dir_all(&keys).unwrap();

    sync_or_panic(&mut a, 0);
    assert!(!cloud_files(&keys).is_empty(), "A did not repair _keys/");
    push_new(&a, &b, &e);
    sync_or_panic(&mut b, 0);
    assert_eq!(joined_id(&b).as_deref(), Some(&e["e-".len()..]));
    b.engine.unlock(PASSWORD).unwrap();
    assert!(unlocked(&b_key), "unlocking left B locked");
    dance_in(&mut a, &mut b, &e);
    assert_eq!(read(&b, NPMRC), fake_secret("npmrc-v1"));
}

/// Copy the legacy layout (everything outside `e-*`) of `from`'s view into
/// the cloud folder `to`.
fn copy_legacy(from: &Device, to: &Path) {
    let src = from.cloud_dir();
    for rel in cloud_files(&src) {
        if is_epoch_path(&rel) {
            continue;
        }
        let dst = to.join("dotlore").join(&rel);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        fs::copy(src.join(&rel), dst).unwrap();
    }
}

/// Switch `dev` to the cloud folder `to` (its view of it); the old folder
/// is returned so it outlives the switch.
fn switch_to(dev: &mut Device, key: &IdentityHandle, to: TempDir) -> TempDir {
    let old = std::mem::replace(&mut dev.provider, to);
    let home = dev.home.path();
    let out = configure_provider_with(home, home, dev.provider.path(), key.clone()).unwrap();
    assert_switched(&out);
    old
}

/// The switch joined the same epoch there, so the `Pending` guard (another
/// key, or none) did not hold any root back.
fn assert_switched(out: &[(String, RootStatus)]) {
    assert!(!out.is_empty(), "the switch synced no root");
    assert!(
        out.iter().all(|(_, st)| *st == RootStatus::Synced),
        "{out:?}"
    );
}

/// An encrypted Mac switching cloud folders takes its epoch along: A
/// recreates `e-<id>/` in the new folder (empty, or holding legacy
/// plaintext-layout data, which stays untouched), B switches into it once
/// it arrived, and both keep syncing sealed in the same epoch.
#[test]
fn secret_switching_folders_keeps_encryption() {
    for legacy in [false, true] {
        let ctx = if legacy { "legacy data" } else { "empty" };
        let mut s = sealed_pair();
        let (dest_a, dest_b) = (TempDir::new().unwrap(), TempDir::new().unwrap());
        if legacy {
            copy_legacy(&s.b, dest_a.path());
            copy_legacy(&s.b, dest_b.path());
        }
        let id = s.e["e-".len()..].to_string();

        let _old_a = switch_to(&mut s.a, &s.a_key, dest_a);
        assert_eq!(epoch_dirs(&s.a), vec![s.e.clone()], "{ctx}");
        assert_eq!(joined_id(&s.a).as_deref(), Some(id.as_str()), "{ctx}");
        assert!(
            !cloud_files(&s.a.cloud_dir().join(&s.e).join("_keys")).is_empty(),
            "{ctx}: the switch did not copy the key wrap"
        );
        let legacy_before = legacy_tree(&s.a);
        assert_eq!(legacy_before.is_empty(), !legacy, "{ctx}");
        sync_or_panic(&mut s.a, 0);

        let _old_b = switch_to_after_push(&mut s, dest_b);
        assert_eq!(joined_id(&s.b).as_deref(), Some(id.as_str()), "{ctx}");

        write(&s.a, NPMRC, &fake_secret("npmrc-moved"));
        dance_in(&mut s.a, &mut s.b, &s.e);
        assert_eq!(read(&s.b, NPMRC), fake_secret("npmrc-moved"), "{ctx}");
        for dev in [&mut s.a, &mut s.b] {
            assert_all(dev, &RootStatus::Synced, ctx);
            assert_eq!(joined_id(dev).as_deref(), Some(id.as_str()), "{ctx}");
            assert!(rejoin_cleared(dev), "{ctx}: a rejoin on {}", dev.id8());
            assert_eq!(epoch_dirs(dev), vec![s.e.clone()], "{ctx}");
            assert_eq!(legacy_tree(dev), legacy_before, "{ctx}: legacy layout");
            assert_eq!(cfg_json(dev)["encryption_notice"], Value::Null, "{ctx}");
            assert_no_sibling(dev);
            assert_sealed(dev, SLUG, NPMRC);
        }
        assert_no_plaintext(
            &[&s.a, &s.b],
            &s.e,
            CONTROL,
            &[marker("npmrc-v1"), marker("auth-v1"), marker("npmrc-moved")],
        );
    }
}

/// A's writes in the new folder reach B's view of it, then B switches.
fn switch_to_after_push(s: &mut Sealed, to: TempDir) -> TempDir {
    let old = std::mem::replace(&mut s.b.provider, to);
    push_new(&s.a, &s.b, &s.e);
    let home = s.b.home.path();
    let out = configure_provider_with(home, home, s.b.provider.path(), s.b_key.clone()).unwrap();
    assert_switched(&out);
    old
}

/// B switches into a folder whose only epoch is A's plain one, its
/// `epoch.json` still an iCloud placeholder: B writes nothing there, not
/// even once the in-flight grace ends (no plaintext legacy-layout sync), and
/// joining it once it downloads raises the downgrade notice naming A.
#[test]
fn secret_switching_into_an_unreadable_epoch_waits_then_notices() {
    let mut s = sealed_pair();
    let _old_a = switch_to(&mut s.a, &s.a_key, TempDir::new().unwrap());
    s.a.engine.wipe_cloud_data().unwrap();
    let plain = the_epoch(&s.a);
    assert_eq!(epoch_json(&s.a, &plain)["format"], json!(1));

    let _old_b = std::mem::replace(&mut s.b.provider, TempDir::new().unwrap());
    mirror_cloud_with(&s.a, &s.b, |rel| {
        if rel.file_name().is_some_and(|n| n == "epoch.json") {
            Lag::Stub
        } else {
            Lag::Now
        }
    });
    assert!(s
        .b
        .cloud_dir()
        .join(&plain)
        .join(".epoch.json.icloud")
        .is_file());
    let before = cloud_tree(&s.b);
    let home = s.b.home.path();
    let out = configure_provider_with(home, home, s.b.provider.path(), s.b_key.clone()).unwrap();
    assert!(
        !out.is_empty() && out.iter().all(|(_, st)| *st == RootStatus::Pending),
        "{out:?}"
    );
    assert_eq!(joined_id(&s.b), None);
    assert!(
        cfg_json(&s.b)["carried_from"][top_key(&s.b)].is_object(),
        "the switch forgot the epoch B left"
    );

    assert_all(&mut s.b, &RootStatus::Pending, "epoch.json is a stub");
    backdate_timers(&s.b);
    for (slug, st) in statuses(&mut s.b) {
        assert!(
            matches!(&st, RootStatus::Error(m) if m.contains("no readable epoch")),
            "after the grace, {slug}: {st:?}"
        );
    }
    assert_eq!(cloud_tree(&s.b), before, "B wrote into the new folder");
    assert_sealed(&s.b, SLUG, NPMRC);
    assert_eq!(cfg_json(&s.b)["encryption_notice"], Value::Null);

    mirror_cloud(&s.a, &s.b);
    // R1: B joins the plain epoch only once it confirms the downgrade.
    s.b.engine.confirm_downgrade().unwrap();
    dance_in(&mut s.a, &mut s.b, &plain);
    let notice = format!(
        "Encryption was turned off by {}",
        s.a.engine.cfg.device_name
    );
    assert_eq!(cfg_json(&s.b)["encryption_notice"], json!(notice));
    assert_eq!(joined_id(&s.b).as_deref(), Some(&plain["e-".len()..]));
    assert_eq!(cfg_json(&s.b)["carried_from"], Value::Null);
    assert!(rejoin_cleared(&s.b));
    assert_all(
        &mut s.b,
        &RootStatus::Synced,
        "after joining the plain epoch",
    );
}

/// B switches into a folder whose newest epoch is A's readable plain one,
/// and that `e-*` is gone before B's next pass (a wipe's deletion delivered
/// first): the dropped rejoin leaves no joined epoch there, and B still
/// writes nothing and syncs no root on the legacy layout with no recipient.
#[test]
fn secret_switching_into_an_epoch_that_vanishes_writes_nothing() {
    let mut s = sealed_pair();
    let _old_a = switch_to(&mut s.a, &s.a_key, TempDir::new().unwrap());
    s.a.engine.wipe_cloud_data().unwrap();
    let plain = the_epoch(&s.a);
    assert_eq!(epoch_json(&s.a, &plain)["format"], json!(1));

    let _old_b = std::mem::replace(&mut s.b.provider, TempDir::new().unwrap());
    mirror_cloud(&s.a, &s.b);
    let home = s.b.home.path();
    let out = configure_provider_with(home, home, s.b.provider.path(), s.b_key.clone()).unwrap();
    assert!(
        !out.is_empty() && out.iter().all(|(_, st)| *st == RootStatus::Pending),
        "{out:?}"
    );
    assert_eq!(joined_id(&s.b), None);

    fs::remove_dir_all(s.b.cloud_dir().join(&plain)).unwrap();
    let before = cloud_tree(&s.b);
    for pass in 0..2 {
        for (slug, st) in statuses(&mut s.b) {
            assert_ne!(st, RootStatus::Synced, "pass {pass}, {slug}");
        }
    }
    assert_eq!(cloud_tree(&s.b), before, "B wrote into the new folder");
    assert_eq!(joined_id(&s.b), None);
    assert_sealed(&s.b, SLUG, NPMRC);
}

/// B, with no root, switches into a folder whose only epoch is A's
/// encrypted one as a placeholder, then on into an empty folder (or one
/// holding legacy data, which stays untouched) before it joined there: the
/// epoch it carried goes along, so that folder gets that epoch, and a root
/// added there seals its Secret files.
#[test]
fn secret_switching_on_before_joining_keeps_encryption() {
    for legacy in [false, true] {
        let ctx = if legacy { "legacy data" } else { "empty" };
        let mut s = sealed_pair();
        let id = s.e["e-".len()..].to_string();
        let last = TempDir::new().unwrap();
        if legacy {
            copy_legacy(&s.b, last.path());
        }
        s.b.engine.remove_root(SLUG).unwrap();

        let _old = std::mem::replace(&mut s.b.provider, TempDir::new().unwrap());
        mirror_cloud_with(&s.a, &s.b, |rel| {
            if rel.file_name().is_some_and(|n| n == "epoch.json") {
                Lag::Stub
            } else {
                Lag::Now
            }
        });
        let home = s.b.home.path();
        let out =
            configure_provider_with(home, home, s.b.provider.path(), s.b_key.clone()).unwrap();
        assert!(out.is_empty(), "{ctx}: {out:?}");
        assert_eq!(joined_id(&s.b), None, "{ctx}");
        assert!(
            cfg_json(&s.b)["carried_from"][top_key(&s.b)].is_object(),
            "{ctx}"
        );

        let _stub = std::mem::replace(&mut s.b.provider, last);
        let legacy_before = legacy_tree(&s.b);
        assert_eq!(legacy_before.is_empty(), !legacy, "{ctx}");
        let out =
            configure_provider_with(home, home, s.b.provider.path(), s.b_key.clone()).unwrap();
        assert!(out.is_empty(), "{ctx}: {out:?}");
        assert_eq!(
            epoch_dirs(&s.b),
            vec![s.e.clone()],
            "{ctx}: the epoch was not carried"
        );
        assert_eq!(joined_id(&s.b).as_deref(), Some(id.as_str()), "{ctx}");
        assert!(
            !cloud_files(&s.b.cloud_dir().join(&s.e).join("_keys")).is_empty(),
            "{ctx}: the switch did not write the cached key wrap"
        );
        assert_eq!(legacy_tree(&s.b), legacy_before, "{ctx}: legacy layout");
        assert_eq!(
            cfg_json(&s.b)["carried_from"][top_key(&s.b)],
            Value::Null,
            "{ctx}"
        );

        s.b.engine.add_root(s.b.root.path(), Some(SLUG)).unwrap();
        sync_or_panic(&mut s.b, 0);
        assert_all(&mut s.b, &RootStatus::Synced, ctx);
        assert_eq!(legacy_tree(&s.b), legacy_before, "{ctx}: legacy layout");
        assert_sealed(&s.b, SLUG, NPMRC);
        assert_no_plaintext(
            &[&s.b],
            &s.e,
            CONTROL,
            &[marker("npmrc-v1"), marker("auth-v1")],
        );
    }
}

/// A joined B's plain epoch in folder D, left for F, turned encryption on
/// there, and switches back to D: the plain epoch A joined on its first
/// visit no longer counts, so no root syncs there before A rejoins it like
/// any other epoch, which raises the downgrade notice naming B.
#[test]
fn secret_switching_back_to_a_plain_epoch_rejoins_it() {
    let (mut a, mut b, a_key, _b_key) = secret_start();
    b.engine.wipe_cloud_data().unwrap();
    let plain = the_epoch(&b);
    mirror_cloud(&b, &a);
    dance(&mut [&mut a, &mut b]);
    let plain_id = plain["e-".len()..].to_string();
    assert_eq!(joined_id(&a).as_deref(), Some(plain_id.as_str()));

    let d = switch_to(&mut a, &a_key, TempDir::new().unwrap());
    enable(&mut a, &a_key, PASSWORD);
    let _f = std::mem::replace(&mut a.provider, d);
    let before = cloud_tree(&a);
    let home = a.home.path();
    let out = configure_provider_with(home, home, a.provider.path(), a_key.clone()).unwrap();
    assert!(
        !out.is_empty() && out.iter().all(|(_, st)| *st == RootStatus::Pending),
        "{out:?}"
    );
    assert_eq!(
        joined_id(&a),
        None,
        "the first visit's plain epoch still counts"
    );
    assert!(cfg_json(&a)["carried_from"][top_key(&a)].is_object());
    assert_eq!(cloud_tree(&a), before, "the switch wrote into D");

    // R1: A joins the plain epoch only once it confirms the downgrade.
    a.engine.confirm_downgrade().unwrap();
    sync_or_panic(&mut a, 0);
    assert_eq!(joined_id(&a).as_deref(), Some(plain_id.as_str()));
    let notice = format!("Encryption was turned off by {}", b.engine.cfg.device_name);
    assert_eq!(cfg_json(&a)["encryption_notice"], json!(notice));
    assert_eq!(cfg_json(&a)["carried_from"], Value::Null);
    assert_eq!(read(&a, NPMRC), fake_secret("npmrc-v1"));
}

/// Restoring an earlier version of a Secret file writes its plaintext, and a
/// "Keep both" copy is sealed like its source, though `.npmrc.restored` and
/// `auth.restored.json` match no sensitive pattern themselves.
#[test]
fn secret_restore_from_history_writes_plaintext() {
    let mut s = sealed_pair();
    write(&s.a, NPMRC, &fake_secret("npmrc-v2"));
    write(&s.a, AUTH, &fake_secret("auth-v2"));
    dance_in(&mut s.a, &mut s.b, &s.e);

    let mut copies = Vec::new();
    for (rel, tag) in [(NPMRC, "npmrc-v1"), (AUTH, "auth-v1")] {
        let commit = oldest_version(&mut s.a, rel);
        match s
            .a
            .engine
            .restore_from_history(SLUG, rel, &commit, RestoreChoice::KeepBoth)
            .unwrap()
        {
            RestoreResult::Done { restored, .. } => {
                assert_eq!(restored.len(), 1, "{rel}: {restored:?}");
                let to = restored[0].to.clone();
                assert!(to.contains(".restored"), "{to}");
                assert_eq!(read(&s.a, &to), fake_secret(tag));
                copies.push((to, tag));
            }
            other => panic!("{rel}: {other:?}"),
        }
    }
    dance_in(&mut s.a, &mut s.b, &s.e);
    for (to, tag) in &copies {
        for dev in [&s.a, &s.b] {
            assert_sealed(dev, SLUG, to);
            assert_eq!(read(dev, to), fake_secret(tag), "{}", dev.id8());
        }
    }

    let commit = oldest_version(&mut s.a, NPMRC);
    let out =
        s.a.engine
            .restore_from_history(SLUG, NPMRC, &commit, RestoreChoice::Replace)
            .unwrap();
    assert!(matches!(out, RestoreResult::Done { .. }), "{out:?}");
    assert_eq!(read(&s.a, NPMRC), fake_secret("npmrc-v1"));
    dance_in(&mut s.a, &mut s.b, &s.e);
    assert_eq!(read(&s.b, NPMRC), fake_secret("npmrc-v1"));
    assert_no_plaintext(
        &[&s.a, &s.b],
        &s.e,
        CONTROL,
        &[
            marker("npmrc-v1"),
            marker("npmrc-v2"),
            marker("auth-v1"),
            marker("auth-v2"),
        ],
    );
    s.assert_legacy_untouched();
}

// --- locked operation: the held ledger ----------------------------------------
//
// A locked Mac never stalls a root: an incoming Secret change it cannot open
// is held (its live file untouched) while every other path keeps syncing both
// ways, and the unlock pass applies it later. Each test locks B after a
// [`sealed_pair`] (or joins it locked) and observes only behaviour: live
// bytes, `main`, siblings on each side and root status.

/// One cycle on `dev`; an `Error` status fails the test, naming `ctx`.
fn sync_not_error(dev: &mut Device, ctx: &str) {
    for (slug, st) in statuses(dev) {
        assert!(
            !matches!(st, RootStatus::Error(_)),
            "{ctx}: {slug} on {}: {st:?}",
            dev.id8()
        );
    }
}

/// No `.conflict-` sibling on `dev`: none in its live root, none in staging.
fn assert_no_sibling(dev: &mut Device) {
    no_markers(dev.root.path());
    let cs = dev.engine.conflicts(SLUG).unwrap();
    assert!(cs.is_empty(), "a sibling on {}: {cs:?}", dev.id8());
}

/// The single conflict sibling on `dev`, which must belong to `live`.
fn the_sibling(dev: &mut Device, live: &str) -> PathBuf {
    let cs = dev.engine.conflicts(SLUG).unwrap();
    assert_eq!(cs.len(), 1, "conflicts on {}: {cs:?}", dev.id8());
    assert_eq!(cs[0].live, Path::new(live), "{cs:?}");
    cs[0].sibling.clone()
}

/// The plaintext `dev` shows for the sibling of `live`.
fn sibling_text(dev: &mut Device, live: &str, sibling: &Path) -> Vec<u8> {
    dev.engine
        .conflict_sides(SLUG, Path::new(live), sibling)
        .unwrap()
        .1
}

/// Locked B receives a Secret change and an ordinary one in the same commit:
/// the ordinary file applies and `main` advances, the Secret live file keeps
/// its old bytes, and B's later cycles never publish a revert of it. After
/// unlock the Secret file holds the new plaintext.
#[test]
fn locked_mac_keeps_syncing_ordinary_files() {
    let mut s = sealed_pair();
    s.b.engine.lock();
    write(&s.a, NPMRC, &fake_secret("npmrc-v2"));
    edit_line(&s.a, "CLAUDE.md", 1, "line 1 while B is locked");
    sync_not_error(&mut s.a, "A publishes");
    let incoming = main_blob(&s.a, SLUG, NPMRC);
    push_new(&s.a, &s.b, &s.e);
    let before = head(&s.b, SLUG);

    sync_not_error(&mut s.b, "locked B receives");
    assert!(
        text(&s.b, "CLAUDE.md").contains("line 1 while B is locked"),
        "the ordinary change did not apply on locked B"
    );
    assert_ne!(head(&s.b, SLUG), before, "B's main did not advance");
    assert_eq!(
        read(&s.b, NPMRC),
        fake_secret("npmrc-v1"),
        "locked B changed the Secret live file"
    );

    for round in 0..3 {
        sync_not_error(&mut s.b, &format!("locked B, round {round}"));
        push_new(&s.b, &s.a, &s.e);
        sync_not_error(&mut s.a, &format!("A, round {round}"));
        push_new(&s.a, &s.b, &s.e);
    }
    assert!(!unlocked(&s.b_key));
    assert_eq!(
        main_blob(&s.b, SLUG, NPMRC),
        incoming,
        "locked B committed over the held envelope"
    );
    assert_eq!(
        read(&s.a, NPMRC),
        fake_secret("npmrc-v2"),
        "locked B published a revert"
    );
    assert_no_sibling(&mut s.a);

    s.b.engine.unlock(PASSWORD).unwrap();
    dance_in(&mut s.a, &mut s.b, &s.e);
    assert_eq!(read(&s.b, NPMRC), fake_secret("npmrc-v2"));
    for dev in [&mut s.a, &mut s.b] {
        assert_no_sibling(dev);
    }
    assert_dir_eq(s.a.root.path(), s.b.root.path());
}

/// B joins the encrypted epoch while locked, over live Secret files that are
/// byte-equal to A's: nothing errors, and after unlock neither Mac has a
/// `.conflict-` file.
#[test]
fn locked_relink_over_identical_secrets_leaves_no_sibling() {
    let (mut a, mut b, a_key, b_key) = secret_start();
    let e = enable(&mut a, &a_key, PASSWORD);
    mirror_cloud_with(&a, &b, stale);
    dance_in(&mut a, &mut b, &e);
    assert_eq!(joined_id(&b).as_deref(), Some(&e["e-".len()..]));
    assert!(!unlocked(&b_key));
    assert_eq!(read(&b, NPMRC), fake_secret("npmrc-v1"));
    assert_eq!(read(&b, AUTH), fake_secret("auth-v1"));

    b.engine.unlock(PASSWORD).unwrap();
    dance_in(&mut a, &mut b, &e);
    for dev in [&mut a, &mut b] {
        assert_no_sibling(dev);
        assert_eq!(read(dev, NPMRC), fake_secret("npmrc-v1"));
        assert_eq!(read(dev, AUTH), fake_secret("auth-v1"));
    }
    assert_dir_eq(a.root.path(), b.root.path());
}

/// A new Mac links the encrypted project while locked and has no Secret
/// file: the ordinary files apply, the Secret ones wait, and no deletion of
/// them reaches A. After unlock its live files hold the plaintext.
#[test]
fn locked_new_mac_links_without_the_secret_file() {
    let (mut a, _b, a_key, _b_key) = secret_start();
    let e = enable(&mut a, &a_key, PASSWORD);
    let mut c = Device::new('c');
    c.engine.set_supported_format(2);
    let c_key = key_handle(&mut c);
    mirror_cloud(&a, &c);
    sync_not_error(&mut c, "C joins");
    assert_eq!(joined_id(&c).as_deref(), Some(&e["e-".len()..]));

    let st = c
        .engine
        .link_root(SLUG, c.root.path())
        .unwrap_or_else(|err| panic!("the locked link failed: {err:#}"));
    assert!(!matches!(st, RootStatus::Error(_)), "{st:?}");
    assert_eq!(read(&c, NOTES), NOTES_TEXT.as_bytes());
    assert!(!c.root.path().join(NPMRC).exists());

    for round in 0..3 {
        sync_not_error(&mut c, &format!("locked C, round {round}"));
        push_new(&c, &a, &e);
        sync_not_error(&mut a, &format!("A, round {round}"));
        push_new(&a, &c, &e);
    }
    assert!(!unlocked(&c_key));
    assert_eq!(
        read(&a, NPMRC),
        fake_secret("npmrc-v1"),
        "a deletion reached A"
    );
    assert_eq!(
        read(&a, AUTH),
        fake_secret("auth-v1"),
        "a deletion reached A"
    );
    assert_sealed(&c, SLUG, NPMRC);
    assert_sealed(&c, SLUG, AUTH);

    c.engine.unlock(PASSWORD).unwrap();
    dance_in(&mut a, &mut c, &e);
    assert_eq!(read(&c, NPMRC), fake_secret("npmrc-v1"));
    assert_eq!(read(&c, AUTH), fake_secret("auth-v1"));
    for dev in [&mut a, &mut c] {
        assert_no_sibling(dev);
    }
    assert_dir_eq(a.root.path(), c.root.path());
}

/// A wipes again with a new password while B is unlocked: B's approval
/// swaps in the new key and B then locks, and the Secret change that
/// follows is held, never an `Error` (`dance_in` panics on one). The new
/// password then applies it.
#[test]
fn locked_rewipe_holds_instead_of_failing() {
    let mut s = sealed_pair();
    assert!(unlocked(&s.b_key));
    let e2 = enable(&mut s.a, &s.a_key, NEW_PASSWORD);
    mirror_cloud(&s.a, &s.b);
    // R1: B joins only once approved with the new password; it locks again.
    s.b.engine.approve_rekey(NEW_PASSWORD).unwrap();
    assert_eq!(
        key_recipient(&s.b_key),
        epoch_json(&s.a, &e2)["recipient"],
        "B kept the old epoch's key"
    );
    s.b.engine.lock();
    dance_in(&mut s.a, &mut s.b, &e2);
    assert_eq!(joined_id(&s.b).as_deref(), Some(&e2["e-".len()..]));
    assert!(!unlocked(&s.b_key), "lock() did not lock");
    assert_eq!(read(&s.b, NPMRC), fake_secret("npmrc-v1"));

    write(&s.a, NPMRC, &fake_secret("npmrc-after-rewipe"));
    dance_in(&mut s.a, &mut s.b, &e2);
    assert_eq!(
        read(&s.b, NPMRC),
        fake_secret("npmrc-v1"),
        "locked B wrote a new version"
    );
    assert_eq!(
        read(&s.a, NPMRC),
        fake_secret("npmrc-after-rewipe"),
        "locked B published a revert"
    );

    s.b.engine.unlock(NEW_PASSWORD).unwrap();
    dance_in(&mut s.a, &mut s.b, &e2);
    assert_eq!(read(&s.b, NPMRC), fake_secret("npmrc-after-rewipe"));
    for dev in [&mut s.a, &mut s.b] {
        assert_no_sibling(dev);
    }
    assert_dir_eq(s.a.root.path(), s.b.root.path());
}

/// A adds a sensitive pattern; the setting reaches B before A's reseal does,
/// so both Macs reseal the same unchanged file. B merges A's envelope while
/// locked: its own side is a pure reseal, so no sibling reaches A, and after
/// unlock B has none either.
#[test]
fn locked_merge_of_equal_secrets_publishes_no_sibling() {
    let mut s = sealed_pair();
    s.b.engine.lock();
    let mut patterns = s.a.engine.sensitive_patterns();
    patterns.push(NOTES.to_string());
    s.a.engine.set_sensitive_patterns(patterns).unwrap();
    push_new(&s.a, &s.b, &format!("{}/_settings", s.e));

    sync_not_error(&mut s.b, "locked B reseals");
    assert_sealed(&s.b, SLUG, NOTES);
    sync_not_error(&mut s.a, "A reseals");
    assert_sealed(&s.a, SLUG, NOTES);
    assert_ne!(
        main_blob(&s.a, SLUG, NOTES),
        main_blob(&s.b, SLUG, NOTES),
        "the two reseals are not two envelopes"
    );

    push_new(&s.a, &s.b, &s.e);
    sync_not_error(&mut s.b, "locked B merges A's envelope");
    push_new(&s.b, &s.a, &s.e);
    sync_not_error(&mut s.a, "A merges B's merge");
    assert!(!unlocked(&s.b_key));
    assert_no_sibling(&mut s.a);
    assert_eq!(read(&s.a, NOTES), NOTES_TEXT.as_bytes());

    s.b.engine.unlock(PASSWORD).unwrap();
    dance_in(&mut s.a, &mut s.b, &s.e);
    for dev in [&mut s.a, &mut s.b] {
        assert_no_sibling(dev);
        assert_eq!(read(dev, NOTES), NOTES_TEXT.as_bytes(), "{}", dev.id8());
    }
    assert_dir_eq(s.a.root.path(), s.b.root.path());
}

/// A edits a Secret file; locked B edits it too, later, so B wins. B merges
/// A's commit while still locked and publishes A's envelope as a sibling in
/// that cycle: A sees the conflict before B ever unlocks, A's edit intact.
#[test]
fn locked_edit_racing_a_peer_edit_publishes_the_sibling_at_once() {
    let mut s = sealed_pair();
    s.b.engine.lock();
    let (on_a, on_b) = (fake_secret("edit-on-a"), fake_secret("edit-on-b"));
    write(&s.a, NPMRC, &on_a);
    sync_not_error(&mut s.a, "A edits");
    let a_envelope = main_blob(&s.a, SLUG, NPMRC);
    // The winner is decided by commit time (1 s resolution).
    std::thread::sleep(Duration::from_secs(2));
    write(&s.b, NPMRC, &on_b);
    sync_not_error(&mut s.b, "locked B edits");
    assert_sealed(&s.b, SLUG, NPMRC);

    push_new(&s.a, &s.b, &s.e);
    sync_not_error(&mut s.b, "locked B merges A's edit");
    assert_eq!(read(&s.b, NPMRC), on_b, "B's newer edit is not live on B");
    let sibling = the_sibling(&mut s.b, NPMRC);
    assert_eq!(
        main_blob(&s.b, SLUG, &sibling),
        a_envelope,
        "B's sibling is not A's envelope as is"
    );

    push_new(&s.b, &s.a, &s.e);
    sync_not_error(&mut s.a, "A receives B's merge");
    assert!(!unlocked(&s.b_key), "B unlocked before A saw the conflict");
    assert_eq!(read(&s.a, NPMRC), on_b, "B's newer edit is not live on A");
    let on_a_side = the_sibling(&mut s.a, NPMRC);
    assert_eq!(on_a_side, sibling);
    assert_eq!(main_blob(&s.a, SLUG, &sibling), a_envelope);
    assert_eq!(
        sibling_text(&mut s.a, NPMRC, &sibling),
        on_a,
        "A's edit was lost"
    );

    s.b.engine.unlock(PASSWORD).unwrap();
    dance_in(&mut s.a, &mut s.b, &s.e);
    assert_eq!(read(&s.b, NPMRC), on_b);
    assert_eq!(the_sibling(&mut s.b, NPMRC), sibling);
    assert_eq!(sibling_text(&mut s.b, NPMRC, &sibling), on_a);
    assert_dir_eq(s.a.root.path(), s.b.root.path());
}

/// B holds a Secret file while an evicted ordinary file keeps B's journal
/// pending (as in `a_peer_edit_waits_for_an_evicted_file`). Unlocking while
/// the file is still away leaves the Secret file held and the root on the
/// evicted-file status; once the file is back, the journal finishes, the
/// held change applies, the fetch brings A's newer edit, and no sibling
/// appears anywhere.
#[test]
fn locked_unlock_with_a_pending_journal_still_applies_held() {
    let mut s = sealed_pair();
    s.b.engine.lock();
    write(&s.a, NPMRC, &fake_secret("npmrc-v2"));
    sync_not_error(&mut s.a, "A edits the Secret file");
    push_new(&s.a, &s.b, &s.e);
    sync_not_error(&mut s.b, "locked B holds it");
    assert_eq!(read(&s.b, NPMRC), fake_secret("npmrc-v1"));

    evict(&s.b, "agents", "x.md");
    sync_not_error(&mut s.b, "B after the eviction");
    write(&s.a, "agents/x.md", b"agent x, edited by A\n");
    sync_not_error(&mut s.a, "A edits the evicted file");
    push_new(&s.a, &s.b, &s.e);
    s.b.engine.sync_all().unwrap();
    assert!(!s.b.root.path().join("agents/x.md").exists());

    write(&s.a, NPMRC, &fake_secret("npmrc-v3"));
    sync_not_error(&mut s.a, "A edits the Secret file again");
    push_new(&s.a, &s.b, &s.e);

    s.b.engine.unlock(PASSWORD).unwrap();
    match statuses(&mut s.b).as_slice() {
        [(_, RootStatus::Error(m))] => assert!(
            m.contains("agents/x.md") && !m.contains(NPMRC),
            "not the evicted-file status: {m}"
        ),
        other => panic!("B does not show the evicted-file status: {other:?}"),
    }
    assert_eq!(
        read(&s.b, NPMRC),
        fake_secret("npmrc-v1"),
        "the held file applied behind a pending journal"
    );
    assert_no_sibling(&mut s.b);

    materialise(&s.b, "agents", "x.md", b"agent x\n");
    dance_in(&mut s.a, &mut s.b, &s.e);
    assert_eq!(read(&s.b, "agents/x.md"), b"agent x, edited by A\n");
    assert_eq!(read(&s.b, NPMRC), fake_secret("npmrc-v3"));
    for dev in [&mut s.a, &mut s.b] {
        assert_no_sibling(dev);
    }
    assert_dir_eq(s.a.root.path(), s.b.root.path());
}

/// B holds a Secret file and the user edits it while B is locked: the edit
/// is captured, and a sibling byte-equal to the incoming envelope is
/// published in that cycle and reaches A before B unlocks. After unlock B
/// keeps its edit and the sibling opens to the incoming plaintext.
#[test]
fn locked_edit_of_a_held_file_keeps_the_edit_and_adds_a_sibling() {
    let mut s = sealed_pair();
    s.b.engine.lock();
    let (incoming, on_b) = (fake_secret("incoming"), fake_secret("edit-on-b"));
    write(&s.a, NPMRC, &incoming);
    sync_not_error(&mut s.a, "A edits");
    let envelope = main_blob(&s.a, SLUG, NPMRC);
    push_new(&s.a, &s.b, &s.e);
    sync_not_error(&mut s.b, "locked B holds A's edit");
    assert_eq!(read(&s.b, NPMRC), fake_secret("npmrc-v1"));

    write(&s.b, NPMRC, &on_b);
    sync_not_error(&mut s.b, "locked B captures its edit");
    assert_sealed(&s.b, SLUG, NPMRC);
    let sibling = the_sibling(&mut s.b, NPMRC);
    assert_eq!(
        main_blob(&s.b, SLUG, &sibling),
        envelope,
        "the sibling is not the incoming envelope as is"
    );

    push_new(&s.b, &s.a, &s.e);
    sync_not_error(&mut s.a, "A receives B's edit");
    assert!(!unlocked(&s.b_key), "B unlocked before A saw the sibling");
    assert_eq!(read(&s.a, NPMRC), on_b);
    assert_eq!(the_sibling(&mut s.a, NPMRC), sibling);
    assert_eq!(main_blob(&s.a, SLUG, &sibling), envelope);
    assert_eq!(sibling_text(&mut s.a, NPMRC, &sibling), incoming);

    s.b.engine.unlock(PASSWORD).unwrap();
    dance_in(&mut s.a, &mut s.b, &s.e);
    assert_eq!(read(&s.b, NPMRC), on_b, "B lost its local edit");
    assert_eq!(the_sibling(&mut s.b, NPMRC), sibling);
    assert_eq!(sibling_text(&mut s.b, NPMRC, &sibling), incoming);
    assert_dir_eq(s.a.root.path(), s.b.root.path());
}
