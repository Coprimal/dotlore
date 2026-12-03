//! Lock the session when the screen locks or Windows suspends, under the
//! `on_screen_lock` policy.
//!
//! A hidden top-level window on its own thread receives both notifications.
//! Not a message-only (`HWND_MESSAGE`) window: those get no power broadcasts.
//!
//! The policy fails closed: when Windows will not deliver either notification,
//! one warning says so, whatever the policy, and the session locks at once
//! under `on_screen_lock`. Choosing `on_screen_lock` later in the same run
//! locks and warns again ([`policy_changed`]).

use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;

use tauri::{App, AppHandle, Manager};
use windows_sys::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Power::{
    RegisterSuspendResumeNotification, UnregisterSuspendResumeNotification,
};
use windows_sys::Win32::System::RemoteDesktop::{
    WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, KillTimer,
    RegisterClassW, SetTimer, DEVICE_NOTIFY_WINDOW_HANDLE, MSG, PBT_APMSUSPEND, WM_CLOSE,
    WM_POWERBROADCAST, WM_TIMER, WM_WTSSESSION_CHANGE, WNDCLASSW, WS_OVERLAPPED, WTS_SESSION_LOCK,
};

use crate::config::LockPolicy;
use crate::state::AppState;
use crate::updater::alert::{self, Style};

static APP: OnceLock<AppHandle> = OnceLock::new();

/// Set by any permanent failure of the observer, whatever the policy. The
/// first one locks and warns; later ones only log.
static FAILED: AtomicBool = AtomicBool::new(false);

/// Retries of `WTSRegisterSessionNotification` so far (watcher thread only).
static WTS_RETRIES: AtomicU32 = AtomicU32::new(0);

/// The `SetTimer` id that retries the screen-lock registration.
const WTS_RETRY_TIMER: usize = 1;

/// Retries 1 s apart, doubling: 1 + 2 + … + 64 s, about two minutes. It
/// fails with `RPC_S_INVALID_BINDING` until Remote Desktop Services is
/// ready, which a launch at sign-in can beat.
const WTS_RETRIES_MAX: u32 = 7;

const WARNING_TITLE: &str = "Dotlore";
pub(crate) const WARNING: &str =
    "Dotlore may not be able to detect screen lock or sleep on this computer, \
so \"On screen lock or sleep\" may not lock it automatically.";
/// Appended to [`WARNING`] only when the key was dropped just now.
const WARNING_LOCKED: &str = " Dotlore has locked now.";

/// The message and its `wParam` together: resume (`PBT_APMRESUMESUSPEND`)
/// has the same value as `WTS_SESSION_LOCK`.
pub(crate) fn locks_session(msg: u32, wparam: WPARAM) -> bool {
    (msg == WM_WTSSESSION_CHANGE && wparam == WTS_SESSION_LOCK as WPARAM)
        || (msg == WM_POWERBROADCAST && wparam == PBT_APMSUSPEND as WPARAM)
}

/// What `window_proc` does with a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    Lock,
    /// Handled here, never by `DefWindowProcW`.
    Swallow,
    RetryWts,
    Default,
}

fn action(msg: u32, wparam: WPARAM) -> Action {
    if locks_session(msg, wparam) {
        Action::Lock
    } else if msg == WM_CLOSE {
        // `DefWindowProcW` would destroy the watcher. A top-level window gets
        // the `WM_CLOSE` meant for the whole app (`taskkill` without `/F`),
        // while the app lives on in the tray.
        Action::Swallow
    } else if msg == WM_TIMER && wparam == WTS_RETRY_TIMER {
        Action::RetryWts
    } else {
        Action::Default
    }
}

pub(crate) fn install(app: &App) {
    if APP.set(app.handle().clone()).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("dotlore-session".into())
        .spawn(listen);
    if let Err(e) = spawned {
        fail_closed(&format!("thread: {e}"));
    }
}

