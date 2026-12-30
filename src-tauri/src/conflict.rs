//! Deterministic conflict resolution and sibling files.
//!
//! Two devices merge each other's history without talking to each other, so
//! the resolution has to be a *function of the two commits* — anything that
//! depends on which side is running it makes the devices disagree, and two
//! trees that disagree re-merge each other forever.
//!
//! The policy, computed identically on both sides:
//!
//! - one winner per merge (not per file): the newer commit, tie broken by the
//!   larger commit hash;
//! - except in a root-edit reconcile (`Transaction::reconcile`), a merge only
//!   one device makes: there the already-merged target always wins
//!   ([`Winner::Theirs`]) and the racing root edit becomes the sibling;
//! - the winner's blob becomes the live file, so no git conflict marker ever
//!   reaches a tracked path;
//! - the loser's bytes are committed next to it as
//!   `<stem>.conflict-<loser id8>-<blob7>.<ext>`, which carries both the
//!   losing device and the losing blob so a repeated or three-way conflict
//!   adds a sibling instead of overwriting one.
//!
//! Everything here runs against the transaction worktree ([`Transaction`]);
//! `main` and its staging worktree are finalized later, by the transaction.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};

use crate::crypt;
use crate::git::Git;
use crate::mirror;
use crate::portable::{self, Excluded};
use crate::project::{self, EntryList};
use crate::repo::{self, Transaction, Winner};

/// Separator between a live name and the generated conflict suffix.
const DELIM: &str = ".conflict-";
/// Characters of the losing device id in a sibling name.
const ID8: usize = 8;
/// Characters of the losing blob's git id in a sibling name.
const BLOB7: usize = 7;

/// A sibling holding the bytes that lost one merge.
#[derive(Debug, Clone, PartialEq)]
pub struct Conflict {
    pub live: PathBuf,
    pub sibling: PathBuf,
    pub loser_id8: String,
}

/// Where the loser's bytes go for `live`.
///
/// `CLAUDE.md` → `CLAUDE.conflict-<id8>-<blob7>.md`, `Makefile` →
/// `Makefile.conflict-<id8>-<blob7>`. The directory is preserved, so two roots
/// with the same file name never collide.
pub fn sibling_name(live: &Path, loser_id8: &str, blob7: &str) -> PathBuf {
    let name = live
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, ext) = split_name(&name);
    let mut out = format!("{stem}{DELIM}{loser_id8}-{blob7}");
    if let Some(ext) = ext {
        out.push('.');
        out.push_str(ext);
    }
    match live.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(out),
        _ => PathBuf::from(out),
    }
}

/// Does this device's side of the merge win?
///
/// Both devices run this over the same two commits and must reach opposite
/// answers. Committer time decides; on a tie the larger commit hash wins,
/// which is arbitrary but identical everywhere.
pub fn winner_is_ours(git: &Git, their_ref: &str) -> Result<bool> {
    let ours = commit_time(git, "HEAD")?;
    let theirs = commit_time(git, their_ref)?;
    if ours != theirs {
        return Ok(ours > theirs);
    }
    let ours = head_id(git, "HEAD")?;
    let theirs = head_id(git, their_ref)?;
    Ok(ours > theirs)
}

/// Resolve every unmerged index entry left by a failed `git merge`.
///
/// Returns the live paths that gained a sibling. The winner is computed once:
/// a merge that split its files between the two sides would leave the devices
/// with different trees.
pub fn resolve_index(
    git: &Git,
    their_ref: &str,
    my_id: &str,
    their_id: &str,
    winner: Winner,
) -> Result<Vec<PathBuf>> {
    let ours_win = match winner {
        Winner::Newer => winner_is_ours(git, their_ref)?,
        Winner::Theirs => false,
    };
    let loser_id8 = short8(if ours_win { their_id } else { my_id })?;
    let unheld = Unheld::read(git)?;
    let mut out = Vec::new();
    for (code, name) in unmerged(git)? {
        // Only Windows and macOS list a name that is not UTF-8 (see `parse_status`),
        // and it can hold none: settled in the index only.
        let live = match std::str::from_utf8(&name) {
            Ok(name) => resolve_one(git, &code, name, ours_win, loser_id8, &unheld)?,
            Err(_) => resolve_unheld(git, &code, &name, ours_win, loser_id8, &unheld)?,
        };
        out.extend(live);
    }
    Ok(out)
}

/// Every committed sibling in this worktree, with the live path it belongs to.
///
/// A tracked file whose name merely contains `.conflict-` but does not carry a
/// well-formed suffix is a user's own file, not a conflict.
///
/// Windows and macOS: a conflict whose live path or sibling this computer cannot hold
/// is not listed here, so it is never offered for resolution: resolving it
/// would write that name. The device that can hold it resolves it.
pub fn list(git: &Git) -> Result<Vec<Conflict>> {
    let names = raw(git, &["ls-files", "-z"])?;
    let fields = split_nul(&names);
    #[cfg(any(windows, target_os = "macos"))]
    let unheld = Excluded::here(&git.repo, fields.iter().copied());
    let mut out = Vec::new();
    for field in fields {
        let Ok(s) = std::str::from_utf8(field) else {
            continue;
        };
        // Exact on unix; on Windows a name it cannot hold is no conflict here.
        let Ok(p) = portable::rel_path(s) else {
            continue;
        };
        if let Some(c) = parse_sibling(&p) {
            #[cfg(any(windows, target_os = "macos"))]
            if cannot_hold(&unheld, &c.live)
                .or_else(|| unheld.issue(field))
                .is_some()
            {
                continue;
            }
            out.push(c);
        }
    }
    Ok(out)
}

/// Windows and macOS: why `rel` cannot be held here, by its own name or by `unheld`.
#[cfg(any(windows, target_os = "macos"))]
fn cannot_hold(unheld: &Excluded, rel: &Path) -> Option<portable::NameIssue> {
    let name = portable::git_rel(rel);
    #[cfg(windows)]
    if let Some(issue) = portable::name_issue(&name) {
        return Some(issue);
    }
    unheld.issue(name.as_bytes())
}

/// Record a user's resolution of `live` in the transaction worktree.
///
/// Only siblings that parse back to exactly this live path — same directory,
/// same stem, same extension — are dropped, so resolving `settings.json`
/// cannot delete a sibling of `settings.md` or of `sub/settings.json`.
/// `main` is untouched; the transaction finalizes it after guarded apply.
///
/// With the transaction's codec sealing (a recipient is set), `content` is
/// committed sealed when `live` is Secret or its staged blob already is an
/// envelope (sticky), unless `content` is an envelope itself.
///
/// Windows and macOS: refused for a live path or sibling this computer cannot hold
/// (see [`list`]); nothing is written.
pub fn resolve(tx: &Transaction, live: &Path, siblings: &[PathBuf], content: &[u8]) -> Result<()> {
    let live_spec = pathspec(live)?;
    #[cfg(any(windows, target_os = "macos"))]
    {
        let unheld = repo::excluded(&tx.git, &[])?;
        for rel in std::iter::once(live).chain(siblings.iter().map(PathBuf::as_path)) {
            if let Some(issue) = cannot_hold(&unheld, rel) {
                bail!("{}", portable::cannot_exist(&portable::git_rel(rel), issue));
            }
        }
    }
    let path = tx.worktree.join(live);
    let sealed = match tx.codec() {
        Some(codec) => match codec.recipient.as_ref() {
            Some(recipient)
                if !crypt::is_envelope(content)
                    && (codec.is_secret(live) || staged_envelope(&path)) =>
            {
                Some(codec.seal(live, recipient, content)?)
            }
            _ => None,
        },
        None => None,
    };
    write_regular(&tx.worktree, &path, sealed.as_deref().unwrap_or(content))?;
    for sibling in siblings {
        match parse_sibling(sibling) {
            Some(c) if c.live == live => {}
            _ => continue,
        }
        tx.git
            .ok(&["rm", "-q", "--cached", "--", &pathspec(sibling)?])?;
        let path = tx.worktree.join(sibling);
        if let Err(e) = fs::remove_file(&path) {
            if e.kind() != std::io::ErrorKind::NotFound {
                return Err(e).with_context(|| format!("removing {}", path.display()));
            }
        }
    }
    // A mode-120000 entry written over keeps its mode on `add`. Unstaged,
    // the path is untracked: `-f`, so a copied `.gitignore` cannot drop it.
    repo::unstage_overwritten_links(&tx.git, &tx.worktree, std::slice::from_ref(&live_spec))?;
    tx.git.ok(&["add", "-f", "--", &live_spec])?;
    tx.git
        .ok(&["commit", "-m", &format!("resolve {}", live.display())])?;
    Ok(())
}

/// Whether the regular file at `path` (a transaction worktree's staged
/// copy) is an envelope. A symlink or a missing file is not.
fn staged_envelope(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|md| md.is_file())
        && fs::read(path).is_ok_and(|b| crypt::is_envelope(&b))
}

// --- presence: delete vs re-add -------------------------------------------

/// Seconds within which a delete and a re-add count as simultaneous; a tie
/// keeps the file.
pub const PRESENCE_TIE_SECS: i64 = 5;

/// Apply the newer-wins presence rule to an in-progress merge.
///
/// git keeps a path one side deleted only when the other side changed it,
/// so a restore with the base's bytes loses to an older delete, and an add
/// that another device deletes later survives. For every path one side
/// deleted since the merge-bases and exactly one tip still holds, each
/// side's last user event on it since the bases is weighed: the holder's
/// and the deleter's. The rule acts only when the holder's last event is a
/// present one and the deleter's is a delete; otherwise git's result
/// stands. A present event at least as new as the delete (minus
/// [`PRESENCE_TIE_SECS`]) keeps or restores the path, otherwise it is
/// removed, but only when the merged blob and mode are what the deleter
/// saw. A modification always beats a deletion.
///
/// Holder and deleter are named by the tips' contents and each side's
/// events are the [`repo::user_events`] of `<tip> ^<bases>`, so the
/// outcome does not depend on which side is HEAD and both devices reach
/// the same tree. Without a merge-base nothing is done: every old delete
/// would be in range. Returns the paths it changed in the index and
/// worktree.
pub fn settle_presence(
    g: &Git,
    ours: &str,
    theirs: &str,
    entries: &EntryList,
) -> Result<Vec<PathBuf>> {
    let tips = [head_id(g, ours)?, head_id(g, theirs)?];
    let bases = merge_bases(g, &tips[0], &tips[1])?;
    if bases.is_empty() {
        return Ok(Vec::new());
    }
    let nots: Vec<String> = bases.iter().map(|b| format!("^{b}")).collect();

    let mut args = vec!["--diff-filter=D", "--end-of-options", &tips[0], &tips[1]];
    args.extend(nots.iter().map(String::as_str));
    args.push("--");
    let deleted: BTreeSet<PathBuf> = repo::user_events(g, &args)?
        .into_iter()
        .flat_map(|(_, changes)| changes)
        .filter(|(rel, change)| *change == Some(None) && entries.contains_rel(rel))
        .map(|(rel, _)| rel)
        .collect();
    if deleted.is_empty() {
        return Ok(Vec::new());
    }
    let holders = one_sided(g, &tips)?;
    let candidates: Vec<(PathBuf, usize)> = deleted
        .into_iter()
        .filter_map(|rel| holders.get(&rel).map(|&h| (rel, h)))
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let last = [
        last_events(g, &tips[0], &nots)?,
        last_events(g, &tips[1], &nots)?,
    ];
    // Windows and macOS: a name this computer cannot hold is settled in the index only.
    let unheld = repo::excluded_here(g, &[&tips[0], &tips[1]])?;
    let mut changed = Vec::new();
    for (rel, holder) in candidates {
        let (Some(h), Some(d)) = (last[holder].get(&rel), last[1 - holder].get(&rel)) else {
            continue;
        };
        if !h.present || d.present {
            continue;
        }
        let index_only =
            !unheld.is_empty() && unheld.issue(portable::git_rel(&rel).as_bytes()).is_some();
        if settle_path(
            g,
            &rel,
            &tips[holder],
            h.time >= d.time - PRESENCE_TIE_SECS,
            &d.commit,
            index_only,
        )? {
            changed.push(rel);
        }
    }
    Ok(changed)
}

/// A side's last user event on one path.
struct LastEvent {
    time: i64,
    present: bool,
    commit: String,
}

