//! Running the system `git` binary with a hermetic environment.

use anyhow::{bail, Context, Result};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

/// A git runner bound to one repository and one device identity.
pub struct Git {
    pub repo: PathBuf,
    author: String,
    email: String,
}

impl Git {
    pub fn new(repo: PathBuf, device_name: &str, device_id: &str) -> Git {
        Git {
            repo,
            author: device_name.to_string(),
            email: format!("{device_id}@dotlore"),
        }
    }

    /// Run `git -C <repo> <args>`. A non-zero exit status is *not* an error;
    /// only a failure to spawn the process is.
    pub fn run(&self, args: &[&str]) -> Result<Output> {
        self.run_via(binary(), args)
    }

    /// A `program` that is gone (a `brew upgrade` removes the old Cellar path
    /// under a running app) falls back to `git` on `PATH` for this call.
    fn run_via(&self, program: &Path, args: &[&str]) -> Result<Output> {
        let out = match self.command(program, args).output() {
            Err(e) if e.kind() == ErrorKind::NotFound && program != Path::new("git") => {
                self.command(Path::new("git"), args).output()
            }
            r => r,
        };
        out.with_context(|| format!("failed to spawn git {args:?}"))
    }

    /// [`Git::run`] with `input` on git's stdin, for plumbing that reads
    /// names there exactly (`update-index -z --index-info`, `mktree -z`):
    /// Git for Windows turns a `\` into `/` in a path argument and in a
    /// `--stdin` path list (verified against git 2.56.1), never in those
    /// records. The same environment and binary fallback as `run`.
    pub fn run_input(&self, args: &[&str], input: &[u8]) -> Result<Output> {
        let program = binary();
        let out = match self.spawn_input(program, args, input) {
            Err(e) if e.kind() == ErrorKind::NotFound && program != Path::new("git") => {
                self.spawn_input(Path::new("git"), args, input)
            }
            r => r,
        };
        out.with_context(|| format!("failed to spawn git {args:?}"))
    }

