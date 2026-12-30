//! Cross-OS path rules.
//!
//! Git trees carry `/`-joined names that any device may have written. Windows
//! is the most restrictive filesystem a peer may sync to, so [`name_issue`]
//! names what NTFS cannot hold, [`case_collisions`] what a case-insensitive
//! filesystem cannot keep apart, [`git_rel`] turns a relative `Path` back into
//! git's `/` form, and [`rel_path`] is the single place a git rel becomes a
//! `Path`.
//!
//! On unix nothing here rejects a name a unix path can hold: [`rel_path`] and
//! [`rel_path_bytes`] are the plain conversions, so macOS behaviour does not
//! depend on these rules.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anyhow::Result;

/// Why a relative path cannot be stored on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NameIssue {
    /// Short human reason, for example `contains ':'`.
    pub reason: &'static str,
}

impl std::fmt::Display for NameIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason)
    }
}

/// `Some` when `rel` cannot be stored on Windows.
///
/// Each `/`-separated component is checked; the first problem, from left to
/// right, wins. Rejected:
/// - every NTFS alias of `.git`, as Git's own `is_ntfs_dotgit` sees it:
///   `.git`, the 8.3 short names `git~1`–`git~9` and Git's hashed short form
///   `gi7eba~1`–`gi7eba~9`, any ASCII case, followed only by dots and spaces
///   up to the end or up to a `:` (an alternate data stream such as
///   `.git::$INDEX_ALLOCATION`);
/// - `< > : " | ? *` and `\`, and control characters U+0000–U+001F;
/// - a trailing `.` or space;
/// - a reserved device stem (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`,
///   `LPT1`–`LPT9`, also with a superscript `¹ ² ³`), any case, with or
///   without an extension such as `nul.txt`;
/// - more than 255 UTF-16 code units.
///
/// Never gates anything on unix.
pub fn name_issue(rel: &str) -> Option<NameIssue> {
    rel.split('/').find_map(component_issue)
}

fn component_issue(component: &str) -> Option<NameIssue> {
    let reason = ntfs_dotgit(component)
        .or_else(|| component.chars().find_map(bad_char))
        .or_else(|| trailing_issue(component))
        .or_else(|| reserved_device(component).then_some("is a reserved Windows device name"))
        .or_else(|| {
            let units: usize = component.chars().map(char::len_utf16).sum();
            (units > 255).then_some("is longer than 255 UTF-16 code units")
        })?;
    Some(NameIssue { reason })
}

/// The `.git` aliases of [`name_issue`]. Checked before the generic rules so
/// `.git.`, `.git ` and `.git::$INDEX_ALLOCATION` report what they are.
fn ntfs_dotgit(component: &str) -> Option<&'static str> {
    let b = component.as_bytes();
    let (reason, rest) = if b.len() >= 4 && b[0] == b'.' && b[1..4].eq_ignore_ascii_case(b"git") {
        ("is a .git name", &b[4..])
    } else if b.len() >= 5 && b[..4].eq_ignore_ascii_case(b"git~") && (b'1'..=b'9').contains(&b[4])
    {
        ("is an 8.3 short name of .git", &b[5..])
    } else if b.len() >= 8
        && b[..7].eq_ignore_ascii_case(b"gi7eba~")
        && (b'1'..=b'9').contains(&b[7])
    {
        ("is an 8.3 short name of .git", &b[8..])
    } else {
        return None;
    };
    let tail = rest
        .iter()
        .position(|c| *c == b':')
        .map_or(rest, |i| &rest[..i]);
    tail.iter()
        .all(|c| matches!(c, b'.' | b' '))
        .then_some(reason)
}

fn bad_char(c: char) -> Option<&'static str> {
    match c {
        '<' => Some("contains '<'"),
        '>' => Some("contains '>'"),
        ':' => Some("contains ':'"),
        '"' => Some("contains '\"'"),
        '|' => Some("contains '|'"),
        '?' => Some("contains '?'"),
        '*' => Some("contains '*'"),
        '\\' => Some("contains '\\'"),
        '\u{0}'..='\u{1f}' => Some("contains a control character"),
        _ => None,
    }
}

fn trailing_issue(component: &str) -> Option<&'static str> {
    if component.ends_with('.') {
        Some("ends with '.'")
    } else if component.ends_with(' ') {
        Some("ends with a space")
    } else {
        None
    }
}

/// The stem is the text before the first `.`, so `nul.txt` matches.
fn reserved_device(component: &str) -> bool {
    let stem = component.split_once('.').map_or(component, |(s, _)| s);
    let chars: Vec<char> = stem.chars().collect();
    let word: String = chars.iter().take(3).collect();
    let word = word.to_ascii_lowercase();
    match chars.len() {
        3 => matches!(word.as_str(), "con" | "prn" | "aux" | "nul"),
        4 => {
            matches!(word.as_str(), "com" | "lpt")
                && matches!(chars[3], '1'..='9' | '\u{b9}' | '\u{b2}' | '\u{b3}')
        }
        _ => false,
    }
}

/// Pairs of names a case-insensitive filesystem cannot keep apart.
///
/// Compared per component: two names collide when they sit in the same
/// (exactly spelled) parent folder and are equal under Unicode lowercase
/// (`str::to_lowercase`). A folder collision is reported once, at the folder
/// (`Docs/x.md` + `docs/y.md` → `("Docs", "docs")`), and a file colliding
/// with a folder counts too (`Docs/x.md` + `docs`). Each pair is the two
/// colliding prefixes, byte-wise ordered; pairs are sorted.
pub fn case_collisions<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<(String, String)> {
    let mut groups: BTreeMap<(&str, String), BTreeSet<&str>> = BTreeMap::new();
    for path in paths {
        let mut end: usize = 0;
        for name in path.split('/') {
            let parent = &path[..end.saturating_sub(1)];
            let prefix = &path[..end + name.len()];
            end += name.len() + 1;
            if name.is_empty() {
                continue;
            }
            groups
                .entry((parent, name.to_lowercase()))
                .or_default()
                .insert(prefix);
        }
    }
    let mut pairs = BTreeSet::new();
    for spellings in groups.into_values() {
        let spellings: Vec<&str> = spellings.into_iter().collect();
        for (i, left) in spellings.iter().enumerate() {
            for right in &spellings[i + 1..] {
                pairs.insert(((*left).to_string(), (*right).to_string()));
            }
        }
    }
    pairs.into_iter().collect()
}

