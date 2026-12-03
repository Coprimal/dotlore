//! Dotlore's macOS menu-bar app.
// A release build on Windows is a GUI app: no console window behind it.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

use std::path::PathBuf;

fn main() {
    // The only environment this binary (the desktop app) reads, once, at
    // startup: `DOTLORE_HOME` (through `default_home`) and `$HOME`
    // (`%USERPROFILE%` on Windows, `%HOME%` when that is unset).
    let home = dotlore::config::default_home();
    #[cfg(unix)]
    let home_dir = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    #[cfg(windows)]
    let home_dir = PathBuf::from(
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .unwrap_or_default(),
    );
    dotlore::run(home, home_dir);
}
