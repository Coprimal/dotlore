//! Dotlore's desktop app: a menu-bar item on macOS, a system tray item on
//! Windows and Linux.
// A release build on Windows is a GUI app: no console window behind it.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;

fn main() {
    // The only environment this binary (the desktop app) reads, once, at
    // startup: `DOTLORE_HOME` (through `default_home`) and `$HOME`
    // (`%USERPROFILE%` on Windows, `%HOME%` when that is unset). Linux adds
    // `XDG_DATA_HOME` (through `default_home`), `XDG_CONFIG_HOME` and
    // `APPIMAGE`, the last two for start at login.
    let home = dotlore::config::default_home();
    #[cfg(unix)]
    let home_dir = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    #[cfg(windows)]
    let home_dir = PathBuf::from(
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .unwrap_or_default(),
    );
    #[cfg(target_os = "linux")]
    dotlore::set_environment(
        std::env::var_os("XDG_CONFIG_HOME"),
        std::env::var_os("APPIMAGE"),
    );
    dotlore::run(home, home_dir);
}
