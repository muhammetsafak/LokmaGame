# Lokma Game

A virtual pet that lives in a small transparent window on your desktop. It earns
points while you use your computer and while you use AI coding tools, and you
spend those points to feed it, play with it and let it rest. Written in Rust, one
self-contained binary per platform, no network access.

The pet is drawn in code, the menus are in Turkish.

> **Status: early version (version 0.1.0, pre-release software).** The game was
> developed and tried out on Windows. On macOS and Linux the
> build and the tests pass in CI, but the window, the tray icon, the idle
> measurement and start at login have not yet been run and checked by hand on
> those systems. The Codex CLI log format has not been checked against a real
> Codex session log; the reader follows community documentation.
>
> This project is not affiliated with Anthropic or OpenAI. The local log formats
> of Claude Code and Codex CLI are not an official or stable interface and may
> change, which can break the token readers.

- [Installing](#installing)
- [Using it](#using-it)
- [Start at login](#start-at-login)
- [Privacy: what is read and what is not](#privacy-what-is-read-and-what-is-not)
- [Linux and Wayland](#linux-and-wayland)
- [Command line and environment](#command-line-and-environment)
- [Building from source](#building-from-source)
- [Where the data lives, and uninstalling](#where-the-data-lives-and-uninstalling)
- [License](#license)

## Installing

Ready-made binaries are published on the
[releases page](https://github.com/muhammetsafak/LokmaGame/releases) when a
version is tagged. If the page is empty, or has no archive for your platform,
build it from source: see [Building from source](#building-from-source).

The release archives are **unsigned** (no Windows code-signing certificate, no
Apple Developer ID), so the operating system warns the first time you start one.
The steps below are how to get past those warnings if you decide to trust the
build. A `SHA256SUMS.txt` is attached to each release so you can check that the
files were not altered in transit.

### Windows

`lokmagame-<version>-windows-x86_64.zip` holds `lokmagame.exe`. It is the
only file you need: copy it anywhere and run it.

Windows SmartScreen shows "Windows protected your PC". Choose **More info**, then
**Run anyway**.

The program is a GUI program, so it opens no console window. One consequence
for the terminal modes (see [Command line](#command-line-and-environment)):
`cmd` and PowerShell do not wait for it, so the prompt can come back before the
output of `lokmagame.exe --diagnose` appears and `%ERRORLEVEL%` is not
reliable. To wait for it, use

```
start /wait lokmagame.exe --diagnose
```

in `cmd`, or `.\lokmagame.exe --diagnose | Out-Host` in PowerShell.

### macOS

`lokmagame-<version>-macos-arm64.zip` (Apple silicon) and
`lokmagame-<version>-macos-x86_64.zip` (Intel) hold `LokmaGame.app`. The app
carries an ad-hoc signature, which is only enough for the system to run it; it is
not notarized. Drag it to Applications (start it from there, not from the
zip or Downloads: see [Start at login](#start-at-login)), then:

1. Open it once. macOS refuses and says it cannot verify the app.
2. Open **System Settings, Privacy & Security**, scroll to the message about
   "Lokma Game" and click **Open Anyway**, then confirm. (Since macOS 15 the old
   Control-click, Open trick no longer bypasses this.)

The app has no Dock icon; it lives in the menu bar (tray icon) and its window.

### Linux

`lokmagame-<version>-linux-x86_64.tar.gz` holds `lokmagame` and a
`lokmagame.desktop` entry. It is built on Ubuntu 22.04, so it runs on any
distribution with a glibc at least that new. It needs an X11 or Wayland session
and OpenGL; both are present on a normal desktop.

```
tar -xzf lokmagame-<version>-linux-x86_64.tar.gz
cd lokmagame-<version>-linux-x86_64
./lokmagame
```

To get it into the application menu, copy `lokmagame` somewhere on your `PATH`
(for example `~/.local/bin`) and `lokmagame.desktop` to
`~/.local/share/applications/`. See [Linux and Wayland](#linux-and-wayland) for
the tray icon and for window behaviour on Wayland.

## Using it

- **Drag** the pet to move it. The position is remembered.
- **Right click** the pet (or focus it with Tab and press Enter) for the menu:
  *Besle* (feed), *Oyna* (play), *Dinlendir* (rest), the start-at-login switch,
  *Gizle* (hide) and *Çık* (quit). Each care action costs points.
- The **tray icon**: left click shows or hides the window; its right-click menu
  has the same toggle and quit.
- Needs fall over time, also while the program is closed (up to 48 hours are
  counted). A pet whose needs reach zero turns sad; it does not die.
- Only one copy runs at a time; starting a second one exits at once.

Points come from two sources: your computer being in use (the time you are not
idle) and the tokens your AI tools use (see below).

## Start at login

Off by default. Switch it on and off from the pet's right-click menu
(*Açılışta başlat*). The setting is the system's own login entry, nothing else:

| System | Entry |
|---|---|
| Windows | the value `LokmaGame` under `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, plus the flag Windows keeps for it under `...\Explorer\StartupApproved\Run` |
| macOS | the launch agent `~/Library/LaunchAgents/io.github.muhammetsafak.lokmagame.plist` |
| Linux | `$XDG_CONFIG_HOME/autostart/lokmagame.desktop` (`~/.config/autostart/`) |

The menu reads the entry again every time it opens, so it shows what the system
will really do:

- **Windows.** The entry also appears in **Settings, Apps, Startup** (and Task
  Manager, Startup). Switching it off there leaves the `Run` value in place and
  only sets its flag, and the menu then shows the box as unchecked. Checking the
  box in the menu switches it on again: it rewrites the value and clears the
  flag. Unchecking it removes both.
- **macOS.** The app has to run from where you keep it (for example
  Applications). A downloaded app opened straight from its zip or from Downloads
  runs from a temporary read-only copy that disappears at the next restart; in
  that case the menu item is disabled with a hint to move the app first.
- **All systems.** The entry points at the copy of the program that switched it
  on. If you move or delete the program, uncheck the box first (or delete the
  entry above); checking it again from the new location repoints it.

## Privacy: what is read and what is not

The game never uses the network. It has no telemetry and installs no keyboard or
mouse hook.

**Read, read-only:**

- **Idle time.** The operating system is asked how long ago the last input
  happened (Windows `GetLastInputInfo`, macOS
  `CGEventSourceSecondsSinceLastEventType`, the X11 screensaver extension, or the
  Wayland `ext-idle-notify-v1` protocol). Only a duration is learned: not which
  keys, not where the pointer is, not which window is in front. A minute without
  input counts as idle. No permission prompt is expected on any system; this is
  confirmed on Windows and **not yet confirmed on macOS**.
- **Token counts of Claude Code and Codex CLI.** The game scans their local
  session logs for the number of tokens each reply used, once about every 45
  seconds:
  - Claude Code: `projects/*/*.jsonl` under `~/.claude` (or `CLAUDE_CONFIG_DIR`),
  - Codex CLI: `sessions/**/rollout-*.jsonl` under `~/.codex` (or `CODEX_HOME`).

  Those files are opened for reading only and never changed. Only the usage
  numbers and the ids needed to avoid counting a reply twice are used; the
  prompts, replies and any other content are not
  stored and not logged (the read positions keep a short hash of each reply id,
  not the id). Usage from before the game was first started is not counted.

**Written:** the game's own files, in its data directory (see
[below](#where-the-data-lives-and-uninstalling)): the pet's state, the read
positions in the AI logs, and a lock file. Plus the start-at-login entry if you
switch it on, and the file you name with `--screenshot` if you use that option.

**Not read:** the contents of your conversations, your code, your files, your
keystrokes, your screen, your clipboard, your browser.

## Linux and Wayland

- **Window.** The game asks for the X11 backend. In a Wayland session that means
  XWayland, where "always on top" works. Set `LOKMAGAME_WAYLAND=1` to use native
  Wayland instead; there the compositor decides and an always-on-top window is
  **not guaranteed**: on GNOME and KDE it may sit behind other windows.
- **Idle time on Wayland** needs the `ext-idle-notify-v1` protocol (KDE Plasma,
  GNOME 48 and newer, wlroots-based compositors). Without it (GNOME older than
  48) the game runs but earns **no points for computer use**; token points still
  work, and the diagnostics report the idle source as `unavailable`.
- **Tray icon.** It uses the StatusNotifierItem protocol over D-Bus, with no GTK
  dependency. KDE shows it out of the box. GNOME needs the *AppIndicator and
  KStatusNotifierItem Support* extension. Without a tray icon the menu entry
  *Gizle* is disabled, because nothing could bring the window back.
- On macOS and Linux (X11 and Wayland) CI only builds the app and runs the
  tests, which open no window; the app itself has not yet been run in a real
  desktop session on those systems. Windows 11 is the platform the game was
  developed and tested on.

## Command line and environment

```
lokmagame                          # the desktop pet
lokmagame --diagnose               # print a JSON summary (state, idle source, providers) and exit
lokmagame --headless               # run engine and sensors without a window, until Ctrl+C
lokmagame --start-hidden           # start with the window hidden (the tray shows it)
lokmagame --exit-after <seconds>   # quit by itself (saves on the way out)
lokmagame --screenshot <file.ppm> [--with-menu]   # write one frame and quit
```

On Windows `--diagnose` and `--headless` print into the terminal that started
them; see the note under [Installing, Windows](#windows).

| Variable | Meaning |
|---|---|
| `LOKMAGAME_DATA_DIR` | Use this directory for the game's files instead of the default. |
| `CLAUDE_CONFIG_DIR` | Where Claude Code keeps its data (default `~/.claude`). |
| `CODEX_HOME` | Where Codex CLI keeps its data (default `~/.codex`). |
| `LOKMAGAME_WAYLAND` | Linux: `1` selects native Wayland. |

## Building from source

Needs Rust 1.95 or newer (the repository's `rust-toolchain.toml` selects the
stable channel).

```
cargo build --release -p pet-app      # target/release/lokmagame[.exe]
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

The release profile favours size (`opt-level = "s"`, LTO, stripped). For a
Windows binary that does not need the Visual C++ runtime installed, build with
`RUSTFLAGS="-C target-feature=+crt-static"`; the release workflow does this.

Layout: `crates/pet-core` (game rules, no IO), `crates/pet-sources` (idle time and
AI usage readers), `crates/pet-app` (the binary: storage, threads, window, tray,
autostart), `packaging/` (macOS `Info.plist`, Linux `.desktop`),
`.github/workflows/` (CI and release).

## Where the data lives, and uninstalling

| System | Default data directory |
|---|---|
| Windows | `%LOCALAPPDATA%\LokmaGame\data` |
| macOS | `~/Library/Application Support/LokmaGame` |
| Linux | `$XDG_DATA_HOME/lokmagame` (`~/.local/share/lokmagame`) |

It holds `pet.json` (the pet), `cursors.json` (read positions in the AI logs),
their `.bak` copies and `lokmagame.lock`. To uninstall: switch *Açılışta
başlat* off, quit, delete the program and, to forget the pet, the data directory.

## License

MIT. See [LICENSE](LICENSE).

Contributions: see [CONTRIBUTING.md](CONTRIBUTING.md). To report a security issue,
see [SECURITY.md](SECURITY.md).
