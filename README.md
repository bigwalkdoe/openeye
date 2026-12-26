<p align="center">
  <img src="assets/brand/banner.png" alt="OpenEye: a voice assistant for Linux" width="100%">
</p>

<p align="center">
  <b>Talk to your computer. It sees your screen, answers out loud, moves the pointer, types, and draws on the screen to show you things.</b>
</p>

<p align="center">
  <img src="https://img.shields.io/badge/Linux-Fedora%2045-294172?logo=fedora&logoColor=white" alt="Linux (Fedora 45)">
  <img src="https://img.shields.io/badge/Rust-stable-3B82FF?logo=rust&logoColor=white" alt="Rust stable">
  <img src="https://img.shields.io/badge/licence-MIT%20or%20Apache--2.0-BFDBFF" alt="MIT or Apache-2.0">
  <img src="https://img.shields.io/badge/status-experimental-FF6A1A" alt="Experimental">
</p>

<p align="center">
  <a href="#demo">Demo</a> ·
  <a href="#install">Install</a> ·
  <a href="#things-to-say">Things to say</a> ·
  <a href="#how-it-works">How it works</a> ·
  <a href="#command-language">Command language</a> ·
  <a href="#safety">Safety</a> ·
  <a href="#roadmap">Roadmap</a>
</p>

---

OpenEye is an open-source Linux voice assistant that sees your screen, answers aloud, and controls the pointer and keyboard. There is no chat window: you start it, you talk, and it works on the screen in front of you.

