# Contributing

Bug reports and pull requests are welcome. For a larger change, please open an
issue first so the idea can be discussed before you spend time on it. To report
a security problem, see [SECURITY.md](SECURITY.md) instead of opening an issue.

## Setup

- **Rust 1.95 or newer.** `pet-app` declares `rust-version = "1.95"` (its
  `eframe` dependency needs it); the other crates declare 1.85. The repository's
  `rust-toolchain.toml` selects the `stable` channel with `clippy` and
  `rustfmt`.
- **Linux.** CI builds on `ubuntu-22.04` without installing any extra system
  packages, so no additional build dependencies are known to be needed. At run
  time the app needs an X11 or Wayland session and OpenGL.

## Before opening a pull request

```
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
```

CI runs the same checks (plus a release build) on Linux, Windows and macOS.

## Trying the app

The app reads the local logs of Claude Code and Codex CLI and keeps its own
state files. When you run it while developing, point all three directories at
temporary ones so your real data is not touched:

```
LOKMAGAME_DATA_DIR=<tmp>/data  CLAUDE_CONFIG_DIR=<tmp>/claude  CODEX_HOME=<tmp>/codex
```

Note that the **start at login** item in the pet's right-click menu writes to
your real system login entry (see "Start at login" in the README); the variables
above do not redirect it. Do not switch it on while experimenting, or switch it
off again afterwards.

## Language

User-facing text (menus and other interface strings) is in Turkish. Code
identifiers, comments, commit messages and documentation are in English.
