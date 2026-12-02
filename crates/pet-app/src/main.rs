//! Placeholder entry point: resolves the data directory and runs the startup
//! sequence. The window, tray and engine thread arrive in later phases.

use std::process::ExitCode;

use pet_app::paths::DataPaths;
use pet_app::startup::{self, StartupError};
use pet_core::Rules;

fn main() -> ExitCode {
    let paths = match DataPaths::resolve() {
        Ok(paths) => paths,
        Err(err) => {
            eprintln!("virtualgame: {err}");
            return ExitCode::FAILURE;
        }
    };
    let rules = Rules::default();
    match startup::open(&paths, &rules, startup::unix_now_ms()) {
        Ok(started) => {
            println!(
                "virtualgame: level {}, {} points, state {:?}",
                started.state.level(&rules),
                started.state.points,
                started.report.load
            );
            ExitCode::SUCCESS
        }
        Err(StartupError::AlreadyRunning) => {
            eprintln!("virtualgame: another instance is already running");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("virtualgame: {err}");
            ExitCode::FAILURE
        }
    }
}