/// Create the window, register for both notifications and pump messages.
/// Everything stays on this thread: a window's messages go to the thread
/// that created it.
fn listen() {
    let class = windows_sys::w!("DotloreSessionWatcher");
    // SAFETY: plain Win32 calls with NUL-terminated static strings; `hwnd`
    // and `power` are used only on this thread.
    unsafe {
        let instance = GetModuleHandleW(ptr::null());
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(window_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: instance,
            hIcon: ptr::null_mut(),
            hCursor: ptr::null_mut(),
            hbrBackground: ptr::null_mut(),
            lpszMenuName: ptr::null(),
            lpszClassName: class,
        };
        if RegisterClassW(&wc) == 0 {
            fail_closed(&format!("class: {}", std::io::Error::last_os_error()));
            return;
        }
        // Never shown: no WS_VISIBLE and no ShowWindow.
        let hwnd: HWND = CreateWindowExW(
            0,
            class,
            windows_sys::w!("Dotlore session"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            instance,
            ptr::null(),
        );
        if hwnd.is_null() {
            fail_closed(&format!("window: {}", std::io::Error::last_os_error()));
            return;
        }
        let power = RegisterSuspendResumeNotification(hwnd as HANDLE, DEVICE_NOTIFY_WINDOW_HANDLE);
        if power == 0 {
            fail_closed(&format!("suspend: {}", std::io::Error::last_os_error()));
        }
        register_wts(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }

        // Nothing posts `WM_QUIT`, so this runs only when `GetMessageW`
        // fails. Windows drops both registrations at process exit anyway.
        fail_closed(&format!(
            "message loop: {}",
            std::io::Error::last_os_error()
        ));
        if power != 0 {
            UnregisterSuspendResumeNotification(power);
        }
        WTSUnRegisterSessionNotification(hwnd);
        DestroyWindow(hwnd);
    }
}

/// Register for screen-lock notifications; on failure, retry later from
/// the message loop (so suspend keeps working meanwhile), then fail closed.
fn register_wts(hwnd: HWND) {
    // SAFETY: `hwnd` is this thread's live watcher window.
    if unsafe { WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION) } != 0 {
        return;
    }
    let err = std::io::Error::last_os_error();
    let retries = WTS_RETRIES.fetch_add(1, Ordering::Relaxed);
    if retries >= WTS_RETRIES_MAX {
        fail_closed(&format!("screen lock: {err}"));
        return;
    }
    // SAFETY: as above; the timer replaces any earlier one with this id.
    if unsafe { SetTimer(hwnd, WTS_RETRY_TIMER, 1000 << retries, None) } == 0 {
        fail_closed(&format!(
            "screen lock: {err}; retry timer: {}",
            std::io::Error::last_os_error()
        ));
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match action(msg, wparam) {
        Action::Lock => {
            lock_session();
        }
        Action::Swallow => return 0,
        Action::RetryWts => {
            // SAFETY: `hwnd` is the window this procedure runs for.
            unsafe { KillTimer(hwnd, WTS_RETRY_TIMER) };
            register_wts(hwnd);
            return 0;
        }
        Action::Default => {}
    }
    // SAFETY: the arguments are the ones Windows passed to this procedure.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Lock under the `on_screen_lock` policy.
fn lock_session() {
    let Some(app) = APP.get() else {
        return;
    };
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    if state.session.policy() == LockPolicy::OnScreenLock {
        state.lock(app);
    }
}

/// Whether part of the observer is gone for good in this run.
pub(crate) fn failed() -> bool {
    FAILED.load(Ordering::SeqCst)
}

/// What happens after the observer died.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trigger {
    /// The observer failed for the first time.
    Failure,
    /// The user chose a policy while it was already dead.
    PolicyChange,
}

/// What a dead observer calls for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Response {
    /// Drop the key now.
    lock: bool,
    /// Show the warning.
    warn: bool,
    /// The warning says the key was dropped just now.
    says_locked: bool,
}

/// The failure itself warns whatever the policy, since the user may pick
/// `on_screen_lock` later; picking it later warns again. Only
/// `on_screen_lock` locks, and the warning says so only when a key was
/// held (at startup nothing is unlocked yet).
fn respond(trigger: Trigger, policy: LockPolicy, unlocked: bool) -> Response {
    let on_lock = policy == LockPolicy::OnScreenLock;
    Response {
        lock: on_lock,
        warn: on_lock || trigger == Trigger::Failure,
        says_locked: on_lock && unlocked,
    }
}

/// Act on [`respond`]. `APP` and `AppState` both exist by the time anything
/// here can fail: `lib.rs` manages `AppState` before [`install`], which sets
/// `APP` before it starts the watcher thread.
fn apply(trigger: Trigger) {
    let Some(app) = APP.get() else {
        return;
    };
    let Some(state) = app.try_state::<AppState>() else {
        return;
    };
    let r = respond(trigger, state.session.policy(), state.session.unlocked());
    if r.lock {
        state.lock(app);
    }
    if r.warn {
        let message = if r.says_locked {
            format!("{WARNING}{WARNING_LOCKED}")
        } else {
            WARNING.to_owned()
        };
        alert::info(app, Style::Warning, WARNING_TITLE, &message);
    }
}

