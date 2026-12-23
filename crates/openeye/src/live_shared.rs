//! Shared session orchestration for macOS (`live`) and Linux (`live_linux`).
//!
//! Contains the platform-agnostic conductor/worker/spawn logic. Platform entry
//! points own sink creation, permission checks, audio setup, and the run loop
//! bootstrap, then hand off to these shared pieces.
//!
//! Platform variation is captured by two traits:
//! - [`Capture`]: the screen capturer type differs per platform.
//! - [`SessionHooks`]: permission/refusal/exit policy differs per platform.

use crate::StartOptions;
use crate::batch::{self, CallLog};
use crate::gate;
use crate::session_log;
use osd_audio::Playback;
use osd_capture::{self, CaptureError, ChangeDetector, Frame, Region, SettleRule, Settler};
use osd_command::{AimedAction, Command, KeyChord, MoveTarget, Point, parse_line};
use osd_engine::locate::{LocateClient, MAX_TARGETS};
use osd_engine::realtime::{RealtimeConfig, SessionEnd};
use osd_engine::{EngineEvent, EngineInput};
use osd_input::{EventSink, Executor, InputError, KEY_GAP, PictureGeometry};
use osd_overlay::cursor::Signals as MoodSignals;
use osd_overlay::{Mood, OverlayHandle};
use std::collections::HashMap;
use std::io::Write;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

/// Time for the screen to settle after earlier lines of a call, before a lookup.
pub const SETTLE: Duration = Duration::from_millis(350);
/// Time between two looks at the screen while waiting for it to stop changing.
pub const SETTLE_POLL: Duration = Duration::from_millis(60);
/// A connection that lasted at least this long counts as having worked; one that ended
/// sooner counts as a failed attempt.
pub const HEALTHY_CONNECTION: Duration = Duration::from_secs(30);
/// How long to wait for the words of a sound heard during a pause before treating it as
/// a request.
pub const WORDS_TIMEOUT: Duration = Duration::from_secs(3);
/// Longest wait for queued speech to finish playing before `--exit-when-idle` exits.
pub const MAX_PLAYBACK_WAIT: Duration = Duration::from_secs(120);
/// How often the cursor's mood is brought up to date.
pub const MOOD_INTERVAL: Duration = Duration::from_millis(60);
/// Refused lookups in a row after which lookups are turned off for the session.
pub const MAX_REFUSALS: u32 = 3;

/// Decides, from an app's bundle identifier, whether its windows are left out of pictures.
pub type HiddenApp = fn(&str) -> bool;

/// Work for the worker thread. `turn` is the turn the work belongs to.
pub enum Work {
    Line {
        call_id: String,
        line: String,
        turn: u64,
    },
    Finish {
        call_id: String,
        turn: u64,
        is_complete: bool,
    },
    /// The batch was cut off; drop its state and release what it held.
    Abort {
        call_id: String,
    },
    Picture,
    /// The session was renewed: forget open batches and let go of everything.
    Reset,
    /// Send a picture if the screen changed by itself and nothing is running.
    Watch,
    /// Send typed text, after any picture queued before it.
    Say(String),
    /// Ask for a reply to what the person said, after any picture queued before it.
    Reply,
}

/// What the conductor reacts to.
pub enum Signal {
    /// Something from the model.
    Engine(EngineEvent),
    /// The person made the stop gesture on the keyboard. (macOS only)
    #[cfg(target_os = "macos")]
    StopKey,
    /// The connection ended and a new session is being started.
    Reconnecting,
    /// The words of a piece of speech heard during a pause did not arrive in time.
    WordsOverdue(String),
    /// The assistant went to sleep (`--wake-word`): stop talking and acting. (macOS only)
    #[cfg(target_os = "macos")]
    Asleep,
}

/// State shared between the conductor and the worker.
pub struct Shared {
    /// Set when the person presses a key; cleared when a new batch begins.
    pub has_person_typed: AtomicBool,
    /// True while a command is being carried out.
    pub is_executing: AtomicBool,
    /// True while a screen check is waiting in the worker's queue.
    pub is_watch_queued: AtomicBool,
    /// True while the assistant is paused because of a sound: no new command may start.
    pub is_held: AtomicBool,
    /// True from the moment a reply is known to be coming until it starts.
    pub is_reply_expected: AtomicBool,
    /// True while the model is producing a reply. Kept for the cursor.
    pub is_replying: AtomicBool,
    /// True from the start of a sound in the microphone until it ends. Kept for the cursor.
    pub is_person_speaking: AtomicBool,
    /// True while a position is being looked up. Kept for the cursor.
    pub is_looking: AtomicBool,
    /// True while the assistant waits for its name (`--wake-word`): nothing from the
    /// microphone or the screen is sent.
    pub is_asleep: AtomicBool,
    pub inputs: UnboundedSender<EngineInput>,
    pub turn: AtomicU64,
    /// Set while the executor should stop what it is doing.
    pub cancel: Arc<AtomicBool>,
}

impl Shared {
    pub fn turn(&self) -> u64 {
        self.turn.load(Ordering::SeqCst)
    }

    pub fn send(&self, input: EngineInput) {
        // A closed channel means the session is over and the process is about to exit.
        let _ = self.inputs.send(input);
    }
}

/// Takes pictures of the primary display. Implemented per platform because the
/// capturer type differs (macOS ScreenCaptureKit vs Linux PipeWire/portal).
///
/// The capturer is created and used on the worker thread and never moved between
/// threads, so it need not be `Send` (macOS's is not).
pub trait Capture: 'static {
    /// Prepares capture scaled to at most `max_width` pixels wide.
    fn new(max_width: u32, is_hidden: HiddenApp) -> Result<Self, CaptureError>
    where
        Self: Sized;
    /// Takes one picture of the full display. Blocks until the platform returns it.
    fn capture(&self) -> Result<Frame, CaptureError>;
    /// Takes one picture of `region` (in picture pixels), enlarged to a full picture.
    fn capture_region(&self, region: Region) -> Result<Frame, CaptureError>;
}

