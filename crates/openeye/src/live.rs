//! The `start` subcommand: a live session with the realtime model.
//! macOS entry point.
//!
//! Threads: the main thread runs AppKit for the overlay and owns the audio streams; a network
//! thread runs the connection; a conductor thread reacts to the model's events; a worker thread
//! executes commands one at a time and takes pictures.
//!
//! Interruption works through turns. Every time the person starts speaking the turn number
//! goes up. Each batch of commands belongs to the turn in which it began, and work from an
//! earlier turn is never executed.
//!
//! All session orchestration lives in [`crate::live_shared`]; this file owns the macOS-specific
//! pieces: AppKit, the CgSink input backend, permissions, audio with wake-word support, the
//! keyboard stop monitor, and the run loop bootstrap.

#[cfg(target_os = "macos")]
mod wake_listener;

use crate::StartOptions;
use crate::batch::{self, CallLog};
use crate::doctor::{MicrophoneAccess, microphone_access};
use crate::live_shared::Locator;
use crate::live_shared::{
    Capture, Conductor, HiddenApp, SessionHooks, Shared, Worker, lock, release, spawn_cursor_mood,
    spawn_network, spawn_screen_watch,
};
use crate::runner::{self, IS_SHUTTING_DOWN, SharedExecutor};
use crate::session_log;
use anyhow::Context;
use core_graphics::display::CGDisplay;
use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
use osd_capture::macos::ScreenCapturer;
use osd_capture::{CaptureError, Frame};
use osd_command::Command;
use osd_engine::locate::LocateClient;
use osd_engine::protocol::SessionSettings;
use osd_engine::realtime::{ApiKey, RealtimeConfig};
use osd_engine::{EngineInput, SAMPLE_RATE, instructions};
use osd_input::macos::{CgSink, main_display_geometry, monitor_keys};
use osd_input::{Executor, ExecutorConfig, PersonKey, PictureGeometry};
use osd_overlay::install;
use std::process::Command as Process;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;
use tokio::sync::mpsc::unbounded_channel;

/// Runs a live session until the connection ends or the process is interrupted.
///
/// # Errors
/// Returns an error when a permission, the API key, the screen or an audio device is missing.
pub fn run(options: StartOptions) -> anyhow::Result<()> {
    let api_key = load_api_key(&options.keychain_service, &options.keychain_account)?;
    run_with_key(options, api_key)
}

/// Runs a live session with a key that is already loaded.
///
/// # Errors
/// As [`run`].
/// How a session started from Finder shows why it ended: it has no terminal for its log.
static FAILURE_DIALOG: std::sync::OnceLock<fn(String)> = std::sync::OnceLock::new();

/// Has a failure that ends the session also be shown with `show`, which must return quickly.
/// Without it, a failure is only logged.
pub fn show_failures_with(show: fn(String)) {
    let _ = FAILURE_DIALOG.set(show);
}

/// Ends the process at once after a failure that ends the session. Opened from Finder, the
/// reason is also shown, so the app does not just vanish.
fn exit_on_failure(reason: &str) -> ! {
    if let Some(show) = FAILURE_DIALOG.get() {
        show(batch::without_key(reason));
    }
    std::process::exit(1)
}

