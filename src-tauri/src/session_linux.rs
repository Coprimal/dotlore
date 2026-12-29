//! Lock the session when the screen locks or the machine suspends, under the
//! `on_screen_lock` policy.
//!
//! logind (systemd's or elogind) on the system bus reports both. Desktops
//! that lock the screen without telling logind announce it on the session
//! bus instead, so that is watched too.
//!
//! logind suspends without waiting for anyone, so a delay lock ([`Inhibitor`])
//! makes it wait until the key is dropped.
//!
//! Everything is asynchronous on the main thread's GLib loop: a bus that is
//! missing or hangs never delays the window.
//!
//! The policy fails closed, as in `session_win.rs`: without logind, sleep
//! goes unseen, so one warning says so, whatever the policy, and the session
//! locks at once under `on_screen_lock`. Choosing `on_screen_lock` later in
//! the same run locks and warns again ([`policy_changed`]). A missing session
//! bus is only logged: logind still reports the lock.

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::fd::{FromRawFd, OwnedFd};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;
use std::time::Duration;

use gio::glib::{self, MainContext, Variant, VariantTy};
use gio::prelude::*;
use gio::{BusType, DBusCallFlags, DBusConnection, DBusSignalFlags, UnixFDList};
use tauri::{App, AppHandle, Manager};

use crate::config::LockPolicy;
use crate::state::AppState;
use crate::updater::alert::{self, Style};

static APP: OnceLock<AppHandle> = OnceLock::new();

/// Set by any permanent failure of the observer, whatever the policy. The
/// first one locks and warns; later ones only log.
static FAILED: AtomicBool = AtomicBool::new(false);

/// GIO's shared connections are weak: without these the subscriptions would
/// go away with the last user of the bus.
static SYSTEM_BUS: OnceLock<DBusConnection> = OnceLock::new();
static SESSION_BUS: OnceLock<DBusConnection> = OnceLock::new();

/// How long a bus or logind may take to answer before it counts as gone.
const TIMEOUT: Duration = Duration::from_secs(10);

const LOGIND: &str = "org.freedesktop.login1";
const LOGIND_PATH: &str = "/org/freedesktop/login1";
const LOGIND_MANAGER: &str = "org.freedesktop.login1.Manager";
const LOGIND_SESSION: &str = "org.freedesktop.login1.Session";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const SCREEN_SAVERS: [&str; 5] = [
    "org.freedesktop.ScreenSaver",
    "org.gnome.ScreenSaver",
    "org.cinnamon.ScreenSaver",
    "org.mate.ScreenSaver",
    "org.xfce.ScreenSaver",
];

const WARNING_TITLE: &str = "Dotlore";
/// The same words as `session_win.rs`.
pub(crate) const WARNING: &str =
    "Dotlore may not be able to detect screen lock or sleep on this computer, \
so \"On screen lock or sleep\" may not lock it automatically.";
/// Appended to [`WARNING`] only when the key was dropped just now.
const WARNING_LOCKED: &str = " Dotlore has locked now.";

/// Whether a signal means the screen locked or the machine is about to
/// sleep. Arguments of an unexpected type do not.
pub(crate) fn locks_session(interface: &str, member: &str, args: &Variant) -> bool {
    match (interface, member) {
        (LOGIND_MANAGER, "PrepareForSleep") => args.get() == Some((true,)),
        (LOGIND_SESSION, "Lock") => true,
        (PROPERTIES, "PropertiesChanged") => args
            .get::<(String, HashMap<String, Variant>, Vec<String>)>()
            .is_some_and(|(of, changed, _)| {
                of == LOGIND_SESSION
                    && changed.get("LockedHint").and_then(Variant::get) == Some(true)
            }),
        (saver, "ActiveChanged") if SCREEN_SAVERS.contains(&saver) => args.get() == Some((true,)),
        _ => false,
    }
}