/// Platform hooks needed by shared orchestration.
pub trait SessionHooks {
    /// Whether the process is shutting down.
    fn is_shutting_down() -> &'static AtomicBool;
    /// Exit after a fatal session failure (may show UI on macOS).
    fn exit_on_failure(reason: &str) -> !;
    /// Refuse risky actions when a protected app is frontmost (or unknown on Linux).
    fn refuse_protected_app() -> Result<(), String>;
    /// The frontmost app's name when it is one that holds secrets; its windows must
    /// never be captured.
    fn protected_frontmost_app() -> Option<String> {
        None
    }
    /// Frontmost app name for reporting, when available.
    fn frontmost_app_name() -> Option<String> {
        None
    }
    /// Ends the session if the main display changed since the session was set up.
    /// `geometry` is the session's expected display geometry; `executor` lets the
    /// platform lift held input before exiting.
    fn exit_if_display_changed<S: EventSink>(
        _geometry: &PictureGeometry,
        _executor: &Arc<Mutex<Executor<S>>>,
    ) {
    }
    /// Refuses a command that would touch a protected window visible behind/beside the
    /// frontmost app. No-op on platforms without per-window detection.
    fn refuse_protected_window<S: EventSink>(
        _executor: &mut Executor<S>,
        _command: &Command,
        _geometry: &PictureGeometry,
    ) -> Result<(), String> {
        Ok(())
    }
    /// Whether `refuse_protected_app` should be enforced for `command` before it runs.
    /// Platforms with a frontmost guard enforce it before risky commands; macOS exempts
    /// `open` because opening an app is the way out of a protected one.
    fn should_refuse_protected_app_before(_command: &Command) -> bool {
        false
    }
    /// Whether a protected app must be refused again after a lookup: one can come to the
    /// front while it runs. Platforms with a frontmost guard check; others do not.
    fn should_refuse_protected_app_after_lookup() -> bool {
        false
    }
    /// Refuses a command the platform cannot carry out safely, such as typing on Linux.
    /// Called before any command runs.
    fn refuse_unsupported(_command: &Command) -> Result<(), String> {
        Ok(())
    }
    /// Handles `open <app>`: macOS opens it; Linux refuses it.
    /// `turn`, `shared`, and `log` are passed so the platform can check staleness,
    /// person-typed, and add notes before opening.
    fn handle_open(
        _command: &Command,
        _turn: u64,
        _shared: &Arc<Shared>,
        _log: &mut CallLog,
    ) -> Result<(), String> {
        Err("opening apps is not available on this platform".to_owned())
    }
    /// Handles `window` / `inspect`: macOS arranges/inspects; Linux inspects the front
    /// window through AT-SPI and refuses window arranging.
    /// `turn`, `shared`, and `log` are passed so the platform can check staleness,
    /// person-typed, and add notes before arranging/inspecting.
    fn handle_window_inspect(
        _command: &Command,
        _geometry: &PictureGeometry,
        _turn: u64,
        _shared: &Arc<Shared>,
        _log: &mut CallLog,
    ) -> Result<(), String> {
        Err("opening apps, arranging windows and inspect are not available on this platform".to_owned())
    }
}

/// Keeps the cursor showing what the assistant is doing.
pub fn spawn_cursor_mood(overlay: OverlayHandle, shared: Arc<Shared>, playback: Option<Playback>) {
    std::thread::spawn(move || {
        let mut shown = Mood::default();
        loop {
            std::thread::sleep(MOOD_INTERVAL);
            let mood = Mood::from_signals(MoodSignals {
                is_person_heard: shared.is_person_speaking.load(Ordering::SeqCst)
                    || shared.is_held.load(Ordering::SeqCst),
                is_looking: shared.is_looking.load(Ordering::SeqCst),
                is_acting: shared.is_executing.load(Ordering::SeqCst),
                is_speaking: playback.as_ref().is_some_and(Playback::is_active),
                is_thinking: shared.is_replying.load(Ordering::SeqCst)
                    || shared.is_reply_expected.load(Ordering::SeqCst),
            });
            if mood != shown {
                shown = mood;
                overlay.set_cursor_mood(mood);
            }
        }
    });
}

/// Asks the worker at regular intervals to check whether the screen changed.
pub fn spawn_screen_watch(
    seconds: f64,
    shared: Arc<Shared>,
    is_ready: Arc<AtomicBool>,
    work: mpsc::Sender<Work>,
) {
    if seconds <= 0.0 {
        return;
    }
    let interval = Duration::from_secs_f64(seconds.clamp(1.0, 600.0));
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(interval);
            if !is_ready.load(Ordering::SeqCst) || shared.is_watch_queued.swap(true, Ordering::SeqCst) {
                continue;
            }
            if work.send(Work::Watch).is_err() {
                return;
            }
        }
    });
}

/// Where a command will leave the pointer, when that is known in advance.
pub fn cursor_target(command: &Command) -> Option<Point> {
    match command {
        Command::Move { target: MoveTarget::Absolute(point), .. } => Some(*point),
        Command::Click { at: Some(point), .. } => Some(*point),
        Command::Drag { path, .. } => path.last().copied(),
        _ => None,
    }
}

/// Lifts every held key and button.
pub fn release<S: EventSink>(executor: &Arc<Mutex<Executor<S>>>) {
    if let Err(error) = executor.lock().expect("the executor lock is poisoned").release_all() {
        tracing::error!(%error, "could not release held input");
    }
}

/// Locks the shared executor.
pub fn lock<S: EventSink>(executor: &Arc<Mutex<Executor<S>>>) -> MutexGuard<'_, Executor<S>> {
    executor.lock().expect("the executor lock is poisoned")
}

pub fn print_line(speaker: &str, text: &str) {
    // Text from the service goes to a terminal; control characters could drive it.
    let text: String = text.chars().filter(|character| !character.is_control()).collect();
    // A closed stdout only loses the transcript.
    let _ = writeln!(std::io::stdout().lock(), "{speaker}: {text}");
}

/// What `find` needs to ask a vision model where things are.
pub struct Locator {
    pub api_key: osd_engine::realtime::ApiKey,
    pub model: String,
    /// Kept for the whole session, so only the first lookup opens a connection.
    pub client: LocateClient,
    /// Set once the service has refused the model or the key, so it is not asked again.
    pub is_broken: AtomicBool,
    /// Requests refused in a row for a reason that may lie in the request itself.
    pub refusals: AtomicU32,
}

/// Sets a flag true for the life of the guard and clears it on drop.
pub struct ExecutingGuard<'a>(pub &'a AtomicBool);

