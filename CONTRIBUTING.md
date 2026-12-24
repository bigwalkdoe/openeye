# Contributing to OpenEye

Thanks for helping. This project controls a real mouse and keyboard, so correctness and
safety come before features.

## Getting set up

You need Fedora 45 (or another recent Linux distribution), a stable Rust toolchain
(`rustup toolchain install stable`), and the GTK4/libxkbcommon/ALSA development packages
(`scripts/linux-deps.sh` prints the exact install command).

```bash
cargo test --workspace                      # hermetic: no network, no input, no permissions
cargo clippy --workspace --all-targets
cargo fmt --all
cargo build -p openeye
scripts/oe doctor                          # check backend status
```

## Rules the code follows

- **Pure logic stays pure.** Parsing, timing, session state and report wording live in
  modules with no I/O and are covered by unit tests. Platform-specific calls live only in
  platform-specific files (e.g. `linux.rs`, `doctor.rs`).
- **Every `unsafe` block has a `// SAFETY:` comment** saying why it is sound.
- **No `unwrap` outside tests.** Return an error with context instead.
- **A failed command stops its batch and releases every held key and button.** Never add a
  path that can leave input held.
- **Nothing private in logs.** Typed text, API keys and picture contents are never logged.
- **Tests are hermetic.** They must not need the network, a permission or a live service.

## Pull requests

- One logical change per pull request, with tests.
- Titles follow [Conventional Commits](https://www.conventionalcommits.org/), for example
  `fix(input): release modifiers when a drag is cancelled`.
- Describe the problem, the approach and how you tested it. For anything touching input,
  capture or the model's instructions, say what you tried in a live session.
- Add a line under **Unreleased** in [`CHANGELOG.md`](CHANGELOG.md) for anything a user
  would notice, with the pull request number.

## Provenance

OpenEye is an independent implementation. Do not contribute code, prompts or other
material copied from proprietary products, and do not add code that connects to another
product's private endpoints or uses its credentials.

## Licence

By contributing you agree that your work is licensed under both the MIT and the Apache-2.0
licences, as the rest of the project is.