> [!NOTE]
> **Lifecycle split:** OpenEye is the **Linux-only** track. The cross-platform line (Linux + macOS) lives in the [`bigwalkdoe/openskydrive`](https://github.com/bigwalkdoe/openskydrive) fork.

> [!WARNING]
> It is early and experimental, and it controls your **real** mouse and keyboard. Read
> [SECURITY.md](SECURITY.md) before you run it.

## Demo

Real sessions. The request is the line at the top or bottom of the clip.

<p align="center">
  The <a href="assets/demo/openeye-demo.mp4">full voice demo</a>
  (2 min 25 s, one real session with the waits shortened; download to play). It was recorded before
  the cursor became the wing mark.
</p>

## What it does

| | |
|---|---|
| 🎙️ **Listens and talks** | A live voice conversation. |
| 👀 **Sees your screen** | It gets a fresh picture after everything it does, when you start speaking, and when the screen changes by itself. |
| 🖱️ **Uses the mouse and keyboard** | Clicks, drags, scrolls, types and presses shortcuts as real input events on Linux, one line at a time as the model thinks. |
| ✏️ **Draws on the screen** | Circles, boxes, arrows and labels in a click-through overlay, to point at the thing instead of describing it. |
| 🔎 **Zooms in** | Asks for an enlarged picture of small text and small targets before it clicks. |
| ✋ **Stops when you say so** | Speak or just grab the mouse: it lets go of every key and button at once. |
| 🔇 **Ignores noise** | A cough or a keyboard only pauses it. It carries on unless you actually said something to it. |
| 🧾 **Keeps a log** | Every session is written to a local log, so you can see exactly what was said and done. |

## Things to say

- "Open Firefox and find the Rust book."
- "Where do I change the wallpaper?" (it circles the place and tells you)
- "Zoom in on the top right corner and read me the time."
- "Type a reply saying I'll be ten minutes late."
- "What does this error mean?"
- "Stop." (or just start talking over it)

## Install

You need Fedora 45 (or another recent distribution), [Rust](https://rustup.rs), and the
GTK4/libxkbcommon/ALSA development packages (`scripts/linux-deps.sh` prints the exact
`dnf` or `apt-get` command). An OpenAI API key with access to the Realtime API is needed
for voice sessions; sessions are billed to that key.

```bash
git clone https://github.com/bigwalkdoe/openeye.git
cd openeye

# 1. Install system packages (prints and runs the distro-specific command).
bash -c "$(scripts/linux-deps.sh)"

# 2. Build the app.
cargo build -p openeye

# 3. Check what is available.
./scripts/oe doctor

# 4. Store your OpenAI API key.
#    There is no setup dialog on Linux: put the key in the Secret Service
#    (org.freedesktop.secrets) if it is running, or paste it into a mode-0600 file under
#    $XDG_CONFIG_HOME/openeye/openai-api-key (or ~/.config/openeye/openai-api-key).
#    You can also set OPENAI_API_KEY in the environment.

# 5. Talk to it.
#    `open`/`window` app-launching is not available on Linux yet.
#    The session log is written under $XDG_STATE_HOME/openeye (or ~/.local/state/openeye).
./scripts/oe start
```

> Linux supports the core loop (capture, input, key store, session log, doctor), the voice
> session (`start`) and the drawing overlay. App opening, window commands, the wake word and
> echo cancellation are not part of the Linux track. On Wayland the protected-app guard cannot
> be enforced for a screencast stream; this is the accepted gap. See the [roadmap](#roadmap).

## Using it

```bash
scripts/oe start                               # talk to it
scripts/oe start --say "Open Firefox"          # type the first request instead of saying it
scripts/oe start --no-audio --say "Circle the menu" --exit-when-idle

scripts/oe logs                                # what was said and done in the last session
scripts/oe doctor                              # backend status
```

`doctor` reports which backends are available (capture portal, input portal/uinput, overlay,
key store, session log directory). `start`, `run`, `capture` and `logs` work. For the opt-in
uinput input backend, run `./scripts/setup-uinput.sh` once (it asks for sudo) and log out and
back in; the portal backend is the default and needs no setup.

While a session runs:

- **Just talk.** A real request stops the assistant and gets an answer. Noise, a hum or a "wow" only pauses it for a moment, and it carries on where it was.
- **Move the mouse or press a key yourself** and the running batch of actions is abandoned.
- **Watch the wing.** The assistant has its own cursor, shaped like the logo, with the tip where it clicks. It flies to where it acts and leaves a short trail, and a ring spreads out when it clicks.

The session log (also at `scripts/oe logs`) is the place to look when something odd
happens: it records what the model said and every command that ran.

## How it works

```mermaid
flowchart LR
    You["You"] -- "speech" --> App["OpenEye<br/>(local, Rust)"]
    App <-- "audio, pictures,<br/>command lines" --> Model["Realtime<br/>voice model"]
    App -- "speech" --> You
    App -- "mouse and keyboard events" --> Apps["apps"]
    App -- "shapes and labels" --> Overlay["Click-through overlay"]
```

1. The app streams your microphone to a realtime voice model (OpenAI Realtime today; the model sits behind one small interface) and sends it pictures of your main display.
2. The model replies with speech and with lines of a small command language, such as `click 640,400`, `text hello` or `rect 100,100,300,200 orange`.
3. Each line is carried out **the moment it arrives**, while the model is still writing the next one. Input lines become real mouse and keyboard events; drawing lines appear in a transparent overlay that is left out of the pictures.
4. After each batch the model gets a report (what ran, what failed, which app is in front) and a fresh picture, and continues.

Sessions renew themselves before the service's 60-minute limit, at a quiet moment, with the recent conversation carried over.

## Command language

Coordinates are pixels in the picture the model sees, origin at the top left.

| Command | Meaning |
|---|---|
| `move X,Y [SPEED]`, `move +DX,-DY` | Move the pointer; SPEED in screen points per second |
| `click [right\|middle] [double\|triple] [X,Y]` | Click |
| `drag X1,Y1 X2,Y2 ...` | Press, move through the points, release |
| `scroll DY[,DX]` | Scroll at the pointer; positive DY scrolls down |
| `text TEXT` | Type the rest of the line exactly |
| `press KEY [KEY ...] [xN]` | Press a key or shortcut, e.g. `press cmd+shift+z`; several keys are pressed in order and `xN` repeats them |
| `hold KEY\|BUTTON`, `release` | Hold a key or button; release everything |
| `sleep [MS]` | Wait |
| `zoom X,Y` | Get an enlarged picture of the area around a point |
| `click [right\|middle] [double\|triple] on DESCRIPTION`, `move on DESCRIPTION`, `drag on FIRST; SECOND` | Aim at something described in words; a vision model finds it and the command runs there |
| `find DESCRIPTION` | Ask a vision model for the position of something, as numbers |
| `inspect` | Get the frontmost app's interface as text |
| `rect`, `circle`, `line`, `polyline`, `arc`, `label` | Draw; options `[COLOR] [fill C] [width N] [id NAME]` |
| `clear [ID]` | Remove drawings |
| `stop` | Stop the batch |

> `open`, `window`, and `hotkey` are not available on Linux.

## Safety

- Commands are refused while a password manager or a system password prompt is in front, and those apps' windows are left out of every picture.
- Speaking, moving the mouse or pressing a key stops the running batch.
- A failed command skips the rest of its batch and releases all held keys and buttons.
- Text the assistant types is recorded in logs only as a length. What you say is recorded as transcribed; `--no-log` turns the session log off.
- Your screen and microphone audio go to the model provider while a session runs.

This is **not a sandbox**: the model can click and type anywhere else on your computer, and text on
your screen can influence it. [SECURITY.md](SECURITY.md) has the details and the known limits.

On Linux, the same safety model applies. One gap is accepted: on Wayland the protected-app
guard (keeping password manager windows out of pictures) cannot yet be enforced, because a
PipeWire screencast stream cannot exclude windows. The app hides its overlay around each capture
instead.

## Roadmap

- [x] Voice in and out
- [x] Mouse, keyboard, zoom
- [x] On-screen drawing overlay
- [x] Session log and automatic session renewal
- [x] Linux: core loop (capture, input, key store, session log, doctor)
- [x] Linux: voice loop and drawing overlay
- [ ] Linux: app opening, window commands, wake word and echo cancellation
- [ ] A second model provider (Gemini Live)

## Troubleshooting

| Symptom | Try |
|---|---|
| `doctor` says the overlay is missing | Install GTK4 layer-shell development packages (`scripts/linux-deps.sh`); the overlay needs them |
| `doctor` says `/dev/uinput` is missing | Run `./scripts/setup-uinput.sh` once (it needs sudo) and log out and back in; the portal backend is the default and needs no setup |
| `doctor` says the capture portal is missing | Make sure `xdg-desktop-portal` and `xdg-desktop-portal-gtk` (or your desktop's portal) are running |
| No OpenAI API key | Paste it into `$XDG_CONFIG_HOME/openeye/openai-api-key` (mode 0600), or ensure the Secret Service is running and store it there |
| The assistant interrupts itself | Lower the volume or use headphones; or pass `--no-echo-cancellation` |
| It clicks slightly off target | Ask it to zoom first, or try `--picture-width 1600` |
| Something went wrong and you want to see why | `scripts/oe logs` |

## Project layout

| Path | Purpose |
|---|---|
| `crates/osd-command` | The command language: types and parser |
| `crates/osd-input` | Carries out input commands as input events; watches for your own key presses |
| `crates/osd-overlay` | The drawing overlay (GTK4 layer-shell on Linux) |
| `crates/osd-capture` | Screen pictures through the ScreenCast portal |
| `crates/osd-inspect` | The frontmost app's accessibility tree as text |
| `crates/osd-audio` | Microphone and speaker |
| `crates/osd-engine` | The realtime model session |
| `crates/openeye` | The app: `start`, `run`, `doctor`, `logs` and the rest |
| `packaging/`, `scripts/` | Desktop metadata and scripts (`scripts/oe`) |

## Contributing

Issues and pull requests are welcome; see [CONTRIBUTING.md](CONTRIBUTING.md). In short:

```bash
cargo test --workspace
cargo clippy --workspace --all-targets
cargo fmt --all --check
```

## License

Licensed under either [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option. See [LICENSE-APACHE](LICENSE-APACHE) and [LICENSE-MIT](LICENSE-MIT). OpenEye is an independent project and is not affiliated with OpenAI.
