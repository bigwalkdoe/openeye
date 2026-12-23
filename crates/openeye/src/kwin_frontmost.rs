//! Linux frontmost-window detection via a small KWin script.
//!
//! KWin 6.8 no longer exposes `activeWindow` on `org.kde.KWin`, and
//! `queryWindowInfo` asks the user to confirm every query. A tiny KWin script
//! (installed next to the app) reads `workspace.activeWindow` inside KWin and
//! reports the Wayland app id to this module over the session bus on every
//! focus change. The protected-app guard fails closed when the script is not
//! active or the bus is unreachable.

use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

use zbus::interface;

const NAME: &str = "org.openeye.Frontmost";
const PATH: &str = "/org/openeye/Frontmost";
const SCRIPT_PLUGIN: &str = "openeye-frontmost";

const METADATA: &str = include_str!("kwin_frontmost/assets/openeye-frontmost/metadata.json");
const SCRIPT: &str = include_str!("kwin_frontmost/assets/openeye-frontmost/contents/code/main.js");

static FRONTMOST: OnceLock<Arc<State>> = OnceLock::new();
static STARTED: AtomicBool = AtomicBool::new(false);

struct State {
    app_id: Mutex<Option<String>>,
    healthy: AtomicBool,
}

impl State {
    fn new() -> Self {
        Self { app_id: Mutex::new(None), healthy: AtomicBool::new(false) }
    }

    fn set(&self, app_id: Option<String>) {
        *self.app_id.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = app_id;
    }

    fn current(&self) -> Option<String> {
        if !self.healthy.load(Ordering::SeqCst) {
            return None;
        }
        self.app_id.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }

    fn healthy(&self) -> bool {
        self.healthy.load(Ordering::SeqCst)
    }
}

enum Guard {
    Protected(String),
    Allowed,
    Unavailable,
}

fn classify(app_id: Option<&str>, healthy: bool) -> Guard {
    if !healthy {
        return Guard::Unavailable;
    }
    match app_id {
        Some(app_id) if crate::batch::is_protected_app(Some(app_id)) => Guard::Protected(app_id.to_owned()),
        Some(_) => Guard::Allowed,
        None => Guard::Unavailable,
    }
}

fn state() -> Arc<State> {
    FRONTMOST.get_or_init(|| Arc::new(State::new())).clone()
}

/// Starts the session-bus bridge and installs/loads the KWin script.
///
/// The first call wins. The bridge is healthy only once the interface is
/// mounted; the guard fails closed until the script reports an active window.
pub fn start() {
    let state = state();
    if STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let thread_state = Arc::clone(&state);
    std::thread::spawn(move || {
        let result = run_monitor(&thread_state);
        thread_state.healthy.store(false, Ordering::SeqCst);
        if let Err(error) = result {
            tracing::warn!(%error, "KWin frontmost monitor stopped");
        }
    });
}

fn run_monitor(state: &Arc<State>) -> anyhow::Result<()> {
    install_script()?;
    let connection = zbus::blocking::Connection::session()?;
    connection.request_name(NAME)?;
    let interface = FrontmostInterface { state: Arc::clone(state) };
    let _ = connection.object_server().at(PATH, interface)?;
    state.healthy.store(true, Ordering::SeqCst);
    // Best effort: load/start the script. If the script manager needs a KWin
    // reload, the guard stays fail-closed until it reports a window.
    if let Err(error) = load_script(&connection) {
        tracing::warn!(%error, "could not load the KWin frontmost script; enable it or restart KWin");
    }
    // Keep the connection (and therefore the interface) alive for the process.
    loop {
        std::thread::park();
    }
}

fn install_script() -> std::io::Result<()> {
    let home = std::env::var_os("HOME")
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "HOME is not set"))?;
    let dir = std::path::Path::new(&home).join(".local/share/kwin/scripts").join(SCRIPT_PLUGIN);
    std::fs::create_dir_all(dir.join("contents/code"))?;
    std::fs::write(dir.join("metadata.json"), METADATA)?;
    std::fs::write(dir.join("contents/code/main.js"), SCRIPT)?;
    Ok(())
}

fn load_script(connection: &zbus::blocking::Connection) -> anyhow::Result<()> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow::anyhow!("HOME is not set"))?;
    let main_js = std::path::Path::new(&home)
        .join(".local/share/kwin/scripts")
        .join(SCRIPT_PLUGIN)
        .join("contents/code/main.js");
    let main_js = main_js.to_string_lossy().to_string();
    connection.call_method(
        Some("org.kde.KWin"),
        "/Scripting",
        Some("org.kde.kwin.Scripting"),
        "loadScript",
        &(main_js.as_str(), SCRIPT_PLUGIN),
    )?;
    connection.call_method(
        Some("org.kde.KWin"),
        "/Scripting",
        Some("org.kde.kwin.Scripting"),
        "start",
        &(),
    )?;
    Ok(())
}

