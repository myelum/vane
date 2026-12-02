//! Executes ordered static and full quality-gate checks for the Vane workspace.

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::Command;

use crate::size::{self, AIM_LIMIT};

/// Selects which platform-specific checks run for a task invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlatformScope {
    /// Full Linux/Unix check suite (includes taplo, typos, cargo-deny, cargo-audit).
    Full,
    /// Windows-safe check subset (Linux CI owns taplo, typos, cargo-deny, cargo-audit).
    Windows,
}

impl PlatformScope {
    /// Return the default scope for the current host OS.
    #[must_use]
    pub const fn host_default() -> Self {
        if cfg!(windows) {
            Self::Windows
        } else {
            Self::Full
        }
    }
}

/// Executable launched by an external gate step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    /// Active `cargo` executable (`$CARGO` or `"cargo"`).
    Cargo,
    /// External binary looked up on `PATH`.
    Tool(&'static str),
}

/// One discrete check in `xtask static` or `xtask gate`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// External command run in the workspace root.
    External {
        name: &'static str,
        program: Program,
        args: &'static [&'static str],
    },
    /// In-process Rust product code size check (`size-exceptions.toml`).
    Size,
}

impl Step {
    /// Short display label for logs and error reports.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::External { name, .. } => name,
            Self::Size => "size",
        }
    }
}

/// Build the ordered list of fast static checks for `scope`.
///
/// Future policy checks (`layers`, `tokens`, `l10n`, `paths`) plug in here.
#[must_use]
pub fn static_steps(scope: PlatformScope) -> Vec<Step> {
    let mut steps = vec![Step::External {
        name: "fmt",
        program: Program::Cargo,
        args: &["fmt", "--all", "--check"],
    }];

    if scope == PlatformScope::Full {
        steps.push(Step::External {
            name: "taplo",
            program: Program::Tool("taplo"),
            args: &["check"],
        });
        steps.push(Step::External {
            name: "typos",
            program: Program::Tool("typos"),
            args: &[],
        });
    }

    steps.push(Step::Size);
    steps
}

/// Build the ordered list of full quality-gate checks for `scope`.
#[must_use]
pub fn gate_steps(scope: PlatformScope) -> Vec<Step> {
    let mut steps = static_steps(scope);
    steps.push(Step::External {
        name: "clippy",
        program: Program::Cargo,
        args: &[
            "clippy",
            "--locked",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings",
        ],
    });

    if scope == PlatformScope::Full {
        steps.push(Step::External {
            name: "deny",
            program: Program::Cargo,
            args: &["deny", "--locked", "check"],
        });
        steps.push(Step::External {
            name: "audit",
            program: Program::Cargo,
            args: &["audit"],
        });
    }

    steps.push(Step::External {
        name: "nextest",
        program: Program::Cargo,
        args: &["nextest", "run", "--locked", "--workspace"],
    });
    steps.push(Step::External {
        name: "doc-tests",
        program: Program::Cargo,
        args: &["test", "--locked", "--doc", "--workspace"],
    });

    steps
}

/// Execute `steps` in order from `workspace_root`, stopping at the first failure.
pub fn run_steps<W, E>(
    label: &str,
    workspace_root: &Path,
    steps: &[Step],
    out: &mut W,
    err: &mut E,
) -> Result<(), String>
where
    W: Write,
    E: Write,
{
    for step in steps {
        let _ = writeln!(out, "==> xtask {label}: {}", step.name());
        run_single_step(workspace_root, step, out, err)?;
    }
    let _ = writeln!(out, "xtask {label}: ok ({} checks passed)", steps.len());
    Ok(())
}

/// Execute only the in-process Rust file size check and print its summary.
pub fn run_size_step<W, E>(workspace_root: &Path, out: &mut W, err: &mut E) -> Result<(), String>
where
    W: Write,
    E: Write,
{
    let report = size::check_workspace(workspace_root)?;
    for notice in &report.aim_notices {
        let _ = writeln!(
            out,
            "note: {}: {} lines (aim <= {AIM_LIMIT}, hard limit {})",
            notice.path, notice.lines, notice.limit
        );
    }
    if !report.violations.is_empty() {
        for violation in &report.violations {
            let _ = writeln!(
                err,
                "size violation: {}: {} lines (limit {})",
                violation.path, violation.lines, violation.limit
            );
        }
        return Err(format!(
            "size check failed: {} file(s) exceed line limits",
            report.violations.len()
        ));
    }
    let _ = writeln!(
        out,
        "size ok ({} files checked, max {} lines)",
        report.checked_files, report.max_lines
    );
    Ok(())
}

fn run_single_step<W, E>(
    workspace_root: &Path,
    step: &Step,
    out: &mut W,
    err: &mut E,
) -> Result<(), String>
where
    W: Write,
    E: Write,
{
    match step {
        Step::Size => run_size_step(workspace_root, out, err),
        Step::External {
            name,
            program,
            args,
        } => run_external(workspace_root, name, *program, args),
    }
}

fn run_external(
    workspace_root: &Path,
    name: &str,
    program: Program,
    args: &[&str],
) -> Result<(), String> {
    let bin = resolve_program(program);
    let status = Command::new(&bin)
        .args(args)
        .current_dir(workspace_root)
        .status()
        .map_err(|err| {
            format!(
                "step `{name}` failed to launch `{}`: {err}",
                bin.to_string_lossy()
            )
        })?;

    if status.success() {
        Ok(())
    } else {
        Err(format!("step `{name}` failed with status {status}"))
    }
}

fn resolve_program(program: Program) -> OsString {
    match program {
        Program::Cargo => std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo")),
        Program::Tool(name) => OsString::from(name),
    }
}

#[cfg(test)]
mod tests {
    use super::{PlatformScope, Program, Step, gate_steps, static_steps};

    #[test]
    fn full_static_and_gate_step_names_match_contract() {
        let static_names: Vec<&str> = static_steps(PlatformScope::Full)
            .iter()
            .map(Step::name)
            .collect();
        assert_eq!(static_names, vec!["fmt", "taplo", "typos", "size"]);

        let gate_names: Vec<&str> = gate_steps(PlatformScope::Full)
            .iter()
            .map(Step::name)
            .collect();
        assert_eq!(
            gate_names,
            vec![
                "fmt",
                "taplo",
                "typos",
                "size",
                "clippy",
                "deny",
                "audit",
                "nextest",
                "doc-tests",
            ]
        );
    }

    #[test]
    fn windows_scope_skips_linux_owned_tools() {
        let static_names: Vec<&str> = static_steps(PlatformScope::Windows)
            .iter()
            .map(Step::name)
            .collect();
        assert_eq!(static_names, vec!["fmt", "size"]);

        let gate_names: Vec<&str> = gate_steps(PlatformScope::Windows)
            .iter()
            .map(Step::name)
            .collect();
        assert_eq!(
            gate_names,
            vec!["fmt", "size", "clippy", "nextest", "doc-tests"]
        );
    }

    #[test]
    fn cargo_build_and_test_steps_pass_locked() {
        let locked_steps = ["clippy", "deny", "nextest", "doc-tests"];
        let all_steps = gate_steps(PlatformScope::Full)
            .into_iter()
            .chain(gate_steps(PlatformScope::Windows));

        for step in all_steps {
            let Step::External {
                name,
                program: Program::Cargo,
                args,
            } = step
            else {
                continue;
            };
            if locked_steps.contains(&name) {
                assert!(
                    args.contains(&"--locked"),
                    "cargo step `{name}` must pass --locked"
                );
            }
        }
    }
}