/// Git's form of a relative path: its components joined with `/`, never
/// `\`. For `<rev>:<path>` arguments, plain `update-index` paths and every
/// rel sent to the webview.
///
/// Nothing is dropped: `.`, `..` and a root stay in the text, so a caller
/// that relies on git (or its own check) to refuse `../x` still sees it. A
/// non-UTF-8 component is decoded lossily: a caller that hands the result to
/// git checks [`Path::to_str`] first.
pub fn git_rel(rel: &Path) -> String {
    let parts: Vec<Cow<'_, str>> = rel
        .components()
        .map(|c| match c {
            Component::RootDir => Cow::Borrowed(""),
            c => c.as_os_str().to_string_lossy(),
        })
        .collect();
    parts.join("/")
}

/// The single place a `/`-joined git rel becomes a [`Path`].
///
/// Unix: the plain conversion, so every caller's own checks stay what they
/// were. Windows: refuses what would not name that one path under the root —
/// an empty rel, `\` (a separator there, a name character on a Mac), any `:`
/// (a drive prefix or an alternate data stream), a root or UNC prefix, `.`
/// and `..`.
pub fn rel_path(rel: &str) -> Result<PathBuf> {
    #[cfg(windows)]
    {
        let p = PathBuf::from(rel);
        let plain = p.components().all(|c| matches!(c, Component::Normal(_)));
        if rel.is_empty() || rel.contains('\\') || rel.contains(':') || !plain {
            anyhow::bail!("path cannot exist on this computer: {rel:?}");
        }
        Ok(p)
    }
    #[cfg(not(windows))]
    Ok(PathBuf::from(rel))
}

/// [`rel_path`] for git's raw `-z` bytes. Unix paths are bytes, so this is
/// exact there; elsewhere only UTF-8 converts.
pub fn rel_path_bytes(bytes: &[u8]) -> Result<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Ok(std::ffi::OsStr::from_bytes(bytes).into())
    }
    #[cfg(not(unix))]
    {
        let rel = std::str::from_utf8(bytes)
            .map_err(|_| anyhow::anyhow!("path cannot exist on this computer: not UTF-8"))?;
        rel_path(rel)
    }
}

/// [`std::fs::canonicalize`] in the form Dotlore stores, shows and hands to
/// git.
///
/// Unix: exactly `fs::canonicalize`. Windows: `fs::canonicalize` answers
/// with a `\\?\` (verbatim) prefix, which git cannot take as a path argument
/// (`git fetch` reads `\\?\C:\…` as an ssh host, `git bundle verify` cannot
/// open it) and the UI should not show; it is dropped whenever the plain
/// form names the same path (see [`plain`]).
pub fn canonicalize(path: &Path) -> std::io::Result<PathBuf> {
    let real = std::fs::canonicalize(path)?;
    Ok(plain(&real).into_owned())
}

/// `path` without its `\\?\` prefix when the plain form names the same path:
/// `\\?\C:\x` → `C:\x`, `\\?\UNC\server\share\x` → `\\server\share\x`.
///
/// The prefix is kept when Win32 would read the plain form differently or
/// not at all: another verbatim kind (`\\?\Volume{…}`), a result of
/// `MAX_PATH` (260) UTF-16 units or more, or a component that only the
/// verbatim form keeps (a trailing `.` or space, a reserved device name, `.`
/// or `..`, a character NTFS refuses). Unix: unchanged.
pub fn plain(path: &Path) -> Cow<'_, Path> {
    #[cfg(windows)]
    if let Some(p) = path.to_str().and_then(plain_form) {
        return Cow::Owned(PathBuf::from(p));
    }
    Cow::Borrowed(path)
}

/// The rule of [`plain`] on text; `None` keeps `text` as it is.
#[cfg(any(windows, test))]
fn plain_form(text: &str) -> Option<String> {
    const MAX_PATH: usize = 260;
    let rest = text.strip_prefix(r"\\?\")?;
    let b = rest.as_bytes();
    let (plain, body) = if b.len() >= 4 && b[..3].eq_ignore_ascii_case(b"UNC") && b[3] == b'\\' {
        (format!(r"\\{}", &rest[4..]), &rest[4..])
    } else if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\' {
        (rest.to_string(), &rest[3..])
    } else {
        return None;
    };
    let plain_component = |c: &str| {
        !c.is_empty()
            && c != "."
            && c != ".."
            && trailing_issue(c).is_none()
            && !reserved_device(c)
            && c.chars().all(|ch| ch != '/' && bad_char(ch).is_none())
    };
    let components_ok = body.is_empty() || body.split('\\').all(plain_component);
    (components_ok && plain.encode_utf16().count() < MAX_PATH).then_some(plain)
}