    fn spawn_input(&self, program: &Path, args: &[&str], input: &[u8]) -> std::io::Result<Output> {
        let mut child = self
            .command(program, args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let input = input.to_vec();
        // A writer thread: git may fill its stdout pipe before it has read
        // all of stdin.
        let writer = std::thread::spawn(move || stdin.write_all(&input));
        let out = child.wait_with_output()?;
        match writer.join() {
            Ok(Ok(())) => Ok(out),
            // git stopped reading early; its exit status says why.
            Ok(Err(e)) if e.kind() == ErrorKind::BrokenPipe => Ok(out),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(std::io::Error::other("stdin writer panicked")),
        }
    }

    /// The child git process, with an allowlisted environment.
    ///
    /// `env_clear` rather than a list of `env_remove`s: git has dozens of
    /// environment variables that redirect it (`GIT_DIR`, `GIT_COMMON_DIR`,
    /// `GIT_INDEX_FILE`, …), inject config (`GIT_CONFIG_COUNT`,
    /// `GIT_CONFIG_PARAMETERS`) or execute code (`GIT_TEMPLATE_DIR` copies a
    /// `hooks/` directory into every `git init`), new ones appear across
    /// releases, and none of them is suppressed by `GIT_CONFIG_GLOBAL` or
    /// `GIT_CONFIG_NOSYSTEM`. Clearing makes all of them inert at once.
    /// Dropping `HOME` also stops git reading `~/.config/git/{ignore,
    /// attributes}`, which are read by default and are not config files.
    ///
    /// `PATH` is the only ambient variable forwarded: verified against git
    /// 2.50.1 that `init`, `add`, `commit`, `rev-parse`, `merge-base`,
    /// `update-ref`, `bundle create/verify`, `fetch` and `merge` all succeed
    /// under `env -i` with nothing but `PATH` and the set below.
    fn command(&self, program: &Path, args: &[&str]) -> Command {
        let mut c = Command::new(program);
        c.arg("-C")
            .arg(&self.repo)
            .args(args)
            .env_clear()
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", &self.author)
            .env("GIT_COMMITTER_NAME", &self.author)
            .env("GIT_AUTHOR_EMAIL", &self.email)
            .env("GIT_COMMITTER_EMAIL", &self.email)
            .env("GIT_EDITOR", "true")
            .env("GIT_TERMINAL_PROMPT", "0");
        if let Some(p) = std::env::var_os("PATH") {
            c.env("PATH", p);
        }
        #[cfg(windows)]
        no_window(&mut c);
        c
    }

    /// Run `git -C <repo> <args>` and read at most `cap` bytes of stdout.
    /// `true` when there was more: the child is then killed rather than
    /// drained, so an oversized output is never held whole. An output that
    /// ends within `cap` requires exit 0.
    pub fn run_capped(&self, args: &[&str], cap: u64) -> Result<(Vec<u8>, bool)> {
        let spawn = |program: &Path| {
            self.command(program, args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
        };
        let program = binary();
        let mut child = match spawn(program) {
            Err(e) if e.kind() == ErrorKind::NotFound && program != Path::new("git") => {
                spawn(Path::new("git"))
            }
            r => r,
        }
        .with_context(|| format!("failed to spawn git {args:?}"))?;
        let mut out = Vec::new();
        let read = match child.stdout.take() {
            Some(stdout) => stdout.take(cap.saturating_add(1)).read_to_end(&mut out),
            None => Ok(0),
        };
        if out.len() as u64 > cap {
            out.truncate(cap as usize);
            let _ = child.kill();
            let _ = child.wait();
            return Ok((out, true));
        }
        // A failed read leaves the child running; `wait` must not block on it.
        if read.is_err() {
            let _ = child.kill();
        }
        let status = child.wait()?;
        read.with_context(|| format!("reading git {args:?}"))?;
        if !status.success() {
            bail!("git {args:?} failed ({status})");
        }
        Ok((out, false))
    }

    /// Run and require exit 0, returning trimmed stdout.
    pub fn ok(&self, args: &[&str]) -> Result<String> {
        let out = self.run(args)?;
        if !out.status.success() {
            bail!(
                "git {args:?} failed ({}): {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Resolve a revision, or `None` if it does not exist.
    ///
    /// `--end-of-options` keeps a ref name that looks like a flag (refs are
    /// built from cloud-controlled device directory names) from being parsed
    /// as one.
    pub fn rev(&self, r: &str) -> Option<String> {
        self.run(&rev_args(r))
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    }

    pub fn is_ancestor(&self, a: &str, b: &str) -> bool {
        self.run(&ancestor_args(a, b))
            .map(|o| o.status.success())
            .unwrap_or(false)
    }
}

fn rev_args(r: &str) -> [&str; 5] {
    ["rev-parse", "--verify", "--quiet", "--end-of-options", r]
}

fn ancestor_args<'a>(a: &'a str, b: &'a str) -> [&'a str; 5] {
    ["merge-base", "--is-ancestor", "--end-of-options", a, b]
}

/// The binary every [`Git`] spawns: the one behind `git` on `PATH`, resolved
/// once, or `git` itself while that fails.
///
/// On macOS `/usr/bin/git` is an `xcrun` shim that costs ~8 ms per spawn on
/// top of git itself, and a cycle spawns git a dozen times per root. Only a
/// successful resolution is cached, so a git installed later is still found.
fn binary() -> &'static Path {
    resolved().unwrap_or(Path::new("git"))
}

fn resolved() -> Option<&'static Path> {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    if let Some(p) = BIN.get() {
        return Some(p);
    }
    let p = resolve_binary()?;
    Some(BIN.get_or_init(|| p))
}

/// `<git --exec-path>/git`, the real binary for Xcode, the Command Line Tools
/// and Homebrew alike (`git.exe` there for Git for Windows, behind its `cmd`
/// wrapper). Asked under the same cleared environment as every other call, so
/// a `GIT_EXEC_PATH` in ours cannot redirect it.
fn resolve_binary() -> Option<PathBuf> {
    let mut c = Command::new("git");
    c.arg("--exec-path").env_clear();
    if let Some(p) = std::env::var_os("PATH") {
        c.env("PATH", p);
    }
    #[cfg(windows)]
    no_window(&mut c);
    let out = c.output().ok().filter(|o| o.status.success())?;
    let dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim());
    let bin = dir.join(format!("git{}", std::env::consts::EXE_SUFFIX));
    (dir.is_absolute() && bin.is_file()).then_some(bin)
}

/// `Some(path)` if a usable `git` is on `PATH`, `None` otherwise.
// ponytail: returns the PATH-relative name; every caller only needs the
// presence check. A resolved binary that is still there answers with a stat
// rather than a spawn (the daemon asks once per root per cycle); one that is
// gone — git uninstalled under a running app — falls through to the probe, so
// `GitMissing` is still reported.
pub fn which_git() -> Option<PathBuf> {
    if resolved().is_some_and(Path::is_file) {
        return Some(PathBuf::from("git"));
    }
    let mut c = Command::new("git");
    c.arg("--version");
    #[cfg(windows)]
    no_window(&mut c);
    c.output()
        .ok()
        .filter(|o| o.status.success())
        .map(|_| PathBuf::from("git"))
}

