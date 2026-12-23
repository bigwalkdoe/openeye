//! The `start` subcommand: a live session with the realtime model on Linux.
//!
//! Threads: the main thread waits for the session to end; a network thread runs the
//! connection; a conductor thread reacts to the model's events; a worker thread executes
//! commands one at a time and takes pictures.
//!
//! Interruption works through turns. Every time the person starts speaking the turn number
//! goes up. Each batch of commands belongs to the turn in which it began, and work from an
//! earlier turn is never executed.
//!
//! All session orchestration lives in [`crate::live_shared`]; this file owns the
//! Linux-specific pieces: the input sink, permissions, audio, and the run loop bootstrap.

use crate::InputBackend;
use crate::StartOptions;
use crate::batch::CallLog;
use crate::live_shared::{
    Capture, Conductor, HiddenApp, SessionHooks, Shared, Worker, lock, spawn_cursor_mood, spawn_network,
    spawn_screen_watch,
};
use crate::session_log;
use anyhow::Context;
use osd_capture::{self, CaptureError, Frame, Region, ScreenCapturer};
use osd_command::{Command, Modifiers, MouseButton};
use osd_engine::locate::LocateClient;
use osd_engine::protocol::SessionSettings;
use osd_engine::realtime::{ApiKey, RealtimeConfig};
use osd_engine::{EngineInput, SAMPLE_RATE, instructions};
use osd_input::linux::{LinuxEventSink, UinputEventSink, monitor_physical_input};
use osd_input::{EventSink, Executor, ExecutorConfig, InputError, MouseAction, PictureGeometry, ScreenPoint};
use osd_overlay::install;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use tokio::sync::mpsc::unbounded_channel;

// Re-exported so the shared `Capture` impl and `SessionHooks` impl can name the types.
use crate::live_shared::Locator;

/// The Linux input sink: the portal backend or the uinput backend, chosen by a flag.
enum SessionSink {
    Portal(LinuxEventSink),
    Uinput(UinputEventSink),
}

impl EventSink for SessionSink {
    fn pointer_position(&mut self) -> Result<ScreenPoint, InputError> {
        match self {
            SessionSink::Portal(sink) => sink.pointer_position(),
            SessionSink::Uinput(sink) => sink.pointer_position(),
        }
    }

    fn mouse(
        &mut self,
        action: MouseAction,
        button: MouseButton,
        at: ScreenPoint,
        click_count: u8,
        modifiers: Modifiers,
    ) -> Result<(), InputError> {
        match self {
            SessionSink::Portal(sink) => sink.mouse(action, button, at, click_count, modifiers),
            SessionSink::Uinput(sink) => sink.mouse(action, button, at, click_count, modifiers),
        }
    }

    fn key(&mut self, keycode: u16, is_down: bool, modifiers: Modifiers) -> Result<(), InputError> {
        match self {
            SessionSink::Portal(sink) => sink.key(keycode, is_down, modifiers),
            SessionSink::Uinput(sink) => sink.key(keycode, is_down, modifiers),
        }
    }

    fn type_character(&mut self, character: char) -> Result<(), InputError> {
        match self {
            SessionSink::Portal(sink) => sink.type_character(character),
            SessionSink::Uinput(sink) => sink.type_character(character),
        }
    }

    fn scroll(&mut self, dy: i32, dx: i32, modifiers: Modifiers) -> Result<(), InputError> {
        match self {
            SessionSink::Portal(sink) => sink.scroll(dy, dx, modifiers),
            SessionSink::Uinput(sink) => sink.scroll(dy, dx, modifiers),
        }
    }

    fn pause(&mut self, duration: Duration) {
        match self {
            SessionSink::Portal(sink) => sink.pause(duration),
            SessionSink::Uinput(sink) => sink.pause(duration),
        }
    }
}

/// The shared executor, for the Linux input sinks.
type SharedExecutor = Arc<Mutex<Executor<SessionSink>>>;

/// Set once the process is exiting on a signal. Nothing may clear the executor's cancel flag
/// after this.
static IS_SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

/// Runs a live session until the connection ends or the process is interrupted.
///
/// # Errors
/// Returns an error when a permission, the API key, the screen or an audio device is missing.
pub fn run(options: StartOptions) -> anyhow::Result<()> {
    let api_key = load_api_key(&options.keychain_service, &options.keychain_account)?;
    run_with_key(options, api_key)
}

