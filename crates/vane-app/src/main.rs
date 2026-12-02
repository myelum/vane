//! Desktop binary entry point for Vane.

use std::io::{self, Write};
use std::process::ExitCode;

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Version,
    Help,
    Launch,
}

fn parse_args<I, S>(args: I) -> Result<CliAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Ok(CliAction::Launch);
    };

    let action = match first.as_ref() {
        "-V" | "--version" => CliAction::Version,
        "-h" | "--help" => CliAction::Help,
        other => return Err(format!("unknown argument: {other}")),
    };

    if let Some(extra) = iter.next() {
        return Err(format!("unexpected extra argument: {}", extra.as_ref()));
    }

    Ok(action)
}

fn run<I, S, W, E>(args: I, mut out: W, mut err: E) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
    W: Write,
    E: Write,
{
    match parse_args(args) {
        Ok(CliAction::Version) => {
            let _ = writeln!(out, "{}", vane_ui::ui_version_banner());
            ExitCode::SUCCESS
        }
        Ok(CliAction::Help) => {
            let _ = writeln!(
                out,
                "{}\n\nUsage: {} [OPTIONS]\n\nOptions:\n  -V, --version  Print version information\n  -h, --help     Print help",
                vane_core::version_line(),
                vane_core::APP_NAME,
            );
            ExitCode::SUCCESS
        }
        Ok(CliAction::Launch) => {
            let _ = writeln!(out, "{}", vane_ui::ui_version_banner());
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

    use super::{CliAction, parse_args, run};

    #[test]
    fn parses_version_and_help_flags() {
        assert_eq!(parse_args(["--version"]), Ok(CliAction::Version));
        assert_eq!(parse_args(["-V"]), Ok(CliAction::Version));
        assert_eq!(parse_args(["--help"]), Ok(CliAction::Help));
        assert_eq!(parse_args(["-h"]), Ok(CliAction::Help));
        assert_eq!(parse_args([""; 0]), Ok(CliAction::Launch));
    }

    #[test]
    fn rejects_unknown_and_extra_arguments() {
        assert!(parse_args(["--bogus"]).is_err());
        assert!(parse_args(["--version", "--help"]).is_err());
    }

    #[test]
    fn version_flag_writes_banner_and_succeeds() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(["--version"], &mut out, &mut err);
        assert_eq!(code, ExitCode::SUCCESS);
        assert_eq!(
            String::from_utf8_lossy(&out),
            format!("{}\n", vane_core::version_line())
        );
        assert!(err.is_empty(), "version output should not write to stderr");
    }

    #[test]
    fn unknown_flag_writes_error_and_fails() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(["--unknown"], &mut out, &mut err);
        assert_eq!(code, ExitCode::FAILURE);
        assert!(out.is_empty(), "failing parse should not write to stdout");
        assert!(
            String::from_utf8_lossy(&err).contains("--unknown"),
            "error message should name the rejected argument"
        );
    }
}