impl<'a> ExecutingGuard<'a> {
    pub fn new(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for ExecutingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Runs the connection on its own thread. When a session ends by itself a new one
/// is started on the same channels; exits when the app closes or keeps failing.
#[allow(clippy::too_many_arguments)]
pub fn spawn_network<S>(
    config: RealtimeConfig,
    mut inputs: UnboundedReceiver<EngineInput>,
    should_renew: bool,
    executor: Arc<Mutex<Executor<S>>>,
    cancel: Arc<AtomicBool>,
    signals: mpsc::Sender<Signal>,
    is_shutting_down: &'static AtomicBool,
    exit_on_failure: fn(&str) -> !,
) where
    S: EventSink + Send + 'static,
{
    std::thread::spawn(move || {
        // `failure` is `None` for a session the app ended itself.
        let stop = |failure: Option<&str>| -> ! {
            // With no session behind them, running and queued commands must stop at once.
            is_shutting_down.store(true, Ordering::SeqCst);
            cancel.store(true, Ordering::SeqCst);
            release(&executor);
            match failure {
                Some(reason) => exit_on_failure(reason),
                None => std::process::exit(0),
            }
        };
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                let reason = batch::without_key(&error.to_string());
                session_log::record("error", &format!("session failed: {reason}"));
                tracing::error!(reason, "session failed");
                stop(Some(&reason));
            }
        };
        let mut has_worked = false;
        let mut failures = 0_u32;
        loop {
            let started = Instant::now();
            // Events go straight into the conductor's queue, so everything a session sent is
            // ahead of the notice that it ended.
            let event_signals = signals.clone();
            let mut on_event = move |event| event_signals.send(Signal::Engine(event)).is_ok();
            let result = runtime.block_on(osd_engine::realtime::run_session(
                config.clone(),
                &mut inputs,
                &mut on_event,
            ));
            let is_planned = matches!(result, Ok(SessionEnd::TimeLimit));
            let reason = match result {
                Ok(SessionEnd::InputsClosed) => {
                    session_log::record("end", "the app closed the session");
                    tracing::info!("session ended");
                    stop(None);
                }
                Ok(SessionEnd::TimeLimit) => "the session reached its time limit".to_owned(),
                Ok(SessionEnd::ServerClosed) => "the service closed the connection".to_owned(),
                // A service message can quote part of a refused key.
                Err(error) => batch::without_key(&error.to_string()),
            };
            if is_planned || started.elapsed() >= HEALTHY_CONNECTION {
                has_worked = true;
                failures = 0;
            } else {
                failures += 1;
            }
            // A session that never worked is a setup problem (a bad key, no network): retrying
            // would only delay the message.
            let delay = match (should_renew, is_planned, has_worked) {
                (false, _, _) | (true, false, false) => None,
                (true, true, _) => Some(Duration::ZERO),
                (true, false, true) => batch::reconnect_delay(failures),
            };
            let Some(delay) = delay else {
                session_log::record("error", &format!("session failed: {reason}"));
                tracing::error!(reason, "session failed");
                stop(Some(&reason));
            };
            session_log::record("reconnect", &reason);
            tracing::warn!(reason, "renewing the session");
            // The conductor only stops when the process exits.
            let _ = signals.send(Signal::Reconnecting);
            std::thread::sleep(delay);
            // What was queued for the old session means nothing to the new one.
            while inputs.try_recv().is_ok() {}
        }
    });
}

/// Reacts to the model's events.
pub struct Conductor<S: EventSink + Send + 'static> {
    shared: Arc<Shared>,
    work: mpsc::Sender<Work>,
    playback: Option<Playback>,
    executor: Arc<Mutex<Executor<S>>>,
    options: StartOptions,
    is_ready: Arc<AtomicBool>,
    /// The turn in which each open batch began.
    call_turns: HashMap<String, u64>,
    /// Decides whether a sound from the microphone stops the assistant.
    gate: gate::Gate,
    /// For timers that report back to this conductor.
    signals: mpsc::Sender<Signal>,
    /// What was said lately, to hand to a renewed session.
    transcript: batch::Transcript,
    /// True once the first session has been ready.
    has_started: bool,
    /// True while the model is producing a reply.
    is_reply_active: bool,
    /// True from an interruption until the interrupted reply has ended. Batches that begin
    /// in between belong to that reply and must not run.
    is_reply_interrupted: bool,
    /// Called when a fatal session error must end the process.
    exit_on_failure: fn(&str) -> !,
}