pub(crate) fn install(app: &App) {
    if APP.set(app.handle().clone()).is_err() {
        return;
    }
    let context = MainContext::default();
    context.spawn_local(async {
        if let Err(e) = observe_system().await {
            fail_closed(&e);
        }
    });
    context.spawn_local(async {
        match connect(BusType::Session).await {
            Ok(bus) => {
                watch_screen_savers(&bus, lock_session);
                let _ = SESSION_BUS.set(bus);
            }
            Err(e) => eprintln!("dotlore: session: session bus: {e}"),
        }
    });
}

async fn observe_system() -> Result<(), String> {
    let bus = connect(BusType::System)
        .await
        .map_err(|e| format!("system bus: {e}"))?;
    // GIO ends the whole process when a shared bus goes away. Losing this
    // one must lock instead.
    bus.set_exit_on_close(false);
    let bus = SYSTEM_BUS.get_or_init(|| bus);
    bus.connect_closed(|_, _, _| fail_closed("system bus: connection closed"));
    if bus.is_closed() {
        return Err("system bus: connection closed".into());
    }
    watch_logind(bus, std::process::id(), lock_session).await
}

/// The shared connection to a bus, or why there is none within [`TIMEOUT`].
pub(crate) async fn connect(bus: BusType) -> Result<DBusConnection, String> {
    match glib::future_with_timeout(TIMEOUT, gio::bus_get_future(bus)).await {
        Ok(Ok(bus)) => Ok(bus),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("no answer".into()),
    }
}

/// logind's "delay" lock on sleep. While its fd is open, logind waits for us
/// (5 s by default) between announcing sleep and suspending, so the key is
/// out of memory before the machine stops or writes it to disk.
///
/// Held whatever the policy: the user may change that at any time, and the
/// announcement releases the lock at once, so holding it delays nothing.
#[derive(Clone, Default)]
struct Inhibitor(Rc<RefCell<Delay>>);

#[derive(Default)]
struct Delay {
    /// Between the announcement of sleep and the resume.
    asleep: bool,
    /// Closing it lets the suspend go on.
    fd: Option<OwnedFd>,
}

impl Inhibitor {
    /// Ask logind for the lock. Being refused is only logged, not a failure
    /// of the observer: logind still announces sleep, and dropping the key
    /// then almost always wins the race. The next resume asks again.
    async fn take(&self, bus: &DBusConnection) {
        match inhibit_sleep(bus).await {
            Ok(fd) => {
                let mut delay = self.0.borrow_mut();
                // Sleep announced before the answer got here has been handled
                // already: keeping the lock would hold it up for nothing.
                if !delay.asleep {
                    delay.fd = Some(fd);
                }
            }
            Err(e) => eprintln!("dotlore: session: sleep may not wait for the lock: {e}"),
        }
    }

    /// Follow `PrepareForSleep`, after the key was dropped: let the suspend
    /// go on, or get ready for the next one on resume.
    fn prepare_for_sleep(&self, bus: &DBusConnection, args: &Variant) {
        let Some((asleep,)) = args.get::<(bool,)>() else {
            return;
        };
        self.0.borrow_mut().asleep = asleep;
        if asleep {
            self.0.borrow_mut().fd = None;
        } else {
            let (inhibitor, bus) = (self.clone(), bus.clone());
            MainContext::ref_thread_default()
                .spawn_local(async move { inhibitor.take(&bus).await });
        }
    }
}

