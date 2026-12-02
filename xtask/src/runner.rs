//! Executes ordered static and full quality-gate checks for the Vane workspace.

use std::ffi::OsString;
use std::io::Write;
use std::path::Path;
use std::process::Command;

use crate::l10n;
use crate::layers;
use crate::panic as panic_check;
use crate::paths;
use crate::size::{self, AIM_LIMIT};
use crate::tokens;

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
    /// In-process crate dependency and import layer boundary check.
    Layers,
    /// In-process UI semantic color token check.
    Tokens,
    /// In-process Fluent `.ftl` syntax and locale parity check.
    L10n,
    /// In-process production `unwrap`/`expect`/`panic` check.
    Panic,
    /// In-process repo hygiene and forbidden path/decision-ID check.
    Paths,
}

impl Step {
    /// Short display label for logs and error reports.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::External { name, .. } => name,
            Self::Size => "size",
            Self::Layers => "layers",
            Self::Tokens => "tokens",
            Self::L10n => "l10n",
            Self::Panic => "panic",
            Self::Paths => "paths",
        }
    }
}

/// Build the ordered list of fast static checks for `scope`.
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
    steps.push(Step::Layers);
    steps.push(Step::Tokens);
    steps.push(Step::L10n);
    steps.push(Step::Panic);
    steps.push(Step::Paths);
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

/// Execute only the in-process crate layer boundary check.
pub fn run_layers_step<W, E>(workspace_root: &Path, out: &mut W, err: &mut E) -> Result<(), String>
where
    W: Write,
    E: Write,
{
    let report = layers::check_workspace(workspace_root)?;
    if !report.violations.is_empty() {
        for violation in &report.violations {
            let _ = writeln!(
                err,
                "layer violation: {}:{}: {}",
                violation.path, violation.line, violation.detail
            );
        }
        return Err(format!(
            "layers check failed: {} violation(s)",
            report.violations.len()
        ));
    }
    let _ = writeln!(out, "layers ok ({} files checked)", report.checked_files);
    Ok(())
}

/// Execute only the in-process UI semantic color token check.
pub fn run_tokens_step<W, E>(workspace_root: &Path, out: &mut W, err: &mut E) -> Result<(), String>
where
    W: Write,
    E: Write,
{
    let report = tokens::check_workspace(workspace_root)?;
    if !report.violations.is_empty() {
        for violation in &report.violations {
            let _ = writeln!(
                err,
                "token violation: {}:{}: hardcoded color `{}`",
                violation.path, violation.line, violation.token
            );
        }
        return Err(format!(
            "tokens check failed: {} hardcoded color(s)",
            report.violations.len()
        ));
    }
    let _ = writeln!(out, "tokens ok ({} files checked)", report.checked_files);
    Ok(())
}

/// Execute only the in-process Fluent `.ftl` localization check.
pub fn run_l10n_step<W, E>(workspace_root: &Path, out: &mut W, err: &mut E) -> Result<(), String>
where
    W: Write,
    E: Write,
{
    let report = l10n::check_workspace(workspace_root)?;
    if !report.violations.is_empty() {
        for violation in &report.violations {
            match violation.line {
                Some(line) => {
                    let _ = writeln!(
                        err,
                        "l10n violation: {}:{}: {}",
                        violation.path, line, violation.detail
                    );
                }
                None => {
                    let _ = writeln!(
                        err,
                        "l10n violation: {}: {}",
                        violation.path, violation.detail
                    );
                }
            }
        }
        return Err(format!(
            "l10n check failed: {} violation(s)",
            report.violations.len()
        ));
    }
    let _ = writeln!(
        out,
        "l10n ok ({} locale root(s), {} file(s) checked)",
        report.locale_roots, report.files_checked
    );
    Ok(())
}

/// Execute only the in-process production panic/unwrap check.
pub fn run_panic_step<W, E>(workspace_root: &Path, out: &mut W, err: &mut E) -> Result<(), String>
where
    W: Write,
    E: Write,
{
    let report = panic_check::check_workspace(workspace_root)?;
    if !report.violations.is_empty() {
        for violation in &report.violations {
            let _ = writeln!(
                err,
                "panic violation: {}:{}: prohibited `{}` in production code",
                violation.path, violation.line, violation.construct
            );
        }
        return Err(format!(
            "panic check failed: {} violation(s)",
            report.violations.len()
        ));
    }
    let _ = writeln!(out, "panic ok ({} files checked)", report.checked_files);
    Ok(())
}

