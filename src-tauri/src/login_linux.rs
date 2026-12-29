//! Start at login on Linux, as an XDG autostart entry.
//!
//! The desktop session starts every entry in `~/.config/autostart` at login.
//! Ours is one small `.desktop` file, written in process: no `systemctl`, no
//! child process.
//!
//! Same contract as `login_item.rs` on macOS: the file is the durable state
//! the checkbox promises, so [`is_enabled`] reads it and [`set`] writes or
//! deletes it. There is no session half to keep in step, unlike launchd.

use std::ffi::{OsStr, OsString};
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{bail, Context, Result};

/// The entry's file name, after the bundle identifier.
const ENTRY: &str = "dev.dinhanhthi.dotlore.desktop";

/// What `main.rs` read from the environment. This module never reads it.
#[derive(Default)]
struct Environment {
    xdg_config_home: Option<OsString>,
    appimage: Option<OsString>,
}

static ENVIRONMENT: OnceLock<Environment> = OnceLock::new();

/// Hand over `$XDG_CONFIG_HOME` and `$APPIMAGE`. Call it once, before `run`;
/// without it both count as unset.
pub fn set_environment(xdg_config_home: Option<OsString>, appimage: Option<OsString>) {
    let _ = ENVIRONMENT.set(Environment {
        xdg_config_home,
        appimage,
    });
}

fn environment() -> &'static Environment {
    ENVIRONMENT.get_or_init(Environment::default)
}

/// Whether the entry is installed and not switched off with `Hidden=true` or
/// `X-GNOME-Autostart-enabled=false`, which is how a desktop's own startup
/// settings may disable it.
pub fn is_enabled(home_dir: &Path) -> bool {
    entry_enabled(&entry_path(
        environment().xdg_config_home.as_deref(),
        home_dir,
    ))
}

/// Write or delete the entry for this user.
pub fn set(home_dir: &Path, enabled: bool) -> Result<()> {
    let env = environment();
    let entry = entry_path(env.xdg_config_home.as_deref(), home_dir);
    if enabled {
        let exe = std::env::current_exe().context("resolving this program's own path")?;
        enable(&entry, &program(env.appimage.as_deref(), &exe))
    } else {
        disable(&entry)
    }
}

/// Nothing to migrate: no older release wrote an entry in another format. An
/// entry for another copy of the app is left alone, as on macOS, so a dev
/// build never repoints the installed app's entry at itself.
pub fn upgrade(_home_dir: &Path) -> Result<()> {
    Ok(())
}

/// The XDG spec says to ignore a relative `XDG_CONFIG_HOME`, which also
/// covers an empty one.
fn entry_path(xdg_config_home: Option<&OsStr>, home_dir: &Path) -> PathBuf {
    xdg_config_home
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home_dir.join(".config"))
        .join("autostart")
        .join(ENTRY)
}

/// The program to start. Inside an AppImage `exe` is in a temporary mount
/// that is gone after exit, so the image itself is what must start.
fn program(appimage: Option<&OsStr>, exe: &Path) -> PathBuf {
    if let Some(image) = own_image(appimage, exe) {
        return image.to_path_buf();
    }
    // The kernel adds this suffix once a package upgrade has replaced the
    // running program; the new one is at the plain path.
    match exe.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(replaced) if !exe.exists() => PathBuf::from(replaced),
        _ => exe.to_path_buf(),
    }
}

/// The AppImage `exe` runs from, if any.
///
/// `$APPIMAGE` alone proves nothing: a program started from another AppImage
/// (a terminal, an editor) inherits that one's value. So it counts only when
/// `exe` is where the AppImage runtime mounts or extracts an image.
fn own_image<'a>(appimage: Option<&'a OsStr>, exe: &Path) -> Option<&'a Path> {
    let in_image = exe.components().any(|c| {
        let name = c.as_os_str().to_string_lossy();
        name.starts_with(".mount_") || name.starts_with("appimage_extracted_")
    });
    appimage
        .map(Path::new)
        .filter(|p| in_image && p.is_absolute())
}

