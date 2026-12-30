//! The window's WebKit web process: ended with the window, replaced when it
//! dies.
//!
//! Destroying the window does not end it here: wry's IPC handler holds a
//! reference to its own webview, so WebKitGTK never frees that and keeps its
//! process. And a window whose process died stays blank, and
//! open too, since the page is what answers a close request (`close-guard.ts`).

use std::cell::Cell;
use std::time::{Duration, Instant};

use gio::glib::prelude::*;
use tauri::{AppHandle, Manager, WebviewWindow};
use webkit2gtk::{WebProcessTerminationReason, WebView, WebViewExt};

use crate::state::AppState;

/// A process that dies again this soon after a reload would only do so forever.
const RELOAD_GAP: Duration = Duration::from_secs(10);

/// Call for every new window, before anything can close it.
pub(crate) fn watch(app: &AppHandle, window: &WebviewWindow) {
    let app = app.clone();
    let watched = window.with_webview(move |webview| {
        let webview = webview.inner();
        end_with_window(&webview);
        recover(app, &webview);
    });
    if let Err(e) = watched {
        eprintln!("dotlore: webview: {e}");
    }
}

/// On GTK's `destroy`, not on a close request: the page may still refuse that
/// one, or have a draft to save first.
fn end_with_window(webview: &WebView) {
    webview.connect_local("destroy", false, |args| {
        if let Some(Ok(webview)) = args.first().map(|arg| arg.get::<WebView>()) {
            webview.terminate_web_process();
        }
        None
    });
}

/// Load the page again when its process crashed or was killed. If that does
/// not last, close the window: the tray or a second launch builds a new one.
fn recover(app: AppHandle, webview: &WebView) {
    let reloaded = Cell::new(None::<Instant>);
    webview.connect_web_process_terminated(move |webview, reason| {
        // `end_with_window` did it.
        if reason == WebProcessTerminationReason::TerminatedByApi {
            return;
        }
        eprintln!("dotlore: webview: web process ended: {reason:?}");
        // A resolver open in the old page never got to close its snapshot.
        app.state::<AppState>().close_all_snapshots();
        if reload_again(reloaded.get().map(|at| at.elapsed())) {
            reloaded.set(Some(Instant::now()));
            webview.reload();
        } else if let Some(window) = app.get_webview_window(crate::WINDOW) {
            // Not `close`: that asks the page, which is gone.
            let _ = window.destroy();
        }
    });
}

/// Whether to reload, given how long ago the last reload was.
fn reload_again(since_last: Option<Duration>) -> bool {
    since_last.is_none_or(|gap| gap >= RELOAD_GAP)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_that_keeps_dying_is_not_reloaded_forever() {
        assert!(reload_again(None));
        assert!(!reload_again(Some(Duration::ZERO)));
        assert!(!reload_again(Some(RELOAD_GAP - Duration::from_millis(1))));
        assert!(reload_again(Some(RELOAD_GAP)));
    }
}