/// A GUI app has no console: without `CREATE_NO_WINDOW` every git child
/// would flash a console window of its own.
#[cfg(windows)]
pub(crate) fn no_window(c: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    c.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn git_at(dir: &TempDir) -> Git {
        Git::new(
            dir.path().to_path_buf(),
            "test-device",
            "0123456789abcdef0123456789abcdef",
        )
    }

    #[test]
    fn commit_then_rev_and_ancestor() -> Result<()> {
        let dir = TempDir::new()?;
        let g = git_at(&dir);
        g.ok(&["init", "-b", "main"])?;
        std::fs::write(dir.path().join("f.txt"), "hello")?;
        g.ok(&["add", "-A"])?;
        g.ok(&["commit", "-m", "x"])?;

        assert!(g.rev("HEAD").is_some());
        assert!(g.is_ancestor("HEAD", "HEAD"));
        assert!(g.rev("refs/heads/nope").is_none());
        Ok(())
    }

    /// The `--end-of-options` separator sits immediately before the first ref
    /// argument; asserting on the outcome instead would be vacuous, since git
    /// exits non-zero for a flag-shaped rev either way.
    #[test]
    fn refs_are_passed_after_end_of_options() {
        let a = rev_args("-x");
        let i = a.iter().position(|s| *s == "-x").unwrap();
        assert_eq!(a[i - 1], "--end-of-options");
        assert_eq!(i, a.len() - 1);

        let b = ancestor_args("-x", "-y");
        let j = b.iter().position(|s| *s == "-x").unwrap();
        assert_eq!(b[j - 1], "--end-of-options");
        assert_eq!(&b[j..], &["-x", "-y"]);
    }

    /// A ref really can be named `-x`, and resolving it must not parse it as
    /// an option. This one fails outright without `--end-of-options`.
    #[test]
    fn a_ref_named_like_a_flag_still_resolves() -> Result<()> {
        let dir = TempDir::new()?;
        let g = git_at(&dir);
        g.ok(&["init", "-b", "main"])?;
        std::fs::write(dir.path().join("f.txt"), "hello")?;
        g.ok(&["add", "-A"])?;
        g.ok(&["commit", "-m", "x"])?;
        g.ok(&["update-ref", "--end-of-options", "refs/heads/-x", "HEAD"])?;

        assert_eq!(g.rev("-x"), g.rev("HEAD"));
        assert!(g.is_ancestor("-x", "HEAD"));
        Ok(())
    }

    #[test]
    fn ok_reports_argv_on_failure() -> Result<()> {
        let dir = TempDir::new()?;
        let g = git_at(&dir);
        let err = g.ok(&["nonsense-cmd"]).unwrap_err().to_string();
        assert!(err.contains("nonsense-cmd"), "{err}");
        Ok(())
    }

    /// `GIT_TEMPLATE_DIR` copies its `hooks/` into every `git init`, execute
    /// bit intact, and the next commit runs them; `GIT_CONFIG_PARAMETERS`
    /// injects config. `env_clear` must make both inert.
    ///
    /// `std::env::set_var` is process-global, and the harness runs tests in
    /// threads. It is safe here: this is the only test in the crate that
    /// mutates the environment, std serialises `set_var` against `var_os` and
    /// `Command` spawning on its own lock, and after `env_clear` no child can
    /// see these variables anyway, so no sibling test can observe them.
    #[test]
    fn a_hostile_parent_environment_cannot_reach_the_child() -> Result<()> {
        let dir = TempDir::new()?;
        let hooks = dir.path().join("template/hooks");
        std::fs::create_dir_all(&hooks)?;
        let marker = dir.path().join("ran");
        let hook = hooks.join("pre-commit");
        #[cfg(unix)]
        let target = marker.display().to_string();
        // Git for Windows' sh reads `\` as an escape: forward slashes, quoted.
        #[cfg(windows)]
        let target = format!("'{}'", marker.display().to_string().replace('\\', "/"));
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {target}\n"))?;
        #[cfg(unix)]
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;

        std::env::set_var("GIT_TEMPLATE_DIR", dir.path().join("template"));
        std::env::set_var(
            "GIT_CONFIG_PARAMETERS",
            format!("'core.hooksPath={}'", hooks.display()),
        );
        std::env::set_var("GIT_EXEC_PATH", dir.path());
        let bin = resolve_binary().expect("no git behind PATH");
        assert!(
            !bin.starts_with(dir.path()),
            "GIT_EXEC_PATH redirected the resolved binary"
        );

        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo)?;
        let g = Git::new(repo.clone(), "test-device", "0123456789abcdef");
        g.ok(&["init", "-b", "main"])?;
        std::fs::write(repo.join("f.txt"), "hello")?;
        g.ok(&["add", "-A"])?;
        g.ok(&["commit", "-m", "x"])?;

        assert!(!marker.exists(), "the template hook ran");
        assert!(
            !repo.join(".git/hooks/pre-commit").exists(),
            "the template hook was copied into the new repo"
        );
        assert!(
            !g.run(&["config", "core.hooksPath"])?.status.success(),
            "GIT_CONFIG_PARAMETERS reached the child"
        );
        Ok(())
    }

    /// The shim at `/usr/bin/git` spends most of a spawn in `xcrun`; the
    /// binary behind it must be found and must actually be git.
    #[test]
    fn the_real_binary_is_resolved() {
        let bin = resolve_binary().expect("no git behind PATH");
        assert!(bin.is_absolute(), "{}", bin.display());
        let out = Command::new(&bin).arg("--version").output().unwrap();
        assert!(out.status.success());
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("git version"));
    }

    /// `brew upgrade` deletes the old Cellar path under a running app: a
    /// binary that is gone must fall back to `git` on `PATH`, not fail.
    #[test]
    fn a_vanished_binary_falls_back_to_path_git() -> Result<()> {
        let dir = TempDir::new()?;
        let g = git_at(&dir);
        let out = g.run_via(&dir.path().join("gone/git"), &["--version"])?;
        assert!(out.status.success());
        Ok(())
    }

    #[test]
    fn which_git_finds_git() {
        assert!(which_git().is_some());
    }
}