pub fn run_with_key(options: StartOptions, api_key: ApiKey) -> anyhow::Result<()> {
    let mtm = MainThreadMarker::new().context("the session must be started on the main thread")?;
    runner::remember_usable_area(mtm);
    if !osd_capture::macos::has_capture_permission() {
        anyhow::bail!("Screen Recording permission is missing; run `openeye doctor --request`");
    }
    if !options.no_audio && microphone_access() == MicrophoneAccess::Denied {
        anyhow::bail!(
            "Microphone access is denied; turn on OpenEye in System Settings > Privacy & Security > Microphone, or pass --no-audio"
        );
    }

    let wake_phrase = if options.wake_word {
        if options.no_audio {
            anyhow::bail!("--wake-word needs the microphone; it cannot be used with --no-audio");
        }
        if options.say.is_some() {
            anyhow::bail!("--say starts a request at once, so it cannot be used with --wake-word");
        }
        let phrase = wake_listener::wake_phrase(&options.wake_phrase).with_context(|| {
            format!(
                "the wake phrase \"{}\" is too short or too long: use two to four words with at least five letters",
                options.wake_phrase
            )
        })?;
        wake_listener::ensure_access()?;
        Some(phrase)
    } else {
        None
    };

    let bounds = CGDisplay::main().bounds();
    let (width, height) =
        osd_capture::picture_size(bounds.size.width, bounds.size.height, options.picture_width);
    if !options.no_log {
        match session_log::start() {
            Ok(path) => tracing::info!(path = %path.display(), "session log"),
            Err(error) => tracing::warn!(%error, "no session log will be written"),
        }
    }
    session_log::record(
        "start",
        &format!(
            "version {} model {} voice {} picture {width}x{height} audio {} wake word {}",
            env!("CARGO_PKG_VERSION"),
            options.model,
            options.voice,
            if options.no_audio { "off" } else { "on" },
            if wake_phrase.is_some() { "on" } else { "off" }
        ),
    );
    let geometry = main_display_geometry(f64::from(width), f64::from(height));
    let sink = CgSink::new().context("cannot post input; run `openeye doctor --request`")?;
    let executor = Executor::new(sink, geometry, ExecutorConfig::default());
    let cancel = executor.cancel_flag();
    let executor: SharedExecutor = Arc::new(Mutex::new(executor));
    runner::release_input_on_interrupt(Some(Arc::clone(&executor)))?;

    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
    let overlay =
        install(mtm, geometry.points_per_pixel).context("there is no screen to draw the overlay on")?;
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

    let is_ready = Arc::new(AtomicBool::new(false));
    // With the wake word, the listener takes the microphone once it exists; until then the
    // audio goes nowhere.
    let listener_slot: Arc<OnceLock<Arc<wake_listener::WakeListener>>> = Arc::new(OnceLock::new());
    let microphone_route = wake_phrase.is_some().then(|| Arc::clone(&listener_slot));
    // Held until the app exits: the monitor stops when dropped.
    let key_monitor = start_key_monitor(&shared, signals.clone(), Arc::clone(&listener_slot));
    // The streams stop when dropped, so they are held until the app exits.
    let audio = if options.no_audio {
        None
    } else {
        Some(start_audio(&shared, Arc::clone(&is_ready), !options.no_echo_cancellation, microphone_route)?)
    };
    let playback = audio.as_ref().map(osd_audio::AudioIo::playback);
    spawn_cursor_mood(overlay, Arc::clone(&shared), audio.as_ref().map(osd_audio::AudioIo::playback));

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
        MacHooks::exit_on_failure,
    );

    let (work, work_queue) = mpsc::channel();
    let worker = Worker::<ScreenCapturer, CgSink, MacHooks>::new(
        locator,
        geometry,
        Arc::clone(&executor),
        overlay,
        Arc::clone(&shared),
        options.picture_width,
    );
    std::thread::spawn(move || worker.run(work_queue));
    if let Some(phrase) = wake_phrase {
        let listener = wake_listener::WakeListener::start(
            phrase,
            Arc::clone(&shared),
            Arc::clone(&is_ready),
            work.clone(),
            signals.clone(),
            // Without echo cancellation the microphone is muted while anything plays, so a
            // chime on waking would silence the first words of the request.
            audio.as_ref().filter(|audio| audio.is_echo_cancelled()).map(osd_audio::AudioIo::playback),
            options.talk_key,
        )?;
        // Set once, here; nothing else sets it.
        let _ = listener_slot.set(listener);
    }
    spawn_screen_watch(options.watch_seconds, Arc::clone(&shared), Arc::clone(&is_ready), work.clone());
    let conductor = Conductor::<CgSink>::new(
        shared,
        work,
        playback,
        executor,
        options,
        is_ready,
        signals.clone(),
        MacHooks::exit_on_failure,
    );
    let is_cursor_shown = !conductor.options().no_cursor;
    let should_check_for_update = !conductor.options().no_update_check;
    let menu_executor = conductor.executor();
    let menu_cancel = conductor.cancel();
    std::thread::spawn(move || conductor.run(signal_queue));

    let newer_version = Arc::new(std::sync::OnceLock::new());
    if should_check_for_update {
        let newer_version = Arc::clone(&newer_version);
        // On its own thread: the answer only matters to the menu, and never delays a session.
        std::thread::spawn(move || {
            if let Some(version) = osd_engine::update::check(env!("CARGO_PKG_VERSION")) {
                session_log::record("update", &format!("version {version} is available"));
                let _ = newer_version.set(version);
            }
        });
    }
    // Held until the app exits: the item leaves the menu bar when dropped.
    let status_item = crate::status_item::install(
        mtm,
        crate::status_item::Actions {
            is_cursor_shown: std::cell::Cell::new(is_cursor_shown),
            on_cursor_shown: Box::new(move |is_shown| {
                session_log::record("cursor", if is_shown { "turned on" } else { "turned off" });
                overlay.set_cursor_enabled(is_shown);
            }),
            on_stop: Box::new(move || {
                // The conductor only stops when the process exits.
                let _ = signals.send(crate::live_shared::Signal::StopKey);
            }),
            newer_version,
            on_quit: Box::new(move || {
                IS_SHUTTING_DOWN.store(true, Ordering::SeqCst);
                menu_cancel.store(true, Ordering::SeqCst);
                release(&menu_executor);
                session_log::record("end", "quit from the menu bar");
                std::process::exit(0);
            }),
        },
    );

    app.run();
    drop(status_item);
    drop(key_monitor);
    drop(audio);
    Ok(())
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
    let output = Process::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .output()
        .context("could not run /usr/bin/security")?;
    let key = ApiKey::new(&String::from_utf8_lossy(&output.stdout));
    if !output.status.success() || key.is_empty() {
        anyhow::bail!(
            "no OpenAI API key: open the OpenEye app to set one up, set OPENAI_API_KEY, or store one in the keychain under service `{service}`, account `{account}`"
        );
    }
    Ok(key)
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
    wake_listener: Option<Arc<OnceLock<Arc<wake_listener::WakeListener>>>>,
) -> anyhow::Result<osd_audio::AudioIo> {
    // Filled in once the audio has started: the speaker's queue when the microphone must be
    // muted while it plays, nothing when echo cancellation makes that unnecessary.
    let mute_slot: Arc<Mutex<Option<osd_audio::Playback>>> = Arc::new(Mutex::new(None));
    let slot = Arc::clone(&mute_slot);
    let inputs = shared.inputs.clone();
    let audio = osd_audio::start(SAMPLE_RATE, should_cancel_echo, move |samples| {
        let is_speaking = slot.lock().ok().and_then(|slot| slot.as_ref().map(osd_audio::Playback::is_active));
        let samples = if is_speaking == Some(true) { vec![0; samples.len()] } else { samples };
        if let Some(route) = &wake_listener {
            // The listener decides what reaches the model, and checks readiness itself.
            if let Some(listener) = route.get() {
                listener.hear(samples);
            }
            return;
        }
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

/// Watches the person's key presses. Any press takes the keyboard back from a running batch;
/// Escape twice stops everything; with `--wake-word`, holding right Option wakes the
/// assistant. Without the monitor the session still works, so a refusal from macOS is only
/// reported.
fn start_key_monitor(
    shared: &Arc<Shared>,
    signals: mpsc::Sender<crate::live_shared::Signal>,
    wake_listener: Arc<OnceLock<Arc<wake_listener::WakeListener>>>,
) -> Option<osd_input::macos::KeyMonitor> {
    let shared = Arc::clone(shared);
    let monitor = monitor_keys(move |key| {
        if let Some(listener) = wake_listener.get() {
            listener.on_key(key);
        }
        if matches!(key, PersonKey::TalkKeyDown | PersonKey::TalkKeyUp | PersonKey::Clicked) {
            // Neither the talk key nor a click is typing, so the keyboard is not taken back.
            return;
        }
        shared.has_person_typed.store(true, Ordering::SeqCst);
        if shared.is_executing.load(Ordering::SeqCst) {
            shared.cancel.store(true, Ordering::SeqCst);
        }
        if key == PersonKey::Stop {
            // The conductor only stops when the process exits.
            let _ = signals.send(crate::live_shared::Signal::StopKey);
        }
    });
    match monitor {
        Ok(monitor) => Some(monitor),
        Err(error) => {
            session_log::record("error", "the keyboard monitor could not start");
            tracing::warn!(%error, "the keyboard monitor could not start; Escape twice will not stop the session");
            None
        }
    }
}

/// The name of the frontmost app when it is one that holds secrets.
fn protected_frontmost_app() -> Option<String> {
    osd_inspect::macos::frontmost_app()
        .filter(|app| batch::is_protected_app(app.bundle_id.as_deref()))
        .map(|app| app.name)
}

/// Platform hooks for macOS: protected-app detection via `osd_inspect`, `open`/`window`/`inspect`
/// commands, display-change exit, and protected-window refusal.
struct MacHooks;

impl SessionHooks for MacHooks {
    fn is_shutting_down() -> &'static AtomicBool {
        &IS_SHUTTING_DOWN
    }
    fn exit_on_failure(reason: &str) -> ! {
        exit_on_failure(reason)
    }
    fn refuse_protected_app() -> Result<(), String> {
        match protected_frontmost_app() {
            Some(app) => Err(format!("{app} is protected; OpenEye does not control or read it")),
            None => Ok(()),
        }
    }
    fn protected_frontmost_app() -> Option<String> {
        protected_frontmost_app()
    }
    fn frontmost_app_name() -> Option<String> {
        osd_inspect::macos::frontmost_app().map(|app| app.name)
    }
    fn exit_if_display_changed<S: osd_input::EventSink>(
        geometry: &PictureGeometry,
        executor: &Arc<Mutex<Executor<S>>>,
    ) {
        let bounds = CGDisplay::main().bounds();
        let expected = geometry;
        let is_same = (bounds.origin.x - expected.display_origin.x).abs() < 0.5
            && (bounds.origin.y - expected.display_origin.y).abs() < 0.5
            && (bounds.size.width - expected.width * expected.points_per_pixel).abs() < 1.0
            && (bounds.size.height - expected.height * expected.points_per_pixel).abs() < 2.0;
        if !is_same {
            release(executor);
            session_log::record("error", "the main display changed");
            tracing::error!("the main display changed; start a new session");
            exit_on_failure("the main display changed, and positions on it would no longer be right");
        }
    }
    fn refuse_protected_window<S: osd_input::EventSink>(
        executor: &mut osd_input::Executor<S>,
        command: &Command,
        geometry: &PictureGeometry,
    ) -> Result<(), String> {
        runner::touched_places(executor, command, *geometry)
            .and_then(|places| runner::refuse_protected_window(&places))
            .map_err(|error| error.to_string())
    }
    fn should_refuse_protected_app_before(command: &Command) -> bool {
        // `open` is allowed even when a protected app is in front: it is the way out of one.
        !matches!(command, Command::Open(_))
    }
    fn should_refuse_protected_app_after_lookup() -> bool {
        true
    }
    fn handle_open(
        command: &Command,
        turn: u64,
        shared: &Arc<Shared>,
        log: &mut CallLog,
    ) -> Result<(), String> {
        if let Command::Open(name) = command {
            if shared.turn() != turn || IS_SHUTTING_DOWN.load(Ordering::SeqCst) {
                return Err(batch::INTERRUPTED.to_owned());
            }
            if shared.has_person_typed.load(Ordering::SeqCst) {
                return Err(batch::PERSON_TYPED.to_owned());
            }
            let app = runner::open_app(name)?;
            log.add_note(&format!("Opened: the frontmost app is now {app}."));
        }
        Ok(())
    }
    fn handle_window_inspect(
        command: &Command,
        geometry: &PictureGeometry,
        turn: u64,
        shared: &Arc<Shared>,
        log: &mut CallLog,
    ) -> Result<(), String> {
        if let Command::Window(action) = command {
            if shared.turn() != turn || IS_SHUTTING_DOWN.load(Ordering::SeqCst) {
                return Err(batch::INTERRUPTED.to_owned());
            }
            if shared.has_person_typed.load(Ordering::SeqCst) {
                return Err(batch::PERSON_TYPED.to_owned());
            }
            log.add_note(&runner::arrange_window(*action)?);
        } else if matches!(command, Command::Inspect) {
            let text = runner::inspect_text(*geometry).map_err(|error| error.to_string())?;
            log.add_note(&text);
        }
        Ok(())
    }
}

/// The `Capture` implementation for the macOS ScreenCaptureKit capturer.
impl Capture for ScreenCapturer {
    fn new(max_width: u32, is_hidden: HiddenApp) -> Result<Self, CaptureError> {
        ScreenCapturer::new(max_width, is_hidden)
    }
    fn capture(&self) -> Result<Frame, CaptureError> {
        self.capture()
    }
    fn capture_region(&self, region: osd_capture::Region) -> Result<Frame, CaptureError> {
        self.capture_region(region)
    }
}
