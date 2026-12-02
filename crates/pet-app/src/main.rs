//! Entry point.
//!
//! - `virtualgame --diagnose`: loads the state, scans once, prints a JSON
//!   summary, saves and exits. No window.
//! - `virtualgame`: runs the engine and the sensors until Ctrl+C. The window
//!   and tray arrive in a later phase.

use std::process::ExitCode;
use std::sync::mpsc;
use std::time::Duration;

use pet_app::diagnose;
use pet_app::engine::{OpenError, Runtime, RuntimeConfig};
use pet_app::paths::DataPaths;
use pet_app::startup::StartupError;
use pet_core::Rules;
use pet_sources::{system_idle_source, system_usage_providers};

const USAGE: &str = "usage: virtualgame [--diagnose]";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => run_headless(),
        [flag] if flag == "--diagnose" => run_diagnose(),
        _ => {
            eprintln!("virtualgame: unrecognized arguments\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

fn resolve_paths() -> Result<DataPaths, ExitCode> {
    DataPaths::resolve().map_err(|err| {
        eprintln!("virtualgame: {err}");
        ExitCode::FAILURE
    })
}

fn report_open_error(err: &OpenError) -> ExitCode {
    match err {
        OpenError::Startup(StartupError::AlreadyRunning) => {
            eprintln!("virtualgame: another instance is already running");
        }
        other => eprintln!("virtualgame: {other}"),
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
                eprintln!("virtualgame: cannot print the summary: {err}");
                ExitCode::FAILURE
            }
        },
        Err(err) => report_open_error(&err),
    }
}

fn run_headless() -> ExitCode {
    let paths = match resolve_paths() {
        Ok(paths) => paths,
        Err(code) => return code,
    };
    let rules = Rules::default();
    let idle = system_idle_source(Duration::from_millis(rules.idle_threshold_ms));
    let runtime = match Runtime::start(
        &paths,
        rules,
        idle,
        system_usage_providers(),
        RuntimeConfig::default(),
    ) {
        Ok(runtime) => runtime,
        Err(err) => return report_open_error(&err),
    };

    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    if let Err(err) = ctrlc::set_handler(move || {
        let _ = stop_tx.send(());
    }) {
        eprintln!("virtualgame: cannot install the Ctrl+C handler: {err}");
        runtime.shutdown();
        return ExitCode::FAILURE;
    }

    println!("virtualgame: running (Ctrl+C to quit)");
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
        "virtualgame: level {}, {} points, hunger {}, happiness {}, energy {}",
        snapshot.level.level, snapshot.points, snapshot.hunger, snapshot.happiness, snapshot.energy
    );
}
