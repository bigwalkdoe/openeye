//! Shared session orchestration for macOS (`live`) and Linux (`live_linux`).
//!
//! Contains the platform-agnostic conductor/worker/spawn logic. Platform entry
//! points own sink creation, permission checks, audio setup, and the run loop
//! bootstrap, then hand off to these shared pieces.

use crate::batch;
use crate::session_log;
use osd_command::{Command, MoveTarget, Point};
use osd_engine::locate::LocateClient;
use osd_engine::realtime::RealtimeConfig;
use osd_engine::{EngineEvent, EngineInput};
use osd_input::{EventSink, Executor};
use osd_overlay::cursor::Signals as MoodSignals;
use osd_overlay::{Mood, OverlayHandle};
use std::io::Write;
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

/// Keeps the cursor showing what the assistant is doing.
pub fn spawn_cursor_mood(overlay: OverlayHandle, shared: Arc<Shared>, playback: Option<osd_audio::Playback>) {
    std::thread::spawn(move || {
        let mut shown = Mood::default();
        loop {
            std::thread::sleep(MOOD_INTERVAL);
            let mood = Mood::from_signals(MoodSignals {
                is_person_heard: shared.is_person_speaking.load(Ordering::SeqCst)
                    || shared.is_held.load(Ordering::SeqCst),
                is_looking: shared.is_looking.load(Ordering::SeqCst),
                is_acting: shared.is_executing.load(Ordering::SeqCst),
                is_speaking: playback.as_ref().is_some_and(osd_audio::Playback::is_active),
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
            let is_planned = matches!(result, Ok(osd_engine::realtime::SessionEnd::TimeLimit));
            let reason = match result {
                Ok(osd_engine::realtime::SessionEnd::InputsClosed) => {
                    session_log::record("end", "the app closed the session");
                    tracing::info!("session ended");
                    stop(None);
                }
                Ok(osd_engine::realtime::SessionEnd::TimeLimit) => {
                    "the session reached its time limit".to_owned()
                }
                Ok(osd_engine::realtime::SessionEnd::ServerClosed) => {
                    "the service closed the connection".to_owned()
                }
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
