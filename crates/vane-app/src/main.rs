//! Desktop binary entry point for Vane.
//!
//! Handles fast `--version` / `--help` CLI paths without initializing GPUI, and boots the
//! pre-created hidden frameless resident launcher window on normal launch.

// Release builds on Windows run without attaching a console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::{self, Write};
use std::process::ExitCode;

use vane_app::host::{ResidentOptions, launch_resident};

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Version,
    Help,
    Launch { trace_stderr: bool },
}

fn parse_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Ok(CliAction::Launch {
            trace_stderr: false,
        });
    };

    let action = match first.as_ref() {
        "-V" | "--version" => CliAction::Version,
        "-h" | "--help" => CliAction::Help,
        "--trace" => CliAction::Launch { trace_stderr: true },
        other => return Err(format!("unknown argument: {other}")),
    };

    if let Some(extra) = iter.next() {
        return Err(format!("unexpected extra argument: {}", extra.as_ref()));
    }

    Ok(action)
}

fn run<I, S, W, E, F>(args: I, mut out: W, mut err: E, launch: F) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
    W: Write,
    E: Write,
    F: FnOnce(ResidentOptions),
{
    match parse_args(args) {
        Ok(CliAction::Version) => {
            let _ = writeln!(out, "{}", vane_ui::ui_version_banner());
            ExitCode::SUCCESS
        }
        Ok(CliAction::Help) => {
            let _ = writeln!(
                out,
                "{}\n\nUsage: {} [OPTIONS]\n\nOptions:\n  -V, --version  Print version information\n  -h, --help     Print help\n      --trace    Emit structured summon telemetry to stderr",
                vane_core::version_line(),
                vane_core::APP_NAME,
            );
            ExitCode::SUCCESS
        }
        Ok(CliAction::Launch { trace_stderr }) => {
            // Release any locked stdio handles before launching so background telemetry writers
            // (e.g. `vane-telemetry` locking stderr) can never deadlock against `main`.
            drop(out);
            drop(err);
            let env_trace = std::env::var_os("VANE_TRACE").is_some_and(|v| v != "0");
            launch(ResidentOptions {
                trace_stderr: trace_stderr || env_trace,
                ..ResidentOptions::default()
            });
            ExitCode::SUCCESS
        }
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run_cli<I, S, F>(args: I, launch: F) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
    F: FnOnce(ResidentOptions),
{
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    run(args, &mut stdout, &mut stderr, launch)
}

fn main() -> ExitCode {
    run_cli(std::env::args().skip(1), launch_resident)
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::Write;
    use std::process::ExitCode;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use vane_app::host::ResidentOptions;

    use super::{CliAction, parse_args, run, run_cli};

    #[test]
    fn parses_version_help_trace_and_launch_flags() {
        assert_eq!(parse_args(["--version"]), Ok(CliAction::Version));
        assert_eq!(parse_args(["-V"]), Ok(CliAction::Version));
        assert_eq!(parse_args(["--help"]), Ok(CliAction::Help));
        assert_eq!(parse_args(["-h"]), Ok(CliAction::Help));
        assert_eq!(
            parse_args(["--trace"]),
            Ok(CliAction::Launch { trace_stderr: true })
        );
        assert_eq!(
            parse_args([""; 0]),
            Ok(CliAction::Launch {
                trace_stderr: false
            })
        );
    }

    #[test]
    fn rejects_unknown_and_extra_arguments() {
        assert!(parse_args(["--bogus"]).is_err());
        assert!(parse_args(["--version", "--help"]).is_err());
        assert!(parse_args(["--trace", "--version"]).is_err());
    }

    #[test]
    fn version_flag_writes_banner_without_launching_ui() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let launched = Cell::new(false);
        let code = run(["--version"], &mut out, &mut err, |_| launched.set(true));
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(!launched.get(), "--version must not initialize resident UI");
        assert_eq!(
            String::from_utf8_lossy(&out),
            format!("{}\n", vane_core::version_line())
        );
        assert!(err.is_empty(), "version output should not write to stderr");
    }

    #[test]
    fn launch_invokes_resident_host_with_trace_option() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let seen = Cell::new(None::<ResidentOptions>);
        let code = run(["--trace"], &mut out, &mut err, |opts| seen.set(Some(opts)));
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(seen.get().map(|o| o.trace_stderr), Some(true));
    }

    #[test]
    fn unknown_flag_writes_error_and_fails() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(["--unknown"], &mut out, &mut err, |_| {});
        assert_eq!(code, ExitCode::FAILURE);
        assert!(out.is_empty(), "failing parse should not write to stdout");
        assert!(
            String::from_utf8_lossy(&err).contains("--unknown"),
            "error message should name the rejected argument"
        );
    }

    #[test]
    fn launch_does_not_hold_stderr_lock_across_resident_runner() {
        let (tx, rx) = mpsc::channel();
        let code = run_cli(["--trace"], |opts| {
            assert!(opts.trace_stderr);
            let writer = thread::spawn(move || {
                let stderr = std::io::stderr();
                let mut lock = stderr.lock();
                let _ = lock.flush();
                let _ = tx.send(());
            });
            rx.recv_timeout(Duration::from_millis(300))
                .expect("telemetry thread must acquire stderr.lock() without deadlocking");
            writer.join().expect("telemetry writer thread panicked");
        });
        assert_eq!(code, ExitCode::SUCCESS);

        // Even if a caller passes locked stdio handles to `run`, they are dropped before `launch`.
        let (tx2, rx2) = mpsc::channel();
        let stdout = std::io::stdout();
        let stderr = std::io::stderr();
        let code2 = run(["--trace"], stdout.lock(), stderr.lock(), |opts| {
            assert!(opts.trace_stderr);
            let writer = thread::spawn(move || {
                let stderr = std::io::stderr();
                let mut lock = stderr.lock();
                let _ = lock.flush();
                let _ = tx2.send(());
            });
            rx2.recv_timeout(Duration::from_millis(300))
                .expect("run must drop locked stderr before invoking launch");
            writer.join().expect("telemetry writer thread panicked");
        });
        assert_eq!(code2, ExitCode::SUCCESS);
    }
}