/// The last user event on each path in `tip ^<bases>`. The newest time
/// wins; at an equal time a present event beats a delete (as a tie keeps
/// the file), then the larger commit id, so the choice never depends on
/// log order.
fn last_events(g: &Git, tip: &str, nots: &[String]) -> Result<HashMap<PathBuf, LastEvent>> {
    let mut args = vec!["--end-of-options", tip];
    args.extend(nots.iter().map(String::as_str));
    args.push("--");
    let mut map: HashMap<PathBuf, LastEvent> = HashMap::new();
    for (event, changes) in repo::user_events(g, &args)? {
        for (rel, change) in changes {
            let Some(blob) = change else {
                continue;
            };
            let e = LastEvent {
                time: event.time,
                present: blob.is_some(),
                commit: event.commit.clone(),
            };
            let newer = map.get(&rel).is_none_or(|old| {
                (e.time, e.present, &e.commit) > (old.time, old.present, &old.commit)
            });
            if newer {
                map.insert(rel, e);
            }
        }
    }
    Ok(map)
}

/// Make the index agree with the decision for one candidate. `holder` is
/// the tip that still has `rel`; `deleter` is the commit of the deleting
/// side's last event on it. With `index_only` (Windows and macOS, a name this
/// computer cannot hold) the worktree is never written: the holder's entry
/// is added skip-worktree, or the entry is removed from the index.
fn settle_path(
    g: &Git,
    rel: &Path,
    holder: &str,
    want_present: bool,
    deleter: &str,
    index_only: bool,
) -> Result<bool> {
    let spec = pathspec(rel)?;
    let staged = entry_at(g, &["ls-files", "-s", "-z", "--", &spec], rel)?;
    if want_present {
        if staged.is_some() {
            return Ok(false);
        }
        if index_only {
            let listing = [
                "ls-tree",
                "-r",
                "-z",
                "--end-of-options",
                holder,
                "--",
                &spec,
            ];
            let (mode, object) = entry_at(g, &listing, rel)?
                .ok_or_else(|| anyhow!("{} is not in {holder}", rel.display()))?;
            add_index_only(g, &mode, &object, portable::git_rel(rel).as_bytes())?;
        } else {
            // git 2.34 (Ubuntu 22.04) rejects `--end-of-options` on checkout.
            // A resolved object name cannot be read as an option.
            let commit = g
                .rev(&format!("{holder}^{{commit}}"))
                .ok_or_else(|| anyhow!("{holder} is not a commit"))?;
            g.ok(&["checkout", &commit, "--", &spec])?;
        }
        return Ok(true);
    }
    // Only an informed delete removes: the deleter saw these exact bytes
    // and mode. Anything else is a modification, which wins.
    let Some(staged) = staged else {
        return Ok(false);
    };
    let parent = format!("{deleter}^");
    let seen = entry_at(
        g,
        &[
            "ls-tree",
            "-r",
            "-z",
            "--end-of-options",
            &parent,
            "--",
            &spec,
        ],
        rel,
    )?;
    if seen != Some(staged) {
        return Ok(false);
    }
    if index_only {
        remove_index_only(g, portable::git_rel(rel).as_bytes())?;
    } else {
        g.ok(&["rm", "-q", "-f", "--", &spec])?;
    }
    Ok(true)
}

/// `(mode, object)` of `rel` in an `ls-files -s -z` or `ls-tree -z`
/// listing. An unmerged index entry is an error: this runs after
/// [`resolve_index`].
fn entry_at(g: &Git, args: &[&str], rel: &Path) -> Result<Option<(String, String)>> {
    let mut found = None;
    for record in split_nul(&raw(g, args)?) {
        // ls-files: "<mode> <object> <stage>\t<path>";
        // ls-tree: "<mode> <type> <object>\t<path>".
        let Some(tab) = record.iter().position(|b| *b == b'\t') else {
            continue;
        };
        // A name with no path form here cannot be `rel`.
        match crate::portable::rel_path_bytes(&record[tab + 1..]) {
            Ok(p) if p == rel => {}
            _ => continue,
        }
        let meta = String::from_utf8_lossy(&record[..tab]);
        let f: Vec<&str> = meta.split(' ').collect();
        let (mode, object) = match (args[0], f.as_slice()) {
            ("ls-files", [mode, object, "0"]) => (mode, object),
            ("ls-files", _) => bail!("{} is unmerged", rel.display()),
            (_, [mode, _, object]) => (mode, object),
            _ => continue,
        };
        found = Some((mode.to_string(), object.to_string()));
    }
    Ok(found)
}

/// Regular files present in exactly one tip, mapped to the index of that
/// tip in `tips`.
fn one_sided(g: &Git, tips: &[String; 2]) -> Result<HashMap<PathBuf, usize>> {
    let out = raw(
        g,
        &[
            "diff-tree",
            "-r",
            "-z",
            "--no-renames",
            "--no-abbrev",
            "--diff-filter=AD",
            "--end-of-options",
            &tips[0],
            &tips[1],
            "--",
        ],
    )?;
    let mut map = HashMap::new();
    let mut fields = out.split(|b| *b == 0);
    while let Some(meta) = fields.next() {
        let Some(path) = fields.next() else {
            break;
        };
        // ":<old mode> <new mode> <old oid> <new oid> <status>"
        let meta = String::from_utf8_lossy(meta.strip_prefix(b":").unwrap_or(meta));
        let f: Vec<&str> = meta.split(' ').collect();
        let holder = match f.as_slice() {
            [old, _, _, _, "D"] if old.starts_with("100") => 0,
            [_, new, _, _, "A"] if new.starts_with("100") => 1,
            _ => continue,
        };
        // Exact on unix; on Windows a name it cannot hold is left alone.
        let Ok(rel) = crate::portable::rel_path_bytes(path) else {
            continue;
        };
        map.insert(rel, holder);
    }
    Ok(map)
}