impl<S: EventSink + Send + 'static> Conductor<S> {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        shared: Arc<Shared>,
        work: mpsc::Sender<Work>,
        playback: Option<Playback>,
        executor: Arc<Mutex<Executor<S>>>,
        options: StartOptions,
        is_ready: Arc<AtomicBool>,
        signals: mpsc::Sender<Signal>,
        exit_on_failure: fn(&str) -> !,
    ) -> Self {
        Conductor {
            shared,
            work,
            playback,
            executor,
            options,
            is_ready,
            call_turns: HashMap::new(),
            gate: gate::Gate::default(),
            signals,
            transcript: batch::Transcript::default(),
            has_started: false,
            is_reply_active: false,
            is_reply_interrupted: false,
            exit_on_failure,
        }
    }

    /// The options this session was started with.
    #[cfg(target_os = "macos")]
    pub fn options(&self) -> &StartOptions {
        &self.options
    }

    /// The shared executor, for the menu bar's quit path.
    #[cfg(target_os = "macos")]
    pub fn executor(&self) -> Arc<Mutex<Executor<S>>> {
        Arc::clone(&self.executor)
    }

    /// The cancel flag, for the menu bar's quit path.
    #[cfg(target_os = "macos")]
    pub fn cancel(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.shared.cancel)
    }

    pub fn run(mut self, signals: mpsc::Receiver<Signal>) {
        let mut spoken = String::new();
        let mut had_call = false;
        for signal in signals {
            let event = match signal {
                Signal::Engine(event) => event,
                Signal::Reconnecting => {
                    // Nothing may be sent or carried out until the new session is ready.
                    self.is_ready.store(false, Ordering::SeqCst);
                    self.interrupt();
                    self.set_reply_active(false);
                    self.shared.is_person_speaking.store(false, Ordering::SeqCst);
                    self.is_reply_interrupted = false;
                    self.call_turns.clear();
                    spoken.clear();
                    had_call = false;
                    self.send_work(Work::Reset);
                    continue;
                }
                #[cfg(target_os = "macos")]
                Signal::Asleep => {
                    // Asleep, nothing goes on: what was being said or done stops, as when
                    // the person interrupts. No picture follows, because pictures are not
                    // taken while asleep.
                    self.interrupt();
                    self.set_reply_active(false);
                    // The sound in progress was cut off and cleared, so its end never comes.
                    self.shared.is_person_speaking.store(false, Ordering::SeqCst);
                    continue;
                }
                #[cfg(target_os = "macos")]
                Signal::StopKey => {
                    session_log::record("stop", "asked for by the keyboard or the menu bar");
                    tracing::info!("stopped by the person");
                    self.interrupt();
                    continue;
                }
                Signal::WordsOverdue(item_id) => {
                    let step = self.gate.on_timeout(&item_id);
                    self.follow(step);
                    continue;
                }
            };
            match event {
                EngineEvent::Ready => {
                    self.is_ready.store(true, Ordering::SeqCst);
                    tracing::info!("ready");
                    session_log::record("ready", "");
                    if std::mem::replace(&mut self.has_started, true) {
                        // A renewed session: give it the recent conversation, then the screen.
                        if let Some(context) = self.transcript.as_context() {
                            self.shared.send(EngineInput::Context(context));
                        }
                        self.send_work(Work::Picture);
                        continue;
                    }
                    self.send_work(Work::Picture);
                    if let Some(text) = self.options.say.clone() {
                        session_log::record("typed", &text);
                        self.transcript.push("User", &text);
                        self.shared.is_reply_expected.store(true, Ordering::SeqCst);
                        self.send_work(Work::Say(text));
                    }
                }
                EngineEvent::SpeechStarted => {
                    self.shared.is_person_speaking.store(true, Ordering::SeqCst);
                    let step = self.gate.on_speech_started(self.is_busy());
                    self.follow(step);
                }
                EngineEvent::SpeechStopped { item_id } => {
                    self.shared.is_person_speaking.store(false, Ordering::SeqCst);
                    let step = self.gate.on_speech_stopped(&item_id);
                    self.follow(step);
                }
                // Audio still arriving from a reply the person interrupted is not played.
                EngineEvent::Audio(_) if self.is_reply_interrupted => {}
                EngineEvent::Audio(samples) => {
                    if let Some(playback) = &self.playback {
                        playback.push(&samples);
                    }
                }
                EngineEvent::AssistantText(text) => spoken.push_str(&text),
                EngineEvent::UserText { item_id, text } => {
                    session_log::record("you", text.trim());
                    let step = self.gate.on_transcript(&item_id, &text);
                    // Noise that was heard as a word is not part of the conversation.
                    let is_noise =
                        matches!(step, gate::Step::Resume { discard: Some(_), .. } | gate::Step::Discard(_));
                    if !is_noise {
                        self.transcript.push("User", &text);
                        print_line("You", text.trim());
                    }
                    self.follow(step);
                }
                EngineEvent::CommandLine { call_id, line } => {
                    had_call = true;
                    let turn = self.turn_of(&call_id);
                    self.send_work(Work::Line { call_id, line, turn });
                }
                EngineEvent::CallFinished { call_id, is_complete } => {
                    had_call = true;
                    let turn = self.turn_of(&call_id);
                    self.call_turns.remove(&call_id);
                    // The batch's result asks for the next reply.
                    self.shared.is_reply_expected.store(true, Ordering::SeqCst);
                    self.send_work(Work::Finish { call_id, turn, is_complete });
                }
                EngineEvent::ResponseStarted { is_cancelled } => {
                    self.set_reply_active(true);
                    // A reply cancelled as it starts is not the one being waited for.
                    if !is_cancelled {
                        self.shared.is_reply_expected.store(false, Ordering::SeqCst);
                    }
                    // A reply requested before the interruption is cancelled as it starts;
                    // anything it still sends belongs to the turn before.
                    self.is_reply_interrupted |= is_cancelled;
                }
                EngineEvent::CallAborted { call_id } => {
                    self.call_turns.remove(&call_id);
                    self.send_work(Work::Abort { call_id });
                }
                EngineEvent::ResponseDone { status, is_followup_requested } => {
                    self.set_reply_active(false);
                    self.is_reply_interrupted = false;
                    if !spoken.trim().is_empty() {
                        session_log::record("assistant", spoken.trim());
                        self.transcript.push("Assistant", &spoken);
                        print_line("OpenEye", spoken.trim());
                    }
                    if status != "completed" {
                        session_log::record("reply", &format!("ended as {status}"));
                    }
                    spoken.clear();
                    tracing::debug!(status, "reply ended");
                    // A reply without commands means the model is done and waiting for the person.
                    let is_idle = !had_call && !is_followup_requested && status == "completed";
                    if self.options.exit_when_idle && is_idle {
                        self.exit_after_playback();
                    }
                    had_call = false;
                }
                EngineEvent::Error(message) if !self.is_ready.load(Ordering::SeqCst) => {
                    let message = batch::without_key(&message);
                    session_log::record("error", &format!("the service rejected the session: {message}"));
                    tracing::error!(message, "the service rejected the session");
                    (self.exit_on_failure)(&format!("the service rejected the session: {message}"));
                }
                EngineEvent::Error(message) => {
                    // The error may be a refused reply, which then never starts.
                    self.shared.is_reply_expected.store(false, Ordering::SeqCst);
                    session_log::record("error", &message);
                    tracing::warn!(message, "the service reported an error");
                    // With nothing running, no reply will end and trigger the exit below.
                    if self.options.exit_when_idle && !self.is_reply_active {
                        std::process::exit(1);
                    }
                }
            }
        }
    }

    /// Records whether the model is producing a reply, here and for the cursor.
    fn set_reply_active(&mut self, is_active: bool) {
        self.is_reply_active = is_active;
        self.shared.is_replying.store(is_active, Ordering::SeqCst);
    }

    /// The turn a batch belongs to: the turn in which its first line arrived. A batch that
    /// begins while an interrupted reply is still winding down belongs to the turn before.
    fn turn_of(&mut self, call_id: &str) -> u64 {
        let current = self.shared.turn();
        let turn = if self.is_reply_interrupted { current.wrapping_sub(1) } else { current };
        *self.call_turns.entry(call_id.to_owned()).or_insert(turn)
    }

    /// True while the assistant is talking or acting, or is about to.
    fn is_busy(&self) -> bool {
        self.is_reply_active
            || !self.call_turns.is_empty()
            || self.shared.is_executing.load(Ordering::SeqCst)
            || self.shared.is_reply_expected.load(Ordering::SeqCst)
            || self.playback.as_ref().is_some_and(Playback::is_active)
    }

    /// Carries out what the gate decided about a sound from the microphone.
    fn follow(&mut self, step: gate::Step) {
        match step {
            gate::Step::Nothing => {}
            gate::Step::Look => self.send_work(Work::Picture),
            gate::Step::Pause => {
                session_log::record("pause", "a sound was heard; waiting to learn if it is speech");
                self.set_held(true);
            }
            gate::Step::Wait(item_id) => {
                let signals = self.signals.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(WORDS_TIMEOUT);
                    // The conductor only stops when the process exits.
                    let _ = signals.send(Signal::WordsOverdue(item_id));
                });
            }
            gate::Step::Reply => self.ask_for_reply(),
            gate::Step::Interrupt { should_reply } => {
                self.interrupt();
                if should_reply {
                    self.ask_for_reply();
                }
            }
            gate::Step::Discard(item_id) => self.shared.send(EngineInput::Discard(item_id)),
            gate::Step::Resume { discard, should_reply } => {
                session_log::record("resume", "it was not a request; carrying on");
                if let Some(item_id) = discard {
                    self.shared.send(EngineInput::Discard(item_id));
                }
                self.set_held(false);
                if should_reply {
                    // Asked for once the assistant has finished what it was saying.
                    self.shared.send(EngineInput::Reply);
                }
            }
        }
    }

    /// Asks the model to answer the person. The request goes through the worker so that it
    /// follows the picture taken when they spoke; the model must see the screen as it is.
    fn ask_for_reply(&self) {
        self.shared.is_reply_expected.store(true, Ordering::SeqCst);
        self.send_work(Work::Reply);
    }

    /// Pauses or resumes the assistant's voice and its next commands, losing neither.
    fn set_held(&self, is_held: bool) {
        self.shared.is_held.store(is_held, Ordering::SeqCst);
        if let Some(playback) = &self.playback {
            playback.set_paused(is_held);
        }
    }

    /// The person started speaking: stop talking, stop acting, let go of everything.
    fn interrupt(&mut self) {
        self.gate.reset();
        self.shared.is_held.store(false, Ordering::SeqCst);
        self.shared.is_reply_expected.store(false, Ordering::SeqCst);
        // Only a reply that is running can be interrupted. When the model is idle, the reply
        // that follows this speech belongs to the new turn and must run.
        self.is_reply_interrupted = self.is_reply_active;
        session_log::record("interrupt", if self.is_reply_active { "during a reply" } else { "while idle" });
        self.shared.turn.fetch_add(1, Ordering::SeqCst);
        self.shared.cancel.store(true, Ordering::SeqCst);
        if let Some(playback) = &self.playback {
            playback.clear();
        }
        // Drops a reply that is owed or on its way, so the model does not talk over the person.
        self.shared.send(EngineInput::Cancel);
        // The cancel flag makes a running command return at once, which frees the lock.
        release(&self.executor);
        // The model should see the screen as it is when the person speaks.
        self.send_work(Work::Picture);
    }

    /// Waits for the spoken answer to finish playing, lingers, and exits.
    fn exit_after_playback(&self) -> ! {
        // Nothing after this point can end a pause, so the rest of the answer is played now.
        self.set_held(false);
        let deadline = Instant::now() + MAX_PLAYBACK_WAIT;
        while self.playback.as_ref().is_some_and(Playback::is_active) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        std::thread::sleep(Duration::from_secs_f64(self.options.linger.min(600.0)));
        std::process::exit(0);
    }

    fn send_work(&self, work: Work) {
        // The worker only stops when the process exits.
        let _ = self.work.send(work);
    }
}

