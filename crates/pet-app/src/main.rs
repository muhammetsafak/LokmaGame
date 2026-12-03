//! Entry point.
//!
//! On Windows the binary is built for the GUI subsystem, so double-clicking it
//! (or an autostart entry) opens the pet and no console window. The terminal
//! modes (`--diagnose`, `--headless`, usage errors) attach to the console of the
//! program that started them; see [`console`].
//!
//! - `lokmagame`: the desktop pet: a transparent always-on-top window with a
//!   tray icon, backed by the engine and the sensors.
//! - `lokmagame --diagnose`: loads the state, scans once, prints a JSON
//!   summary, saves and exits. No window.
//! - `lokmagame --headless`: runs the engine and the sensors without a
//!   window until Ctrl+C.
//! - `lokmagame --check-update`: asks the release page once whether a newer
//!   signed release exists, prints a JSON report and exits. Installs nothing.
//! - `lokmagame --update`: checks, verifies and installs a newer release over
//!   this program, prints a JSON report and exits. No window, no restart.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use pet_app::diagnose;
use pet_app::engine::{OpenError, Runtime, RuntimeConfig};
use pet_app::paths::DataPaths;
use pet_app::settings;
use pet_app::startup::{StartupError, unix_now_ms};
use pet_app::ui::{self, UiOptions};
use pet_app::update;
use pet_core::Rules;
use pet_sources::{system_idle_source, system_usage_providers};

const USAGE: &str = "usage: lokmagame [--diagnose | --headless | --check-update | --update]
       lokmagame [--start-hidden] [--exit-after <seconds>] [--screenshot <file.ppm> [--with-menu]]";

/// Output for the terminal modes.
///
/// A GUI-subsystem Windows program has no console. When it is started from a
/// terminal, `AttachConsole` joins that terminal; if the terminal did not hand
/// down redirected output handles, stdout and stderr are pointed at the console
/// buffer. Redirected handles (a pipe or a file) are left alone. Started from
/// Explorer there is nothing to attach to and output goes nowhere, which is
/// right for the window mode.
///
/// Caveat of the GUI subsystem: `cmd` and PowerShell do not wait for the
/// program, so the prompt may come back before the output (use
/// `start /wait` or `| Out-Host` to wait). `cargo run` and pipes wait as usual.
#[cfg(windows)]
mod console {
    use std::fs::OpenOptions;
    use std::os::windows::io::IntoRawHandle;
    use std::sync::Once;

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        SetStdHandle,
    };

    pub fn attach() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            // SAFETY: no pointers; fails harmlessly when there is no parent
            // console.
            unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
            for std_handle in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                // SAFETY: plain queries and a handle we own and hand over.
                let current = unsafe { GetStdHandle(std_handle) };
                if !current.is_null() && current != INVALID_HANDLE_VALUE {
                    continue; // already redirected or inherited
                }
                if let Ok(console) = OpenOptions::new().write(true).open("CONOUT$") {
                    // The handle stays open for the life of the process.
                    unsafe { SetStdHandle(std_handle, console.into_raw_handle()) };
                }
            }
        });
    }
}

#[cfg(not(windows))]
mod console {
    pub fn attach() {}
}

/// What the command line asks for.
#[derive(Debug)]
enum Mode {
    Window(UiOptions),
    Headless,
    Diagnose,
    CheckUpdate,
    Update,
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match parse_args(&args) {
        Ok(Mode::Window(options)) => run_window(options),
        Ok(Mode::CheckUpdate) => {
            console::attach();
            run_check_update()
        }
        Ok(Mode::Update) => {
            console::attach();
            run_update()
        }
        Ok(Mode::Headless) => {
            console::attach();
            run_headless()
        }
        Ok(Mode::Diagnose) => {
            console::attach();
            run_diagnose()
        }
        Err(message) => {
            console::attach();
            eprintln!("lokmagame: {message}\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn parse_args(args: &[String]) -> Result<Mode, String> {
    match args {
        [flag] if flag == "--diagnose" => return Ok(Mode::Diagnose),
        [flag] if flag == "--headless" => return Ok(Mode::Headless),
        [flag] if flag == "--check-update" => return Ok(Mode::CheckUpdate),
        [flag] if flag == "--update" => return Ok(Mode::Update),
        _ => {}
    }
    let mut options = UiOptions::default();
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "--start-hidden" => options.start_hidden = true,
            "--with-menu" => options.screenshot_menu = true,
            "--exit-after" => {
                let value = iter
                    .next()
                    .ok_or("--exit-after needs a number of seconds")?;
                let seconds: f64 = value
                    .parse()
                    .ok()
                    .filter(|s: &f64| s.is_finite() && *s >= 0.0)
                    .ok_or_else(|| format!("not a number of seconds: {value}"))?;
                options.exit_after = Some(Duration::from_secs_f64(seconds));
            }
            "--screenshot" => {
                let value = iter.next().ok_or("--screenshot needs a file name")?;
                options.screenshot = Some(PathBuf::from(value));
            }
            other => return Err(format!("unrecognized argument: {other}")),
        }
    }
    if options.screenshot_menu && options.screenshot.is_none() {
        return Err("--with-menu only makes sense with --screenshot".to_owned());
    }
    Ok(Mode::Window(options))
}

fn resolve_paths() -> Result<DataPaths, ExitCode> {
    DataPaths::resolve().map_err(|err| {
        console::attach();
        eprintln!("lokmagame: {err}");
        ExitCode::FAILURE
    })
}

fn report_open_error(err: &OpenError) -> ExitCode {
    console::attach();
    match err {
        OpenError::Startup(StartupError::AlreadyRunning) => {
            eprintln!("lokmagame: another instance is already running");
        }
        other => eprintln!("lokmagame: {other}"),
    }
    ExitCode::FAILURE
}

fn run_diagnose() -> ExitCode {
    let paths = match resolve_paths() {
        Ok(paths) => paths,
        Err(code) => return code,
    };
    match diagnose::run_system(&paths) {
        Ok(summary) => match serde_json::to_string_pretty(&summary) {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("lokmagame: cannot print the summary: {err}");
                ExitCode::FAILURE
            }
        },
        Err(err) => report_open_error(&err),
    }
}