/// Ends the process at once after a failure that ends the session.
fn exit_on_failure(reason: &str) -> ! {
    session_log::record("error", reason);
    tracing::error!(reason, "session failed");
    std::process::exit(1)
}

/// Platform hooks for Linux: the KWin frontmost bridge provides the frontmost app id
/// and protected-app detection. The bridge fails closed when it is unhealthy or has not
/// reported a window, and the Linux hooks enforce that guard before risky commands.
struct LinuxHooks;

impl SessionHooks for LinuxHooks {
    fn is_shutting_down() -> &'static AtomicBool {
        &IS_SHUTTING_DOWN
    }
    fn exit_on_failure(reason: &str) -> ! {
        exit_on_failure(reason)
    }
    fn refuse_protected_app() -> Result<(), String> {
        crate::kwin_frontmost::refuse_protected_app()
    }
    fn frontmost_app_name() -> Option<String> {
        crate::kwin_frontmost::frontmost_app_name()
    }
    fn protected_frontmost_app() -> Option<String> {
        crate::kwin_frontmost::protected_frontmost_app()
    }
    fn should_refuse_protected_app_before(_command: &Command) -> bool {
        true
    }
    fn should_refuse_protected_app_after_lookup() -> bool {
        true
    }
    fn refuse_unsupported(command: &Command) -> Result<(), String> {
        if matches!(command, Command::Open(_) | Command::Window(_)) {
            return Err("opening apps and arranging windows are not available on Linux".to_owned());
        }
        if matches!(command, Command::Text(_)) {
            return Err("typing is refused on Linux; use inspect to read the front window".to_owned());
        }
        Ok(())
    }
    fn handle_open(
        _command: &Command,
        _turn: u64,
        _shared: &Arc<Shared>,
        _log: &mut CallLog,
    ) -> Result<(), String> {
        Err("opening apps is not available on Linux".to_owned())
    }
    fn handle_window_inspect(
        command: &Command,
        geometry: &PictureGeometry,
        _turn: u64,
        _shared: &Arc<Shared>,
        log: &mut CallLog,
    ) -> Result<(), String> {
        if matches!(command, Command::Inspect) {
            let text = inspect(*geometry)?;
            log.add_note(&text);
            Ok(())
        } else {
            Err("arranging windows is not available on Linux".to_owned())
        }
    }
}

/// Reads the front window as text for the `inspect` command.
///
/// The KWin guard refuses protected apps and fails closed when it is not ready; AT-SPI
/// then supplies the window and its controls. The geometry is the session's, so the frames
/// in the text are in picture pixels.
pub(crate) fn inspect(geometry: PictureGeometry) -> Result<String, String> {
    crate::kwin_frontmost::refuse_protected_app().map_err(|error| error.to_string())?;
    let app_id = crate::kwin_frontmost::frontmost_app_name().ok_or_else(|| {
        "the KWin frontmost guard is not ready; enable the OpenEye KWin script or start a session".to_owned()
    })?;
    let snapshot = osd_inspect::linux::snapshot_for_app(&app_id).map_err(|error| error.to_string())?;
    Ok(osd_inspect::render(&snapshot, to_picture(geometry), osd_inspect::RenderLimits::default()))
}

/// Converts a screen frame to picture pixels, clipped to the picture, or `None` when it
/// lies outside it.
fn to_picture(geometry: PictureGeometry) -> impl Fn(osd_inspect::Frame) -> Option<[i64; 4]> {
    move |frame| {
        let top_left = geometry.to_picture(ScreenPoint { x: frame.x, y: frame.y });
        let bottom_right =
            geometry.to_picture(ScreenPoint { x: frame.x + frame.width, y: frame.y + frame.height });
        if bottom_right.x <= 0.0
            || bottom_right.y <= 0.0
            || top_left.x >= geometry.width
            || top_left.y >= geometry.height
        {
            return None;
        }
        Some([
            top_left.x.max(0.0).round() as i64,
            top_left.y.max(0.0).round() as i64,
            bottom_right.x.min(geometry.width).round() as i64,
            bottom_right.y.min(geometry.height).round() as i64,
        ])
    }
}

/// The `Capture` implementation for the Linux PipeWire/portal capturer.
impl Capture for ScreenCapturer {
    fn new(max_width: u32, is_hidden: HiddenApp) -> Result<Self, CaptureError> {
        ScreenCapturer::new(max_width, is_hidden)
    }
    fn capture(&self) -> Result<Frame, CaptureError> {
        self.capture()
    }
    fn capture_region(&self, region: Region) -> Result<Frame, CaptureError> {
        self.capture_region(region)
    }
}

