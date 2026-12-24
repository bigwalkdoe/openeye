//! OpenEye: voice-first computer control for Linux.

mod batch;
mod gate;
mod key_store;
mod kwin_frontmost;
mod linux;
mod live_linux;
mod live_shared;
mod session_log;

use clap::{Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "openeye", version, about)]
struct Cli {
    /// With no subcommand the app sets up what is missing and starts a session.
    #[command(subcommand)]
    command: Option<CliCommand>,
    /// Set by `scripts/oe`: the directory relative paths in the arguments are resolved against.
    #[arg(long, global = true, hide = true)]
    working_dir: Option<std::path::PathBuf>,
    /// Set by `scripts/oe`: a token that lets the script find this exact process again.
    #[arg(long, global = true, hide = true)]
    launch_id: Option<String>,
}

/// `path` as given when it is absolute, otherwise inside `base`.
fn resolve(base: Option<&std::path::Path>, path: &std::path::Path) -> std::path::PathBuf {
    match base {
        Some(base) if path.is_relative() => base.join(path),
        _ => path.to_path_buf(),
    }
}

/// Parses a number of seconds: finite and not negative.
fn parse_seconds(text: &str) -> Result<f64, String> {
    match text.parse::<f64>() {
        Ok(seconds) if seconds.is_finite() && seconds >= 0.0 => Ok(seconds),
        _ => Err("expected a number of seconds, zero or more".to_owned()),
    }
}

#[derive(Debug, Subcommand)]
enum CliCommand {
    /// Report which backends are available.
    Doctor,
    /// Print the frontmost app's interface as a text outline.
    Inspect,
    /// Take one picture of the screen and write it as a JPEG.
    Capture {
        /// Where to write the picture.
        path: std::path::PathBuf,
        /// Largest picture width in pixels.
        #[arg(long, default_value_t = 1280)]
        max_width: u32,
    },
    /// Start a live voice session with the model.
    Start(StartOptions),
    /// Print the record of the latest live session.
    Logs {
        /// Print the file's path instead of its contents.
        #[arg(long)]
        path: bool,
        /// List every kept session file, newest first.
        #[arg(long)]
        list: bool,
    },
    /// Read commands from standard input, one per line, and carry them out.
    Run(RunOptions),
}

/// The keychain item `start` reads when none is named.
const DEFAULT_KEYCHAIN_SERVICE: &str = "openeye.openai";
/// The account of that item.
const DEFAULT_KEYCHAIN_ACCOUNT: &str = "default";

/// Options for the `start` subcommand.
#[derive(Debug, clap::Args)]
struct StartOptions {
    /// The realtime model to talk to.
    #[arg(long, default_value = "gpt-realtime-2.1")]
    model: String,
    /// The voice the model speaks with.
    #[arg(long, default_value = "marin")]
    voice: String,
    /// Largest width in pixels of the pictures sent to the model.
    #[arg(long, default_value_t = 1280)]
    picture_width: u32,
    /// Secret Service item that holds the OpenAI API key, used when OPENAI_API_KEY is not set.
    #[arg(long, default_value = DEFAULT_KEYCHAIN_SERVICE)]
    keychain_service: String,
    /// Secret Service account that holds the OpenAI API key.
    #[arg(long, default_value = DEFAULT_KEYCHAIN_ACCOUNT)]
    keychain_account: String,
    /// Send this text as the first request instead of waiting for speech.
    #[arg(long)]
    say: Option<String>,
    /// Do not open the microphone or the speaker.
    #[arg(long)]
    no_audio: bool,
    /// Seconds between checks for a changed screen while nothing is running. 0 turns this off.
    #[arg(long, default_value_t = 3.0, value_parser = parse_seconds)]
    watch_seconds: f64,
    /// Minutes after which the session is renewed.
    #[arg(long, default_value_t = 55.0, value_parser = parse_seconds)]
    session_minutes: f64,
    /// Do not write a log of this session.
    #[arg(long)]
    no_log: bool,
    /// The vision model that `find` asks for positions. An empty name turns `find` off.
    #[arg(long, default_value = "gpt-6-luna")]
    locator_model: String,
    /// Do not show the assistant's cursor.
    #[arg(long)]
    no_cursor: bool,
    /// Do not ask GitHub at start whether a newer version exists.
    #[arg(long)]
    no_update_check: bool,
    /// Exit once the model finishes a reply without asking to act.
    #[arg(long)]
    exit_when_idle: bool,
    /// Seconds to keep the overlay on screen before exiting with --exit-when-idle.
    #[arg(long, default_value_t = 2.0, value_parser = parse_seconds)]
    linger: f64,
    /// Which backend carries out the input: the RemoteDesktop portal (default) or `/dev/uinput`.
    #[arg(long, default_value_t = InputBackend::Portal)]
    input_backend: InputBackend,
}

/// Options for the `run` subcommand.
#[derive(Debug, clap::Args)]
struct RunOptions {
    /// Draw annotations and the agent cursor, but post no mouse or keyboard input.
    #[arg(long)]
    no_input: bool,
    /// Largest picture width in pixels used to map coordinates.
    #[arg(long)]
    picture_width: Option<f64>,
    /// Seconds to keep the overlay on screen after the last command.
    #[arg(long, default_value_t = 0.0, value_parser = parse_seconds)]
    linger: f64,
    /// Where to write a PNG picture of the overlay when the run ends.
    #[arg(long)]
    snapshot: Option<std::path::PathBuf>,
    /// Which backend carries out the input: the RemoteDesktop portal (default) or `/dev/uinput`.
    #[arg(long, default_value_t = InputBackend::Portal)]
    input_backend: InputBackend,
}

/// How input is carried out on Linux.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputBackend {
    /// The `org.freedesktop.portal.RemoteDesktop` portal.
    Portal,
    /// A virtual device at `/dev/uinput`.
    Uinput,
}

impl std::fmt::Display for InputBackend {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            InputBackend::Portal => "portal",
            InputBackend::Uinput => "uinput",
        })
    }
}

impl std::str::FromStr for InputBackend {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "portal" => Ok(InputBackend::Portal),
            "uinput" => Ok(InputBackend::Uinput),
            other => Err(format!("unknown input backend `{other}`; expected `portal` or `uinput`")),
        }
    }
}

fn main() {
    let cli = Cli::parse();
    if let Err(error) = linux::run(cli) {
        eprintln!("{error:#}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::parse_seconds;

    #[test]
    fn seconds_accepts_zero_and_positive_fractions() {
        assert_eq!(parse_seconds("0"), Ok(0.0));
        assert_eq!(parse_seconds("0.5"), Ok(0.5));
        assert_eq!(parse_seconds("4"), Ok(4.0));
    }

    #[test]
    fn seconds_rejects_negative_and_not_a_number() {
        assert!(parse_seconds("-1").is_err());
        assert!(parse_seconds("NaN").is_err());
        assert!(parse_seconds("nope").is_err());
    }
}