/// `--check-update`: one update check against the network, a JSON report on
/// stdout, nothing installed. Exits non-zero when the check failed (network,
/// signature, manifest); an available update is a success. No window, no
/// state files, no instance lock.
fn run_check_update() -> ExitCode {
    let (report, ok) = update::run_check_update();
    match serde_json::to_string_pretty(&report) {
        Ok(text) => println!("{text}"),
        Err(err) => {
            eprintln!("lokmagame: cannot print the report: {err}");
            return ExitCode::FAILURE;
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// `--update`: checks, verifies and installs a newer release over this
/// program, a JSON report on stdout. Exits non-zero when it failed; "already
/// up to date" is a success. No window, no restart, no instance lock: a running
/// copy keeps going on its old code until it is restarted.
fn run_update() -> ExitCode {
    let (report, ok) = update::run_update();
    match serde_json::to_string_pretty(&report) {
        Ok(text) => println!("{text}"),
        Err(err) => {
            eprintln!("lokmagame: cannot print the report: {err}");
            return ExitCode::FAILURE;
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Starts the game (state files, engine thread, sensors).
fn start_runtime(rules: &Rules) -> Result<Runtime, ExitCode> {
    let paths = resolve_paths()?;
    let idle = system_idle_source(Duration::from_millis(rules.idle_threshold_ms));
    Runtime::start(
        &paths,
        rules.clone(),
        idle,
        system_usage_providers(),
        RuntimeConfig::default(),
    )
    .map_err(|err| report_open_error(&err))
}

fn run_window(options: UiOptions) -> ExitCode {
    let rules = Rules::default();
    let mut runtime = match start_runtime(&rules) {
        Ok(runtime) => runtime,
        Err(code) => return code,
    };
    // Local housekeeping after an earlier update; the lock is held by now.
    update::cleanup_after_update();
    // `--screenshot` never touches the network (ADR-015).
    if options.screenshot.is_none() {
        attach_updater(&mut runtime);
    }
    match ui::run(runtime, rules, options) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            console::attach();
            eprintln!("lokmagame: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Starts the update worker of the window mode. It is always attached (when
/// this installation can update at all) so that the menu can switch checks on
/// later; with the setting off, or unknown, it makes no request at all.
fn attach_updater(runtime: &mut Runtime) {
    let setting = match resolve_paths() {
        Ok(paths) => settings::read_update_check_setting(&paths, unix_now_ms()),
        Err(_) => return,
    };
    match update::spawn_system_worker(setting.allows_checks()) {
        Ok(handle) => runtime.attach_updater(handle),
        Err(err) => eprintln!("lokmagame: updates are unavailable: {}", err.message),
    }
}

fn run_headless() -> ExitCode {
    let runtime = match start_runtime(&Rules::default()) {
        Ok(runtime) => runtime,
        Err(code) => return code,
    };

    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    if let Err(err) = ctrlc::set_handler(move || {
        let _ = stop_tx.send(());
    }) {
        eprintln!("lokmagame: cannot install the Ctrl+C handler: {err}");
        runtime.shutdown();
        return ExitCode::FAILURE;
    }

    println!("lokmagame: running (Ctrl+C to quit)");
    // Waits for Ctrl+C; a timeout prints a status line.
    while stop_rx.recv_timeout(Duration::from_secs(60)).is_err() {
        print_status(&runtime);
    }
    print_status(&runtime);
    runtime.shutdown();
    ExitCode::SUCCESS
}

fn print_status(runtime: &Runtime) {
    let snapshot = runtime.snapshot();
    println!(
        "lokmagame: level {}, {} points, hunger {}, happiness {}, energy {}",
        snapshot.level.level, snapshot.points, snapshot.hunger, snapshot.happiness, snapshot.energy
    );
}