/// Runs a live session with a key that is already loaded.
pub fn run_with_key(options: StartOptions, api_key: ApiKey) -> anyhow::Result<()> {
    // Linux has no wake word: the microphone is always listening when the session runs.
    if options.wake_word {
        anyhow::bail!("--wake-word is not available on Linux: there is no speech recognition here");
    }
    if options.talk_key {
        anyhow::bail!("--talk-key is not available on Linux: there is no speech recognition here");
    }
    if options.say.is_some() && options.wake_word {
        anyhow::bail!("--say starts a request at once, so it cannot be used with --wake-word");
    }

    // The KWin bridge reports the frontmost app id and the protected-app guard can refuse
    // risky actions. On Wayland a PipeWire screencast stream still cannot exclude windows,
    // so a password manager or system password prompt that is visible may appear in
    // pictures. Warn the person once at session start.
    crate::kwin_frontmost::start();
    if is_running_on_wayland() {
        tracing::warn!(
            "running on Wayland: the KWin frontmost guard can refuse input when a password \
             manager is frontmost, but a PipeWire screencast stream cannot exclude windows, \
             so a password manager or system password prompt that is visible may appear in \
             pictures. Close sensitive apps before starting a session."
        );
    }

    // Linux has no display configuration to read, so the picture is `picture_width`
    // pixels wide and 16:9 tall; the first capture reports the real size.
    let width = options.picture_width;
    let height = width * 9 / 16;

    if !options.no_log {
        match session_log::start() {
            Ok(path) => tracing::info!(path = %path.display(), "session log"),
            Err(error) => tracing::warn!(%error, "no session log will be written"),
        }
    }
    session_log::record(
        "start",
        &format!(
            "version {} model {} voice {} picture {width}x{height} audio {} backend {}",
            env!("CARGO_PKG_VERSION"),
            options.model,
            options.voice,
            if options.no_audio { "off" } else { "on" },
            options.input_backend,
        ),
    );
    let geometry = PictureGeometry {
        display_origin: ScreenPoint { x: 0.0, y: 0.0 },
        points_per_pixel: 1.0,
        width: width as f64,
        height: height as f64,
    };
    let sink = open_sink(options.input_backend)?;
    let executor = Executor::new(sink, geometry, ExecutorConfig::default());
    let cancel = executor.cancel_flag();
    let executor: SharedExecutor = Arc::new(Mutex::new(executor));
    release_input_on_interrupt(Some(Arc::clone(&executor)))?;

    let overlay = install(geometry.points_per_pixel).context("there is no screen to draw the overlay on")?;
    if options.record {
        // Safe for the model's pictures: the capturer leaves this app's windows out.
        overlay.set_visible_in_recordings(true);
    }
    overlay.set_cursor_enabled(!options.no_cursor);
    // The cursor starts where the pointer is; from then on it goes where the assistant acts.
    match lock(&executor).pointer_in_picture() {
        Ok(pointer) => overlay.set_cursor(pointer),
        Err(error) => tracing::warn!(%error, "the cursor could not be placed yet"),
    }

    let (inputs, engine_inputs) = unbounded_channel();
    let shared = Arc::new(Shared {
        has_person_typed: AtomicBool::new(false),
        is_executing: AtomicBool::new(false),
        is_watch_queued: AtomicBool::new(false),
        is_held: AtomicBool::new(false),
        is_reply_expected: AtomicBool::new(false),
        is_replying: AtomicBool::new(false),
        is_person_speaking: AtomicBool::new(false),
        is_looking: AtomicBool::new(false),
        is_asleep: AtomicBool::new(false),
        inputs,
        turn: AtomicU64::new(0),
        cancel,
    });
    let (signals, signal_queue) = mpsc::channel();

    // Watches the person's own key presses without grabbing anything, so a takeover
    // ends a running batch. Held until the app exits: the watcher stops when dropped.
    let _key_monitor = monitor_physical_input({
        let shared = Arc::clone(&shared);
        move || {
            shared.has_person_typed.store(true, Ordering::SeqCst);
            if shared.is_executing.load(Ordering::SeqCst) {
                shared.cancel.store(true, Ordering::SeqCst);
            }
        }
    });
    if _key_monitor.is_none() {
        session_log::record("error", "the physical input monitor could not start");
        tracing::warn!(
            "the physical input monitor could not start (no readable device in /dev/input; \
             the input group is needed); typing will not end a running batch"
        );
    }

    let is_ready = Arc::new(AtomicBool::new(false));
    // The streams stop when dropped, so they are held until the app exits.
    let audio = if options.no_audio {
        None
    } else {
        Some(start_audio(&shared, Arc::clone(&is_ready), !options.no_echo_cancellation)?)
    };
    let playback = audio.as_ref().map(|audio| audio.playback());
    spawn_cursor_mood(overlay, Arc::clone(&shared), audio.as_ref().map(|audio| audio.playback()));

    let locator = (!options.locator_model.trim().is_empty()).then(|| Locator {
        api_key: api_key.clone(),
        model: options.locator_model.trim().to_owned(),
        client: LocateClient::new(),
        is_broken: AtomicBool::new(false),
        refusals: AtomicU32::new(0),
    });
    let config = RealtimeConfig {
        api_key,
        model: options.model.clone(),
        settings: SessionSettings {
            instructions: instructions::build(width, height, locator.is_some()),
            voice: options.voice.clone(),
        },
        max_session: (options.session_minutes > 0.0)
            .then(|| Duration::from_secs_f64((options.session_minutes * 60.0).clamp(10.0, 55.0 * 60.0))),
    };
    spawn_network(
        config,
        engine_inputs,
        // A scripted run has nobody to ask again, so it ends with an error instead.
        !options.exit_when_idle,
        Arc::clone(&executor),
        Arc::clone(&shared.cancel),
        signals.clone(),
        &IS_SHUTTING_DOWN,
        LinuxHooks::exit_on_failure,
    );

    let (work, work_queue) = mpsc::channel();
    let worker = Worker::<ScreenCapturer, SessionSink, LinuxHooks>::new(
        locator,
        geometry,
        Arc::clone(&executor),
        overlay,
        Arc::clone(&shared),
        options.picture_width,
    );
    std::thread::spawn(move || worker.run(work_queue));
    spawn_screen_watch(options.watch_seconds, Arc::clone(&shared), Arc::clone(&is_ready), work.clone());
    let should_check_for_update = !options.no_update_check;
    let conductor = Conductor::new(
        shared,
        work,
        playback,
        executor,
        options,
        is_ready,
        signals,
        LinuxHooks::exit_on_failure,
    );
    std::thread::spawn(move || conductor.run(signal_queue));

    if should_check_for_update {
        let newer_version = Arc::new(std::sync::OnceLock::new());
        // On its own thread: the answer only matters to the menu, and never delays a session.
        let newer_version = Arc::clone(&newer_version);
        std::thread::spawn(move || {
            if let Some(version) = osd_engine::update::check(env!("CARGO_PKG_VERSION")) {
                session_log::record("update", &format!("version {version} is available"));
                let _ = newer_version.set(version);
            }
        });
    }
    // The main thread waits for the session to end.
    loop {
        std::thread::park();
    }
}

