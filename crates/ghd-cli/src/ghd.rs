//! `ghd`: the native binary bundled into the wheel.
//!
//! `ghd daemon` runs the long-lived daemon (`ghd-daemon`, behind the
//! amalgam's `daemon` feature); every other subcommand is a short-lived
//! client call (`ghd-core`'s CLI).

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("daemon") if args.len() == 1 => ghd::run_daemon().map(|()| ExitCode::SUCCESS),
        _ => ghd::cli::run(&args),
    };
    match result {
        Ok(code) => code,
        Err(e) => {
            if let Some(code) = ghd::compat::exit_code(&e) {
                std::process::exit(code);
            }
            if let Some(refused) = ghd::cli::refused(&e) {
                eprintln!("ghd: {refused}\nghd-refusal: {}", refused.json());
                std::process::exit(ghd::refusal::EXIT_CODE);
            }
            eprintln!("ghd: {e}");
            ExitCode::FAILURE
        }
    }
}