/// Windows: whether the absolute `path` (as [`canonicalize`] gives it, or
/// with one more name joined) can be named only in its `\\?\` form, which
/// git cannot take as a path argument and the Win32 form would read as
/// another path (see [`plain`]): 260 UTF-16 units or more, a name ending in
/// `.` or a space, a reserved device name, a path that is not valid
/// Unicode. Such a provider or root would fail every cycle. Never off
/// Windows.
pub fn verbatim_only(path: &Path) -> bool {
    #[cfg(windows)]
    {
        let Some(text) = path.to_str() else {
            return true;
        };
        let verbatim = if text.starts_with(r"\\?\") {
            text.to_string()
        } else if let Some(unc) = text.strip_prefix(r"\\") {
            format!(r"\\?\UNC\{unc}")
        } else {
            format!(r"\\?\{text}")
        };
        plain_form(&verbatim).is_none()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Equal after stripping a leading Windows verbatim prefix.
///
/// `\\?\C:\x` equals `C:\x`. `\\?\UNC\server\share` equals `\\server\share`.
/// A path with no `\\?\` prefix — every macOS path — uses [`Path`] equality
/// unchanged.
pub fn same_path(a: &Path, b: &Path) -> bool {
    without_verbatim(a) == without_verbatim(b)
}

/// Comparison form of `path`. Not for filesystem calls: the `\\?\` prefix is
/// what lets Windows open a path longer than `MAX_PATH`.
pub(crate) fn without_verbatim(path: &Path) -> Cow<'_, Path> {
    let Some(text) = path.to_str() else {
        return Cow::Borrowed(path);
    };
    let b = text.as_bytes();
    if !b.starts_with(br"\\?\") {
        return Cow::Borrowed(path);
    }
    if b.len() >= 8 && b[4..7].eq_ignore_ascii_case(b"UNC") && b[7] == b'\\' {
        return Cow::Owned(PathBuf::from(format!(r"\\{}", &text[8..])));
    }
    Cow::Owned(PathBuf::from(&text[4..]))
}

/// Longest quoted parts of a report line: `rel`, `device` and `why` come
/// from another device or from git, so each is one bounded line of its own
/// and cannot push the rest of the line out of view. `rel` gets the most
/// room, since its tail names the file to rename; `device` matches
/// [`crate::cloud::clean_name`].
const REL_MAX: usize = 260;
const DEVICE_MAX: usize = 64;
const WHY_MAX: usize = 160;

/// `part` as it is quoted in a report line ([`crate::cloud::bounded_line`]).
fn quoted(part: &str, max: usize) -> String {
    crate::cloud::bounded_line(part, max)
}

/// `rel` as it is quoted in a report line ([`crate::cloud::one_line`]): its
/// spaces are kept as they are, since a trailing space may be the very
/// reason the name cannot exist.
fn quoted_rel(rel: &str) -> String {
    crate::cloud::one_line(rel, REL_MAX)
}

/// The report line for `rel` (git's `/` form), a name or slug this
/// computer cannot hold: never an error that stops a sync.
pub fn cannot_exist(rel: &str, issue: NameIssue) -> String {
    format!(
        "{}: cannot exist on this computer ({issue})",
        quoted_rel(rel)
    )
}

/// The report line for `rel`, a name in `device`'s newest bundle that
/// git refuses here ([`git_refuses`]): that bundle is not merged until a
/// newer one renames or removes it. Never an error that stops a sync.
pub fn waits_for_rename(rel: &str, issue: NameIssue, device: &str) -> String {
    format!(
        "{}, changes from {} wait until it is renamed",
        cannot_exist(rel, issue),
        quoted(device, DEVICE_MAX)
    )
}

/// The report line for `device`'s newest bundle when git cannot merge it
/// here, or read its tree, for a reason no single name explains; `why` is
/// git's own words. That bundle is held and tried again in the next cycle.
/// Never an error that stops a sync.
pub fn merge_waits(device: &str, why: &str) -> String {
    format!(
        "changes from {} wait: git cannot merge them on this computer ({})",
        quoted(device, DEVICE_MAX),
        quoted(why, WHY_MAX)
    )
}

/// Why Git for Windows refuses to put the raw tree name `name` in an index
/// even with `core.protectNTFS=false` (verified against git 2.56.1): its
/// `verify_path` reads a drive prefix at the start of the path (any ASCII
/// byte, or up to four non-ASCII bytes, then `:`), and splits on `\` as on
/// `/`, refusing an empty, `.`, `..` or `.git` part (any case) and, for a
/// symlink, a `.gitmodules` part. A tree holding such a name cannot be
/// merged at all, so the Windows engine holds that peer's bundle instead.
/// Pure; never gates anything elsewhere, where these names are ordinary.
pub fn git_refuses(name: &[u8], symlink: bool) -> Option<NameIssue> {
    let reason = if drive_prefix(name) {
        "starts with a drive prefix"
    } else {
        name.split(|b| matches!(b, b'/' | b'\\'))
            .find_map(|part| refused_part(part, symlink))?
    };
    Some(NameIssue { reason })
}

/// Git's `has_dos_drive_prefix` on Windows.
fn drive_prefix(name: &[u8]) -> bool {
    match name.first() {
        None => false,
        Some(b) if b & 0x80 == 0 => name.get(1) == Some(&b':'),
        Some(_) => {
            let mut i = 1;
            while i < 4 && name.get(i).is_some_and(|b| b & 0x80 != 0) {
                i += 1;
            }
            name.get(i) == Some(&b':')
        }
    }
}

/// Git's `verify_dotfile` on one part, plus the empty part.
fn refused_part(part: &[u8], symlink: bool) -> Option<&'static str> {
    if part.is_empty() {
        Some("has an empty part between separators")
    } else if part == b"." || part == b".." {
        Some("has a '.' or '..' part between separators")
    } else if part.eq_ignore_ascii_case(b".git") {
        Some("has a .git part between separators")
    } else if symlink && part.eq_ignore_ascii_case(b".gitmodules") {
        Some("is a symlink with a .gitmodules part")
    } else {
        None
    }
}

/// A tree name that is not UTF-8. Git for Windows reads each invalid byte
/// as the Latin-1 character, so `caf\xe9.md` would land on `café.md`.
pub const NOT_UTF8: NameIssue = NameIssue {
    reason: "is not UTF-8",
};

/// A name that a case-insensitive filesystem cannot keep apart from
/// another one (see [`case_collisions`]).
pub const CASE_COLLISION: NameIssue = NameIssue {
    reason: "differs from another name only in letter case",
};

/// The tree names a worktree here must never hold, as `/`-joined
/// prefixes of git's raw names: for each name, the shortest prefix whose
/// last component has a [`name_issue`] or is not UTF-8 ([`NOT_UTF8`]), and
/// both prefixes of every [`case_collisions`] pair among the remaining
/// names ([`CASE_COLLISION`]). A prefix under another excluded prefix is
/// dropped: the folder covers it.
///
/// Built from the union of every tree a git command may write into a
/// worktree, so the patterns of [`Excluded::sparse_checkout`] hold for all
/// of them. The Windows and macOS engines use it ([`Excluded::here`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Excluded {
    prefixes: BTreeMap<Vec<u8>, NameIssue>,
}