/// The user just chose a policy. Call after `Session::set_policy`, so a
/// failure racing with it sees the new policy in [`fail_closed`] or here.
pub(crate) fn policy_changed() {
    if failed() {
        apply(Trigger::PolicyChange);
    }
}

/// Part of the observer is gone for good: warn once and lock now under the
/// policy, rather than leave the key in memory on the next screen lock.
fn fail_closed(what: &str) {
    eprintln!("dotlore: session: {what}");
    if FAILED.swap(true, Ordering::SeqCst) {
        return;
    }
    apply(Trigger::Failure);
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND, PBT_APMSUSPEND, WM_CLOSE, WM_POWERBROADCAST,
        WM_TIMER, WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
    };

    #[test]
    fn screen_lock_and_suspend_lock_the_session() {
        let cases = [
            (WM_WTSSESSION_CHANGE, WTS_SESSION_LOCK, true),
            (WM_POWERBROADCAST, PBT_APMSUSPEND, true),
            (WM_WTSSESSION_CHANGE, WTS_SESSION_UNLOCK, false),
            (WM_POWERBROADCAST, PBT_APMRESUMEAUTOMATIC, false),
            // Same wParam values under the other message: resume is 7, like
            // WTS_SESSION_LOCK; 4 is WTS_REMOTE_DISCONNECT.
            (WM_POWERBROADCAST, PBT_APMRESUMESUSPEND, false),
            (WM_WTSSESSION_CHANGE, PBT_APMSUSPEND, false),
            (0x0010 /* WM_CLOSE */, WTS_SESSION_LOCK, false),
        ];
        for (msg, wparam, want) in cases {
            assert_eq!(
                locks_session(msg, wparam as WPARAM),
                want,
                "msg {msg:#x} wparam {wparam}"
            );
        }
    }

    #[test]
    fn close_is_swallowed_and_the_retry_timer_is_routed() {
        let cases = [
            (
                WM_WTSSESSION_CHANGE,
                WTS_SESSION_LOCK as WPARAM,
                Action::Lock,
            ),
            (WM_POWERBROADCAST, PBT_APMSUSPEND as WPARAM, Action::Lock),
            (
                WM_POWERBROADCAST,
                PBT_APMRESUMESUSPEND as WPARAM,
                Action::Default,
            ),
            // DefWindowProcW would destroy the watcher.
            (WM_CLOSE, 0, Action::Swallow),
            (WM_TIMER, WTS_RETRY_TIMER, Action::RetryWts),
            (WM_TIMER, WTS_RETRY_TIMER + 1, Action::Default),
        ];
        let wrong: Vec<_> = cases
            .into_iter()
            .map(|(msg, wparam, want)| (msg, wparam, want, action(msg, wparam)))
            .filter(|(_, _, want, got)| want != got)
            .collect();
        assert!(wrong.is_empty(), "(msg, wparam, want, got): {wrong:x?}");
    }

    #[test]
    fn a_dead_observer_warns_whatever_the_policy_and_locks_only_on_screen_lock() {
        use LockPolicy::{IdleMinutes, OnScreenLock, UntilQuit};
        use Trigger::{Failure, PolicyChange};
        let idle = IdleMinutes { minutes: 5 };
        // (trigger, policy, unlocked, lock, warn, says_locked)
        let cases = [
            (Failure, OnScreenLock, true, true, true, true),
            // At startup: nothing to drop, so the warning does not say it locked.
            (Failure, OnScreenLock, false, true, true, false),
            (Failure, UntilQuit, true, false, true, false),
            (Failure, UntilQuit, false, false, true, false),
            (Failure, idle, true, false, true, false),
            (PolicyChange, OnScreenLock, true, true, true, true),
            (PolicyChange, OnScreenLock, false, true, true, false),
            (PolicyChange, UntilQuit, true, false, false, false),
            (PolicyChange, idle, true, false, false, false),
        ];
        let wrong: Vec<_> = cases
            .into_iter()
            .map(|(trigger, policy, unlocked, lock, warn, says_locked)| {
                let want = Response {
                    lock,
                    warn,
                    says_locked,
                };
                (
                    trigger,
                    policy,
                    unlocked,
                    want,
                    respond(trigger, policy, unlocked),
                )
            })
            .filter(|(.., want, got)| want != got)
            .collect();
        assert!(
            wrong.is_empty(),
            "(trigger, policy, unlocked, want, got): {wrong:?}"
        );
    }
}
