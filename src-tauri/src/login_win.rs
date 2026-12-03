//! Start at login on Windows, as a value under the per-user `Run` key.
//!
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` holds one value,
//! `Dotlore`, whose data is the quoted path of this program; Windows starts
//! it at the next sign-in. The registry is reached through `windows-sys`, in
//! process: no `reg.exe`, no child process.
//!
//! Same contract as `login_item.rs` on macOS: the value is the durable state
//! the checkbox promises, so [`is_enabled`] reads it and [`set`] writes or
//! deletes it. There is no session half to keep in step, unlike launchd.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::ptr;

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, WIN32_ERROR};
use windows_sys::Win32::System::Registry::{
    RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ,
};

/// The per-user key Windows reads at sign-in.
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// The value's name; Task Manager's Startup tab lists it under this name.
const VALUE: &str = "Dotlore";

/// Whether the `Run` value exists. `_home_dir` keeps the macOS signature:
/// the registry, not the home folder, holds the state here.
pub fn is_enabled(_home_dir: &Path) -> bool {
    let key = wide(OsStr::new(RUN_KEY));
    let name = wide(OsStr::new(VALUE));
    // SAFETY: both strings are NUL-terminated and outlive the call; null
    // type and data pointers ask only whether the value exists.
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
        )
    };
    rc == ERROR_SUCCESS
}

/// Write or delete the `Run` value for this user.
pub fn set(_home_dir: &Path, enabled: bool) -> Result<()> {
    let key = wide(OsStr::new(RUN_KEY));
    let name = wide(OsStr::new(VALUE));
    if enabled {
        let program = std::env::current_exe().context("resolving this program's own path")?;
        // Quoted, so a path with spaces (`C:\Program Files\…`) is one argument.
        let mut data: Vec<u16> = Vec::new();
        data.push(u16::from(b'"'));
        data.extend(program.as_os_str().encode_wide());
        data.push(u16::from(b'"'));
        data.push(0);
        let bytes = u32::try_from(data.len() * 2).context("program path too long")?;
        // SAFETY: NUL-terminated strings; `data` is `bytes` long, NUL included,
        // as `REG_SZ` wants.
        let rc = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                data.as_ptr().cast(),
                bytes,
            )
        };
        check(rc).context("writing the start-at-login registry value")
    } else {
        // SAFETY: both strings are NUL-terminated and outlive the call.
        let rc = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, key.as_ptr(), name.as_ptr()) };
        if rc == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        check(rc).context("removing the start-at-login registry value")
    }
}

/// Nothing to migrate: no older release wrote a `Run` value in another
/// format. A value pointing at another copy of the app is left alone, as on
/// macOS, so a dev build never repoints the installed app's entry at itself.
pub fn upgrade(_home_dir: &Path) -> Result<()> {
    Ok(())
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn check(rc: WIN32_ERROR) -> Result<()> {
    if rc == ERROR_SUCCESS {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(rc as i32).into())
    }
}