impl Excluded {
    /// The exclusions for `names`, git's raw `/`-joined tree or index names.
    pub fn of<'a>(names: impl IntoIterator<Item = &'a [u8]>) -> Excluded {
        Excluded::by(names, component_issue, true)
    }

    /// What the volume of `worktree` (which holds a `.git`) cannot hold of
    /// `names`. Windows: [`Excluded::of`]. macOS: a name that is not UTF-8,
    /// which APFS refuses, and a case collision where the volume ignores
    /// letter case; every name only NTFS refuses is held. Elsewhere: nothing.
    pub fn here<'a>(worktree: &Path, names: impl IntoIterator<Item = &'a [u8]>) -> Excluded {
        #[cfg(windows)]
        {
            let _ = worktree;
            Excluded::of(names)
        }
        #[cfg(target_os = "macos")]
        {
            let case_blind = std::fs::symlink_metadata(worktree.join(".GIT")).is_ok();
            Excluded::by(names, |_| None, case_blind)
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        {
            let _ = (worktree, names.into_iter());
            Excluded::default()
        }
    }

    fn by<'a>(
        names: impl IntoIterator<Item = &'a [u8]>,
        issue: impl Fn(&str) -> Option<NameIssue>,
        case_blind: bool,
    ) -> Excluded {
        let mut found: BTreeMap<Vec<u8>, NameIssue> = BTreeMap::new();
        let mut plain: Vec<&str> = Vec::new();
        for name in names {
            match first_issue(name, &issue) {
                Some((end, issue)) => {
                    found.entry(name[..end].to_vec()).or_insert(issue);
                }
                None if case_blind => plain.extend(std::str::from_utf8(name).ok()),
                None => {}
            }
        }
        for (a, b) in case_collisions(plain) {
            for p in [a, b] {
                found.entry(p.into_bytes()).or_insert(CASE_COLLISION);
            }
        }
        let all: BTreeSet<Vec<u8>> = found.keys().cloned().collect();
        found.retain(|p, _| !ancestors(p).any(|a| all.contains(a)));
        Excluded { prefixes: found }
    }

    /// Why `rel` (git's raw name) cannot be held: the issue of `rel` or of
    /// the excluded folder it sits under.
    pub fn issue(&self, rel: &[u8]) -> Option<NameIssue> {
        ancestors(rel)
            .chain([rel])
            .find_map(|p| self.prefixes.get(p).copied())
    }

    /// [`Excluded::issue`] with ASCII letters compared case-blind, the way
    /// git matches sparse patterns on a case-insensitive volume
    /// (`core.ignorecase`): a live spelling the tree never had (`DOCS/y.md`
    /// beside an excluded `docs`) is outside the sparse definition too.
    pub fn issue_folded(&self, rel: &[u8]) -> Option<NameIssue> {
        ancestors(rel).chain([rel]).find_map(|p| {
            self.prefixes
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(p))
                .map(|(_, i)| *i)
        })
    }

    /// Both sets: every prefix either keeps out, a prefix under another
    /// one dropped as in [`Excluded::of`]. Unlike `of` over both name lists,
    /// two names that collide only across the lists stay in.
    pub fn union(mut self, other: &Excluded) -> Excluded {
        for (p, issue) in &other.prefixes {
            self.prefixes.entry(p.clone()).or_insert(*issue);
        }
        let all: BTreeSet<Vec<u8>> = self.prefixes.keys().cloned().collect();
        self.prefixes
            .retain(|p, _| !ancestors(p).any(|a| all.contains(a)));
        self
    }

    /// Whether nothing is excluded.
    pub fn is_empty(&self) -> bool {
        self.prefixes.is_empty()
    }

    /// Every excluded prefix with its issue, byte-wise ordered.
    pub fn iter(&self) -> impl Iterator<Item = (&[u8], NameIssue)> {
        self.prefixes.iter().map(|(p, i)| (p.as_slice(), *i))
    }

    /// The whole non-cone sparse-checkout file: `/*`, then one
    /// [`sparse_exclude`] line per excluded prefix.
    pub fn sparse_checkout(&self) -> Vec<u8> {
        let mut out = b"/*\n".to_vec();
        for p in self.prefixes.keys() {
            out.extend(exclude_line(p));
            out.push(b'\n');
        }
        out
    }
}

/// The end of the shortest prefix of `name` whose last component cannot be
/// held, with the reason.
fn first_issue(
    name: &[u8],
    issue: impl Fn(&str) -> Option<NameIssue>,
) -> Option<(usize, NameIssue)> {
    let mut end = 0;
    for component in name.split(|b| *b == b'/') {
        end += component.len();
        let issue = match std::str::from_utf8(component) {
            Ok(s) => issue(s),
            Err(_) => Some(NOT_UTF8),
        };
        if let Some(issue) = issue {
            return Some((end, issue));
        }
        end += 1;
    }
    None
}

/// Every proper folder prefix of `rel`: `a/b/c` → `a`, `a/b`.
fn ancestors(rel: &[u8]) -> impl Iterator<Item = &[u8]> {
    rel.iter()
        .enumerate()
        .filter(|(_, b)| **b == b'/')
        .map(move |(i, _)| &rel[..i])
}

/// The non-cone sparse-checkout pattern (gitignore syntax) that leaves out
/// exactly `rel`, a raw `/`-joined git name, and everything under it.
///
/// `!/` anchors a negation at the worktree root; every `\ * ? [ ] ! #` and
/// every trailing space is backslash-escaped, so git matches the name
/// literally (a trailing space would otherwise be trimmed). A line break
/// has no escape in a pattern line: `?` stands in for each LF and CR, so
/// that name is still left out, along with any sibling that differs from
/// it only there.
pub fn sparse_exclude(rel: &str) -> String {
    String::from_utf8(exclude_line(rel.as_bytes()))
        .expect("only ASCII is added or replaced, so UTF-8 stays UTF-8")
}