async fn inhibit_sleep(bus: &DBusConnection) -> Result<OwnedFd, String> {
    let args = ("sleep", "Dotlore", "Lock the encryption key", "delay").to_variant();
    let (reply, fds) = bus
        .call_with_unix_fd_list_future(
            Some(LOGIND),
            LOGIND_PATH,
            LOGIND_MANAGER,
            "Inhibit",
            Some(&args),
            Some(VariantTy::new("(h)").map_err(|e| e.to_string())?),
            DBusCallFlags::NONE,
            TIMEOUT.as_millis() as i32,
            None::<&UnixFDList>,
        )
        .await
        .map_err(|e| e.to_string())?;
    // Taken out of the list rather than duplicated: logind waits until every
    // copy is closed.
    let fds: Vec<OwnedFd> = fds
        .steal_fds()
        .into_iter()
        // SAFETY: the list gave up these open fds, so each has one owner here.
        .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) })
        .collect();
    let handle = reply.child_value(0).get::<glib::variant::Handle>();
    handle
        .and_then(|h| usize::try_from(h.0).ok())
        .and_then(|i| fds.into_iter().nth(i))
        .ok_or_else(|| "logind sent no lock".into())
}

/// Call `lock` when logind announces sleep, before letting it go on, or a
/// lock of the session of `pid`. An error means logind is not there.
async fn watch_logind(
    bus: &DBusConnection,
    pid: u32,
    lock: impl Fn() + Clone + 'static,
) -> Result<(), String> {
    let watch = |interface, member, path: Option<&str>, arg0| {
        let lock = lock.clone();
        subscribe(bus, Some(LOGIND), interface, member, path, arg0, lock);
    };
    let inhibitor = Inhibitor::default();
    let (on_sleep, lock_first) = (inhibitor.clone(), lock.clone());
    bus.signal_subscribe(
        Some(LOGIND),
        Some(LOGIND_MANAGER),
        Some("PrepareForSleep"),
        Some(LOGIND_PATH),
        None,
        DBusSignalFlags::NONE,
        move |bus, _, _, interface, member, args| {
            if locks_session(interface, member, args) {
                lock_first();
            }
            on_sleep.prepare_for_sleep(bus, args);
        },
    );

    let found = call(
        bus,
        LOGIND,
        LOGIND_PATH,
        LOGIND_MANAGER,
        "GetSessionByPID",
        &(pid,).to_variant(),
    )
    .await;
    let session = match &found {
        Ok(reply) => reply.try_child_value(0),
        Err(e) => {
            // Asking also starts a logind that is started on demand, so by
            // now one that exists owns its name.
            owner(bus, LOGIND)
                .await
                .map_err(|_| format!("logind: {e}"))?;
            // Normal for an app the desktop starts as a user service. Then
            // any session counts: a lock too many is the safe direction.
            None
        }
    };
    let session = session.as_ref().and_then(Variant::str);
    watch(LOGIND_SESSION, "Lock", session, None);
    watch(
        PROPERTIES,
        "PropertiesChanged",
        session,
        Some(LOGIND_SESSION),
    );
    inhibitor.take(bus).await;
    Ok(())
}

/// Call `lock` when a screen saver becomes active. From any sender: which
/// service emits these differs between desktops.
fn watch_screen_savers(bus: &DBusConnection, lock: impl Fn() + Clone + 'static) {
    for interface in SCREEN_SAVERS {
        let lock = lock.clone();
        subscribe(bus, None, interface, "ActiveChanged", None, None, lock);
    }
}

/// Call `lock` for each such signal that [`locks_session`]. The subscription
/// lasts as long as the connection.
fn subscribe(
    bus: &DBusConnection,
    sender: Option<&str>,
    interface: &str,
    member: &str,
    path: Option<&str>,
    arg0: Option<&str>,
    lock: impl Fn() + 'static,
) {
    bus.signal_subscribe(
        sender,
        Some(interface),
        Some(member),
        path,
        arg0,
        DBusSignalFlags::NONE,
        move |_, _, _, interface, member, args| {
            if locks_session(interface, member, args) {
                lock();
            }
        },
    );
}

async fn call(
    bus: &DBusConnection,
    name: &str,
    path: &str,
    interface: &str,
    method: &str,
    args: &Variant,
) -> Result<Variant, glib::Error> {
    let timeout = TIMEOUT.as_millis() as i32;
    let flags = DBusCallFlags::NONE;
    bus.call_future(
        Some(name),
        path,
        interface,
        method,
        Some(args),
        None,
        flags,
        timeout,
    )
    .await
}

