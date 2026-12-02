//! Workspace automation tasks for Vane.

use std::io::{self, Write};
use std::process::ExitCode;

#[derive(Debug, PartialEq, Eq)]
enum Task {
    Help,
    Static,
    Gate,
}

fn parse_task<I, S>(args: I) -> Result<Task, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Ok(Task::Help);
    };

    let task = match first.as_ref() {
        "-h" | "--help" | "help" => Task::Help,
        "static" => Task::Static,
        "gate" => Task::Gate,
        other => return Err(format!("unknown xtask command: {other}")),
    };

    if let Some(extra) = iter.next() {
        return Err(format!("unexpected extra argument: {}", extra.as_ref()));
    }

    Ok(task)
}

fn run<I, S, W, E>(args: I, mut out: W, mut err: E) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
    W: Write,
    E: Write,
{
    match parse_task(args) {
        Ok(Task::Help) => {
            let _ = writeln!(
                out,
                "Usage: cargo run -p xtask -- <COMMAND>\n\nCommands:\n  static  Run static repository checks\n  gate    Run full workspace quality gate\n  help    Show this help message"
            );
            ExitCode::SUCCESS
        }
        Ok(Task::Static) => {
            let _ = writeln!(out, "xtask static: scaffold ok");
            ExitCode::SUCCESS
        }
        Ok(Task::Gate) => {
            let _ = writeln!(out, "xtask gate: scaffold ok");
            ExitCode::SUCCESS
        }
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let stdout = io::stdout();
    let stderr = io::stderr();
    run(std::env::args().skip(1), stdout.lock(), stderr.lock())
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use super::{Task, parse_task, run};

    #[test]
    fn parses_known_subcommands() {
        assert_eq!(parse_task(["static"]), Ok(Task::Static));
        assert_eq!(parse_task(["gate"]), Ok(Task::Gate));
        assert_eq!(parse_task(["--help"]), Ok(Task::Help));
        assert_eq!(parse_task(["-h"]), Ok(Task::Help));
        assert_eq!(parse_task([""; 0]), Ok(Task::Help));
    }

    #[test]
    fn help_output_advertises_static_and_gate() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(["--help"], &mut out, &mut err);
        assert_eq!(code, ExitCode::SUCCESS);
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("\n  static"), "help must list static command");
        assert!(text.contains("\n  gate"), "help must list gate command");
    }

    #[test]
    fn rejects_unknown_subcommand() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(["unknown"], &mut out, &mut err);
        assert_eq!(code, ExitCode::FAILURE);
        assert!(String::from_utf8_lossy(&err).contains("unknown"));
    }
}