/// Reads the API key. The environment comes first. With the default item names, the key
/// pasted into the app comes next, so that a key entered in setup is the one used. Last is
/// the keychain item named by `service` and `account`, read through the system's own
/// `security` tool, which the keychain already trusts to read an item made on the command
/// line. When an item is named, the app's own key is never used in its place: a mistyped name
/// must not start a session on another key.
pub(crate) fn load_api_key(service: &str, account: &str) -> anyhow::Result<ApiKey> {
    if let Ok(key) = std::env::var("OPENAI_API_KEY") {
        let key = ApiKey::new(&key);
        if !key.is_empty() {
            return Ok(key);
        }
    }
    let is_default_item =
        service == crate::DEFAULT_KEYCHAIN_SERVICE && account == crate::DEFAULT_KEYCHAIN_ACCOUNT;
    if is_default_item && let Some(key) = crate::key_store::load() {
        return Ok(ApiKey::new(&key));
    }
    anyhow::bail!(
        "no OpenAI API key: set OPENAI_API_KEY, or store one in the key store (service `{service}`, account `{account}`)"
    )
}

/// Starts the microphone and speaker. With echo cancellation the microphone stays open all
/// the time. Without it the microphone sends silence while the model is speaking, because
/// the model would otherwise hear and interrupt itself.
/// Nothing is sent before the session is ready, so speech can never reach a session that
/// does not have its instructions yet.
fn start_audio(
    shared: &Arc<Shared>,
    is_ready: Arc<AtomicBool>,
    should_cancel_echo: bool,
) -> anyhow::Result<osd_audio::AudioIo> {
    // Filled in once the audio has started: the speaker's queue when the microphone must be
    // muted while it plays, nothing when echo cancellation makes that unnecessary.
    let mute_slot: Arc<Mutex<Option<osd_audio::Playback>>> = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&mute_slot);
    let inputs = shared.inputs.clone();
    let audio = osd_audio::start(SAMPLE_RATE, should_cancel_echo, move |samples| {
        let is_speaking = slot.lock().ok().and_then(|slot| slot.as_ref().map(osd_audio::Playback::is_active));
        let samples = if is_speaking == Some(true) { vec![0; samples.len()] } else { samples };
        if !is_ready.load(Ordering::SeqCst) {
            return;
        }
        // A closed channel means the session is over; the audio thread just stops sending.
        let _ = inputs.send(EngineInput::Audio(samples));
    })
    .context("could not start audio; check the Microphone permission")?;
    let is_echo_cancelled = audio.is_echo_cancelled();
    if !is_echo_cancelled && let Ok(mut slot) = mute_slot.lock() {
        *slot = Some(audio.playback());
    }
    session_log::record(
        "audio",
        if is_echo_cancelled { "echo cancellation on" } else { "echo cancellation off" },
    );
    tracing::info!(is_echo_cancelled, "audio started");
    Ok(audio)
}