/// Executes commands and takes pictures, one thing at a time.
pub struct Worker<C: Capture, S: EventSink + Send + 'static, H: SessionHooks> {
    locator: Option<Locator>,
    geometry: PictureGeometry,
    executor: Arc<Mutex<Executor<S>>>,
    overlay: OverlayHandle,
    shared: Arc<Shared>,
    picture_width: u32,
    // Function pointers, so the worker stays `Send` even when the capturer is not.
    _marker: PhantomData<fn() -> (C, H)>,
}

impl<C: Capture, S: EventSink + Send + 'static, H: SessionHooks> Worker<C, S, H> {
    pub(crate) fn new(
        locator: Option<Locator>,
        geometry: PictureGeometry,
        executor: Arc<Mutex<Executor<S>>>,
        overlay: OverlayHandle,
        shared: Arc<Shared>,
        picture_width: u32,
    ) -> Self {
        Worker { locator, geometry, executor, overlay, shared, picture_width, _marker: PhantomData }
    }

    pub fn run(self, queue: mpsc::Receiver<Work>) {
        let mut capturer: Option<C> = None;
        let mut detector = ChangeDetector::default();
        let mut pace = batch::WatchPace::default();
        let mut calls: HashMap<String, CallLog> = HashMap::new();
        for work in queue {
            match work {
                // Asleep, the screen stays as it is.
                Work::Picture | Work::Watch if self.shared.is_asleep.load(Ordering::SeqCst) => {
                    self.shared.is_watch_queued.store(false, Ordering::SeqCst);
                }
                Work::Picture => {
                    if let Some(frame) = self.capture(&mut capturer) {
                        detector.remember(&frame);
                        self.shared.send(EngineInput::Picture(frame.jpeg));
                    }
                }
                Work::Watch => {
                    self.shared.is_watch_queued.store(false, Ordering::SeqCst);
                    // While a batch is open its own result brings the next picture.
                    if !calls.is_empty() || !pace.may_send() {
                        continue;
                    }
                    let changed = self.capture(&mut capturer).filter(|frame| detector.is_new(frame));
                    pace.record(changed.is_some());
                    if let Some(frame) = changed {
                        detector.remember(&frame);
                        session_log::record("picture", "the screen changed");
                        self.shared.send(EngineInput::Picture(frame.jpeg));
                    }
                }
                Work::Say(text) => self.shared.send(EngineInput::Text(text)),
                Work::Reply => self.shared.send(EngineInput::Reply),
                Work::Line { call_id, line, turn } => {
                    if !calls.contains_key(&call_id) {
                        // Keys pressed before this batch began say nothing about it.
                        self.shared.has_person_typed.store(false, Ordering::SeqCst);
                    }
                    let log = calls.entry(call_id).or_default();
                    self.wait_while_held(turn);
                    if self.is_stale(turn) {
                        log.fail(batch::INTERRUPTED);
                    } else {
                        self.run_line(&line, turn, log, &mut capturer);
                    }
                }
                Work::Reset => {
                    calls.clear();
                    release(&self.executor);
                }
                Work::Abort { call_id } => {
                    calls.remove(&call_id);
                    release(&self.executor);
                }
                Work::Finish { call_id, turn, is_complete } => {
                    let mut log = calls.remove(&call_id).unwrap_or_default();
                    if !is_complete {
                        log.fail(batch::CUT_OFF);
                    }
                    self.finish(call_id, turn, log, &mut capturer, &mut detector);
                }
            }
        }
    }

    /// Reports a finished batch to the model, with a picture taken after the screen settles.
    pub fn finish(
        &self,
        call_id: String,
        turn: u64,
        mut log: CallLog,
        capturer: &mut Option<C>,
        detector: &mut ChangeDetector,
    ) {
        release(&self.executor);
        let waited = Instant::now();
        let mut picture = self.settled_picture(turn, capturer);
        let waited = waited.elapsed();
        // The person may have started speaking during the settle or the capture. Their words
        // decide what happens next, so the model must not start replying over them.
        let is_stale = self.is_stale(turn);
        if is_stale {
            log.fail(batch::INTERRUPTED);
            picture = None;
        }
        // A click that changes nothing on screen has usually missed; the model is told, since
        // it otherwise goes on as if the click had worked.
        let is_unchanged = picture.as_ref().is_some_and(|frame| detector.shows_the_same(frame));
        if is_unchanged && log.has_clicked_cleanly() {
            log.set_screen_unchanged();
            session_log::record("click", "the screen looks the same as before it");
        }
        let zoom = picture.as_ref().and(log.zoom()).and_then(|point| {
            let region =
                osd_capture::zoom_region(point.x, point.y, self.geometry.width, self.geometry.height);
            let frame = self.capture_zoom(capturer, region)?;
            log.set_zoom_note(batch::zoom_note(region));
            Some(frame.jpeg)
        });
        let pointer = lock(&self.executor).pointer_in_picture().ok();
        let frontmost = H::frontmost_app_name();
        session_log::record("front app", frontmost.as_deref().unwrap_or("unknown"));
        session_log::record(
            "result",
            &format!(
                "{} picture {}",
                log.summary(),
                match picture {
                    Some(_) => format!("sent after {:.2} s", waited.as_secs_f64()),
                    None => "not sent".to_owned(),
                }
            ),
        );
        self.shared.send(EngineInput::CallResult {
            call_id,
            report: log.report(pointer, picture.is_some(), frontmost.as_deref()),
            picture: picture.map(|frame| {
                detector.remember(&frame);
                frame.jpeg
            }),
            zoom,
            should_reply: !is_stale,
        });
    }

    /// Waits while the assistant is paused because of a sound. The pause ends when the sound
    /// turns out to be noise, or when the person's words make this batch stale. Returns how
    /// long it waited.
    pub fn wait_while_held(&self, turn: u64) -> Duration {
        let started = Instant::now();
        while self.shared.is_held.load(Ordering::SeqCst)
            // A key or button held down must not stay down for the length of a pause: the
            // batch goes on until it has let go.
            && !lock(&self.executor).is_holding()
            && !self.is_stale(turn)
            && !H::is_shutting_down().load(Ordering::SeqCst)
        {
            std::thread::sleep(Duration::from_millis(20));
        }
        started.elapsed()
    }

    /// Takes a fresh picture and asks the vision model where the described things are: one
    /// entry per target, `None` for one that is not visible. Runs after the protected-app
    /// check, so such a window is never sent.
    pub fn locate(
        &self,
        targets: &[String],
        turn: u64,
        capturer: &mut Option<C>,
    ) -> Result<Vec<Option<(u32, u32)>>, String> {
        const UNAVAILABLE: &str = "finding things by description is not available in this session; do not use `find`, `click on`, `move on` or `drag on` again. Take positions from `inspect` boxes instead, and use `zoom` for small targets";
        let locator = self.locator.as_ref().ok_or(UNAVAILABLE)?;
        if locator.is_broken.load(Ordering::SeqCst) {
            return Err(UNAVAILABLE.to_owned());
        }
        if targets.is_empty() || targets.len() > MAX_TARGETS {
            return Err(format!("name 1 to {} things, separated by `;`", MAX_TARGETS));
        }
        let frame = self.capture(capturer).ok_or("could not take a picture")?;
        // Taking the picture takes a moment; a person who spoke meanwhile does not want it sent.
        if self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst) {
            return Err(batch::INTERRUPTED.to_owned());
        }
        let _looking = ExecutingGuard::new(&self.shared.is_looking);
        // The request runs on its own thread so that an interruption is noticed at once
        // instead of after the service answers.
        let (sender, receiver) = mpsc::channel();
        let (client, api_key) = (locator.client.clone(), locator.api_key.clone());
        let (model, wanted) = (locator.model.clone(), targets.to_vec());
        std::thread::spawn(move || {
            let result = client.locate(&api_key, &model, &frame.jpeg, frame.width, frame.height, &wanted);
            // The receiver is gone when the lookup was abandoned.
            let _ = sender.send(result);
        });
        let positions = loop {
            if self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst) {
                return Err(batch::INTERRUPTED.to_owned());
            }
            match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => break result,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("the lookup stopped unexpectedly".to_owned());
                }
            }
        };
        match positions {
            Ok(positions) => {
                locator.refusals.store(0, Ordering::SeqCst);
                Ok(positions)
            }
            // One refused request can be about that picture alone; several in a row are not.
            Err(error)
                if error.is_permanent()
                    || (error.is_refusal()
                        && locator.refusals.fetch_add(1, Ordering::SeqCst) + 1 >= MAX_REFUSALS) =>
            {
                locator.is_broken.store(true, Ordering::SeqCst);
                let reason = match &error {
                    osd_engine::locate::LocateError::Refused(_, reason) => reason.as_str(),
                    _ => "",
                };
                tracing::error!(%error, reason, "lookups are turned off for this session; check --locator-model");
                Err(UNAVAILABLE.to_owned())
            }
            Err(error) => {
                // Refusals count only in a row: any other outcome breaks the run.
                if !error.is_refusal() {
                    locator.refusals.store(0, Ordering::SeqCst);
                }
                Err(error.to_string())
            }
        }
    }

    /// Turns a pointer command aimed by description into one with coordinates, so the model
    /// can aim and act in the same call instead of spending a call on the lookup. Fails,
    /// which stops the batch, when a target is not visible: nothing is ever clicked on a guess.
    pub fn aim(
        &self,
        action: AimedAction,
        targets: &[String],
        turn: u64,
        log: &mut CallLog,
        capturer: &mut Option<C>,
    ) -> Result<Command, String> {
        if self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst) {
            return Err(batch::INTERRUPTED.to_owned());
        }
        // A lookup takes a second or two; nothing may stay held down for that long.
        if lock(&self.executor).is_holding() {
            return Err("release what is held before aiming at a description".to_owned());
        }
        if !log.is_untouched() {
            // Earlier lines of this call may have changed the screen; look once it is still.
            std::thread::sleep(SETTLE);
        }
        let started = Instant::now();
        let pointer_before = lock(&self.executor).pointer_in_picture().map_err(|error| error.to_string())?;
        let positions = self.locate(targets, turn, capturer)?;
        // A sound during the lookup pauses the assistant like it does between lines.
        let paused_for = self.wait_while_held(turn);
        if self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst) {
            return Err(batch::INTERRUPTED.to_owned());
        }
        // A pause can last long enough for a dialog to come up where the target was. A blip of
        // noise cannot, and must not cost a paid lookup.
        if paused_for > batch::MAX_AIM_PAUSE {
            return Err(batch::PAUSED_WHILE_AIMING.to_owned());
        }
        // The lookup, and a pause, took a moment. The positions belong to the picture the
        // lookup was given, so they are dropped when the person has since moved the mouse or
        // a protected app came up.
        let pointer_after = lock(&self.executor).pointer_in_picture().map_err(|error| error.to_string())?;
        if batch::has_pointer_drifted(Some(pointer_before), pointer_after) {
            return Err(batch::MOUSE_MOVED.to_owned());
        }
        // A protected app can come to the front during the lookup.
        if H::should_refuse_protected_app_after_lookup() {
            H::refuse_protected_app()?;
        }
        let found = batch::aimed_points(targets, &positions)?;
        let note = osd_engine::locate::describe(targets, &positions);
        // The log keeps counts only: descriptions name what is on the screen.
        session_log::record(
            "found",
            &format!(
                "{} of {} ({:.1} s)",
                positions.iter().flatten().count(),
                targets.len(),
                started.elapsed().as_secs_f64()
            ),
        );
        // The positions go back to the model too, so it can reuse them without a lookup.
        log.add_note(&note);
        action.at(&found).ok_or_else(|| "the wrong number of things was described".to_owned())
    }

    /// Takes a picture of `region` (in picture pixels), enlarged to a full picture.
    pub fn capture_zoom(&self, capturer: &Option<C>, region: Region) -> Option<Frame> {
        if self.shared.is_asleep.load(Ordering::SeqCst) || H::protected_frontmost_app().is_some() {
            return None;
        }
        match capturer.as_ref()?.capture_region(region) {
            Ok(frame) => Some(frame),
            Err(error) => {
                tracing::error!(%error, "could not take an enlarged picture");
                None
            }
        }
    }

    /// Takes a picture, unless an app that holds secrets is frontmost: its window must never
    /// be sent to the model. The capturer is created on first use and again after a failure.
    /// A picture of the screen once it has stopped changing after a batch, or `None` when the
    /// turn was overtaken or no picture can be taken. Waiting for the screen, and not for a
    /// fixed time, gives a quick answer on a quiet screen and a finished picture after a
    /// transition.
    pub fn settled_picture(&self, turn: u64, capturer: &mut Option<C>) -> Option<Frame> {
        let started = Instant::now();
        let mut settler = Settler::new(SettleRule::default());
        let mut latest: Option<Frame> = None;
        loop {
            if self.is_stale(turn) {
                return None;
            }
            let Some(frame) = self.capture(capturer) else {
                // One failed look must not cost the picture: an earlier one is better than none.
                return latest;
            };
            if settler.observe(started.elapsed(), &frame.thumbnail) {
                return Some(frame);
            }
            latest = Some(frame);
            std::thread::sleep(SETTLE_POLL);
        }
    }

    /// Takes a fresh picture.
    pub fn capture(&self, capturer: &mut Option<C>) -> Option<Frame> {
        if self.shared.is_asleep.load(Ordering::SeqCst) {
            tracing::info!("no picture taken while asleep");
            return None;
        }
        if let Some(app) = H::protected_frontmost_app() {
            tracing::info!(app, "no picture taken while a protected app is frontmost");
            return None;
        }
        H::exit_if_display_changed(&self.geometry, &self.executor);
        if capturer.is_none() {
            match C::new(self.picture_width, batch::is_hidden_from_pictures) {
                Ok(created) => *capturer = Some(created),
                Err(error) => tracing::error!(%error, "screen capture is unavailable"),
            }
        }
        match capturer.as_ref()?.capture() {
            Ok(frame) => Some(frame),
            Err(error) => {
                tracing::error!(%error, "could not take a picture");
                // Start afresh next time, in case the capturer itself went bad.
                *capturer = None;
                None
            }
        }
    }

    /// Presses a row of keys one press at a time, with everything that happens between two
    /// lines of a call happening between two presses as well: a sound pauses the row, and a
    /// protected app coming to the front, the person typing or speaking ends it. A row can
    /// last seconds, far too long to run unchecked.
    pub fn press_row(
        &self,
        chords: &[KeyChord],
        times: u32,
        turn: u64,
        log: &mut CallLog,
    ) -> Result<(), String> {
        let mut is_first = true;
        for _ in 0..times {
            for chord in chords {
                if !std::mem::take(&mut is_first) {
                    self.wait_while_held(turn);
                    H::refuse_protected_app()?;
                }
                self.act(&Command::Press(*chord), turn, log, KEY_GAP)?;
            }
        }
        Ok(())
    }

    /// Carries out one input command, then waits `linger` so the app can take it in. Checked
    /// first: that the turn still stands, that the person has not typed, and that the pointer
    /// is where the last command left it.
    pub fn act(
        &self,
        command: &Command,
        turn: u64,
        log: &mut CallLog,
        linger: Duration,
    ) -> Result<(), String> {
        let mut executor = lock(&self.executor);
        let _executing = ExecutingGuard::new(&self.shared.is_executing);
        // An interruption from an earlier turn is over once work from the current turn starts.
        // Checking again after clearing closes the gap in which a new interruption, or the
        // process shutting down, could set the flag just before it is cleared here.
        self.shared.cancel.store(false, Ordering::SeqCst);
        if self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst) {
            self.shared.cancel.store(true, Ordering::SeqCst);
            return Err(batch::INTERRUPTED.to_owned());
        }
        if self.shared.has_person_typed.load(Ordering::SeqCst) {
            return Err(batch::PERSON_TYPED.to_owned());
        }
        let before = executor.pointer_in_picture().map_err(|error| error.to_string())?;
        if batch::has_pointer_drifted(log.expected_pointer(), before) {
            return Err(batch::MOUSE_MOVED.to_owned());
        }
        // The frontmost app was checked already; this covers a protected window that is
        // visible behind or beside it.
        H::refuse_protected_window::<S>(&mut executor, command, &self.geometry)
            .map_err(|error| error.to_string())?;
        if let Some(target) = cursor_target(command) {
            self.overlay.set_cursor(target);
        }
        let explain = |error: InputError| {
            // A key press cancels the running command; say why, not just that it was cancelled.
            if self.shared.has_person_typed.load(Ordering::SeqCst) {
                batch::PERSON_TYPED.to_owned()
            } else {
                error.to_string()
            }
        };
        executor.execute(command).map_err(explain)?;
        if !linger.is_zero() {
            // The executor's own pause, so that an interruption cuts it short.
            let milliseconds = u64::try_from(linger.as_millis()).unwrap_or(u64::MAX);
            executor.execute(&Command::Sleep { milliseconds }).map_err(explain)?;
        }
        let after = executor.pointer_in_picture().map_err(|error| error.to_string())?;
        self.overlay.set_cursor(after);
        if matches!(command, Command::Click { .. } | Command::Drag { .. }) {
            self.overlay.click_cursor();
        }
        if matches!(command, Command::Click { .. }) {
            log.record_click(after);
        }
        log.set_expected_pointer(after);
        Ok(())
    }

    /// Carries out a single parsed command: opens/arranges/inspects (platform-specific),
    /// aims at descriptions, presses keys, or executes input.
    pub fn execute(
        &self,
        command: &Command,
        turn: u64,
        log: &mut CallLog,
        capturer: &mut Option<C>,
    ) -> Result<(), String> {
        if command.is_annotation() {
            self.overlay.apply(command.clone());
            return Ok(());
        }
        if matches!(command, Command::Stop) {
            return Err("stopped as requested".to_owned());
        }
        if let Command::Zoom(point) = command {
            log.request_zoom(*point);
            return Ok(());
        }
        H::refuse_unsupported(command)?;
        if let Command::Open(_) = command {
            H::handle_open(command, turn, &self.shared, log)?;
            return Ok(());
        }
        // macOS refuses a protected app frontmost for everything after `open`, `open`
        // itself being the way out of one. Linux has no protected-app detection here.
        if H::should_refuse_protected_app_before(command) {
            H::refuse_protected_app()?;
        }
        if matches!(command, Command::Window(_) | Command::Inspect) {
            H::handle_window_inspect(command, &self.geometry, turn, &self.shared, log)?;
            return Ok(());
        }
        if let Command::Find(text) = command {
            if self.is_stale(turn) || H::is_shutting_down().load(Ordering::SeqCst) {
                return Err(batch::INTERRUPTED.to_owned());
            }
            // Alone in its call: nothing is held down or still moving while the lookup runs,
            // its result always fits, and a stray line of typed text that happens to start
            // with "find" is not sent anywhere.
            if !log.is_untouched() {
                return Err("find must be the only line of a call".to_owned());
            }
            let targets = osd_engine::locate::targets(text);
            let positions = self.locate(&targets, turn, capturer)?;
            log.add_note(&osd_engine::locate::describe(&targets, &positions));
            log.mark_found();
            return Ok(());
        }
        let aimed;
        let command = match command {
            Command::Aimed { action, targets } => {
                aimed = self.aim(*action, targets, turn, log, capturer)?;
                &aimed
            }
            other => other,
        };
        if let Command::Keys { chords, times } = command {
            return self.press_row(chords, *times, turn, log);
        }
        self.act(command, turn, log, Duration::ZERO)
    }

    /// Parses a line and dispatches it to `execute`, recording success or failure.
    pub fn run_line(&self, line: &str, turn: u64, log: &mut CallLog, capturer: &mut Option<C>) {
        if log.has_failed() {
            return;
        }
        let parsed = parse_line(line);
        // After a find only lines that act on nothing may follow: drawing around what was found
        // is what find is for, but an input line would act on a guess.
        let is_safe_after_find = matches!(&parsed,
            Ok(command) if command.is_annotation() || matches!(command, Command::Zoom(_) | Command::Stop));
        if log.has_found() && !is_safe_after_find {
            session_log::record("command", &batch::loggable(line));
            session_log::record("failed", batch::AFTER_FIND);
            return log.fail(batch::AFTER_FIND);
        }
        // A line that describes something right after typed text is most likely the rest of
        // that text, broken over two lines: it is private, and must not be logged, sent to
        // the lookup model or acted on.
        let is_stray_text =
            log.follows_text() && matches!(parsed, Ok(Command::Aimed { .. } | Command::Find(_)));
        log.set_follows_text(matches!(parsed, Ok(Command::Text(_))));
        let shown = if is_stray_text { batch::hidden(line) } else { batch::loggable(line) };
        tracing::info!(command = %shown, "command");
        session_log::record("command", &shown);
        if is_stray_text {
            release(&self.executor);
            session_log::record("failed", batch::AIMED_AFTER_TEXT);
            return log.fail(batch::AIMED_AFTER_TEXT);
        }
        let command = match parsed {
            Ok(command) => command,
            Err(error) => {
                release(&self.executor);
                session_log::record("failed", &batch::loggable_error(&error));
                return log.fail(&format!("`{line}`: {error}"));
            }
        };
        if let Err(reason) = self.execute(&command, turn, log, capturer) {
            release(&self.executor);
            // A reason can quote a description, which names what is on the screen.
            session_log::record("failed", &batch::without_quotes(&reason));
            log.fail(&format!("`{line}`: {reason}"));
        } else {
            log.record_success();
        }
    }

    fn is_stale(&self, turn: u64) -> bool {
        turn != self.shared.turn()
    }
}