struct FrontmostInterface {
    state: Arc<State>,
}

#[interface(name = "org.openeye.Frontmost")]
impl FrontmostInterface {
    fn update(&mut self, app_id: String) {
        let app_id = app_id.trim();
        self.state.set(if app_id.is_empty() { None } else { Some(app_id.to_owned()) });
    }
}

/// True once the session-bus bridge is mounted and healthy.
#[allow(dead_code)] // used by the ignored bridge/inspect tests and external harnesses
pub fn healthy() -> bool {
    state().healthy()
}

/// The frontmost app id when the bridge is healthy and a window is active.
pub fn frontmost_app_name() -> Option<String> {
    let state = state();
    if state.healthy() { state.current() } else { None }
}

/// The frontmost app id when it holds secrets and the bridge is healthy.
pub fn protected_frontmost_app() -> Option<String> {
    let state = state();
    match classify(state.current().as_deref(), state.healthy()) {
        Guard::Protected(app_id) => Some(app_id),
        Guard::Allowed | Guard::Unavailable => None,
    }
}

/// Refuses risky actions when a protected app is frontmost, and fails closed
/// when the bridge is not healthy or has not reported a window yet.
pub fn refuse_protected_app() -> Result<(), String> {
    let state = state();
    match classify(state.current().as_deref(), state.healthy()) {
        Guard::Protected(app_id) => {
            Err(format!("{app_id} is protected; OpenEye does not control or read it"))
        }
        Guard::Allowed => Ok(()),
        Guard::Unavailable => Err("frontmost detection is unavailable; risky actions are refused".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // The bridge is a process-wide singleton, so the live tests share one lock.
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn protected_apps_are_refused() {
        assert!(matches!(classify(Some("com.bitwarden.desktop"), true), Guard::Protected(_)));
        assert!(matches!(classify(Some("org.keepassxc.keepassxc"), true), Guard::Protected(_)));
        assert!(matches!(classify(Some("org.kde.keepassxc"), true), Guard::Protected(_)));
    }

    #[test]
    fn ordinary_apps_are_allowed() {
        assert!(matches!(classify(Some("org.kde.kate"), true), Guard::Allowed));
    }

    #[test]
    fn unknown_or_unhealthy_fails_closed() {
        assert!(matches!(classify(None, true), Guard::Unavailable));
        assert!(matches!(classify(Some("org.kde.kate"), false), Guard::Unavailable));
    }

    #[test]
    #[ignore = "starts the KWin bridge/script; run with --ignored"]
    fn bridge_reports_protected_and_normal_apps() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        start();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !healthy() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(healthy(), "KWin frontmost bridge did not become healthy");

        let connection = zbus::blocking::Connection::session().expect("session bus");
        call_update(&connection, "com.bitwarden.desktop");
        assert!(protected_frontmost_app().is_some());
        assert!(refuse_protected_app().is_err());

        call_update(&connection, "org.kde.kate");
        assert_eq!(frontmost_app_name().as_deref(), Some("org.kde.kate"));
        assert!(refuse_protected_app().is_ok());
    }

    #[test]
    #[ignore = "starts the KWin bridge/script; run with --ignored"]
    fn inspect_reads_the_front_window_through_the_bridge() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        start();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !healthy() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(healthy(), "KWin frontmost bridge did not become healthy");

        // The KWin script reports the real frontmost window when it starts, so let
        // that initial update settle before overriding it for the test.
        std::thread::sleep(std::time::Duration::from_millis(400));
        let connection = zbus::blocking::Connection::session().expect("session bus");
        call_update(&connection, "konsole");
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(
            frontmost_app_name().as_deref(),
            Some("konsole"),
            "the bridge did not accept the test window"
        );

        let geometry = osd_input::PictureGeometry {
            display_origin: osd_input::ScreenPoint { x: 0.0, y: 0.0 },
            points_per_pixel: 1.0,
            width: 1920.0,
            height: 1080.0,
        };
        let text = crate::live_linux::inspect(geometry).expect("inspect the front window");
        assert!(text.contains("Frontmost app: konsole"), "text was: {text}");
    }

    fn call_update(connection: &zbus::blocking::Connection, app_id: &str) {
        connection
            .call_method(Some(NAME), PATH, Some("org.openeye.Frontmost"), "Update", &(app_id,))
            .expect("Update");
    }
}