/// Exit status used when the process is interrupted by a signal, following shell convention.
const INTERRUPTED_EXIT_CODE: i32 = 130;

/// On Ctrl-C or termination, stops execution and lifts every held key and button before exiting.
fn release_input_on_interrupt(executor: Option<SharedExecutor>) -> anyhow::Result<()> {
    // The flag is fetched now, while nothing else holds the lock: at interrupt time a running
    // command may be holding it, and setting the flag is what makes that command let go.
    let cancel = executor.as_ref().map(|executor| lock(executor).cancel_flag());
    ctrlc::set_handler(move || {
        IS_SHUTTING_DOWN.store(true, Ordering::SeqCst);
        crate::session_log::record("end", "stopped by a signal");
        if let (Some(executor), Some(cancel)) = (&executor, &cancel) {
            cancel.store(true, Ordering::Relaxed);
            if let Err(error) = lock(executor).release_all() {
                tracing::error!(%error, "could not release held input");
            }
        }
        std::process::exit(INTERRUPTED_EXIT_CODE);
    })
    .context("could not install the interrupt handler")
}

/// Opens the input sink for the chosen backend.
fn open_sink(backend: InputBackend) -> anyhow::Result<SessionSink> {
    let centre = ScreenPoint { x: 640.0, y: 360.0 };
    match backend {
        InputBackend::Portal => Ok(SessionSink::Portal(
            LinuxEventSink::new(centre).context("could not open the portal input backend")?,
        )),
        InputBackend::Uinput => Ok(SessionSink::Uinput(
            UinputEventSink::new(centre)
                .context("could not open the uinput input backend; run the uinput setup first")?,
        )),
    }
}

/// Returns true when the session is running under a Wayland compositor.
///
/// Detected from the `XDG_SESSION_TYPE` environment variable (set by most display
/// managers) and the presence of `WAYLAND_DISPLAY`. Neither check is perfect — a
/// nested X11 session inside Wayland could report either way — but together they
/// catch the common case well enough to warn the person once at session start.
fn is_running_on_wayland() -> bool {
    std::env::var("XDG_SESSION_TYPE").is_ok_and(|v| v == "wayland")
        || std::env::var_os("WAYLAND_DISPLAY").is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuse_protected_app_fails_closed_on_linux() {
        // With the KWin bridge not running or not reporting a window, risky actions
        // must be refused rather than silently allowed.
        assert!(LinuxHooks::refuse_protected_app().is_err());
        assert_eq!(
            LinuxHooks::refuse_protected_app().expect_err("refuse_protected_app must fail closed"),
            "frontmost detection is unavailable; risky actions are refused"
        );
    }

    #[test]
    fn is_running_on_wayland_runs_without_panic() {
        // Reads only environment variables; never mutates global state.
        let _ = is_running_on_wayland();
    }
}
