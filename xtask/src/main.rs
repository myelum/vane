//! Workspace automation tasks for Vane.
//!
//! Exposes `static` (fast static and policy checks), `gate` (full quality gate),
//! and individual policy commands (`size`, `layers`, `tokens`, `l10n`, `panic`,
//! `paths`) with host-aware `--windows` scoping.

mod l10n;
mod layers;
mod panic;
mod paths;
mod runner;
mod rust_scan;
mod size;
mod tokens;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use runner::{
    PlatformScope, gate_steps, run_l10n_step, run_layers_step, run_panic_step, run_paths_step,
    run_size_step, run_steps, run_tokens_step, static_steps,
};

#[derive(Debug, PartialEq, Eq)]
enum Task {
    Help,
    Static(PlatformScope),
    Gate(PlatformScope),
    Size,
    Layers,
    Tokens,
    L10n,
    Panic,
    Paths,
}

fn parse_task<I, S>(args: I, default_scope: PlatformScope) -> Result<Task, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        return Ok(Task::Help);
    };

    let command = first.as_ref();
    let rest: Vec<String> = iter.map(|arg| arg.as_ref().to_string()).collect();

    match command {
        "-h" | "--help" | "help" => {
            reject_extra_args(&rest)?;
            Ok(Task::Help)
        }
        "static" => Ok(Task::Static(parse_scope_flags(&rest, default_scope)?)),
        "gate" => Ok(Task::Gate(parse_scope_flags(&rest, default_scope)?)),
        "size" => {
            reject_extra_args(&rest)?;
            Ok(Task::Size)
        }
        "layers" => {
            reject_extra_args(&rest)?;
            Ok(Task::Layers)
        }
        "tokens" => {
            reject_extra_args(&rest)?;
            Ok(Task::Tokens)
        }
        "l10n" => {
            reject_extra_args(&rest)?;
            Ok(Task::L10n)
        }
        "panic" => {
            reject_extra_args(&rest)?;
            Ok(Task::Panic)
        }
        "paths" => {
            reject_extra_args(&rest)?;
            Ok(Task::Paths)
        }
        other => Err(format!("unknown xtask command: {other}")),
    }
}

fn parse_scope_flags(
    args: &[String],
    default_scope: PlatformScope,
) -> Result<PlatformScope, String> {
    let mut scope = default_scope;
    for arg in args {
        match arg.as_str() {
            "--windows" => scope = PlatformScope::Windows,
            other => return Err(format!("unexpected extra argument: {other}")),
        }
    }
    Ok(scope)
}

fn reject_extra_args(args: &[String]) -> Result<(), String> {
    if let Some(extra) = args.first() {
        return Err(format!("unexpected extra argument: {extra}"));
    }
    Ok(())
}

fn find_workspace_root() -> Result<PathBuf, String> {
    if let Ok(cwd) = std::env::current_dir()
        && let Some(root) = walk_up_for_workspace(&cwd)
    {
        return Ok(root);
    }

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    if let Some(parent) = manifest_dir.parent()
        && is_workspace_root(parent)
    {
        return Ok(parent.to_path_buf());
    }

    Err("could not locate workspace root Cargo.toml with [workspace]".to_string())
}

fn walk_up_for_workspace(start: &Path) -> Option<PathBuf> {
    let mut current = Some(start);
    while let Some(dir) = current {
        if is_workspace_root(dir) {
            return Some(dir.to_path_buf());
        }
        current = dir.parent();
    }
    None
}

fn is_workspace_root(dir: &Path) -> bool {
    let manifest = dir.join("Cargo.toml");
    fs::read_to_string(manifest)
        .map(|content| content.contains("[workspace]"))
        .unwrap_or(false)
}

fn print_help<W: Write>(out: &mut W) {
    let _ = writeln!(
        out,
        "Usage: cargo xtask <COMMAND> [OPTIONS]\n\
         \n\
         Commands:\n  \
         static [--windows]  Run fast static checks (fmt, taplo, typos, size, layers, tokens, l10n, panic, paths)\n  \
         gate [--windows]    Run full workspace quality gate (static + clippy, deny, audit, nextest, doc-tests)\n  \
         size                Check non-test Rust file size limits\n  \
         layers              Check crate dependency and import layer boundaries\n  \
         tokens              Check UI source files for hardcoded color literals\n  \
         l10n                Check Fluent .ftl syntax and locale key parity\n  \
         panic               Check workspace crates for production unwrap/expect/panic calls\n  \
         paths               Check repository hygiene and forbidden strings/decision IDs\n  \
         help                Show this help message\n\
         \n\
         Options:\n  \
         --windows           Run only Windows-safe checks (skips Linux-owned taplo, typos, deny, audit)"
    );
}