/// [`sparse_exclude`] on raw bytes: git names need not be UTF-8.
fn exclude_line(rel: &[u8]) -> Vec<u8> {
    let trailing = rel.len() - rel.iter().rev().take_while(|b| **b == b' ').count();
    let mut out = b"!/".to_vec();
    for (i, &b) in rel.iter().enumerate() {
        match b {
            b'\n' | b'\r' => out.push(b'?'),
            b'\\' | b'*' | b'?' | b'[' | b']' | b'!' | b'#' => out.extend([b'\\', b]),
            b' ' if i >= trailing => out.extend([b'\\', b' ']),
            _ => out.push(b),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE: &str = "is a reserved Windows device name";
    const DOT_GIT: &str = "is a .git name";
    const SHORT_GIT: &str = "is an 8.3 short name of .git";
    const DRIVE: &str = "starts with a drive prefix";
    const DOT_GIT_PART: &str = "has a .git part between separators";
    const DOT_PART: &str = "has a '.' or '..' part between separators";
    const EMPTY_PART: &str = "has an empty part between separators";
    const GITMODULES_LINK: &str = "is a symlink with a .gitmodules part";

    /// One row per rule and per `.git` alias form. Every alias row asserts
    /// the alias reason, so the generic `:` / trailing-dot rules cannot make
    /// it pass by accident.
    #[test]
    fn name_issue_table() {
        let rows: &[(&str, Option<&str>)] = &[
            // Plain names.
            ("ok.md", None),
            ("docs/a.md", None),
            ("docs/.github/x.md", None),
            (".gitignore", None),
            (".github", None),
            (".gitx", None),
            ("git", None),
            ("git~0", None),
            ("gi7eba", None),
            ("CONSOLE.md", None),
            ("COM10", None),
            ("LPT0", None),
            ("a.b.c", None),
            ("Ünïcödé.md", None),
            // Characters NTFS refuses.
            ("a<b", Some("contains '<'")),
            ("a>b", Some("contains '>'")),
            ("a:b.md", Some("contains ':'")),
            ("docs/a:b.md", Some("contains ':'")),
            ("a\"b", Some("contains '\"'")),
            ("a|b", Some("contains '|'")),
            ("a?b", Some("contains '?'")),
            ("a*b.md", Some("contains '*'")),
            ("docs\\x.md", Some("contains '\\'")),
            ("a\u{1}b", Some("contains a control character")),
            ("a\u{1f}b", Some("contains a control character")),
            ("a\tb", Some("contains a control character")),
            // Trailing dot or space, in any component.
            ("trail.", Some("ends with '.'")),
            ("trail ", Some("ends with a space")),
            ("dir./x.md", Some("ends with '.'")),
            ("dir /x.md", Some("ends with a space")),
            // Reserved device names: any case, with or without extension.
            ("CON", Some(DEVICE)),
            ("con", Some(DEVICE)),
            ("CON.md", Some(DEVICE)),
            ("PRN", Some(DEVICE)),
            ("aux.txt", Some(DEVICE)),
            ("NUL", Some(DEVICE)),
            ("nul.tar.gz", Some(DEVICE)),
            ("COM1", Some(DEVICE)),
            ("com9.log", Some(DEVICE)),
            ("LPT1", Some(DEVICE)),
            ("lpt9", Some(DEVICE)),
            ("COM\u{b9}", Some(DEVICE)),
            ("com\u{b2}.md", Some(DEVICE)),
            ("LPT\u{b3}", Some(DEVICE)),
            ("docs/CON/x.md", Some(DEVICE)),
            // `.git` in any case.
            (".git", Some(DOT_GIT)),
            (".GIT", Some(DOT_GIT)),
            (".Git/config", Some(DOT_GIT)),
            ("docs/.git/hooks/post-commit", Some(DOT_GIT)),
            // `.git` with trailing dots or spaces.
            (".git.", Some(DOT_GIT)),
            (".git..", Some(DOT_GIT)),
            (".git ", Some(DOT_GIT)),
            (".git. ", Some(DOT_GIT)),
            (".GIT ./config", Some(DOT_GIT)),
            ("docs/.git ", Some(DOT_GIT)),
            // `.git` with an alternate data stream suffix.
            (".git::$INDEX_ALLOCATION", Some(DOT_GIT)),
            (".git::$INDEX_ALLOCATION/hooks/x", Some(DOT_GIT)),
            (".git:stream", Some(DOT_GIT)),
            (".git. :x", Some(DOT_GIT)),
            // 8.3 short names `git~1`..`git~9`, any case, dots/spaces/ADS.
            ("git~1", Some(SHORT_GIT)),
            ("GIT~1", Some(SHORT_GIT)),
            ("GIT~1/hooks/post-commit", Some(SHORT_GIT)),
            ("git~9", Some(SHORT_GIT)),
            ("Git~2.", Some(SHORT_GIT)),
            ("git~1 ", Some(SHORT_GIT)),
            ("git~1::$INDEX_ALLOCATION", Some(SHORT_GIT)),
            // Git's hashed short form `gi7eba~1`..`gi7eba~9`.
            ("gi7eba~1", Some(SHORT_GIT)),
            ("GI7EBA~1", Some(SHORT_GIT)),
            ("gi7eba~9", Some(SHORT_GIT)),
            ("gi7eba~1.", Some(SHORT_GIT)),
            ("gi7eba~1 ", Some(SHORT_GIT)),
            ("gi7eba~1:x", Some(SHORT_GIT)),
            // Not an alias: more text after the prefix.
            (".git.x", None),
            ("git~1x", None),
            ("gi7eba~1x", None),
            ("git~10", None),
            // NTFS component limit is 255 UTF-16 code units.
            (&"a".repeat(255), None),
        ];
        for (rel, want) in rows {
            assert_eq!(
                name_issue(rel).map(|i| i.reason),
                *want,
                "name_issue({rel:?})"
            );
        }
        // U+10000 is one scalar and two UTF-16 units: 128 of them is 256.
        let long: String = std::iter::repeat_n('\u{10000}', 128).collect();
        assert_eq!(
            name_issue(&long).map(|i| i.reason),
            Some("is longer than 255 UTF-16 code units")
        );
    }

    #[test]
    fn case_collisions_per_component_and_prefix() {
        let rows: &[(&[&str], &[(&str, &str)])] = &[
            (&["A.md", "a.md"], &[("A.md", "a.md")]),
            (&["a/b.md", "a/B.md"], &[("a/B.md", "a/b.md")]),
            // A folder collides once, at the folder, not per file below it.
            (&["Docs/a.md", "docs/a.md"], &[("Docs", "docs")]),
            (&["Docs/x.md", "docs/y.md"], &[("Docs", "docs")]),
            // File versus folder.
            (&["Docs/x.md", "docs"], &[("Docs", "docs")]),
            (&["a.md", "b.md", "docs/a.md"], &[]),
            (&["x.md", "x.md"], &[]),
            // Unicode lowercase, not ASCII only.
            (&["Ä.md", "ä.md"], &[("Ä.md", "ä.md")]),
            (
                &["a.md", "A.md", "A.MD"],
                &[("A.MD", "A.md"), ("A.MD", "a.md"), ("A.md", "a.md")],
            ),
        ];
        for (paths, want) in rows {
            let want: Vec<(String, String)> = want
                .iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect();
            assert_eq!(case_collisions(paths.iter().copied()), want, "{paths:?}");
        }
    }

    #[test]
    fn git_rel_joins_normal_components_with_slashes() {
        assert_eq!(git_rel(Path::new("CLAUDE.md")), "CLAUDE.md");
        assert_eq!(git_rel(Path::new("docs/a.md")), "docs/a.md");
        assert_eq!(
            git_rel(&Path::new("docs").join("deep").join("a.md")),
            "docs/deep/a.md"
        );
        assert_eq!(git_rel(Path::new("docs/")), "docs");
        assert_eq!(git_rel(Path::new("")), "");
        // Nothing a caller's check (or git) must still refuse is dropped.
        assert_eq!(git_rel(Path::new("../outside.md")), "../outside.md");
        assert_eq!(git_rel(Path::new("docs/../x.md")), "docs/../x.md");
        assert_eq!(git_rel(Path::new("./x.md")), "./x.md");
        assert_eq!(git_rel(Path::new("/abs.md")), "/abs.md");
        #[cfg(windows)]
        assert_eq!(git_rel(Path::new(r"docs\deep\a.md")), "docs/deep/a.md");
        // On unix `\` is part of a name, never a separator.
        #[cfg(unix)]
        assert_eq!(git_rel(Path::new(r"docs/a\b.md")), r"docs/a\b.md");
    }

    #[test]
    fn rel_path_keeps_slashes_and_rejects_windows_escapes() {
        assert_eq!(rel_path("docs/a.md").unwrap(), PathBuf::from("docs/a.md"));
        assert_eq!(rel_path("docs/a.md").unwrap().to_str(), Some("docs/a.md"));
        assert_eq!(
            rel_path_bytes(b"docs/a.md").unwrap().to_str(),
            Some("docs/a.md")
        );
        let windows_only = [
            r"docs\x.md",
            "a:b.md",
            "C:x.md",
            "docs/a.md:stream",
            "//server/share/x",
            "/abs.md",
            "../x.md",
            "docs/../x.md",
            "",
        ];
        for rel in windows_only {
            if cfg!(windows) {
                assert!(rel_path(rel).is_err(), "{rel:?}");
                assert!(rel_path_bytes(rel.as_bytes()).is_err(), "{rel:?}");
            } else {
                // Unix keeps the plain conversion: callers vet as before.
                assert_eq!(rel_path(rel).unwrap(), PathBuf::from(rel), "{rel:?}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn rel_path_bytes_is_exact_on_unix() {
        use std::os::unix::ffi::OsStrExt;
        for bytes in [&b"a\\b.md"[..], b"a\x01b", b"caf\xe9.md", b"docs/x.md"] {
            assert_eq!(rel_path_bytes(bytes).unwrap().as_os_str().as_bytes(), bytes);
        }
    }

    #[cfg(windows)]
    #[test]
    fn rel_path_bytes_needs_utf8_on_windows() {
        assert!(rel_path_bytes(b"caf\xe9.md").is_err());
    }

    #[test]
    fn verbatim_paths_compare_equal_to_plain_paths() {
        assert!(same_path(Path::new(r"\\?\C:\x"), Path::new(r"C:\x")));
        assert!(!same_path(Path::new(r"\\?\C:\x"), Path::new(r"C:\y")));
        assert!(same_path(
            Path::new(r"\\?\UNC\server\share"),
            Path::new(r"\\server\share"),
        ));
        assert!(same_path(
            Path::new(r"\\?\unc\server\share"),
            Path::new(r"\\server\share"),
        ));
        assert!(!same_path(
            Path::new(r"\\?\UNC\server\share"),
            Path::new(r"\\other\share"),
        ));
        assert!(same_path(Path::new("/tmp/a"), Path::new("/tmp/a")));
        assert!(!same_path(Path::new("/tmp/a"), Path::new("/tmp/b")));
        assert_eq!(without_verbatim(Path::new("/tmp/a")), Path::new("/tmp/a"));
    }

    /// Contract: what `canonicalize` stores on Windows. Pure text, so it runs
    /// on every OS; `plain` itself is the identity off Windows.
    #[test]
    fn plain_form_drops_the_verbatim_prefix_only_when_it_names_the_same_path() {
        let long = format!(r"\\?\C:\{}", "a".repeat(257));
        let fits = format!(r"\\?\C:\{}", "a".repeat(256));
        let rows: &[(&str, Option<&str>)] = &[
            (r"\\?\C:\Users\thi\x", Some(r"C:\Users\thi\x")),
            (r"\\?\c:\", Some(r"c:\")),
            (r"\\?\C:\r\.git\x.md", Some(r"C:\r\.git\x.md")),
            (r"\\?\UNC\server\share\x", Some(r"\\server\share\x")),
            (r"\\?\unc\server\share", Some(r"\\server\share")),
            (&fits, Some(&fits[4..])),
            // Not verbatim, or another verbatim kind.
            (r"C:\x", None),
            ("/tmp/x", None),
            (r"\\?\Volume{0b1c2d3e-0000-0000-0000-000000000000}\x", None),
            (r"\\?\GLOBALROOT\Device\x", None),
            // Only the verbatim form names these.
            (r"\\?\C:\dir.\x", None),
            (r"\\?\C:\dir \x", None),
            (r"\\?\C:\x\CON", None),
            (r"\\?\C:\x\nul.txt", None),
            (r"\\?\C:\x\..\y", None),
            (r"\\?\C:\x\.\y", None),
            (r"\\?\C:\x\\y", None),
            (r"\\?\C:\x/y", None),
            (r"\\?\C:\x\a:b", None),
            (&long, None),
        ];
        for (text, want) in rows {
            assert_eq!(plain_form(text).as_deref(), *want, "{text:?}");
        }
        #[cfg(unix)]
        assert_eq!(plain(Path::new(r"\\?\C:\x")), Path::new(r"\\?\C:\x"));
    }

    #[test]
    fn sparse_exclude_escapes_every_pattern_character() {
        let rows = [
            (".git ", r"!/.git\ "),
            ("trail  ", r"!/trail\ \ "),
            ("in side.md", "!/in side.md"),
            (r"docs\x.md", r"!/docs\\x.md"),
            ("a*b.md", r"!/a\*b.md"),
            ("a?b.md", r"!/a\?b.md"),
            ("#x", r"!/\#x"),
            ("!x", r"!/\!x"),
            ("[ab].md", r"!/\[ab\].md"),
            ("docs/a*b.md", r"!/docs/a\*b.md"),
            ("GIT~1", "!/GIT~1"),
            // No escape exists for a line break: `?` stands in for it.
            ("new\nline", "!/new?line"),
            ("cr\r", "!/cr?"),
        ];
        for (rel, want) in rows {
            assert_eq!(sparse_exclude(rel), want, "{rel:?}");
        }
    }

    /// Security/contract: git's own sparse matcher, not a reading of the
    /// gitignore rules, decides what each pattern leaves out. Every
    /// excluded name must come out skip-worktree (`S`) and absent; every
    /// other name, including the near misses, checked out (`H`).
    #[test]
    fn sparse_exclude_patterns_skip_exactly_their_paths_in_git() {
        use crate::git::Git;

        let dir = tempfile::TempDir::new().unwrap();
        let repo = dir.path().join("repo");
        fs_create(&repo);
        let g = Git::new(repo.clone(), "test", "0123456789abcdef0123456789abcdef");
        g.ok(&["init", "-q", "-b", "main"]).unwrap();
        for (k, v) in [
            ("core.sparseCheckout", "true"),
            ("core.sparseCheckoutCone", "false"),
            ("core.protectNTFS", "false"),
            ("sparse.expectFilesOutsideOfPatterns", "true"),
        ] {
            g.ok(&["config", k, v]).unwrap();
        }

        let leaves = [
            ".git ",
            r"docs\x.md",
            "a*b.md",
            "#x",
            "!x",
            "[ab].md",
            "trail  ",
            "new\nline",
            "cr\r",
        ];
        // (pattern, the names it must cover)
        let mut rules: Vec<(String, Vec<String>)> = Vec::new();
        for leaf in leaves {
            for rel in [leaf.to_string(), format!("docs/{leaf}")] {
                rules.push((rel.clone(), vec![rel]));
            }
        }
        rules.push((
            "GIT~1".to_string(),
            vec!["GIT~1/hooks/post-commit".into(), "GIT~1/config".into()],
        ));
        let kept = [
            "docs/x.md",
            "axb.md",
            "docs/axb.md",
            "a.md",
            "b.md",
            "docs/a.md",
            "x",
            "trail",
            "docs/trail",
            "GIT~10/x",
            "keep.md",
        ];

        let blob_src = dir.path().join("blob");
        std::fs::write(&blob_src, b"bytes\n").unwrap();
        let blob = g
            .ok(&["hash-object", "-w", blob_src.to_str().unwrap()])
            .unwrap();
        let excluded: Vec<&str> = rules
            .iter()
            .flat_map(|(_, names)| names.iter().map(String::as_str))
            .collect();
        for name in excluded.iter().chain(kept.iter()) {
            let info = format!("100644,{blob},{name}");
            g.ok(&["update-index", "--add", "--cacheinfo", &info])
                .unwrap();
        }
        let tree = g.ok(&["write-tree"]).unwrap();
        let commit = g.ok(&["commit-tree", "-m", "x", &tree]).unwrap();
        g.ok(&["update-ref", "refs/heads/main", &commit]).unwrap();
        g.ok(&["read-tree", "--empty"]).unwrap();

        let mut file = String::from("/*\n");
        for (rel, _) in &rules {
            file.push_str(&sparse_exclude(rel));
            file.push('\n');
        }
        let at = g
            .ok(&["rev-parse", "--git-path", "info/sparse-checkout"])
            .unwrap();
        let at = repo.join(at);
        fs_create(at.parent().unwrap());
        std::fs::write(&at, file).unwrap();
        g.ok(&["read-tree", "-mu", "HEAD"]).unwrap();

        let out = g.run(&["ls-files", "-t", "-z"]).unwrap();
        assert!(out.status.success());
        let mut tags = BTreeMap::new();
        for field in out.stdout.split(|b| *b == 0).filter(|f| !f.is_empty()) {
            let text = String::from_utf8(field.to_vec()).unwrap();
            let (tag, name) = text.split_once(' ').unwrap();
            tags.insert(name.to_string(), tag.to_string());
        }
        assert_eq!(tags.len(), excluded.len() + kept.len(), "{tags:?}");
        for name in &excluded {
            assert_eq!(tags[*name], "S", "{name:?} was not left out");
            assert!(!written(&repo, name), "{name:?} was written");
        }
        for name in &kept {
            assert_eq!(tags[*name], "H", "{name:?} was left out");
            assert!(repo.join(name).is_file(), "{name:?} was not written");
        }
    }

    fn fs_create(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
    }

    /// Whether `name` (git's `/` form) is in the worktree `repo` under
    /// exactly that spelling: each part among its folder's real entries.
    /// Not `exists()`: on NTFS `.git ` reaches `.git` and `docs\x.md` is a
    /// path under `docs`.
    fn written(repo: &Path, name: &str) -> bool {
        let mut dir = repo.to_path_buf();
        for part in name.split('/') {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                return false;
            };
            if !entries
                .flatten()
                .any(|e| e.file_name() == std::ffi::OsStr::new(part))
            {
                return false;
            }
            dir.push(part);
        }
        true
    }

    #[test]
    fn excluded_names_are_shortest_issue_prefixes_and_case_collisions() {
        let names: &[&[u8]] = &[
            b"ok.md",
            b"docs/x.md",
            b"GIT~1/hooks/post-commit",
            b"GIT~1/config",
            b".git./config",
            b"sub/.git ",
            b".git ",
            b"docs\\x.md",
            b"docs/a*b.md",
            b"docs/axb.md",
            b"caf\xe9.md",
            b"Team/a.md",
            b"team/b.md",
            // Only the bad name collides: `Notes` stays.
            b"Notes/a.md",
            b"notes/a*b.md",
        ];
        let ex = Excluded::of(names.iter().copied());
        let got: Vec<(&[u8], &str)> = ex.iter().map(|(p, i)| (p, i.reason)).collect();
        let want: Vec<(&[u8], &str)> = vec![
            (b".git ", "is a .git name"),
            (b".git.", "is a .git name"),
            (b"GIT~1", "is an 8.3 short name of .git"),
            (b"Team", CASE_COLLISION.reason),
            (b"caf\xe9.md", NOT_UTF8.reason),
            (b"docs/a*b.md", "contains '*'"),
            (b"docs\\x.md", "contains '\\'"),
            (b"notes/a*b.md", "contains '*'"),
            (b"sub/.git ", "is a .git name"),
            (b"team", CASE_COLLISION.reason),
        ];
        assert_eq!(got, want);

        assert_eq!(
            ex.issue(b"GIT~1/hooks/post-commit").map(|i| i.reason),
            Some("is an 8.3 short name of .git")
        );
        assert_eq!(ex.issue(b"team/b.md"), Some(CASE_COLLISION));
        for kept in [
            &b"ok.md"[..],
            b"docs/x.md",
            b"docs/axb.md",
            b"Notes/a.md",
            b"GIT~10",
        ] {
            assert_eq!(ex.issue(kept), None, "{}", String::from_utf8_lossy(kept));
        }

        let lines: Vec<Vec<u8>> = ex
            .sparse_checkout()
            .split(|b| *b == b'\n')
            .map(<[u8]>::to_vec)
            .collect();
        assert_eq!(lines.first().map(Vec::as_slice), Some(&b"/*"[..]));
        assert_eq!(lines.len(), want.len() + 2, "{lines:?}");
        assert_eq!(lines[3], sparse_exclude("GIT~1").into_bytes());
        assert_eq!(lines[5], b"!/caf\xe9.md".to_vec());
        assert_eq!(Excluded::of([&b"ok.md"[..]]).sparse_checkout(), b"/*\n");

        // A union keeps each set's own names out, and a name under the
        // other set's folder goes with it, but two spellings that collide
        // only across the sets (a case-only rename) both stay in.
        let before = Excluded::of([&b"docs/Notes.md"[..], b"GIT~1/hooks/x"]);
        let after = Excluded::of([
            &b"docs/notes.md"[..],
            b"GIT~1/config",
            b"Docs/a.md",
            b"docs/b.md",
        ]);
        let both = before.union(&after);
        let got: Vec<&[u8]> = both.iter().map(|(p, _)| p).collect();
        assert_eq!(got, vec![&b"Docs"[..], b"GIT~1", b"docs"]);
        assert!(Excluded::of([&b"docs/Notes.md"[..]])
            .union(&Excluded::of([&b"docs/notes.md"[..]]))
            .is_empty());
    }

    /// git matches sparse patterns ASCII case-blind on a case-insensitive
    /// volume, so the staging skip must too; `issue` stays exact.
    #[test]
    fn excluded_issue_folded_ignores_ascii_case_only() {
        let ex = Excluded::of([&b"Docs/x.md"[..], b"docs/y.md", b"a:b.md"]);
        assert!(!ex.is_empty());
        assert!(Excluded::of([&b"ok.md"[..]]).is_empty());
        for (rel, want) in [
            (&b"docs/y.md"[..], Some(CASE_COLLISION.reason)),
            (b"DOCS/z.md", Some(CASE_COLLISION.reason)),
            (b"dOcS", Some(CASE_COLLISION.reason)),
            (b"A:B.MD", Some("contains ':'")),
            (b"ok.md", None),
            (b"docsx/y.md", None),
        ] {
            assert_eq!(
                ex.issue_folded(rel).map(|i| i.reason),
                want,
                "{}",
                String::from_utf8_lossy(rel)
            );
        }
        assert_eq!(ex.issue(b"DOCS/z.md"), None);
        // Only ASCII folds, as in git: `É` is not `é`.
        let ex = Excluded::of([&"\u{c9}:/x.md".as_bytes()[..]]);
        assert!(ex.issue_folded("\u{c9}:/x.md".as_bytes()).is_some());
        assert_eq!(ex.issue_folded("\u{e9}:/x.md".as_bytes()), None);
        assert_eq!(
            cannot_exist(
                "docs/a:b.md",
                NameIssue {
                    reason: "contains ':'"
                }
            ),
            "docs/a:b.md: cannot exist on this computer (contains ':')"
        );
        // The rel keeps the spaces that make it unholdable; a line break
        // still becomes one space and a control is dropped.
        let why = NameIssue { reason: "x" };
        assert_eq!(
            cannot_exist("sub/.git ", why),
            "sub/.git : cannot exist on this computer (x)"
        );
        assert_eq!(
            cannot_exist("a  b\n\u{7}c ", why),
            "a  b c : cannot exist on this computer (x)"
        );
        // Still one bounded line: bidi controls dropped, a long rel cut.
        assert_eq!(
            cannot_exist("gpj\u{202e}.exe", why),
            "gpj.exe: cannot exist on this computer (x)"
        );
        let long = cannot_exist(&"d/".repeat(REL_MAX), why);
        assert!(
            long.starts_with(&format!("{}…: ", "d/".repeat(REL_MAX / 2))),
            "{long}"
        );
    }
    /// Contract (Phase 6 task 2d): the names Git for Windows 2.56.1 refuses
    /// to put in an index even with `core.protectNTFS=false`, row for row
    /// from the VM probe (`update-index --cacheinfo`, `merge --ff-only` and
    /// `merge --no-ff` each exit non-zero with "invalid path" exactly for
    /// the `Some` rows). The `None` rows are held through the sparse
    /// exclusion instead, so a stray `Some` would hold a bundle for nothing.
    #[test]
    fn git_refuses_exactly_the_names_git_for_windows_rejects() {
        let rows: &[(&[u8], Option<&str>)] = &[
            // A drive prefix at the very start of the path.
            (b"a:b.md", Some(DRIVE)),
            (b"C:x", Some(DRIVE)),
            (b"a:", Some(DRIVE)),
            (b"1:x.md", Some(DRIVE)),
            (b".:x", Some(DRIVE)),
            ("\u{e4}:x.md".as_bytes(), Some(DRIVE)),
            ("\u{e9}\u{e9}:x.md".as_bytes(), Some(DRIVE)),
            (b":x.md", None),
            (b"ab:c.md", None),
            (b"docs/a:b.md", None),
            (b"docs/a:", None),
            (b"docs/C:x", None),
            (b"x\\y:z.md", None),
            // `\` is a separator to git here: no empty, `.`, `..` or
            // `.git` part around it.
            (b"docs\\x.md", None),
            (b"docs\\.gitmodules", None),
            (b"docs/.git.", None),
            (b"docs\\.git", Some(DOT_GIT_PART)),
            (b"docs\\.GIT", Some(DOT_GIT_PART)),
            (b"docs\\.git\\config", Some(DOT_GIT_PART)),
            (b".git\\x", Some(DOT_GIT_PART)),
            (b"docs/x\\.git", Some(DOT_GIT_PART)),
            (b"docs\\..\\x.md", Some(DOT_PART)),
            (b"docs\\.\\x.md", Some(DOT_PART)),
            (b"docs/x\\..\\y.md", Some(DOT_PART)),
            (b"\\x.md", Some(EMPTY_PART)),
            (b"x.md\\", Some(EMPTY_PART)),
            (b"docs\\\\x.md", Some(EMPTY_PART)),
            // Not UTF-8: held through the exclusion, never refused.
            (b"caf\xe9.md", None),
        ];
        for (name, want) in rows {
            assert_eq!(
                git_refuses(name, false).map(|i| i.reason),
                *want,
                "{}",
                String::from_utf8_lossy(name)
            );
        }
        // `/` parts too, as git checks every part the same way.
        for (name, want) in [
            (&b"docs/./x.md"[..], DOT_PART),
            (b"docs/../x.md", DOT_PART),
            (b"docs//x.md", EMPTY_PART),
            (b"docs/.GIT/x", DOT_GIT_PART),
        ] {
            assert_eq!(git_refuses(name, false).map(|i| i.reason), Some(want));
        }
        // A `.gitmodules` part is refused for a symlink only.
        assert_eq!(
            git_refuses(b"docs\\.GITMODULES", true).map(|i| i.reason),
            Some(GITMODULES_LINK)
        );
        assert_eq!(
            waits_for_rename("a:b.md", NameIssue { reason: DRIVE }, "Ada's Mac"),
            "a:b.md: cannot exist on this computer (starts with a drive prefix), \
             changes from Ada's Mac wait until it is renamed"
        );
    }
}