/// The connection that owns `name`, or an error when none does.
pub(crate) async fn owner(bus: &DBusConnection, name: &str) -> Result<Variant, glib::Error> {
    const DBUS: &str = "org.freedesktop.DBus";
    let args = (name,).to_variant();
    call(
        bus,
        DBUS,
        "/org/freedesktop/DBus",
        DBUS,
        "GetNameOwner",
        &args,
    )
    .await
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

/// Whether the observer is gone for good in this run.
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
/// `APP` before it asks for a bus.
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

/// The observer is gone for good: warn once and lock now under the policy,
/// rather than leave the key in memory on the next screen lock.
fn fail_closed(what: &str) {
    eprintln!("dotlore: session: {what}");
    if FAILED.swap(true, Ordering::SeqCst) {
        return;
    }
    apply(Trigger::Failure);
}

/// A private `dbus-daemon` for tests, stopped on drop.
#[cfg(test)]
pub(crate) mod test_bus {
    use std::io::{BufRead, BufReader, ErrorKind};
    use std::process::{Child, Command, Stdio};

    use super::*;
    use gio::{Cancellable, DBusConnectionFlags};

    pub(crate) struct TestBus {
        daemon: Child,
        address: String,
    }

    impl TestBus {
        /// `None`, with a message, on a machine without `dbus-daemon`.
        pub(crate) fn start() -> Option<Self> {
            let spawned = Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn();
            let mut daemon = match spawned {
                Ok(daemon) => daemon,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    eprintln!("skipped: dbus-daemon is not on PATH");
                    return None;
                }
                Err(e) => panic!("dbus-daemon: {e}"),
            };
            let stdout = daemon.stdout.take().unwrap();
            let mut bus = Self {
                daemon,
                address: String::new(),
            };
            BufReader::new(stdout).read_line(&mut bus.address).unwrap();
            assert!(!bus.address.trim().is_empty(), "dbus-daemon did not start");
            Some(bus)
        }

        pub(crate) fn connect(&self) -> DBusConnection {
            let flags = DBusConnectionFlags::AUTHENTICATION_CLIENT
                | DBusConnectionFlags::MESSAGE_BUS_CONNECTION;
            let address = self.address.trim();
            DBusConnection::for_address_sync(address, flags, None, Cancellable::NONE).unwrap()
        }

        pub(crate) fn stop(&mut self) {
            let _ = self.daemon.kill();
            let _ = self.daemon.wait();
        }
    }

    impl Drop for TestBus {
        fn drop(&mut self) {
            self.stop();
        }
    }

    /// Run `test` on a main context of its own, as the app runs on GTK's.
    pub(crate) fn run(test: impl std::future::Future<Output = ()>) {
        let context = MainContext::new();
        context
            .with_thread_default(|| context.block_on(test))
            .unwrap();
    }

    /// Own `name`, as a service does.
    pub(crate) async fn own(bus: &DBusConnection, name: &str) {
        bus_method(bus, "RequestName", &(name, 0u32).to_variant()).await;
    }

    /// Everything `from` sent has reached the callbacks of `to`: messages
    /// keep their order, so a reply comes after them.
    pub(crate) async fn settle(from: &DBusConnection, to: &DBusConnection) {
        for bus in [from, to] {
            bus_method(bus, "GetId", &().to_variant()).await;
        }
    }

    pub(crate) async fn bus_method(bus: &DBusConnection, method: &str, args: &Variant) {
        let name = "org.freedesktop.DBus";
        call(bus, name, "/org/freedesktop/DBus", name, method, args)
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::{ErrorKind, Read};
    use std::os::unix::net::UnixStream;
    use std::sync::{Arc, Mutex};

    use super::test_bus::{own, run, settle, TestBus};
    use super::*;
    use gio::glib::variant::ObjectPath;

    const OWN_SESSION: &str = "/org/freedesktop/login1/session/_31";
    const OTHER_SESSION: &str = "/org/freedesktop/login1/session/_32";

    fn changed(interface: &str, property: &str, value: impl ToVariant) -> Variant {
        let changed = HashMap::from([(property.to_owned(), value.to_variant())]);
        (interface, changed, Vec::<String>::new()).to_variant()
    }

    #[test]
    fn screen_lock_and_suspend_lock_the_session() {
        let on = (true,).to_variant();
        let off = (false,).to_variant();
        let none = ().to_variant();
        let saver = "org.gnome.ScreenSaver";
        let changes = "PropertiesChanged";
        let cases = [
            (LOGIND_MANAGER, "PrepareForSleep", on.clone(), true),
            // Resume.
            (LOGIND_MANAGER, "PrepareForSleep", off.clone(), false),
            (LOGIND_MANAGER, "PrepareForSleep", none.clone(), false),
            (LOGIND_MANAGER, "PrepareForShutdown", on.clone(), false),
            (LOGIND_SESSION, "Lock", none.clone(), true),
            (LOGIND_SESSION, "Unlock", none.clone(), false),
            (
                PROPERTIES,
                changes,
                changed(LOGIND_SESSION, "LockedHint", true),
                true,
            ),
            (
                PROPERTIES,
                changes,
                changed(LOGIND_SESSION, "LockedHint", false),
                false,
            ),
            (
                PROPERTIES,
                changes,
                changed(LOGIND_SESSION, "IdleHint", true),
                false,
            ),
            (
                PROPERTIES,
                changes,
                changed(LOGIND_MANAGER, "LockedHint", true),
                false,
            ),
            (PROPERTIES, changes, on.clone(), false),
            (saver, "ActiveChanged", on.clone(), true),
            (saver, "ActiveChanged", off, false),
            ("org.example.Other", "ActiveChanged", on, false),
        ];
        for (interface, member, args, want) in cases {
            assert_eq!(
                locks_session(interface, member, &args),
                want,
                "{interface}.{member} {args}"
            );
        }
    }

    /// Counts the locks a watcher asks for.
    fn counter() -> (Rc<Cell<u32>>, impl Fn() + Clone + 'static) {
        let count = Rc::new(Cell::new(0));
        let lock = {
            let count = count.clone();
            move || count.set(count.get() + 1)
        };
        (count, lock)
    }

    /// Emit each signal and check whether it locked.
    async fn expect(
        from: &DBusConnection,
        to: &DBusConnection,
        count: &Cell<u32>,
        cases: &[(&str, &str, &str, Variant, bool)],
    ) {
        for (path, interface, member, args, want) in cases {
            count.set(0);
            from.emit_signal(None, path, interface, member, Some(args))
                .unwrap();
            settle(from, to).await;
            let what = format!("{interface}.{member} {args} on {path}");
            assert_eq!(count.get(), u32::from(*want), "{what}");
        }
    }

    /// logind's ends of the delay locks it handed out, oldest first.
    type Locks = Arc<Mutex<Vec<UnixStream>>>;

    /// Whether each lock is still held: closing its last copy ends the stream.
    fn held(locks: &Locks) -> Vec<bool> {
        let open = |mut end: &UnixStream| match end.read(&mut [0]) {
            Ok(0) => false,
            Err(e) if e.kind() == ErrorKind::WouldBlock => true,
            other => panic!("{other:?}"),
        };
        locks.lock().unwrap().iter().map(open).collect()
    }

    async fn until_held(locks: &Locks, want: &[bool]) {
        for _ in 0..500 {
            if held(locks) == want {
                return;
            }
            glib::timeout_future(Duration::from_millis(10)).await;
        }
        panic!("{:?} are held, not {want:?}", held(locks));
    }

    /// Own logind's name, answer `GetSessionByPID` for `known` only and hand
    /// out delay locks on sleep.
    async fn fake_logind(bus: &DBusConnection, known: u32) -> Locks {
        let locks = Locks::default();
        let given = locks.clone();
        let xml = "<node><interface name='org.freedesktop.login1.Manager'>\
             <method name='GetSessionByPID'><arg type='u' direction='in'/>\
             <arg type='o' direction='out'/></method>\
             <method name='Inhibit'><arg type='s' direction='in'/>\
             <arg type='s' direction='in'/><arg type='s' direction='in'/>\
             <arg type='s' direction='in'/><arg type='h' direction='out'/>\
             </method></interface></node>";
        let node = gio::DBusNodeInfo::for_xml(xml).unwrap();
        let interface = node.lookup_interface(LOGIND_MANAGER).unwrap();
        bus.register_object(
            LOGIND_PATH,
            &interface,
            move |_, _, _, _, method, args, invocation| {
                if method == "Inhibit" {
                    let (what, _, _, mode) =
                        args.get::<(String, String, String, String)>().unwrap();
                    assert_eq!((what.as_str(), mode.as_str()), ("sleep", "delay"));
                    let (ours, theirs) = UnixStream::pair().unwrap();
                    ours.set_nonblocking(true).unwrap();
                    given.lock().unwrap().push(ours);
                    let fds = UnixFDList::from_array([theirs]);
                    let reply = (glib::variant::Handle(0),).to_variant();
                    invocation.return_value_with_unix_fd_list(Some(&reply), Some(&fds));
                } else if args.get() == Some((known,)) {
                    let path = ObjectPath::try_from(OWN_SESSION.to_owned()).unwrap();
                    invocation.return_value(Some(&(path,).to_variant()));
                } else {
                    let error = "org.freedesktop.login1.NoSessionForPID";
                    invocation.return_dbus_error(error, "no session");
                }
            },
            |_, _, _, _, _| ().to_variant(),
            |_, _, _, _, _, _| false,
        )
        .unwrap();
        own(bus, LOGIND).await;
        locks
    }

    #[test]
    fn suspend_waits_for_the_lock_and_resume_gets_ready_for_the_next() {
        let Some(daemon) = TestBus::start() else {
            return;
        };
        run(async {
            let (logind, bus) = (daemon.connect(), daemon.connect());
            let locks = fake_logind(&logind, 42).await;
            let at_lock = Rc::new(RefCell::new(Vec::new()));
            let lock = {
                let (locks, at_lock) = (locks.clone(), at_lock.clone());
                move || at_lock.borrow_mut().push(held(&locks))
            };
            watch_logind(&bus, 42, lock).await.unwrap();
            assert_eq!(held(&locks), [true], "not taken at install");
            // The fake's own copy of the fd is gone once its answer is sent.
            settle(&logind, &bus).await;

            let sleep = |on: bool| {
                let args = (on,).to_variant();
                logind
                    .emit_signal(
                        None,
                        LOGIND_PATH,
                        LOGIND_MANAGER,
                        "PrepareForSleep",
                        Some(&args),
                    )
                    .unwrap();
            };
            sleep(true);
            until_held(&locks, &[false]).await;
            assert_eq!(*at_lock.borrow(), [[true]], "released before the lock");

            sleep(false);
            until_held(&locks, &[false, true]).await;
            sleep(true);
            until_held(&locks, &[false, false]).await;
            assert_eq!(at_lock.borrow().len(), 2);
            assert_eq!(at_lock.borrow()[1], [false, true]);
        });
    }

    /// The answer to `Inhibit` can arrive after sleep was announced, when
    /// nothing is left to release it.
    #[test]
    fn a_delay_lock_granted_during_suspend_is_not_kept() {
        let Some(daemon) = TestBus::start() else {
            return;
        };
        run(async {
            let (logind, bus) = (daemon.connect(), daemon.connect());
            let locks = fake_logind(&logind, 42).await;
            let inhibitor = Inhibitor::default();
            inhibitor.prepare_for_sleep(&bus, &(true,).to_variant());
            inhibitor.take(&bus).await;
            until_held(&locks, &[false]).await;
        });
    }

    #[test]
    fn logind_signals_lock_for_this_session_or_any_when_it_is_unknown() {
        let Some(daemon) = TestBus::start() else {
            return;
        };
        run(async {
            let (logind, bus) = (daemon.connect(), daemon.connect());
            fake_logind(&logind, 42).await;
            for (pid, other_locks) in [(42, false), (43, true)] {
                let (count, lock) = counter();
                let bus = if other_locks {
                    daemon.connect()
                } else {
                    bus.clone()
                };
                watch_logind(&bus, pid, lock).await.unwrap();
                let sleep = |on: bool| (on,).to_variant();
                let hint = |on: bool| changed(LOGIND_SESSION, "LockedHint", on);
                let none = ().to_variant();
                let changes = "PropertiesChanged";
                let cases = [
                    (
                        LOGIND_PATH,
                        LOGIND_MANAGER,
                        "PrepareForSleep",
                        sleep(true),
                        true,
                    ),
                    (
                        LOGIND_PATH,
                        LOGIND_MANAGER,
                        "PrepareForSleep",
                        sleep(false),
                        false,
                    ),
                    (OWN_SESSION, LOGIND_SESSION, "Lock", none.clone(), true),
                    (OWN_SESSION, LOGIND_SESSION, "Unlock", none.clone(), false),
                    (OWN_SESSION, PROPERTIES, changes, hint(true), true),
                    (OWN_SESSION, PROPERTIES, changes, hint(false), false),
                    (OTHER_SESSION, LOGIND_SESSION, "Lock", none, other_locks),
                    (OTHER_SESSION, PROPERTIES, changes, hint(true), other_locks),
                ];
                expect(&logind, &bus, &count, &cases).await;
            }
        });
    }

    #[test]
    fn every_screen_saver_that_becomes_active_locks() {
        let Some(daemon) = TestBus::start() else {
            return;
        };
        run(async {
            let (desktop, bus) = (daemon.connect(), daemon.connect());
            let (count, lock) = counter();
            watch_screen_savers(&bus, lock);
            settle(&bus, &bus).await;
            for saver in SCREEN_SAVERS {
                let active = |on: bool| (on,).to_variant();
                let cases = [
                    ("/ScreenSaver", saver, "ActiveChanged", active(true), true),
                    ("/ScreenSaver", saver, "ActiveChanged", active(false), false),
                ];
                expect(&desktop, &bus, &count, &cases).await;
            }
        });
    }

    #[test]
    fn a_bus_without_logind_is_a_failure() {
        let Some(daemon) = TestBus::start() else {
            return;
        };
        run(async {
            let watched = watch_logind(&daemon.connect(), 42, || {}).await;
            assert!(watched.is_err_and(|e| e.starts_with("logind: ")));
        });
    }

    /// `observe_system` relies on this to notice a bus that goes away.
    #[test]
    fn a_bus_that_goes_away_reports_closed() {
        let Some(mut daemon) = TestBus::start() else {
            return;
        };
        run(async {
            let bus = daemon.connect();
            let closed = Arc::new(AtomicBool::new(false));
            let seen = closed.clone();
            bus.connect_closed(move |_, _, _| seen.store(true, Ordering::SeqCst));
            daemon.stop();
            for _ in 0..500 {
                if closed.load(Ordering::SeqCst) {
                    return;
                }
                glib::timeout_future(Duration::from_millis(10)).await;
            }
            panic!("no closed signal");
        });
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
        for (trigger, policy, unlocked, lock, warn, says_locked) in cases {
            let want = Response {
                lock,
                warn,
                says_locked,
            };
            assert_eq!(
                respond(trigger, policy, unlocked),
                want,
                "{trigger:?} {policy:?} unlocked: {unlocked}"
            );
        }
    }
}