fn run<I, S, W, E>(args: I, default_scope: PlatformScope, mut out: W, mut err: E) -> ExitCode
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
    W: Write,
    E: Write,
{
    let task = match parse_task(args, default_scope) {
        Ok(task) => task,
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            return ExitCode::FAILURE;
        }
    };

    if task == Task::Help {
        print_help(&mut out);
        return ExitCode::SUCCESS;
    }

    let root = match find_workspace_root() {
        Ok(root) => root,
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            return ExitCode::FAILURE;
        }
    };

    let result = match task {
        Task::Help => Ok(()),
        Task::Static(scope) => {
            let steps = static_steps(scope);
            run_steps("static", &root, &steps, &mut out, &mut err)
        }
        Task::Gate(scope) => {
            let steps = gate_steps(scope);
            run_steps("gate", &root, &steps, &mut out, &mut err)
        }
        Task::Size => run_size_step(&root, &mut out, &mut err),
        Task::Layers => run_layers_step(&root, &mut out, &mut err),
        Task::Tokens => run_tokens_step(&root, &mut out, &mut err),
        Task::L10n => run_l10n_step(&root, &mut out, &mut err),
        Task::Panic => run_panic_step(&root, &mut out, &mut err),
        Task::Paths => run_paths_step(&root, &mut out, &mut err),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            let _ = writeln!(err, "error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    let stdout = io::stdout();
    let stderr = io::stderr();
    run(
        std::env::args().skip(1),
        PlatformScope::host_default(),
        stdout.lock(),
        stderr.lock(),
    )
}

#[cfg(test)]
mod tests {
    use std::process::ExitCode;

    use crate::runner::PlatformScope;

    use super::{Task, parse_task, run};

    #[test]
    fn parses_known_subcommands_and_windows_flag() {
        assert_eq!(
            parse_task(["static"], PlatformScope::Full),
            Ok(Task::Static(PlatformScope::Full))
        );
        assert_eq!(
            parse_task(["static", "--windows"], PlatformScope::Full),
            Ok(Task::Static(PlatformScope::Windows))
        );
        assert_eq!(
            parse_task(["gate"], PlatformScope::Full),
            Ok(Task::Gate(PlatformScope::Full))
        );
        assert_eq!(
            parse_task(["gate", "--windows"], PlatformScope::Full),
            Ok(Task::Gate(PlatformScope::Windows))
        );
        assert_eq!(parse_task(["size"], PlatformScope::Full), Ok(Task::Size));
        assert_eq!(parse_task(["--help"], PlatformScope::Full), Ok(Task::Help));
        assert_eq!(parse_task(["-h"], PlatformScope::Full), Ok(Task::Help));
        assert_eq!(parse_task([""; 0], PlatformScope::Full), Ok(Task::Help));
    }

    #[test]
    fn rejects_invalid_flags_and_unknown_subcommands() {
        assert!(parse_task(["unknown"], PlatformScope::Full).is_err());
        assert!(parse_task(["size", "--windows"], PlatformScope::Full).is_err());
        assert!(parse_task(["gate", "--bogus"], PlatformScope::Full).is_err());
        assert!(parse_task(["help", "extra"], PlatformScope::Full).is_err());
    }

    #[test]
    fn help_output_advertises_static_gate_and_size() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(["--help"], PlatformScope::Full, &mut out, &mut err);
        assert_eq!(code, ExitCode::SUCCESS);
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("\n  static"), "help must list static command");
        assert!(text.contains("\n  gate"), "help must list gate command");
        assert!(text.contains("\n  size"), "help must list size command");
    }

    #[test]
    fn rejects_unknown_subcommand_at_runtime() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(["unknown"], PlatformScope::Full, &mut out, &mut err);
        assert_eq!(code, ExitCode::FAILURE);
        assert!(String::from_utf8_lossy(&err).contains("unknown"));
    }
}