/// Whether this process runs from an AppImage file, which the updater can
/// then replace.
pub(crate) fn runs_from_appimage() -> bool {
    std::env::current_exe()
        .is_ok_and(|exe| own_image(environment().appimage.as_deref(), &exe).is_some())
}

fn entry_enabled(entry: &Path) -> bool {
    is_regular(entry).unwrap_or(false)
        && fs::read_to_string(entry).is_ok_and(|text| {
            !text.lines().any(|line| {
                line.split_once('=').is_some_and(|(k, v)| {
                    matches!(
                        (k.trim(), v.trim()),
                        ("Hidden", "true") | ("X-GNOME-Autostart-enabled", "false")
                    )
                })
            })
        })
}

/// `false` when nothing is there. Anything but a regular file, a symlink
/// included, is an error: it is not ours to follow, replace or remove.
fn is_regular(entry: &Path) -> Result<bool> {
    match fs::symlink_metadata(entry) {
        Ok(md) if md.is_file() => Ok(true),
        Ok(_) => bail!("{} is not a regular file", entry.display()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("reading {}", entry.display())),
    }
}

fn enable(entry: &Path, program: &Path) -> Result<()> {
    let text = entry_content(program)?;
    is_regular(entry)?;
    let dir = entry.parent().context("the autostart directory")?;
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))?;
    // Not a `.desktop` name, so a leftover is never started.
    let tmp = dir.join(format!("{ENTRY}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let res = (|| -> std::io::Result<()> {
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .open(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        fs::rename(&tmp, entry)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res.with_context(|| format!("writing {}", entry.display()))
}

fn disable(entry: &Path) -> Result<()> {
    if is_regular(entry)? {
        fs::remove_file(entry).with_context(|| format!("removing {}", entry.display()))?;
    }
    Ok(())
}

fn entry_content(program: &Path) -> Result<String> {
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Dotlore\n\
         Exec={}\n\
         Icon=dotlore\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        exec(program)?
    ))
}

