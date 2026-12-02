//! Lock the session when the Mac sleeps or the screen locks, under the
//! `on_screen_lock` policy.

use std::sync::OnceLock;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{define_class, msg_send, sel, AnyThread, MainThreadMarker};
use objc2_app_kit::{
    NSWorkspace, NSWorkspaceScreensDidSleepNotification, NSWorkspaceWillSleepNotification,
};
use objc2_foundation::{NSDistributedNotificationCenter, NSNotification, NSString};
use tauri::{App, AppHandle, Manager};

use crate::config::LockPolicy;
use crate::state::AppState;

static HANDLE: OnceLock<AppHandle> = OnceLock::new();
static OBSERVER: OnceLock<Retained<SessionObserver>> = OnceLock::new();

pub(crate) fn locks_session(name: &str) -> bool {
    name == "NSWorkspaceWillSleepNotification"
        || name == "NSWorkspaceScreensDidSleepNotification"
        || name == "com.apple.screenIsLocked"
}

pub(crate) fn install(app: &App) {
    if MainThreadMarker::new().is_none() {
        eprintln!("dotlore: session: not on the main thread");
        return;
    }
    if HANDLE.set(app.handle().clone()).is_err() {
        return;
    }
    let observer = SessionObserver::new();
    register(&observer);
    let _ = OBSERVER.set(observer);
}

fn register(observer: &SessionObserver) {
    let observer: &AnyObject = observer.as_ref();
    let center = NSWorkspace::sharedWorkspace().notificationCenter();
    let locked = NSString::from_str("com.apple.screenIsLocked");
    unsafe {
        center.addObserver_selector_name_object(
            observer,
            sel!(lockSession:),
            Some(NSWorkspaceWillSleepNotification),
            None,
        );
        center.addObserver_selector_name_object(
            observer,
            sel!(lockSession:),
            Some(NSWorkspaceScreensDidSleepNotification),
            None,
        );
        NSDistributedNotificationCenter::defaultCenter().addObserver_selector_name_object(
            observer,
            sel!(lockSession:),
            Some(&locked),
            None,
        );
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    struct SessionObserver;

    impl SessionObserver {
        #[unsafe(method(lockSession:))]
        fn lock_session(&self, notification: &NSNotification) {
            if !locks_session(&notification.name().to_string()) {
                return;
            }
            let Some(app) = HANDLE.get() else {
                return;
            };
            let Some(state) = app.try_state::<AppState>() else {
                return;
            };
            if state.session.policy() == LockPolicy::OnScreenLock {
                state.lock(app);
            }
        }
    }
);

impl SessionObserver {
    fn new() -> Retained<Self> {
        let this = Self::alloc().set_ivars(());
        unsafe { msg_send![super(this), init] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_and_screen_lock_names_lock_the_session() {
        assert!(locks_session("NSWorkspaceWillSleepNotification"));
        assert!(locks_session("NSWorkspaceScreensDidSleepNotification"));
        assert!(locks_session("com.apple.screenIsLocked"));
        assert!(!locks_session("NSWorkspaceDidWakeNotification"));
        assert!(!locks_session("com.apple.screenIsUnlocked"));
    }
}