/// Execute only the in-process repository hygiene check.
pub fn run_paths_step<W, E>(workspace_root: &Path, out: &mut W, err: &mut E) -> Result<(), String>
where
    W: Write,
    E: Write,
{
    let report = paths::check_workspace(workspace_root)?;
    if !report.violations.is_empty() {
        for violation in &report.violations {
            let _ = writeln!(
                err,
                "paths violation: {}:{}: forbidden {} `{}`",
                violation.path, violation.line, violation.rule, violation.matched
            );
        }
        return Err(format!(
            "paths check failed: {} violation(s)",
            report.violations.len()
        ));
    }
    let _ = writeln!(out, "paths ok ({} files checked)", report.checked_files);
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
        Step::Layers => run_layers_step(workspace_root, out, err),
        Step::Tokens => run_tokens_step(workspace_root, out, err),
        Step::L10n => run_l10n_step(workspace_root, out, err),
        Step::Panic => run_panic_step(workspace_root, out, err),
        Step::Paths => run_paths_step(workspace_root, out, err),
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
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    use crate::size::HARD_LIMIT;

    use super::{
        PlatformScope, Program, Step, gate_steps, run_l10n_step, run_layers_step, run_panic_step,
        run_paths_step, run_size_step, run_steps, run_tokens_step, static_steps,
    };

    fn make_temp_workspace(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "vane-runner-{label}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir_all(dir.join("crates/vane-core/src")).expect("create core src");
        fs::create_dir_all(dir.join("crates/vane-ui/src")).expect("create ui src");
        fs::create_dir_all(dir.join("crates/vane-app/src")).expect("create app src");
        fs::write(
            dir.join("crates/vane-core/Cargo.toml"),
            "[package]\nname = \"vane-core\"\n",
        )
        .expect("core toml");
        fs::write(
            dir.join("crates/vane-ui/Cargo.toml"),
            "[package]\nname = \"vane-ui\"\n[dependencies]\ngpui-kit = \"=0.9.1\"\nvane-core = { path = \"../vane-core\" }\n",
        )
        .expect("ui toml");
        fs::write(
            dir.join("crates/vane-app/Cargo.toml"),
            "[package]\nname = \"vane-app\"\n[dependencies]\nvane-core = { path = \"../vane-core\" }\nvane-ui = { path = \"../vane-ui\" }\n",
        )
        .expect("app toml");
        fs::write(dir.join("crates/vane-core/src/lib.rs"), "pub fn ok() {}\n").expect("core lib");
        fs::write(dir.join("crates/vane-ui/src/lib.rs"), "pub fn ui() {}\n").expect("ui lib");
        fs::write(dir.join("crates/vane-app/src/main.rs"), "fn main() {}\n").expect("app main");
        dir
    }

    #[test]
    fn full_static_and_gate_step_names_match_contract() {
        let static_names: Vec<&str> = static_steps(PlatformScope::Full)
            .iter()
            .map(Step::name)
            .collect();
        assert_eq!(
            static_names,
            vec![
                "fmt", "taplo", "typos", "size", "layers", "tokens", "l10n", "panic", "paths"
            ]
        );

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
                "layers",
                "tokens",
                "l10n",
                "panic",
                "paths",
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
        assert_eq!(
            static_names,
            vec!["fmt", "size", "layers", "tokens", "l10n", "panic", "paths"]
        );

        let gate_names: Vec<&str> = gate_steps(PlatformScope::Windows)
            .iter()
            .map(Step::name)
            .collect();
        assert_eq!(
            gate_names,
            vec![
                "fmt",
                "size",
                "layers",
                "tokens",
                "l10n",
                "panic",
                "paths",
                "clippy",
                "nextest",
                "doc-tests",
            ]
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

    fn assert_bad_policy_fixtures_fail(dir: &Path) {
        let mut out = Vec::new();
        let mut err = Vec::new();

        // 1. Oversized file -> Err
        let mut big = String::new();
        for i in 0..=HARD_LIMIT {
            big.push_str(&format!("pub const N_{i}: usize = {i};\n"));
        }
        fs::write(dir.join("crates/vane-core/src/big.rs"), &big).expect("write big.rs");
        assert!(
            run_size_step(dir, &mut out, &mut err).is_err(),
            "oversized file must fail"
        );
        fs::remove_file(dir.join("crates/vane-core/src/big.rs")).expect("rm big.rs");

        // 2. Layer violation -> Err
        fs::write(
            dir.join("crates/vane-core/src/lib.rs"),
            "use std::fs;\npub fn bad() { let _ = fs::read(\"a\"); }\n",
        )
        .expect("write bad layer");
        assert!(
            run_layers_step(dir, &mut out, &mut err).is_err(),
            "core OS import must fail"
        );
        fs::write(dir.join("crates/vane-core/src/lib.rs"), "pub fn ok() {}\n")
            .expect("restore core");

        // 3. Hardcoded UI color token -> Err
        fs::write(
            dir.join("crates/vane-ui/src/lib.rs"),
            "pub fn ui() { let _ = rgb(0x112233); }\n",
        )
        .expect("write bad token");
        assert!(
            run_tokens_step(dir, &mut out, &mut err).is_err(),
            "hardcoded rgb must fail"
        );
        fs::write(dir.join("crates/vane-ui/src/lib.rs"), "pub fn ui() {}\n").expect("restore ui");
    }

    fn assert_bad_l10n_panic_paths_fixtures_fail(dir: &Path) {
        let mut out = Vec::new();
        let mut err = Vec::new();

        // 4. Mismatched / invalid Fluent .ftl key -> Err
        fs::create_dir_all(dir.join("crates/vane-ui/locales/en-US")).expect("en-US");
        fs::create_dir_all(dir.join("crates/vane-ui/locales/ro-RO")).expect("ro-RO");
        fs::write(
            dir.join("crates/vane-ui/locales/en-US/main.ftl"),
            "greeting = Hello\n",
        )
        .expect("write en-US");
        fs::write(
            dir.join("crates/vane-ui/locales/ro-RO/main.ftl"),
            "other-key = Salut\n",
        )
        .expect("write ro-RO");
        assert!(
            run_l10n_step(dir, &mut out, &mut err).is_err(),
            "mismatched ftl keys must fail"
        );
        fs::write(
            dir.join("crates/vane-ui/locales/ro-RO/main.ftl"),
            "greeting = Salut\n",
        )
        .expect("fix ro-RO");

        // 5. Production unwrap/expect/panic -> Err
        fs::write(
            dir.join("crates/vane-core/src/lib.rs"),
            "pub fn bad() { let _ = Some(1).unwrap(); }\n",
        )
        .expect("write bad unwrap");
        assert!(
            run_panic_step(dir, &mut out, &mut err).is_err(),
            "production unwrap must fail"
        );
        fs::write(dir.join("crates/vane-core/src/lib.rs"), "pub fn ok() {}\n")
            .expect("restore core");

        // 6. Forbidden path / token / decision ID -> Err
        fs::write(
            dir.join("crates/vane-core/src/lib.rs"),
            "// Decision D136a from sidewise\npub fn ok() {}\n",
        )
        .expect("write bad paths");
        assert!(
            run_paths_step(dir, &mut out, &mut err).is_err(),
            "forbidden token/id must fail"
        );
        fs::write(dir.join("crates/vane-core/src/lib.rs"), "pub fn ok() {}\n")
            .expect("restore core");
    }

    #[test]
    fn policy_steps_fail_red_on_invalid_fixtures_and_pass_green_on_clean_tree() {
        let dir = make_temp_workspace("policy-fixtures");
        assert_bad_policy_fixtures_fail(&dir);
        assert_bad_l10n_panic_paths_fixtures_fail(&dir);

        let policy_steps = [
            Step::Size,
            Step::Layers,
            Step::Tokens,
            Step::L10n,
            Step::Panic,
            Step::Paths,
        ];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let res = run_steps("policy", &dir, &policy_steps, &mut out, &mut err);
        assert!(
            res.is_ok(),
            "clean fixture workspace must pass all policy steps, err: {:?}",
            String::from_utf8_lossy(&err)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn real_workspace_passes_all_in_process_policy_steps() {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask parent is workspace root");
        let policy_steps = [
            Step::Size,
            Step::Layers,
            Step::Tokens,
            Step::L10n,
            Step::Panic,
            Step::Paths,
        ];
        let mut out = Vec::new();
        let mut err = Vec::new();
        let res = run_steps("policy", workspace_root, &policy_steps, &mut out, &mut err);
        assert!(
            res.is_ok(),
            "real workspace must pass all policy steps, stderr:\n{}",
            String::from_utf8_lossy(&err)
        );
    }
}