/// `program` as an `Exec` value. The Desktop Entry spec unescapes twice: the
/// string value first, then the quoted argument. So a backslash that escapes
/// a character inside the quotes is itself doubled, and a literal one becomes
/// four. `%` starts a field code, and `%%` is a plain one.
fn exec(program: &Path) -> Result<String> {
    let path = program
        .to_str()
        .with_context(|| format!("{} is not valid UTF-8", program.display()))?;
    // A newline would end the value and start a key of its own.
    if path.chars().any(char::is_control) {
        bail!("{path:?} has a control character in its path");
    }
    let mut out = String::from("\"");
    for c in path.chars() {
        match c {
            '"' | '`' | '$' => {
                out.push_str(r"\\");
                out.push(c);
            }
            '\\' => out.push_str(r"\\\\"),
            '%' => out.push_str("%%"),
            _ => out.push(c),
        }
    }
    out.push('"');
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use tempfile::TempDir;

    #[test]
    fn the_entry_lands_in_the_xdg_autostart_folder() {
        let at = |xdg: Option<&str>| entry_path(xdg.map(OsStr::new), Path::new("/home/ada"));
        assert_eq!(
            at(Some("/cfg")),
            Path::new("/cfg/autostart/dev.dinhanhthi.dotlore.desktop")
        );
        let default = Path::new("/home/ada/.config/autostart/dev.dinhanhthi.dotlore.desktop");
        assert_eq!(at(None), default);
        assert_eq!(at(Some("")), default);
        assert_eq!(at(Some("relative/cfg")), default);
    }

    #[test]
    fn enabling_writes_the_entry_and_disabling_removes_it() {
        let td = TempDir::new().unwrap();
        let entry = entry_path(None, td.path());
        assert!(!entry_enabled(&entry));
        disable(&entry).unwrap();

        enable(&entry, Path::new("/usr/bin/dotlore")).unwrap();
        assert_eq!(
            fs::read_to_string(&entry).unwrap(),
            "[Desktop Entry]\nType=Application\nName=Dotlore\nExec=\"/usr/bin/dotlore\"\n\
             Icon=dotlore\nTerminal=false\nX-GNOME-Autostart-enabled=true\n"
        );
        assert!(entry_enabled(&entry));
        let dir = entry.parent().unwrap();
        let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "created with {mode:o}");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1, "a temp file is left");

        disable(&entry).unwrap();
        assert!(!entry.exists());
        assert!(!entry_enabled(&entry));
    }

    #[test]
    fn an_entry_a_desktop_tool_disabled_is_off_until_enabled_again() {
        let td = TempDir::new().unwrap();
        let entry = entry_path(None, td.path());
        let program = Path::new("/usr/bin/dotlore");
        enable(&entry, program).unwrap();
        let on = fs::read_to_string(&entry).unwrap();
        let gnome = "X-GNOME-Autostart-enabled=";
        for off in [
            format!("{on}Hidden=true\n"),
            on.replace(&format!("{gnome}true"), &format!("{gnome}false")),
        ] {
            assert_ne!(off, on);
            fs::write(&entry, &off).unwrap();
            assert!(!entry_enabled(&entry), "{off}");

            enable(&entry, program).unwrap();
            assert!(entry_enabled(&entry));
        }
    }

    #[test]
    fn the_exec_path_is_escaped_for_both_passes() {
        let got = |p: &str| exec(Path::new(p)).unwrap();
        assert_eq!(got("/opt/My Apps/dotlore"), r#""/opt/My Apps/dotlore""#);
        assert_eq!(got(r#"/a"b"#), r#""/a\\"b""#);
        assert_eq!(got("/a$b"), r#""/a\\$b""#);
        assert_eq!(got("/a`b"), r#""/a\\`b""#);
        assert_eq!(got(r"/a\b"), r#""/a\\\\b""#);
        assert_eq!(got("/100%u"), r#""/100%%u""#);
    }

    #[test]
    fn a_path_the_entry_cannot_hold_is_refused_and_nothing_is_written() {
        let td = TempDir::new().unwrap();
        let entry = entry_path(None, td.path());
        for bad in [&b"/a\nExec=evil"[..], b"/a\tb", b"/a\xffb"] {
            assert!(enable(&entry, Path::new(OsStr::from_bytes(bad))).is_err());
            assert!(!entry.exists());
        }
    }

    #[test]
    fn a_symlink_at_the_entry_is_refused_and_left_alone() {
        let td = TempDir::new().unwrap();
        let entry = entry_path(None, td.path());
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        let target = td.path().join("target");
        fs::write(&target, "mine").unwrap();
        symlink(&target, &entry).unwrap();

        assert!(!entry_enabled(&entry));
        assert!(enable(&entry, Path::new("/usr/bin/dotlore")).is_err());
        assert!(disable(&entry).is_err());
        assert_eq!(fs::read_link(&entry).unwrap(), target);
        assert_eq!(fs::read_to_string(&target).unwrap(), "mine");
    }

    #[test]
    fn an_appimage_starts_the_image_not_its_temporary_mount() {
        let image = Some(OsStr::new("/home/ada/Dotlore.AppImage"));
        let started = |image, exe: &str| program(image, Path::new(exe));
        for exe in [
            "/tmp/.mount_DotlorAbC123/usr/bin/dotlore",
            "/tmp/appimage_extracted_0123abcd/usr/bin/dotlore",
        ] {
            assert_eq!(
                started(image, exe),
                Path::new("/home/ada/Dotlore.AppImage"),
                "{exe}"
            );
        }
        // Inherited from another AppImage, such as a terminal.
        assert_eq!(
            started(image, "/usr/bin/dotlore"),
            Path::new("/usr/bin/dotlore")
        );
        assert_eq!(
            started(None, "/usr/bin/dotlore"),
            Path::new("/usr/bin/dotlore")
        );
    }

    #[test]
    fn a_program_replaced_by_an_upgrade_keeps_its_plain_path() {
        assert_eq!(
            program(None, Path::new("/nonexistent-dotlore/dotlore (deleted)")),
            Path::new("/nonexistent-dotlore/dotlore")
        );
    }
}
