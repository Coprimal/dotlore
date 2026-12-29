//! Whether this desktop shows tray icons at all.
//!
//! The icon is a StatusNotifierItem: it is drawn only while something owns
//! `org.kde.StatusNotifierWatcher` on the session bus. Stock GNOME has
//! nothing that does, and the icon still builds there without an error.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use gio::glib::MainContext;
use gio::{BusType, DBusConnection, DBusSignalFlags};

use crate::session_linux::{connect, owner};

const WATCHER: &str = "org.kde.StatusNotifierWatcher";

/// Kept up to date by the subscription, so reading it never waits on the bus.
static SHOWN: AtomicBool = AtomicBool::new(false);

/// Holds the connection, and the subscription with it, for the process.
static BUS: OnceLock<DBusConnection> = OnceLock::new();

/// Start following the watcher. Without a session bus there is none.
pub(crate) fn install() {
    MainContext::default().spawn_local(async {
        match connect(BusType::Session).await {
            Ok(bus) => {
                follow_watcher(BUS.get_or_init(|| bus), |shown| {
                    SHOWN.store(shown, Ordering::SeqCst);
                })
                .await;
            }
            Err(e) => eprintln!("dotlore: tray: session bus: {e}"),
        }
    });
}

pub(crate) fn is_shown() -> bool {
    SHOWN.load(Ordering::SeqCst)
}

/// Report whether the watcher is there, now and on each change. Not
/// `gio::bus_watch_name`: its Rust closure panics when the bus goes away.
async fn follow_watcher(bus: &DBusConnection, report: impl Fn(bool) + Clone + 'static) {
    let changed = report.clone();
    bus.signal_subscribe(
        Some("org.freedesktop.DBus"),
        Some("org.freedesktop.DBus"),
        Some("NameOwnerChanged"),
        None,
        Some(WATCHER),
        DBusSignalFlags::NONE,
        move |_, _, _, _, _, args| {
            if let Some((_, _, new)) = args.get::<(String, String, String)>() {
                changed(!new.is_empty());
            }
        },
    );
    // Asked after subscribing, so no change falls in between.
    report(owner(bus, WATCHER).await.is_ok());
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use super::*;
    use crate::session_linux::test_bus::{bus_method, own, run, settle, TestBus};
    use gio::glib::prelude::ToVariant;

    #[test]
    fn the_tray_shows_only_while_a_watcher_is_there() {
        let Some(daemon) = TestBus::start() else {
            return;
        };
        run(async {
            let (desktop, bus) = (daemon.connect(), daemon.connect());
            let shown = Rc::new(Cell::new(None));
            let seen = shown.clone();
            follow_watcher(&bus, move |now| seen.set(Some(now))).await;
            assert_eq!(shown.get(), Some(false));

            own(&desktop, WATCHER).await;
            settle(&desktop, &bus).await;
            assert_eq!(shown.get(), Some(true));

            // One that was there first.
            let late = Rc::new(Cell::new(None));
            let seen = late.clone();
            follow_watcher(&daemon.connect(), move |now| seen.set(Some(now))).await;
            assert_eq!(late.get(), Some(true));

            bus_method(&desktop, "ReleaseName", &(WATCHER,).to_variant()).await;
            settle(&desktop, &bus).await;
            assert_eq!(shown.get(), Some(false));
        });
    }
}