/// Every merge-base of two commits; empty for unrelated histories.
pub(crate) fn merge_bases(g: &Git, a: &str, b: &str) -> Result<Vec<String>> {
    let out = g.run(&["merge-base", "--all", "--end-of-options", a, b])?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    match out.status.code() {
        Some(0) => Ok(stdout.lines().map(str::to_string).collect()),
        Some(1) if stdout.trim().is_empty() => Ok(Vec::new()),
        _ => bail!(
            "git merge-base failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

// --- one unmerged entry ----------------------------------------------------

/// The whole policy table. Every unmerged state git can produce is named here;
/// anything else is an error, because silently skipping an entry leaves the
/// index unmerged and the cycle stalls with no way to see why.
fn resolve_one(
    git: &Git,
    code: &str,
    name: &str,
    ours_win: bool,
    loser_id8: &str,
    unheld: &Unheld,
) -> Result<Option<PathBuf>> {
    if unheld.keeps_out(name) {
        return resolve_unheld(git, code, name.as_bytes(), ours_win, loser_id8, unheld);
    }
    let path = portable::rel_path(name)?;
    let path = path.as_path();
    let spec = pathspec(path)?;
    match code {
        // Include-list: union the two blobs. Never consults ours_win, never
        // writes a sibling. Guarded on the status so AU/UA/UD/DU/DD still
        // reach the existing one-sided arms — stage_blob bails when only one
        // side has a blob.
        "UU" | "AA" if path == Path::new(project::PROJECT_FILE) => {
            let ours = raw(git, &["cat-file", "blob", &stage_blob(git, path, 2)?])?;
            let theirs = raw(git, &["cat-file", "blob", &stage_blob(git, path, 3)?])?;
            let merged = project::merge(&project::parse(&ours)?, &project::parse(&theirs)?);
            write_regular(&git.repo, &git.repo.join(path), &merged.to_bytes()?)?;
            git.ok(&["add", "--", &spec])?;
            Ok(None)
        }
        // Both sides have a blob: winner lives, loser is preserved beside it.
        "UU" | "AA" => {
            let (win, win_stage, lose) = if ours_win {
                ("--ours", 2, 3)
            } else {
                ("--theirs", 3, 2)
            };
            let mode = mode_to_keep(git, path, win_stage)?;
            git.ok(&["checkout", win, "--", &spec])?;
            let blob = stage_blob(git, path, lose)?;
            let sibling = sibling_name(path, loser_id8, &blob[..BLOB7]);
            let sibling_git = portable::git_rel(&sibling);
            if unheld.keeps_out_sibling(sibling_git.as_bytes()) {
                // The mode a fresh sibling file gets everywhere else.
                add_index_only(git, "100644", &blob, sibling_git.as_bytes())?;
                git.ok(&["add", "--", &spec])?;
            } else {
                let bytes = raw(git, &["cat-file", "blob", &blob])?;
                write_regular(&git.repo, &git.repo.join(&sibling), &bytes)?;
                git.ok(&["add", "--", &spec, &pathspec(&sibling)?])?;
            }
            keep_mode(git, path, mode)?;
            Ok(Some(path.to_path_buf()))
        }
        // Only our side has a blob; the worktree already holds it. Windows and macOS:
        // not after a merge into a scratch work tree (`repo::merge_into`),
        // so it is written from stage 2 first.
        "AU" | "UD" => {
            if cfg!(any(windows, target_os = "macos")) {
                git.ok(&["checkout", "--ours", "--", &spec])?;
            }
            git.ok(&["add", "--", &spec])?;
            Ok(None)
        }
        // Only their side has a blob.
        "UA" | "DU" => {
            let mode = mode_to_keep(git, path, 3)?;
            git.ok(&["checkout", "--theirs", "--", &spec])?;
            git.ok(&["add", "--", &spec])?;
            keep_mode(git, path, mode)?;
            Ok(None)
        }
        // Neither side kept it.
        "DD" => {
            git.ok(&["rm", "-q", "--cached", "--", &spec])?;
            Ok(None)
        }
        _ => bail!("unhandled merge state {code} for {}", path.display()),
    }
}

/// [`resolve_one`] for a conflicted name this computer cannot hold
/// (Windows and macOS): the same table, settled in the index only. The winner's
/// entry (with its stage's mode) and the loser's sibling (`100644`, the
/// mode a fresh file gets on a Mac) are added skip-worktree and never
/// written; a sibling this computer can hold is written like any other.
/// `name` is git's raw name, which need not be UTF-8. Stages are read from
/// the exact names of `ls-files -s -z`, never through a pathspec, which
/// turns a `\` into `/` on Windows.
fn resolve_unheld(
    git: &Git,
    code: &str,
    name: &[u8],
    ours_win: bool,
    loser_id8: &str,
    unheld: &Unheld,
) -> Result<Option<PathBuf>> {
    let shown = String::from_utf8_lossy(name);
    let stage = |n: usize| {
        unheld
            .stage(name, n)
            .ok_or_else(|| anyhow!("no stage {n} for {shown} in the merged index"))
    };
    match code {
        // Unreachable through the engine, which holds a peer's bundle that
        // would keep the include-list out (`Repo::held_bundle`): its union
        // needs the file.
        "UU" | "AA" if name == project::PROJECT_FILE.as_bytes() => {
            bail!("{shown} cannot be merged here")
        }
        "UU" | "AA" => {
            let (win, lose) = if ours_win { (2, 3) } else { (3, 2) };
            let (mode, blob) = stage(win)?;
            let (_, lost) = stage(lose)?;
            let sibling = sibling_git_name(name, loser_id8, &lost[..BLOB7]);
            add_index_only(git, &mode, &blob, name)?;
            match utf8_rel(&sibling).filter(|_| !unheld.keeps_out_sibling(&sibling)) {
                Some(rel) => {
                    let bytes = raw(git, &["cat-file", "blob", &lost])?;
                    write_regular(&git.repo, &git.repo.join(&rel), &bytes)?;
                    git.ok(&["add", "--", &pathspec(&rel)?])?;
                }
                None => add_index_only(git, "100644", &lost, &sibling)?,
            }
            Ok(utf8_rel(name))
        }
        "AU" | "UD" => {
            let (mode, blob) = stage(2)?;
            add_index_only(git, &mode, &blob, name)?;
            Ok(None)
        }
        "UA" | "DU" => {
            let (mode, blob) = stage(3)?;
            add_index_only(git, &mode, &blob, name)?;
            Ok(None)
        }
        "DD" => {
            remove_index_only(git, name)?;
            Ok(None)
        }
        _ => bail!("unhandled merge state {code} for {shown}"),
    }
}

/// The path form of git name `name`, when it is UTF-8 and this computer
/// has one ([`portable::rel_path`]).
fn utf8_rel(name: &[u8]) -> Option<PathBuf> {
    portable::rel_path(std::str::from_utf8(name).ok()?).ok()
}

/// [`sibling_name`] on git's raw `/`-joined form of a name, which need not
/// be a path here (`docs\x.md` is one file name) nor UTF-8.
fn sibling_git_name(name: &[u8], loser_id8: &str, blob7: &str) -> Vec<u8> {
    let (dir, file) = match name.iter().rposition(|b| *b == b'/') {
        Some(i) => (Some(&name[..i]), &name[i + 1..]),
        None => (None, name),
    };
    // `split_name`'s rule: the last `.`, neither first nor last.
    let (stem, ext) = match file.iter().rposition(|b| *b == b'.') {
        Some(i) if i > 0 && i + 1 < file.len() => (&file[..i], Some(&file[i + 1..])),
        _ => (file, None),
    };
    let mut out = Vec::new();
    if let Some(dir) = dir {
        out.extend_from_slice(dir);
        out.push(b'/');
    }
    out.extend_from_slice(stem);
    out.extend_from_slice(format!("{DELIM}{loser_id8}-{blob7}").as_bytes());
    if let Some(ext) = ext {
        out.push(b'.');
        out.extend_from_slice(ext);
    }
    out
}

/// Put `<mode> <object>` at git name `name` as a resolved (stage 0) entry,
/// replacing its unmerged stages, without writing the worktree. The name
/// goes through `update-index -z --index-info` on stdin, which takes it
/// exactly (verified against git 2.56.1, also for `docs\x.md` beside
/// `docs/x.md` and for a name that is not UTF-8). The skip-worktree bit is
/// set by path, which Git for Windows would turn from `docs\x.md` into
/// `docs/x.md` (also through `--stdin`): such a name, or one that is not
/// UTF-8 and so has no argument form, gets its bit from the sparse
/// patterns at the transaction's next checkout (`sparse-checkout
/// reapply`), which matches it exactly.
fn add_index_only(git: &Git, mode: &str, object: &str, name: &[u8]) -> Result<()> {
    index_info(git, format!("{mode} {object}"), name)?;
    if let Ok(text) = std::str::from_utf8(name) {
        if !text.contains('\\') {
            git.ok(&["update-index", "--skip-worktree", "--", text])?;
        }
    }
    Ok(())
}

/// Drop git name `name` (every stage of it) from the index without
/// touching the worktree: a mode-0 `--index-info` record (see
/// [`add_index_only`]), so `docs\x.md` never drops `docs/x.md`.
fn remove_index_only(git: &Git, name: &[u8]) -> Result<()> {
    index_info(git, format!("0 {}", "0".repeat(40)), name)
}

/// One `update-index -z --index-info` record, `<meta>\t<name>`. git skips
/// a path it refuses with a warning and exit 0, so that is an error here.
fn index_info(git: &Git, meta: String, name: &[u8]) -> Result<()> {
    let mut record = meta.into_bytes();
    record.push(b'\t');
    record.extend_from_slice(name);
    record.push(0);
    let args = ["update-index", "-z", "--index-info"];
    let out = git.run_input(&args, &record)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() || stderr.contains("Ignoring path") {
        bail!(
            "git {args:?} for {} failed ({}): {}",
            String::from_utf8_lossy(name),
            out.status,
            stderr.trim()
        );
    }
    Ok(())
}

/// Windows and macOS: the conflicted index's raw names and stages, and the names in
/// it this computer cannot hold. Empty elsewhere, where nothing is read and
/// nothing is kept out.
#[derive(Default)]
struct Unheld {
    worktree: PathBuf,
    names: Vec<Vec<u8>>,
    excluded: Excluded,
    /// `(mode, object)` of stages 1–3 of each unmerged name.
    stages: HashMap<Vec<u8>, [Option<(String, String)>; 3]>,
}

impl Unheld {
    #[cfg(not(any(windows, target_os = "macos")))]
    fn read(_git: &Git) -> Result<Unheld> {
        Ok(Unheld::default())
    }

    #[cfg(any(windows, target_os = "macos"))]
    fn read(git: &Git) -> Result<Unheld> {
        let listing = raw(git, &["ls-files", "-s", "-z"])?;
        let mut out = Unheld {
            worktree: git.repo.clone(),
            ..Unheld::default()
        };
        for record in split_nul(&listing) {
            // "<mode> <object> <stage>\t<name>"
            let Some(tab) = record.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let name = record[tab + 1..].to_vec();
            let meta = String::from_utf8_lossy(&record[..tab]);
            if let [mode, object, stage] = meta.split(' ').collect::<Vec<_>>().as_slice() {
                if let Ok(n @ 1..=3) = stage.parse::<usize>() {
                    let slot = out.stages.entry(name.clone()).or_default();
                    slot[n - 1] = Some((mode.to_string(), object.to_string()));
                }
            }
            out.names.push(name);
        }
        out.excluded = Excluded::here(&git.repo, out.names.iter().map(Vec::as_slice));
        Ok(out)
    }

    /// Whether the conflicted `name` is one this computer cannot hold: no
    /// path form here, or excluded. Never elsewhere.
    fn keeps_out(&self, name: &str) -> bool {
        cfg!(any(windows, target_os = "macos"))
            && (portable::rel_path(name).is_err() || self.excluded.issue(name.as_bytes()).is_some())
    }

    /// Whether a new sibling `name` (git's raw name) cannot be held here:
    /// its own name, or a collision with a name already in the index.
    /// Never elsewhere.
    fn keeps_out_sibling(&self, name: &[u8]) -> bool {
        cfg!(any(windows, target_os = "macos"))
            && (utf8_rel(name).is_none()
                || Excluded::here(
                    &self.worktree,
                    self.names.iter().map(Vec::as_slice).chain([name]),
                )
                .issue(name)
                .is_some())
    }

    /// `(mode, object)` of stage `n` (1–3) of the unmerged raw `name`.
    fn stage(&self, name: &[u8], n: usize) -> Option<(String, String)> {
        self.stages.get(name)?.get(n.checked_sub(1)?)?.clone()
    }
}

// --- git plumbing ----------------------------------------------------------

fn commit_time(git: &Git, r: &str) -> Result<i64> {
    let s = git.ok(&["log", "-1", "--format=%ct", "--end-of-options", r])?;
    s.parse()
        .with_context(|| format!("commit time of {r} is not a number: {s:?}"))
}

fn head_id(git: &Git, r: &str) -> Result<String> {
    git.rev(r).ok_or_else(|| anyhow!("cannot resolve {r}"))
}

/// The unmerged entries, in `git status` order, each with git's raw name.
fn unmerged(git: &Git) -> Result<Vec<(String, Vec<u8>)>> {
    parse_status(&raw(
        git,
        &["status", "--porcelain=v1", "-z", "--untracked-files=no"],
    )?)
}

/// `-z` records are `XY <path>` with no quoting; a rename or copy appends the
/// original path as a bare extra record, which must not be read as a status.
///
/// The name is kept as git wrote it: on Windows and macOS one this computer cannot
/// hold (`docs/a:b.md`, `docs\x.md`, a name that is not UTF-8) has no path
/// form, and [`resolve_one`] settles it in the index only.
fn parse_status(stdout: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut fields = split_nul(stdout).into_iter();
    while let Some(f) = fields.next() {
        if f.len() < 4 || f[2] != b' ' {
            bail!(
                "unparseable git status record {:?}",
                String::from_utf8_lossy(f)
            );
        }
        let code = std::str::from_utf8(&f[..2])
            .with_context(|| "non-utf8 git status code".to_string())?
            .to_string();
        if code.starts_with('R') || code.starts_with('C') {
            fields.next();
        }
        if !is_unmerged(&code) {
            continue;
        }
        // `Git` takes `&str` argv, so a path we cannot decode could never be
        // handed back to git to resolve it. Windows and macOS settle such a name in
        // the index only, through stdin.
        if !cfg!(any(windows, target_os = "macos")) && std::str::from_utf8(&f[3..]).is_err() {
            bail!("non-utf8 unmerged path in git status");
        }
        out.push((code, f[3..].to_vec()));
    }
    Ok(out)
}

/// git's own rule: a `U` on either side, plus both-added and both-deleted.
/// Deliberately not a list of the seven known codes — a state this module has
/// no arm for must reach [`resolve_one`]'s error, not be filtered out here.
fn is_unmerged(code: &str) -> bool {
    let b = code.as_bytes();
    b[0] == b'U' || b[1] == b'U' || code == "AA" || code == "DD"
}

/// The object id of one merge stage of `path`.
///
/// This is exactly what `git hash-object --stdin` over that stage's bytes
/// returns — it is the same blob — and it costs one command instead of two
/// plus a pipe (`Git` forwards no stdin).
fn stage_blob(git: &Git, path: &Path, stage: u8) -> Result<String> {
    stage_entry(git, path, stage).map(|(_, object)| object)
}

/// `(mode, object)` of `path` at `stage` in the unmerged index.
fn stage_entry(git: &Git, path: &Path, stage: u8) -> Result<(String, String)> {
    let listing = git.ok(&["ls-files", "-u", "--", &pathspec(path)?])?;
    for line in listing.lines() {
        // "<mode> <object> <stage>\t<path>"
        let (meta, _) = line.split_once('\t').unwrap_or((line, ""));
        let mut it = meta.split_whitespace();
        let (Some(mode), Some(object), Some(s)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        if s == stage.to_string() && object.len() >= BLOB7 {
            return Ok((mode.to_string(), object.to_string()));
        }
    }
    bail!(
        "no stage {stage} for {} in the merged index",
        path.display()
    )
}

/// The winning stage's mode, read before the `git add` that resolves
/// `path`, where the filesystem has no exec bit (Windows): with
/// `core.filemode=false` that add records the mode of stage 2, or of the
/// merge base, not the side checked out, so a peer's `100755` would be
/// lost. `None` on unix, where the add reads the checked-out file's bit.
fn mode_to_keep(git: &Git, path: &Path, stage: u8) -> Result<Option<String>> {
    if cfg!(unix) {
        return Ok(None);
    }
    stage_entry(git, path, stage).map(|(mode, _)| Some(mode))
}

/// Put the [`mode_to_keep`] exec bit back on the resolved index entry.
/// `update-index` takes a path, not a pathspec; [`pathspec`] still vets it.
fn keep_mode(git: &Git, path: &Path, mode: Option<String>) -> Result<()> {
    let flag = match mode.as_deref() {
        Some("100755") => "--chmod=+x",
        Some("100644") => "--chmod=-x",
        _ => return Ok(()),
    };
    pathspec(path)?;
    git.ok(&["update-index", flag, "--", &portable::git_rel(path)])?;
    Ok(())
}

/// Run and require exit 0, keeping stdout as raw bytes.
///
/// [`Git::ok`] trims and lossily decodes, which silently corrupts a binary
/// blob and drops trailing newlines — both fatal for bytes we are about to
/// commit as someone's file.
fn raw(git: &Git, args: &[&str]) -> Result<Vec<u8>> {
    let out = git.run(args)?;
    if !out.status.success() {
        bail!(
            "git {args:?} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

fn split_nul(bytes: &[u8]) -> Vec<&[u8]> {
    bytes.split(|b| *b == 0).filter(|f| !f.is_empty()).collect()
}

// --- names -----------------------------------------------------------------

/// `Path::file_stem` / `Path::extension`, on a name we already have as `str`.
fn split_name(name: &str) -> (&str, Option<&str>) {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => (&name[..i], Some(&name[i + 1..])),
        _ => (name, None),
    }
}

/// The [`Conflict`] a sibling name encodes, or `None` if it encodes none.
///
/// Occurrences of the delimiter are tried right to left: the sibling of a
/// sibling (`x.conflict-a-b.conflict-c-d.md`) belongs to `x.conflict-a-b.md`,
/// and only the rightmost reading reconstructs that.
fn parse_sibling(sibling: &Path) -> Option<Conflict> {
    let name = sibling.file_name()?.to_str()?;
    let mut search = name.len();
    while let Some(i) = name[..search].rfind(DELIM) {
        search = i;
        let stem = &name[..i];
        let tail = &name[i + DELIM.len()..];
        let (ids, ext) = match tail.find('.') {
            Some(d) => (&tail[..d], Some(&tail[d + 1..])),
            None => (tail, None),
        };
        // A generated extension comes from `Path::extension`: never empty,
        // never containing a dot of its own.
        if ext.is_some_and(|e| e.is_empty() || e.contains('.')) {
            continue;
        }
        if stem.is_empty() || !valid_ids(ids) {
            continue;
        }
        let mut live = String::from(stem);
        if let Some(ext) = ext {
            live.push('.');
            live.push_str(ext);
        }
        let live = match sibling.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.join(live),
            _ => PathBuf::from(live),
        };
        return Some(Conflict {
            live,
            sibling: sibling.to_path_buf(),
            loser_id8: ids[..ID8].to_string(),
        });
    }
    None
}

/// `<8 device chars>-<7 blob chars>`, the complete generated suffix.
fn valid_ids(ids: &str) -> bool {
    let b = ids.as_bytes();
    b.len() == ID8 + 1 + BLOB7
        && b[ID8] == b'-'
        && b.iter()
            .enumerate()
            .all(|(i, c)| i == ID8 || c.is_ascii_alphanumeric())
}

fn short8(device_id: &str) -> Result<&str> {
    device_id
        .get(..ID8)
        .ok_or_else(|| anyhow!("device id {device_id:?} is shorter than {ID8} characters"))
}

/// A repo-relative path as a literal pathspec.
///
/// `:(literal)` stops a real file called `a[b].md` from being read as a glob.
/// The traversal check matters for [`resolve`], whose sibling list is chosen
/// in the UI and reaches `fs::remove_file`.
fn pathspec(p: &Path) -> Result<String> {
    let s = p
        .to_str()
        .ok_or_else(|| anyhow!("non-utf8 path {}", p.display()))?;
    if s.is_empty() || p.components().any(|c| !matches!(c, Component::Normal(_))) {
        bail!("unsafe path {s:?}");
    }
    Ok(format!(":(literal){s}"))
}

/// Write bytes, refusing anything that is not already a plain file, or a
/// path with a symlink between `root` and it.
///
/// Live files are sacred and symlinks are never followed: a mode-120000 blob
/// checked out from another device must not turn a write into a write
/// somewhere else. The parent check comes before `create_dir_all`, which
/// would follow a symlinked directory.
fn write_regular(root: &Path, path: &Path, bytes: &[u8]) -> Result<()> {
    if mirror::symlink_on_path(root, path.parent().unwrap_or(root)) {
        bail!(
            "refusing to write {}: a symlink on its path",
            path.display()
        );
    }
    if let Ok(md) = fs::symlink_metadata(path) {
        if !md.file_type().is_file() {
            bail!("refusing to write {}: not a regular file", path.display());
        }
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::Repo;
    use std::process::Command;
    use tempfile::TempDir;

    const ID_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ID_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const PK: &str = "pk";

    const BASE: &[u8] = b"one\ntwo\nthree\n";
    const A_TEXT: &[u8] = b"A-line\ntwo\nthree\n";
    const B_TEXT: &[u8] = b"B-line\ntwo\nthree\n";

    /// A symlinked directory between the worktree and the file is refused,
    /// never followed: the bytes (and any missing parents) would land
    /// wherever the link points.
    #[test]
    fn write_regular_refuses_a_symlinked_parent() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("root");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        crate::nofollow::dir_link(&root.join("sub"), &outside);

        assert!(write_regular(&root, &root.join("sub/f.md"), b"x").is_err());
        assert!(write_regular(&root, &root.join("sub/new/f.md"), b"x").is_err());
        assert!(!outside.join("f.md").exists());
        assert!(!outside.join("new").exists());
    }

    // --- fixtures ---------------------------------------------------------

    /// Two clones of one base commit, the shape every device pair has.
    struct Pair {
        _dir: TempDir,
        a: PathBuf,
        b: PathBuf,
    }

    impl Pair {
        fn ga(&self) -> Git {
            Git::new(self.a.clone(), "Mac A Pro", ID_A)
        }
        fn gb(&self) -> Git {
            Git::new(self.b.clone(), "Mac B Pro", ID_B)
        }
        /// Fetch one side's `main` into the other's provider-scoped ref.
        fn fetch(&self, into: &Git, from: &Path, their_id: &str) -> String {
            let r = format!("refs/remotes/{PK}/{their_id}/main");
            into.ok(&["fetch", from.to_str().unwrap(), &format!("+main:{r}")])
                .unwrap();
            r
        }
        /// The blob id git would give these bytes, hashed outside any repo.
        fn blob7(&self, bytes: &[u8]) -> String {
            let f = self._dir.path().join("hash-src");
            fs::write(&f, bytes).unwrap();
            let id = self
                .ga()
                .ok(&["hash-object", "--", f.to_str().unwrap()])
                .unwrap();
            id[..BLOB7].to_string()
        }
    }

    fn configure(git: &Git) {
        for (k, v) in [
            ("core.autocrlf", "false"),
            ("merge.conflictstyle", "merge"),
            ("gc.auto", "0"),
            ("commit.gpgsign", "false"),
        ] {
            git.ok(&["config", k, v]).unwrap();
        }
    }

    fn pair(seed: &[(&str, &[u8])]) -> Pair {
        let dir = TempDir::new().unwrap();
        let a = dir.path().join("A");
        let b = dir.path().join("B");
        fs::create_dir_all(&a).unwrap();
        let ga = Git::new(a.clone(), "Mac A Pro", ID_A);
        ga.ok(&["init", "-b", "main"]).unwrap();
        configure(&ga);
        for (rel, body) in seed {
            write(&a, rel, body);
        }
        commit_at(&a, "base", 1_000_000);
        ga.ok(&["clone", "-q", a.to_str().unwrap(), b.to_str().unwrap()])
            .unwrap();
        configure(&Git::new(b.clone(), "Mac B Pro", ID_B));
        Pair { _dir: dir, a, b }
    }

    /// Both devices rewrite line 1 of `CLAUDE.md` at the given commit times.
    fn diverged(a_epoch: i64, b_epoch: i64) -> Pair {
        let p = pair(&[("CLAUDE.md", BASE)]);
        write(&p.a, "CLAUDE.md", A_TEXT);
        commit_at(&p.a, "a1", a_epoch);
        write(&p.b, "CLAUDE.md", B_TEXT);
        commit_at(&p.b, "b1", b_epoch);
        p
    }

    /// `git merge`, asserting it really left an unmerged index.
    fn merge_conflicted(git: &Git, r: &str) {
        let out = git.run(&["merge", "--no-edit", r]).unwrap();
        assert!(
            !out.status.success(),
            "expected a conflicted merge: {}",
            String::from_utf8_lossy(&out.stdout)
        );
    }

    /// A fixture commit at a pinned time.
    ///
    /// `Git`'s child environment is an allowlist and `GIT_COMMITTER_DATE` is
    /// not in it — deliberately, since production commits are dated now. The
    /// allowlist is replicated here rather than widened there, so these
    /// commits are just as hermetic as the engine's.
    fn commit_at(repo: &Path, msg: &str, epoch: i64) {
        fixture_git(repo, epoch, &["add", "-A"]);
        fixture_git(repo, epoch, &["commit", "-q", "-m", msg]);
    }

    fn fixture_git(repo: &Path, epoch: i64, args: &[&str]) {
        let date = format!("@{epoch} +0000");
        let mut c = Command::new("git");
        c.arg("-C")
            .arg(repo)
            .args(args)
            .env_clear()
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "fixture")
            .env("GIT_COMMITTER_NAME", "fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@dotlore")
            .env("GIT_COMMITTER_EMAIL", "fixture@dotlore")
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

    fn write(base: &Path, rel: &str, body: &[u8]) {
        let p = base.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn read(base: &Path, rel: &str) -> Vec<u8> {
        fs::read(base.join(rel)).unwrap()
    }

    /// No file under `dir` (outside `.git`) carries a git conflict marker.
    fn no_markers(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name() == ".git" {
                continue;
            }
            let p = entry.path();
            if p.is_dir() {
                no_markers(&p);
            } else {
                let bytes = fs::read(&p).unwrap();
                assert!(
                    !bytes.windows(7).any(|w| w == b"<<<<<<<"),
                    "conflict marker in {}",
                    p.display()
                );
            }
        }
    }

    fn committed(git: &Git) -> Vec<String> {
        git.ok(&["ls-tree", "-r", "--name-only", "HEAD"])
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn pf_bytes(pairs: &[(&str, u64, crate::project::State)]) -> Vec<u8> {
        use crate::project::{EntryRecord, ProjectFile};
        ProjectFile {
            entries: pairs
                .iter()
                .map(|(k, g, s)| ((*k).to_string(), EntryRecord { gen: *g, state: *s }))
                .collect(),
        }
        .to_bytes()
        .unwrap()
    }

    fn no_conflict_siblings(dir: &Path) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            if entry.file_name() == ".git" {
                continue;
            }
            let name = entry.file_name();
            assert!(
                !name.to_string_lossy().contains(".conflict-"),
                "sibling written: {}",
                name.to_string_lossy()
            );
            if entry.path().is_dir() {
                no_conflict_siblings(&entry.path());
            }
        }
    }

    // --- UU: text ---------------------------------------------------------

    #[test]
    fn uu_newer_ours_wins_and_the_loser_becomes_a_sibling() {
        let p = diverged(2_000_000, 1_000_000);
        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        assert!(winner_is_ours(&ga, &r).unwrap());
        merge_conflicted(&ga, &r);

        let got = resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap();
        assert_eq!(got, vec![PathBuf::from("CLAUDE.md")]);

        let sibling = format!("CLAUDE.conflict-bbbbbbbb-{}.md", p.blob7(B_TEXT));
        assert_eq!(read(&p.a, "CLAUDE.md"), A_TEXT);
        assert_eq!(read(&p.a, &sibling), B_TEXT);
        no_markers(&p.a);

        ga.ok(&["commit", "--no-edit", "-m", "merge bbbbbbbb"])
            .unwrap();
        assert_eq!(ga.ok(&["status", "--porcelain"]).unwrap(), "");
        assert_eq!(committed(&ga), vec![sibling, "CLAUDE.md".to_string()]);
    }

    /// `Theirs` ignores commit time: ours is strictly newer and still loses.
    #[test]
    fn uu_theirs_policy_wins_even_when_ours_is_newer() {
        let p = diverged(2_000_000, 1_000_000);
        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        assert!(winner_is_ours(&ga, &r).unwrap());
        merge_conflicted(&ga, &r);

        resolve_index(&ga, &r, ID_A, ID_B, Winner::Theirs).unwrap();

        let sibling = format!("CLAUDE.conflict-aaaaaaaa-{}.md", p.blob7(A_TEXT));
        assert_eq!(read(&p.a, "CLAUDE.md"), B_TEXT);
        assert_eq!(read(&p.a, &sibling), A_TEXT);
        no_markers(&p.a);
    }

    #[test]
    fn uu_newer_theirs_wins_and_our_bytes_become_the_sibling() {
        let p = diverged(1_000_000, 2_000_000);
        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        assert!(!winner_is_ours(&ga, &r).unwrap());
        merge_conflicted(&ga, &r);

        resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap();

        let sibling = format!("CLAUDE.conflict-aaaaaaaa-{}.md", p.blob7(A_TEXT));
        assert_eq!(read(&p.a, "CLAUDE.md"), B_TEXT);
        assert_eq!(read(&p.a, &sibling), A_TEXT);
        no_markers(&p.a);

        ga.ok(&["commit", "--no-edit", "-m", "merge bbbbbbbb"])
            .unwrap();
        assert_eq!(ga.ok(&["status", "--porcelain"]).unwrap(), "");
    }

    /// A Mac peer's `chmod +x`: NTFS cannot hold the bit, so a Windows test
    /// plants it in the peer's index, beside an edit, in one commit.
    #[cfg(windows)]
    fn commit_exec_edit(repo: &Path, rel: &str, body: &[u8], msg: &str, epoch: i64) {
        write(repo, rel, body);
        fixture_git(repo, epoch, &["add", "-A"]);
        fixture_git(repo, epoch, &["update-index", "--chmod=+x", "--", rel]);
        fixture_git(repo, epoch, &["commit", "-q", "-m", msg]);
    }

    /// Both repos as a Windows staging repo has them: no exec bit on disk.
    #[cfg(windows)]
    fn windows_pair(seed: &[(&str, &[u8])]) -> Pair {
        let p = pair(seed);
        for g in [p.ga(), p.gb()] {
            g.ok(&["config", "core.filemode", "false"]).unwrap();
        }
        p
    }

    #[cfg(windows)]
    fn head_mode(git: &Git, rel: &str) -> String {
        let entry = git.ok(&["ls-tree", "HEAD", "--", rel]).unwrap();
        entry
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_string()
    }

    /// Windows: put `body` at raw git name `name` in `git`'s index only
    /// (`--index-info`, which takes the name exactly).
    #[cfg(windows)]
    fn index_raw(git: &Git, name: &[u8], body: &[u8], scratch: &Path) {
        let src = scratch.join("raw-src");
        fs::write(&src, body).unwrap();
        let oid = git
            .ok(&["hash-object", "-w", "--", src.to_str().unwrap()])
            .unwrap();
        let mut record = format!("100644 {oid}\t").into_bytes();
        record.extend_from_slice(name);
        record.push(0);
        let out = git
            .run_input(&["update-index", "-z", "--index-info"], &record)
            .unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    }

    /// Bug regression (Windows, every cycle failed): both sides edit a name
    /// that is not UTF-8, which has no path form here. The conflict is
    /// settled in the index only: the newer side's blob at the exact name,
    /// the loser's as its sibling, both read back as raw bytes.
    #[cfg(windows)]
    #[test]
    fn a_conflict_on_a_name_that_is_not_utf8_is_settled_in_the_index() {
        const NAME: &[u8] = b"caf\xe9.md";
        let p = windows_pair(&[("ok.md", BASE)]);
        let (ga, gb) = (p.ga(), p.gb());
        let scratch = p._dir.path();
        index_raw(&ga, NAME, BASE, scratch);
        fixture_git(&p.a, 1_100_000, &["commit", "-q", "-m", "base name"]);
        let base = p.fetch(&gb, &p.a, ID_A);
        gb.ok(&["reset", "-q", "--hard", &base]).unwrap();
        index_raw(&ga, NAME, A_TEXT, scratch);
        fixture_git(&p.a, 2_000_000, &["commit", "-q", "-m", "a1"]);
        index_raw(&gb, NAME, B_TEXT, scratch);
        fixture_git(&p.b, 1_500_000, &["commit", "-q", "-m", "b1"]);
        let r = p.fetch(&ga, &p.b, ID_B);
        let _ = ga.run(&["merge", "--no-edit", &r]).unwrap();
        let unmerged = unmerged(&ga).unwrap();
        assert_eq!(unmerged, vec![("UU".to_string(), NAME.to_vec())]);

        let got = resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap();
        assert!(got.is_empty(), "{got:?}");
        ga.ok(&["commit", "--no-edit", "-m", "merge bbbbbbbb"])
            .unwrap();
        let tree = ga.run(&["ls-tree", "-r", "-z", "HEAD"]).unwrap().stdout;
        let entries: Vec<(&[u8], String)> = tree
            .split(|b| *b == 0)
            .filter(|r| !r.is_empty())
            .map(|r| {
                let tab = r.iter().position(|b| *b == b'\t').unwrap();
                let meta = String::from_utf8_lossy(&r[..tab]).into_owned();
                (&r[tab + 1..], meta.split(' ').nth(2).unwrap().to_string())
            })
            .collect();
        let blob = |bytes: &[u8]| {
            let f = scratch.join("hash-src");
            fs::write(&f, bytes).unwrap();
            ga.ok(&["hash-object", "--", f.to_str().unwrap()]).unwrap()
        };
        let mut sibling = b"caf\xe9.conflict-bbbbbbbb-".to_vec();
        sibling.extend_from_slice(p.blob7(B_TEXT).as_bytes());
        sibling.extend_from_slice(b".md");
        let want: Vec<(&[u8], String)> = vec![
            (NAME, blob(A_TEXT)),
            (sibling.as_slice(), blob(B_TEXT)),
            (&b"ok.md"[..], blob(BASE)),
        ];
        let mut got_sorted = entries.clone();
        got_sorted.sort();
        let mut want_sorted = want;
        want_sorted.sort();
        assert_eq!(got_sorted, want_sorted);
    }

    /// Contract (Windows): a nested conflict's sibling reaches git as
    /// `docs/CLAUDE.conflict-….md`, read back as text, never with a `\`.
    #[cfg(windows)]
    #[test]
    fn git_rel_uses_forward_slashes() {
        let p = windows_pair(&[("docs/CLAUDE.md", BASE)]);
        write(&p.a, "docs/CLAUDE.md", A_TEXT);
        commit_at(&p.a, "a1", 2_000_000);
        write(&p.b, "docs/CLAUDE.md", B_TEXT);
        commit_at(&p.b, "b1", 1_000_000);
        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        merge_conflicted(&ga, &r);

        let got = resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap();
        assert_eq!(got, vec![PathBuf::from("docs/CLAUDE.md")]);
        ga.ok(&["commit", "--no-edit", "-m", "merge bbbbbbbb"])
            .unwrap();

        let sibling = format!("docs/CLAUDE.conflict-bbbbbbbb-{}.md", p.blob7(B_TEXT));
        assert_eq!(committed(&ga), vec![sibling, "docs/CLAUDE.md".to_string()]);
    }

    /// Bug regression (Windows exec bit): the newer peer edited `run.sh` and
    /// made it executable; this device's older edit loses. The merge keeps
    /// the winner's `100755`, as a Mac records it, not the losing stage's.
    #[cfg(windows)]
    #[test]
    fn exec_bit_a_winning_peer_chmod_survives_the_automatic_resolve() {
        let p = windows_pair(&[("run.sh", BASE)]);
        commit_exec_edit(&p.a, "run.sh", A_TEXT, "a1", 2_000_000);
        write(&p.b, "run.sh", B_TEXT);
        commit_at(&p.b, "b1", 1_000_000);
        let gb = p.gb();
        let r = p.fetch(&gb, &p.a, ID_A);
        assert!(!winner_is_ours(&gb, &r).unwrap());
        merge_conflicted(&gb, &r);

        resolve_index(&gb, &r, ID_B, ID_A, Winner::Newer).unwrap();
        gb.ok(&["commit", "--no-edit", "-m", "merge aaaaaaaa"])
            .unwrap();

        assert_eq!(read(&p.b, "run.sh"), A_TEXT);
        assert_eq!(head_mode(&gb, "run.sh"), "100755");
    }

    /// Bug regression (Windows exec bit): this device deleted `run.sh`; the
    /// peer edited it and made it executable. The modification is kept with
    /// its `100755`, not the merge base's `100644`.
    #[cfg(windows)]
    #[test]
    fn exec_bit_a_peer_chmod_survives_a_local_delete() {
        let p = windows_pair(&[("run.sh", BASE), ("other.md", BASE)]);
        commit_exec_edit(&p.a, "run.sh", A_TEXT, "a1", 2_000_000);
        fs::remove_file(p.b.join("run.sh")).unwrap();
        commit_at(&p.b, "b1", 1_000_000);
        let gb = p.gb();
        let r = p.fetch(&gb, &p.a, ID_A);
        merge_conflicted(&gb, &r);

        resolve_index(&gb, &r, ID_B, ID_A, Winner::Newer).unwrap();
        gb.ok(&["commit", "--no-edit", "-m", "merge aaaaaaaa"])
            .unwrap();

        assert_eq!(read(&p.b, "run.sh"), A_TEXT);
        assert_eq!(head_mode(&gb, "run.sh"), "100755");
    }

    /// The convergence guarantee, and the only test that pins the tie-break
    /// *direction*: both devices flipping together would still converge.
    #[test]
    fn equal_times_let_the_larger_hash_win_on_both_devices() {
        let p = diverged(1_500_000, 1_500_000);
        let (ga, gb) = (p.ga(), p.gb());
        let (ha, hb) = (ga.rev("HEAD").unwrap(), gb.rev("HEAD").unwrap());
        assert_ne!(ha, hb);

        // Both fetches happen before either merge, so each side still sees
        // the other's pre-merge head.
        let rb = p.fetch(&ga, &p.b, ID_B);
        let ra = p.fetch(&gb, &p.a, ID_A);

        assert_eq!(winner_is_ours(&ga, &rb).unwrap(), ha > hb);
        assert_eq!(winner_is_ours(&gb, &ra).unwrap(), hb > ha);

        merge_conflicted(&ga, &rb);
        resolve_index(&ga, &rb, ID_A, ID_B, Winner::Newer).unwrap();
        ga.ok(&["commit", "--no-edit", "-m", "merge b"]).unwrap();

        merge_conflicted(&gb, &ra);
        resolve_index(&gb, &ra, ID_B, ID_A, Winner::Newer).unwrap();
        gb.ok(&["commit", "--no-edit", "-m", "merge a"]).unwrap();

        assert_eq!(
            ga.ok(&["ls-tree", "-r", "HEAD"]).unwrap(),
            gb.ok(&["ls-tree", "-r", "HEAD"]).unwrap(),
            "the two devices did not converge on one tree"
        );
        let winner = if ha > hb { A_TEXT } else { B_TEXT };
        assert_eq!(read(&p.a, "CLAUDE.md"), winner);
        assert_eq!(read(&p.b, "CLAUDE.md"), winner);
        no_markers(&p.a);
        no_markers(&p.b);
    }

    #[test]
    fn a_second_conflict_adds_a_second_sibling_and_keeps_the_first() {
        let p = diverged(2_000_000, 1_000_000);
        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        merge_conflicted(&ga, &r);
        resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap();
        ga.ok(&["commit", "--no-edit", "-m", "merge 1"]).unwrap();

        const A2: &[u8] = b"A-again\ntwo\nthree\n";
        const B2: &[u8] = b"B-again\ntwo\nthree\n";
        write(&p.a, "CLAUDE.md", A2);
        commit_at(&p.a, "a2", 4_000_000);
        write(&p.b, "CLAUDE.md", B2);
        commit_at(&p.b, "b2", 3_000_000);

        let r = p.fetch(&ga, &p.b, ID_B);
        merge_conflicted(&ga, &r);
        resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap();
        ga.ok(&["commit", "--no-edit", "-m", "merge 2"]).unwrap();

        let first = format!("CLAUDE.conflict-bbbbbbbb-{}.md", p.blob7(B_TEXT));
        let second = format!("CLAUDE.conflict-bbbbbbbb-{}.md", p.blob7(B2));
        assert_ne!(first, second);
        assert_eq!(read(&p.a, "CLAUDE.md"), A2);
        assert_eq!(read(&p.a, &first), B_TEXT, "the earlier sibling was lost");
        assert_eq!(read(&p.a, &second), B2);

        let mut names: Vec<String> = list(&ga)
            .unwrap()
            .into_iter()
            .map(|c| c.sibling_s())
            .collect();
        names.sort();
        assert_eq!(names, {
            let mut v = vec![first, second];
            v.sort();
            v
        });
    }

    // --- UU: binary -------------------------------------------------------

    /// `AA`: the only arm where `checkout --ours` resolves against an index
    /// with no stage 1. Both devices created the same name with different
    /// bytes, so there is no common version to fall back on — if the winner
    /// were taken from a base that isn't there, this is where it shows.
    #[test]
    fn aa_both_devices_added_the_same_name_with_different_bytes() {
        let p = pair(&[("agents/x.md", b"agent x\n")]);
        write(&p.a, "CLAUDE.md", A_TEXT);
        commit_at(&p.a, "a adds CLAUDE.md", 2_000_000);
        write(&p.b, "CLAUDE.md", B_TEXT);
        commit_at(&p.b, "b adds CLAUDE.md", 1_000_000);

        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        merge_conflicted(&ga, &r);

        // The shape that makes this fixture worth having: stages 2 and 3 only.
        let stages: Vec<String> = ga
            .ok(&["ls-files", "-u", "--", ":(literal)CLAUDE.md"])
            .unwrap()
            .lines()
            .map(|l| l.split_whitespace().nth(2).unwrap().to_string())
            .collect();
        assert_eq!(stages, vec!["2", "3"], "expected an AA entry, no stage 1");
        assert_eq!(unmerged(&ga).unwrap()[0].0, "AA");

        let got = resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap();
        assert_eq!(got, vec![PathBuf::from("CLAUDE.md")]);

        let sibling = format!("CLAUDE.conflict-bbbbbbbb-{}.md", p.blob7(B_TEXT));
        assert_eq!(read(&p.a, "CLAUDE.md"), A_TEXT, "the newer side lives");
        assert_eq!(read(&p.a, &sibling), B_TEXT);
        no_markers(&p.a);

        ga.ok(&["commit", "--no-edit", "-m", "merge bbbbbbbb"])
            .unwrap();
        assert_eq!(ga.ok(&["status", "--porcelain"]).unwrap(), "");
        assert_eq!(
            committed(&ga),
            vec![sibling, "CLAUDE.md".to_string(), "agents/x.md".to_string()]
        );
    }

    #[test]
    fn uu_binary_follows_the_same_rule() {
        let base: &[u8] = &[0x89, b'P', b'N', b'G', 0x00, 0x01];
        let mine: &[u8] = &[0x89, b'P', b'N', b'G', 0x00, 0xAA, 0xBB, 0x00];
        let theirs: &[u8] = &[0x89, b'P', b'N', b'G', 0x00, 0xCC, 0x00, 0xDD];
        assert!(crate::mirror::is_binary(theirs));

        let p = pair(&[("icon.png", base)]);
        write(&p.a, "icon.png", mine);
        commit_at(&p.a, "a1", 2_000_000);
        write(&p.b, "icon.png", theirs);
        commit_at(&p.b, "b1", 1_000_000);

        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        merge_conflicted(&ga, &r);
        resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap();

        let sibling = format!("icon.conflict-bbbbbbbb-{}.png", p.blob7(theirs));
        assert_eq!(read(&p.a, "icon.png"), mine);
        assert_eq!(read(&p.a, &sibling), theirs);
    }

    // --- one-sided states -------------------------------------------------

    /// Rename/rename is the state that produces `AU`, `UA` and `DD` at once.
    #[test]
    fn rename_rename_keeps_both_names_and_drops_the_original() {
        let p = pair(&[("f.md", b"shared\n"), ("k.md", b"k\n")]);
        fs::rename(p.a.join("f.md"), p.a.join("a.md")).unwrap();
        commit_at(&p.a, "a1", 2_000_000);
        fs::rename(p.b.join("f.md"), p.b.join("b.md")).unwrap();
        commit_at(&p.b, "b1", 1_000_000);

        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        merge_conflicted(&ga, &r);
        // `UA` must take *their* stage, not whatever the merge left on disk.
        write(&p.a, "b.md", b"stale junk\n");

        assert_eq!(
            resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap(),
            Vec::<PathBuf>::new()
        );
        ga.ok(&["commit", "--no-edit", "-m", "merge"]).unwrap();

        assert_eq!(ga.ok(&["status", "--porcelain"]).unwrap(), "");
        assert_eq!(committed(&ga), vec!["a.md", "b.md", "k.md"]);
        assert_eq!(read(&p.a, "a.md"), b"shared\n");
        assert_eq!(read(&p.a, "b.md"), b"shared\n");
        assert!(list(&ga).unwrap().is_empty());
    }

    /// `UD` keeps our modification; `DU` restores theirs. Both in one merge.
    #[test]
    fn delete_versus_modify_keeps_the_modification_on_either_side() {
        let p = pair(&[("keep.md", b"base\n"), ("take.md", b"base\n")]);
        write(&p.a, "keep.md", b"mine\n");
        fs::remove_file(p.a.join("take.md")).unwrap();
        commit_at(&p.a, "a1", 2_000_000);
        fs::remove_file(p.b.join("keep.md")).unwrap();
        write(&p.b, "take.md", b"theirs\n");
        commit_at(&p.b, "b1", 1_000_000);

        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        merge_conflicted(&ga, &r);
        // `DU` must take their stage, not whatever the merge left on disk.
        write(&p.a, "take.md", b"stale junk\n");

        assert_eq!(
            resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap(),
            Vec::<PathBuf>::new()
        );
        ga.ok(&["commit", "--no-edit", "-m", "merge"]).unwrap();

        assert_eq!(ga.ok(&["status", "--porcelain"]).unwrap(), "");
        assert_eq!(committed(&ga), vec!["keep.md", "take.md"]);
        assert_eq!(read(&p.a, "keep.md"), b"mine\n");
        assert_eq!(read(&p.a, "take.md"), b"theirs\n");
    }

    // --- unknown states ---------------------------------------------------

    // --- include-list (.dotloreproject) ------------------------------------

    #[test]
    fn two_include_lists_merge_to_their_union_without_a_sibling() {
        use crate::project::{self, State};
        let a_list = pf_bytes(&[("CLAUDE.md", 1, State::Tracked)]);
        let b_list = pf_bytes(&[("docs/", 1, State::Tracked)]);
        let p = pair(&[("notes.md", b"shared\n")]);
        write(&p.a, project::PROJECT_FILE, &a_list);
        commit_at(&p.a, "a adds include-list", 2_000_000);
        write(&p.b, project::PROJECT_FILE, &b_list);
        commit_at(&p.b, "b adds include-list", 1_000_000);

        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        merge_conflicted(&ga, &r);
        assert_eq!(unmerged(&ga).unwrap()[0].0, "AA");

        let got = resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap();
        assert_eq!(got, Vec::<PathBuf>::new());
        no_conflict_siblings(&p.a);
        assert!(list(&ga).unwrap().is_empty());

        let expected = project::merge(
            &project::parse(&a_list).unwrap(),
            &project::parse(&b_list).unwrap(),
        )
        .to_bytes()
        .unwrap();
        assert_eq!(read(&p.a, project::PROJECT_FILE), expected);

        ga.ok(&["commit", "--no-edit", "-m", "merge"]).unwrap();
        assert_eq!(ga.ok(&["status", "--porcelain"]).unwrap(), "");
        assert!(!committed(&ga).iter().any(|n| n.contains(".conflict-")));
    }

    #[test]
    fn a_tombstone_outlives_a_peers_older_include_list() {
        use crate::project::{self, State};
        let base = pf_bytes(&[("docs/", 1, State::Tracked)]);
        let tombstone = pf_bytes(&[("docs/", 2, State::Removed)]);
        let older = pf_bytes(&[
            ("docs/", 1, State::Tracked),
            ("CLAUDE.md", 1, State::Tracked),
        ]);
        let p = pair(&[(project::PROJECT_FILE, base.as_slice())]);
        write(&p.a, project::PROJECT_FILE, &tombstone);
        commit_at(&p.a, "a untracks docs", 2_000_000);
        write(&p.b, project::PROJECT_FILE, &older);
        commit_at(&p.b, "b still tracks docs", 1_000_000);

        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        merge_conflicted(&ga, &r);
        resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap();

        let merged = project::parse(&read(&p.a, project::PROJECT_FILE)).unwrap();
        assert_eq!(merged.entries["docs/"].gen, 2);
        assert_eq!(merged.entries["docs/"].state, State::Removed);
        assert_eq!(merged.entries["CLAUDE.md"].gen, 1);
        assert_eq!(merged.entries["CLAUDE.md"].state, State::Tracked);
        no_conflict_siblings(&p.a);
    }

    #[test]
    fn both_devices_compute_the_same_merged_include_list() {
        use crate::project::{self, State};
        let a_list = pf_bytes(&[("docs/", 1, State::Tracked)]);
        let b_list = pf_bytes(&[("CLAUDE.md", 1, State::Tracked)]);
        let expected = project::merge(
            &project::parse(&a_list).unwrap(),
            &project::parse(&b_list).unwrap(),
        )
        .to_bytes()
        .unwrap();
        assert_eq!(
            expected,
            project::merge(
                &project::parse(&b_list).unwrap(),
                &project::parse(&a_list).unwrap(),
            )
            .to_bytes()
            .unwrap()
        );

        let p = pair(&[("notes.md", b"shared\n")]);
        write(&p.a, project::PROJECT_FILE, &a_list);
        commit_at(&p.a, "a list", 2_000_000);
        write(&p.b, project::PROJECT_FILE, &b_list);
        commit_at(&p.b, "b list", 1_000_000);

        let (ga, gb) = (p.ga(), p.gb());
        let rb = p.fetch(&ga, &p.b, ID_B);
        let ra = p.fetch(&gb, &p.a, ID_A);

        merge_conflicted(&ga, &rb);
        resolve_index(&ga, &rb, ID_A, ID_B, Winner::Newer).unwrap();
        merge_conflicted(&gb, &ra);
        resolve_index(&gb, &ra, ID_B, ID_A, Winner::Newer).unwrap();

        assert_eq!(read(&p.a, project::PROJECT_FILE), expected);
        assert_eq!(read(&p.b, project::PROJECT_FILE), expected);
        assert_eq!(
            read(&p.a, project::PROJECT_FILE),
            read(&p.b, project::PROJECT_FILE)
        );
        no_conflict_siblings(&p.a);
        no_conflict_siblings(&p.b);
    }

    #[test]
    fn a_project_file_conflict_does_not_change_a_user_files_winner() {
        use crate::project::{self, State};
        let base_list = pf_bytes(&[("notes.md", 1, State::Tracked)]);
        let a_list = pf_bytes(&[("docs/", 1, State::Tracked)]);
        let b_list = pf_bytes(&[("agents/", 1, State::Tracked)]);
        let p = pair(&[
            ("CLAUDE.md", BASE),
            (project::PROJECT_FILE, base_list.as_slice()),
        ]);
        write(&p.a, "CLAUDE.md", A_TEXT);
        write(&p.a, project::PROJECT_FILE, &a_list);
        commit_at(&p.a, "a1", 2_000_000);
        write(&p.b, "CLAUDE.md", B_TEXT);
        write(&p.b, project::PROJECT_FILE, &b_list);
        commit_at(&p.b, "b1", 1_000_000);

        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        assert!(winner_is_ours(&ga, &r).unwrap());
        merge_conflicted(&ga, &r);

        let got = resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap();
        assert_eq!(got, vec![PathBuf::from("CLAUDE.md")]);

        let sibling = format!("CLAUDE.conflict-bbbbbbbb-{}.md", p.blob7(B_TEXT));
        assert_eq!(read(&p.a, "CLAUDE.md"), A_TEXT);
        assert_eq!(read(&p.a, &sibling), B_TEXT);

        let expected = project::merge(
            &project::parse(&a_list).unwrap(),
            &project::parse(&b_list).unwrap(),
        )
        .to_bytes()
        .unwrap();
        assert_eq!(read(&p.a, project::PROJECT_FILE), expected);
        assert!(!p.a.read_dir().unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(&format!("{}.conflict-", project::PROJECT_FILE))));
    }

    #[test]
    fn a_one_sided_project_file_conflict_falls_through_to_the_existing_arms() {
        use crate::project::{self, State};
        let body = pf_bytes(&[("docs/", 1, State::Tracked)]);
        let p = pair(&[("f.md", body.as_slice())]);
        fs::rename(p.a.join("f.md"), p.a.join(project::PROJECT_FILE)).unwrap();
        commit_at(&p.a, "a renames to project file", 2_000_000);
        fs::rename(p.b.join("f.md"), p.b.join("other.md")).unwrap();
        commit_at(&p.b, "b renames elsewhere", 1_000_000);

        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        merge_conflicted(&ga, &r);
        let codes: Vec<(String, Vec<u8>)> = unmerged(&ga).unwrap();
        assert!(
            codes
                .iter()
                .any(|(c, path)| c == "AU" && path == project::PROJECT_FILE.as_bytes()),
            "expected AU on {}: {codes:?}",
            project::PROJECT_FILE
        );

        assert!(resolve_one(
            &ga,
            "AU",
            project::PROJECT_FILE,
            true,
            "bbbbbbbb",
            &Unheld::default(),
        )
        .unwrap()
        .is_none());
        assert_eq!(
            resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap(),
            Vec::<PathBuf>::new()
        );
        ga.ok(&["commit", "--no-edit", "-m", "merge"]).unwrap();
        assert_eq!(ga.ok(&["status", "--porcelain"]).unwrap(), "");
        assert!(p.a.join(project::PROJECT_FILE).is_file());
    }

    /// git cannot produce an eighth unmerged code from a real index — the
    /// seven are exhaustive over the stage subsets — so the arm is reached
    /// directly. Swallowing it would leave the index unmerged forever.
    #[test]
    fn an_unhandled_merge_state_is_reported_not_swallowed() {
        let p = pair(&[("CLAUDE.md", BASE)]);
        let err = resolve_one(
            &p.ga(),
            "XU",
            "CLAUDE.md",
            true,
            "bbbbbbbb",
            &Unheld::default(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("unhandled merge state XU for CLAUDE.md"),
            "{err}"
        );
    }

    #[test]
    fn status_parsing_keeps_unknown_unmerged_codes_and_skips_rename_origins() {
        let buf = b"R  new.md\0old.md\0XU weird.md\0?? junk.md\0M  quiet.md\0UU CLAUDE.md\0";
        assert_eq!(
            parse_status(buf).unwrap(),
            vec![
                ("XU".to_string(), b"weird.md".to_vec()),
                ("UU".to_string(), b"CLAUDE.md".to_vec()),
            ]
        );
    }

    // --- names ------------------------------------------------------------

    #[test]
    fn sibling_names_round_trip_through_parsing() {
        for live in [
            "CLAUDE.md",
            "Makefile",
            "a.tar.gz",
            ".env",
            "sub/dir/settings.json",
        ] {
            let s = sibling_name(Path::new(live), "bbbbbbbb", "1234567");
            let c = parse_sibling(&s).unwrap_or_else(|| panic!("{live} -> {s:?} did not parse"));
            assert_eq!(c.live, PathBuf::from(live));
            assert_eq!(c.sibling, s);
            assert_eq!(c.loser_id8, "bbbbbbbb");
        }
    }

    #[test]
    fn sibling_names_are_spelled_as_the_spec_says() {
        assert_eq!(
            sibling_name(Path::new("agents/CLAUDE.md"), "bbbbbbbb", "1234567"),
            PathBuf::from("agents/CLAUDE.conflict-bbbbbbbb-1234567.md")
        );
        assert_eq!(
            sibling_name(Path::new("Makefile"), "bbbbbbbb", "1234567"),
            PathBuf::from("Makefile.conflict-bbbbbbbb-1234567")
        );
    }

    /// A user's own file that merely contains the delimiter is not a conflict;
    /// treating it as one would offer to delete it.
    #[test]
    fn a_malformed_name_is_not_a_conflict() {
        for name in [
            "notes.conflict-log.md",
            "x.conflict-bbbbbbbb.md",
            "x.conflict-bbbbbbbb-12345.md",
            "x.conflict-bbbbbbbb-1234567.tar.gz",
            ".conflict-bbbbbbbb-1234567.md",
        ] {
            assert!(
                parse_sibling(Path::new(name)).is_none(),
                "{name} parsed as a conflict"
            );
        }
    }

    /// The sibling of a sibling belongs to the sibling, not to the original.
    #[test]
    fn the_rightmost_suffix_names_the_live_file() {
        let c = parse_sibling(Path::new(
            "x.conflict-aaaaaaaa-1111111.conflict-bbbbbbbb-2222222.md",
        ))
        .unwrap();
        assert_eq!(c.live, PathBuf::from("x.conflict-aaaaaaaa-1111111.md"));
        assert_eq!(c.loser_id8, "bbbbbbbb");
    }

    // --- list -------------------------------------------------------------

    #[test]
    fn list_reports_the_committed_sibling_and_its_live_path() {
        let p = diverged(2_000_000, 1_000_000);
        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        merge_conflicted(&ga, &r);
        resolve_index(&ga, &r, ID_A, ID_B, Winner::Newer).unwrap();
        ga.ok(&["commit", "--no-edit", "-m", "merge"]).unwrap();

        assert_eq!(
            list(&ga).unwrap(),
            vec![Conflict {
                live: PathBuf::from("CLAUDE.md"),
                sibling: PathBuf::from(format!("CLAUDE.conflict-bbbbbbbb-{}.md", p.blob7(B_TEXT))),
                loser_id8: "bbbbbbbb".to_string(),
            }]
        );
    }

    // --- blob7 ------------------------------------------------------------

    /// The spec names `hash-object --stdin` over the loser's bytes; this uses
    /// the merge stage's object id instead. If those ever differ, every
    /// device stops agreeing on sibling names.
    #[test]
    fn the_sibling_hash_is_git_s_hash_of_the_loser_bytes() {
        let p = diverged(2_000_000, 1_000_000);
        let ga = p.ga();
        let r = p.fetch(&ga, &p.b, ID_B);
        merge_conflicted(&ga, &r);

        let stage = stage_blob(&ga, Path::new("CLAUDE.md"), 3).unwrap();
        let f = p._dir.path().join("loser");
        fs::write(&f, B_TEXT).unwrap();
        assert_eq!(
            stage,
            ga.ok(&["hash-object", "--", f.to_str().unwrap()]).unwrap()
        );
    }

    // --- resolve ----------------------------------------------------------

    /// C2: resolving `settings.json` may not touch the siblings of
    /// `settings.md` or of `sub/settings.json`, and an unselected sibling of
    /// the same live file survives too. `main` stays where it was.
    #[test]
    fn resolve_removes_only_the_selected_siblings_of_that_live_path() {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let repo = Repo::init(home.path(), "proj-claude", root.path(), "Mac A Pro", ID_A).unwrap();

        let selected = "settings.conflict-bbbbbbbb-1111111.json";
        let kept = [
            "settings.conflict-bbbbbbbb-2222222.json",
            "settings.conflict-bbbbbbbb-3333333.md",
            "sub/settings.conflict-bbbbbbbb-4444444.json",
        ];
        for rel in [
            "settings.json",
            "settings.md",
            "sub/settings.json",
            selected,
            kept[0],
            kept[1],
            kept[2],
        ] {
            write(&repo.staging, rel, rel.as_bytes());
        }
        repo.git.ok(&["add", "-A"]).unwrap();
        repo.git.ok(&["commit", "-m", "seed"]).unwrap();
        let main_before = repo.git.rev("refs/heads/main").unwrap();
        let files_before = repo.git.ok(&["ls-files"]).unwrap();

        let tx = repo.begin_tx(PK, "HEAD", resolve_index).unwrap();
        // The two wrong-live entries are offered and must be ignored.
        let selection = [
            PathBuf::from(selected),
            PathBuf::from(kept[1]),
            PathBuf::from(kept[2]),
        ];
        resolve(&tx, Path::new("settings.json"), &selection, b"merged").unwrap();

        let tracked = committed(&tx.git);
        assert!(
            !tracked.iter().any(|f| f == selected),
            "the selected sibling survived: {tracked:?}"
        );
        for k in kept {
            assert!(
                tracked.iter().any(|f| f == k),
                "{k} was removed: {tracked:?}"
            );
        }
        assert_eq!(
            fs::read(tx.worktree.join("settings.json")).unwrap(),
            b"merged"
        );
        assert!(!tx.worktree.join(selected).exists());
        assert_eq!(tx.git.ok(&["status", "--porcelain"]).unwrap(), "");

        assert_eq!(repo.git.rev("refs/heads/main").unwrap(), main_before);
        assert_eq!(repo.git.ok(&["ls-files"]).unwrap(), files_before);
        assert_eq!(
            fs::read(repo.staging.join(selected)).unwrap(),
            selected.as_bytes()
        );
    }

    /// Symlinks are never followed. Another device can commit a mode-120000
    /// blob at a live path; writing "through" it would put a user's merged
    /// bytes wherever it points.
    #[cfg(unix)]
    #[test]
    fn resolve_refuses_to_write_through_a_symlink() {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let repo = Repo::init(home.path(), "proj-claude", root.path(), "Mac A Pro", ID_A).unwrap();
        // A staging repo checked out by an older build, before `core.symlinks=false`.
        repo.git.ok(&["config", "core.symlinks", "true"]).unwrap();
        write(&repo.staging, "elsewhere.json", b"untouched");
        std::os::unix::fs::symlink("elsewhere.json", repo.staging.join("settings.json")).unwrap();
        repo.git.ok(&["add", "-A"]).unwrap();
        repo.git.ok(&["commit", "-m", "seed"]).unwrap();

        let tx = repo.begin_tx(PK, "HEAD", resolve_index).unwrap();
        let err = resolve(&tx, Path::new("settings.json"), &[], b"merged")
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a regular file"), "{err}");
        assert_eq!(
            fs::read(tx.worktree.join("elsewhere.json")).unwrap(),
            b"untouched"
        );
        assert!(fs::symlink_metadata(tx.worktree.join("settings.json"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    /// Under `core.symlinks=false` a mode-120000 entry is checked out as a
    /// plain file, and `git add` would keep the link mode over the chosen
    /// text, which receivers then drop: the resolve commits a regular file.
    #[test]
    fn resolve_over_a_symlink_entry_commits_a_regular_file() {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let repo = Repo::init(home.path(), "proj-claude", root.path(), "Mac A Pro", ID_A).unwrap();
        write(home.path(), "link-text", b"elsewhere.json");
        let src = home.path().join("link-text");
        let oid = repo
            .git
            .ok(&["hash-object", "-w", "--", src.to_str().unwrap()])
            .unwrap();
        let info = format!("120000,{oid},settings.json");
        repo.git
            .ok(&["update-index", "--add", "--cacheinfo", &info])
            .unwrap();
        // A `.gitignore` copied in from the tracked root governs that
        // project's repo, never ours: the regular file is staged anyway.
        write(&repo.staging, ".gitignore", b"*.json\n");
        repo.git.ok(&["add", "-f", "--", ".gitignore"]).unwrap();
        repo.git.ok(&["commit", "-m", "seed"]).unwrap();

        let tx = repo.begin_tx(PK, "HEAD", resolve_index).unwrap();
        resolve(&tx, Path::new("settings.json"), &[], b"merged").unwrap();

        let tree = tx
            .git
            .ok(&["ls-tree", "HEAD", "--", "settings.json"])
            .unwrap();
        assert!(tree.starts_with("100644 blob "), "{tree}");
    }

    /// With a sealing codec, the chosen text of a Secret path is committed
    /// sealed, so is a non-Secret path whose staged blob is an envelope
    /// (sticky), and an envelope handed in is committed as it is.
    #[test]
    fn resolve_seals_a_secret_path_once() {
        let home = TempDir::new().unwrap();
        let root = TempDir::new().unwrap();
        let mut repo =
            Repo::init(home.path(), "proj-claude", root.path(), "Mac A Pro", ID_A).unwrap();
        let id = crypt::generate().unwrap();
        let staging = repo.staging.clone();
        repo.set_codec(crate::mirror::Codec::new(
            Some(id.recipient()),
            std::sync::Arc::new(std::sync::RwLock::new(Some(id.clone()))),
            crate::project::SensitiveMatcher::default_secret(),
            &staging,
        ));
        let sealed = |plain: &[u8]| crypt::seal(&id.recipient(), plain).unwrap();
        write(&repo.staging, ".npmrc", &sealed(b"TOKEN=base\n"));
        write(&repo.staging, "notes.md", &sealed(b"sticky\n"));
        repo.git.ok(&["add", "-A"]).unwrap();
        repo.git.ok(&["commit", "-m", "seed"]).unwrap();

        let tx = repo.begin_tx(PK, "HEAD", resolve_index).unwrap();
        let head = |rel: &str| raw(&tx.git, &["cat-file", "blob", &format!("HEAD:{rel}")]).unwrap();

        resolve(&tx, Path::new(".npmrc"), &[], b"TOKEN=chosen\n").unwrap();
        let blob = head(".npmrc");
        assert!(crypt::is_envelope(&blob));
        assert_eq!(crypt::open(&id, &blob).unwrap(), b"TOKEN=chosen\n");

        let envelope = sealed(b"TOKEN=other\n");
        resolve(&tx, Path::new(".npmrc"), &[], &envelope).unwrap();
        assert_eq!(head(".npmrc"), envelope);

        resolve(&tx, Path::new("notes.md"), &[], b"edited\n").unwrap();
        let blob = head("notes.md");
        assert!(crypt::is_envelope(&blob));
        assert_eq!(crypt::open(&id, &blob).unwrap(), b"edited\n");
    }

    // --- presence: delete vs re-add ----------------------------------------

    const V: &[u8] = b"v\n";
    const W: &[u8] = b"w\n";
    const T0: i64 = 1_000_000;

    fn tracked(keys: &[&str]) -> EntryList {
        use crate::project::{EntryRecord, ProjectFile, State};
        ProjectFile {
            entries: keys
                .iter()
                .map(|k| {
                    let rec = EntryRecord {
                        gen: 1,
                        state: State::Tracked,
                    };
                    ((*k).to_string(), rec)
                })
                .collect(),
        }
        .tracked()
    }

    /// A user event writing `rel`, at `T0 + at`.
    fn put(repo: &Path, rel: &str, body: &[u8], subject: &str, at: i64) {
        write(repo, rel, body);
        commit_at(repo, subject, T0 + at);
    }

    /// A user event deleting `rels`, at `T0 + at`.
    fn del(repo: &Path, rels: &[&str], subject: &str, at: i64) {
        for rel in rels {
            fs::remove_file(repo.join(rel)).unwrap();
        }
        commit_at(repo, subject, T0 + at);
    }

    /// `git merge --no-commit` as the engine will run it: a conflict is
    /// resolved first, so the index holds the merge result.
    fn merge_in_progress(git: &Git, r: &str, my_id: &str, their_id: &str, extra: &[&str]) {
        let mut args = vec!["merge", "--no-ff", "--no-commit", "--no-edit"];
        args.extend_from_slice(extra);
        args.push(r);
        let out = git.run(&args).unwrap();
        if !out.status.success() {
            resolve_index(git, r, my_id, their_id, Winner::Newer).unwrap();
        }
    }

    fn index_tree(git: &Git) -> String {
        git.ok(&["write-tree"]).unwrap()
    }

    fn in_index(git: &Git, rel: &str) -> bool {
        !git.ok(&["ls-files", "--", &format!(":(literal){rel}")])
            .unwrap()
            .is_empty()
    }

    /// Each device merges the other and settles. Returns what each settle
    /// changed and asserts the two index trees are identical.
    fn settle_both(p: &Pair, entries: &EntryList) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let (ga, gb) = (p.ga(), p.gb());
        let rb = p.fetch(&ga, &p.b, ID_B);
        let ra = p.fetch(&gb, &p.a, ID_A);
        merge_in_progress(&ga, &rb, ID_A, ID_B, &[]);
        merge_in_progress(&gb, &ra, ID_B, ID_A, &[]);
        let got_a = settle_presence(&ga, "HEAD", &rb, entries).unwrap();
        let got_b = settle_presence(&gb, "HEAD", &ra, entries).unwrap();
        assert_eq!(index_tree(&ga), index_tree(&gb), "settled trees differ");
        (got_a, got_b)
    }

    /// `rel` is staged and live on both devices with `body`, or gone from both.
    fn assert_presence(p: &Pair, rel: &str, body: Option<&[u8]>) {
        for (dir, git) in [(&p.a, p.ga()), (&p.b, p.gb())] {
            assert_eq!(in_index(&git, rel), body.is_some(), "{rel} in index");
            match body {
                Some(b) => assert_eq!(read(dir, rel), b, "{rel} bytes"),
                None => assert!(!dir.join(rel).exists(), "{rel} still live"),
            }
        }
    }

    fn paths(rels: &[&str]) -> Vec<PathBuf> {
        rels.iter().map(PathBuf::from).collect()
    }

    /// A deletes F and restores it; B deletes F `b_delete` seconds in. git
    /// alone deletes F (A's F equals the base).
    fn restore_vs_delete(a_restore: i64, b_delete: i64) -> Pair {
        let p = pair(&[("F.md", V)]);
        del(&p.a, &["F.md"], "local aaaaaaaa", 100);
        put(&p.a, "F.md", V, "local aaaaaaaa", a_restore);
        del(&p.b, &["F.md"], "local bbbbbbbb", b_delete);
        p
    }

    #[test]
    fn presence_a_re_add_newer_than_the_delete_is_kept() {
        let p = restore_vs_delete(300, 200);
        let (a, b) = settle_both(&p, &tracked(&["F.md"]));
        assert_eq!((a, b), (paths(&["F.md"]), paths(&["F.md"])));
        assert_presence(&p, "F.md", Some(V));
    }

    #[test]
    fn presence_a_delete_newer_than_the_restore_stays_deleted() {
        let p = restore_vs_delete(200, 300);
        let (a, b) = settle_both(&p, &tracked(&["F.md"]));
        assert_eq!((a, b), (vec![], vec![]));
        assert_presence(&p, "F.md", None);
    }

    /// `tp == td - PRESENCE_TIE_SECS` is a tie and keeps the file; one more
    /// second and the delete wins.
    #[test]
    fn presence_events_within_the_tie_window_keep_the_file() {
        let p = restore_vs_delete(200, 200 + PRESENCE_TIE_SECS);
        let (a, b) = settle_both(&p, &tracked(&["F.md"]));
        assert_eq!((a, b), (paths(&["F.md"]), paths(&["F.md"])));
        assert_presence(&p, "F.md", Some(V));

        let p = restore_vs_delete(200, 201 + PRESENCE_TIE_SECS);
        let (a, b) = settle_both(&p, &tracked(&["F.md"]));
        assert_eq!((a, b), (vec![], vec![]));
        assert_presence(&p, "F.md", None);
    }

    /// The base lacks F. A adds F and deletes it later; B adds F in between.
    /// git keeps B's add, so the settle itself has to remove it.
    fn add_vs_later_delete(b_body: &[u8], b_exec: bool) -> Pair {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let p = pair(&[("other.md", V)]);
        put(&p.a, "F.md", V, "local aaaaaaaa", 100);
        del(&p.a, &["F.md"], "local aaaaaaaa", 300);
        write(&p.b, "F.md", b_body);
        if b_exec {
            #[cfg(unix)]
            fs::set_permissions(p.b.join("F.md"), fs::Permissions::from_mode(0o755)).unwrap();
        }
        commit_at(&p.b, "local bbbbbbbb", T0 + 200);
        p
    }

    #[test]
    fn presence_a_newer_informed_delete_removes_a_peer_add() {
        let p = add_vs_later_delete(V, false);
        let (a, b) = settle_both(&p, &tracked(&["F.md"]));
        assert_eq!((a, b), (paths(&["F.md"]), paths(&["F.md"])));
        assert_presence(&p, "F.md", None);
    }

    #[test]
    fn presence_never_removes_different_bytes() {
        let p = add_vs_later_delete(W, false);
        let (a, b) = settle_both(&p, &tracked(&["F.md"]));
        assert_eq!((a, b), (vec![], vec![]));
        assert_presence(&p, "F.md", Some(W));
    }

    #[cfg(unix)]
    #[test]
    fn presence_never_removes_a_changed_mode() {
        let p = add_vs_later_delete(V, true);
        let (a, b) = settle_both(&p, &tracked(&["F.md"]));
        assert_eq!((a, b), (vec![], vec![]));
        assert_presence(&p, "F.md", Some(V));
        let mode = p.ga().ok(&["ls-files", "-s", "--", "F.md"]).unwrap();
        assert!(mode.starts_with("100755"), "{mode}");
    }

    /// Modify/delete: resolve_index keeps the modification, and a newer
    /// delete does not take it away.
    #[test]
    fn presence_a_newer_delete_never_beats_a_modification() {
        let p = pair(&[("F.md", V)]);
        put(&p.a, "F.md", W, "local aaaaaaaa", 100);
        del(&p.b, &["F.md"], "local bbbbbbbb", 300);
        let (a, b) = settle_both(&p, &tracked(&["F.md"]));
        assert_eq!((a, b), (vec![], vec![]));
        assert_presence(&p, "F.md", Some(W));
    }

    #[test]
    fn presence_skips_untracked_private_and_sibling_paths() {
        let names = [
            "docs/keep.md",
            "docs/.dotloreproject",
            "docs/x.conflict-aaaaaaaa-1234567.md",
            "other.md",
        ];
        let seed: Vec<(&str, &[u8])> = names.iter().map(|n| (*n, V)).collect();
        let p = pair(&seed);
        del(&p.a, &names, "local aaaaaaaa", 100);
        for n in names {
            write(&p.a, n, V);
        }
        commit_at(&p.a, "local aaaaaaaa", T0 + 300);
        del(&p.b, &names, "local bbbbbbbb", 200);

        let (a, b) = settle_both(&p, &tracked(&["docs/"]));
        assert_eq!((a, b), (paths(&["docs/keep.md"]), paths(&["docs/keep.md"])));
        assert_presence(&p, "docs/keep.md", Some(V));
        for n in &names[1..] {
            assert_presence(&p, n, None);
        }
    }

    /// The result is a function of the two tips, not of which one is HEAD.
    #[test]
    fn presence_swapping_ours_and_theirs_gives_the_same_tree() {
        let p = pair(&[("F.md", V), ("G.md", V), ("H.md", V)]);
        // F: A restores late. G: B deletes late. H: both edit, a conflict.
        del(&p.a, &["F.md", "G.md"], "local aaaaaaaa", 100);
        write(&p.a, "F.md", V);
        write(&p.a, "G.md", V);
        write(&p.a, "H.md", W);
        commit_at(&p.a, "local aaaaaaaa", T0 + 300);
        del(&p.b, &["F.md"], "local bbbbbbbb", 200);
        write(&p.b, "H.md", b"b\n");
        commit_at(&p.b, "local bbbbbbbb", T0 + 250);
        del(&p.b, &["G.md"], "local bbbbbbbb", 400);

        let (a, b) = settle_both(&p, &tracked(&["F.md", "G.md", "H.md"]));
        assert_eq!(a, b);
        assert_presence(&p, "F.md", Some(V));
        assert_presence(&p, "G.md", None);
    }

    /// Case 4. M0 has F; C deletes it Sunday; A deletes it Monday and B
    /// restores it Tuesday on top. When D_A is the kept head R fast-forwards;
    /// when D_C is kept, R merges into D_C. This function never compares
    /// hashes, so that merge in both directions is every order there is.
    #[test]
    fn presence_case_4_keeps_the_restore_in_either_direction() {
        const DAY: i64 = 86_400;
        let p = pair(&[("F.md", V)]);
        del(&p.b, &["F.md"], "local cccccccc", DAY);
        del(&p.a, &["F.md"], "local aaaaaaaa", 2 * DAY);
        put(&p.a, "F.md", V, "local bbbbbbbb", 3 * DAY);

        let (a, b) = settle_both(&p, &tracked(&["F.md"]));
        assert_eq!((a, b), (paths(&["F.md"]), paths(&["F.md"])));
        assert_presence(&p, "F.md", Some(V));
    }

    /// Without a merge-base every old event would be in range; an ancient
    /// delete of a same-named path must not act.
    #[test]
    fn presence_does_nothing_without_a_merge_base() {
        let dir = TempDir::new().unwrap();
        let (a, b) = (dir.path().join("A"), dir.path().join("B"));
        for d in [&a, &b] {
            fs::create_dir_all(d).unwrap();
            fixture_git(d, T0, &["init", "-q", "-b", "main"]);
        }
        put(&a, "G.md", V, "local aaaaaaaa", 50);
        put(&a, "F.md", V, "local aaaaaaaa", 100);
        del(&a, &["F.md"], "local aaaaaaaa", 300);
        put(&b, "F.md", V, "local bbbbbbbb", 200);

        let ga = Git::new(a.clone(), "Mac A Pro", ID_A);
        let r = "refs/remotes/pk/b/main";
        ga.ok(&["fetch", b.to_str().unwrap(), &format!("+main:{r}")])
            .unwrap();
        merge_in_progress(&ga, r, ID_A, ID_B, &["--allow-unrelated-histories"]);
        let got = settle_presence(&ga, "HEAD", r, &tracked(&["F.md", "G.md"])).unwrap();
        assert!(got.is_empty(), "{got:?}");
        assert!(in_index(&ga, "F.md"));
        assert_eq!(read(&a, "F.md"), V);
    }

    #[test]
    fn presence_has_no_candidates_when_a_peer_only_added_files() {
        let p = pair(&[("F.md", V)]);
        put(&p.a, "H.md", V, "local aaaaaaaa", 100);
        put(&p.b, "G.md", V, "local bbbbbbbb", 200);
        let (a, b) = settle_both(&p, &tracked(&["F.md", "G.md", "H.md"]));
        assert_eq!((a, b), (vec![], vec![]));
        for f in ["F.md", "G.md", "H.md"] {
            assert_presence(&p, f, Some(V));
        }
    }

    /// One side deleted, the other never touched the path: there is no
    /// present event to weigh, so git's clean delete stands.
    #[test]
    fn presence_leaves_a_lone_delete_alone() {
        let p = pair(&[("F.md", V)]);
        del(&p.a, &["F.md"], "local aaaaaaaa", 100);
        put(&p.b, "G.md", V, "local bbbbbbbb", 200);
        let (a, b) = settle_both(&p, &tracked(&["F.md", "G.md"]));
        assert_eq!((a, b), (vec![], vec![]));
        assert_presence(&p, "F.md", None);
    }

    /// A edits F and deletes it within the tie window; B never touches F.
    /// Both events are A's, so there is nothing to weigh: the delete stands.
    #[test]
    fn presence_a_same_side_edit_then_delete_is_left_alone() {
        let p = pair(&[("F.md", V)]);
        put(&p.a, "F.md", W, "local aaaaaaaa", 100);
        del(&p.a, &["F.md"], "local aaaaaaaa", 103);
        put(&p.b, "G.md", V, "local bbbbbbbb", 200);
        let (a, b) = settle_both(&p, &tracked(&["F.md", "G.md"]));
        assert_eq!((a, b), (vec![], vec![]));
        assert_presence(&p, "F.md", None);
    }

    /// A deletes F and re-adds it within the tie window; B never touches F.
    /// git's result stands.
    #[test]
    fn presence_a_same_side_delete_then_re_add_is_left_alone() {
        let p = pair(&[("F.md", V)]);
        del(&p.a, &["F.md"], "local aaaaaaaa", 100);
        put(&p.a, "F.md", V, "local aaaaaaaa", 103);
        put(&p.b, "G.md", V, "local bbbbbbbb", 200);
        let (a, b) = settle_both(&p, &tracked(&["F.md", "G.md"]));
        assert_eq!((a, b), (vec![], vec![]));
        assert_presence(&p, "F.md", Some(V));
    }

    impl Conflict {
        fn sibling_s(&self) -> String {
            self.sibling.to_string_lossy().into_owned()
        }
    }
}
