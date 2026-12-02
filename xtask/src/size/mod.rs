//! Enforces non-test Rust product code line limits across the workspace.
//!
//! Scans `crates/` and `xtask/`, honors justified overrides in
//! `size-exceptions.toml`, and reports aim notices (>450) and hard violations (>600).

mod count;

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub use count::count_code_lines;

/// Review signal ceiling for non-test Rust files.
pub const AIM_LIMIT: usize = 450;
/// Hard CI ceiling for non-test Rust files without an exception.
pub const HARD_LIMIT: usize = 600;
/// Maximum permitted limit for a documented exception in `size-exceptions.toml`.
pub const EXCEPTION_CEILING: usize = 1000;

/// One documented size exception from `size-exceptions.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeException {
    /// Workspace-relative POSIX-style path (e.g. `crates/vane-ui/src/view.rs`).
    pub path: String,
    /// Approved line ceiling, up to [`EXCEPTION_CEILING`].
    pub limit: usize,
    /// Non-blank justification for exceeding [`HARD_LIMIT`].
    pub reason: String,
}

/// Errors produced while loading or validating `size-exceptions.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SizeError {
    /// Syntax or schema failure in `size-exceptions.toml`.
    InvalidToml(String),
    /// Exception requests a limit above [`EXCEPTION_CEILING`].
    LimitAboveCeiling { path: String, limit: usize },
    /// Exception omits a non-blank justification.
    MissingReason { path: String },
    /// Two exceptions target the same file.
    DuplicatePath { path: String },
}

impl fmt::Display for SizeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidToml(msg) => write!(f, "invalid size-exceptions.toml: {msg}"),
            Self::LimitAboveCeiling { path, limit } => {
                write!(
                    f,
                    "{path}: exception limit {limit} exceeds ceiling {EXCEPTION_CEILING}"
                )
            }
            Self::MissingReason { path } => {
                write!(f, "{path}: exception requires a non-blank reason")
            }
            Self::DuplicatePath { path } => {
                write!(f, "{path}: duplicate size exception entry")
            }
        }
    }
}

/// A file that exceeds its effective hard line limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeViolation {
    /// Workspace-relative POSIX-style path.
    pub path: String,
    /// Counted non-test product code lines.
    pub lines: usize,
    /// Effective line limit that was exceeded.
    pub limit: usize,
}

/// A file between [`AIM_LIMIT`] and its effective hard limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeNotice {
    /// Workspace-relative POSIX-style path.
    pub path: String,
    /// Counted non-test product code lines.
    pub lines: usize,
    /// Effective hard line limit.
    pub limit: usize,
}

/// Summary produced by checking all non-test Rust files in a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SizeReport {
    /// Number of non-test Rust files inspected.
    pub checked_files: usize,
    /// Maximum counted line total across checked files.
    pub max_lines: usize,
    /// Files exceeding [`AIM_LIMIT`] but within their hard limit.
    pub aim_notices: Vec<SizeNotice>,
    /// Files exceeding their effective hard limit.
    pub violations: Vec<SizeViolation>,
}

/// Check non-test Rust file sizes under `workspace_root`.
pub fn check_workspace(workspace_root: &Path) -> Result<SizeReport, String> {
    let exceptions_path = workspace_root.join("size-exceptions.toml");
    let exceptions = if exceptions_path.is_file() {
        let raw = fs::read_to_string(&exceptions_path)
            .map_err(|err| format!("reading {}: {err}", exceptions_path.display()))?;
        parse_exceptions(&raw).map_err(|err| err.to_string())?
    } else {
        Vec::new()
    };

    let files = collect_rust_files(workspace_root)
        .map_err(|err| format!("scanning workspace Rust files: {err}"))?;
    evaluate_files(workspace_root, &files, &exceptions)
}

/// Evaluate a list of workspace-relative Rust paths against size limits.
pub fn evaluate_files(
    workspace_root: &Path,
    rel_paths: &[PathBuf],
    exceptions: &[SizeException],
) -> Result<SizeReport, String> {
    let mut limits: BTreeMap<String, usize> = BTreeMap::new();
    for exc in exceptions {
        limits.insert(normalize_rel_path(Path::new(&exc.path)), exc.limit);
    }

    let mut report = SizeReport {
        checked_files: 0,
        max_lines: 0,
        aim_notices: Vec::new(),
        violations: Vec::new(),
    };

    for rel in rel_paths {
        let full = workspace_root.join(rel);
        let source = fs::read_to_string(&full)
            .map_err(|err| format!("reading {}: {err}", full.display()))?;
        let lines = count_code_lines(&source);
        let key = normalize_rel_path(rel);
        let limit = limits.get(&key).copied().unwrap_or(HARD_LIMIT);

        report.checked_files += 1;
        report.max_lines = report.max_lines.max(lines);
        if lines > limit {
            report.violations.push(SizeViolation {
                path: key,
                lines,
                limit,
            });
        } else if lines > AIM_LIMIT {
            report.aim_notices.push(SizeNotice {
                path: key,
                lines,
                limit,
            });
        }
    }

    Ok(report)
}

/// Collect sorted workspace-relative paths of non-test Rust source files.
pub fn collect_rust_files(workspace_root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for root_name in ["crates", "xtask"] {
        let dir = workspace_root.join(root_name);
        if dir.is_dir() {
            walk_rust_dir(workspace_root, &dir, &mut found)?;
        }
    }
    found.sort();
    Ok(found)
}

fn walk_rust_dir(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            if !is_excluded_dir(entry.file_name().to_str()) {
                walk_rust_dir(root, &path, out)?;
            }
            continue;
        }
        if !file_type.is_file() || !is_product_rust_file(&path) {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_path_buf());
        }
    }
    Ok(())
}

fn is_excluded_dir(name: Option<&str>) -> bool {
    matches!(
        name,
        Some("target" | "tests" | "benches" | "examples" | ".git")
    )
}

fn is_product_rust_file(path: &Path) -> bool {
    let is_rs = path.extension().and_then(|ext| ext.to_str()) == Some("rs");
    if !is_rs {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name != "tests.rs" && !name.ends_with("_tests.rs") && !name.ends_with("_test.rs")
}

fn normalize_rel_path(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let parts: Vec<&str> = raw
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();
    parts.join("/")
}

#[derive(Default)]
struct RawException {
    path: Option<String>,
    limit: Option<usize>,
    reason: Option<String>,
}

/// Parse `[[exception]]` entries from `size-exceptions.toml`.
pub fn parse_exceptions(source: &str) -> Result<Vec<SizeException>, SizeError> {
    let mut entries = Vec::new();
    let mut seen_paths = BTreeMap::new();
    let mut current: Option<RawException> = None;

    for (index, raw_line) in source.lines().enumerate() {
        let line_no = index + 1;
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[exception]]" {
            if let Some(prev) = current.take() {
                push_validated_exception(prev, &mut seen_paths, &mut entries)?;
            }
            current = Some(RawException::default());
            continue;
        }
        let Some(active) = current.as_mut() else {
            return Err(SizeError::InvalidToml(format!(
                "line {line_no}: expected `[[exception]]` before `{line}`"
            )));
        };
        apply_exception_field(active, line, line_no)?;
    }

    if let Some(last) = current.take() {
        push_validated_exception(last, &mut seen_paths, &mut entries)?;
    }
    Ok(entries)
}

fn apply_exception_field(
    active: &mut RawException,
    line: &str,
    line_no: usize,
) -> Result<(), SizeError> {
    let Some((key, value)) = line.split_once('=') else {
        return Err(SizeError::InvalidToml(format!(
            "line {line_no}: expected `key = value`"
        )));
    };
    let key = key.trim();
    let value = value.trim();
    match key {
        "path" => active.path = Some(parse_toml_string(value, line_no)?),
        "reason" => active.reason = Some(parse_toml_string(value, line_no)?),
        "limit" => {
            let parsed = value.parse::<usize>().map_err(|err| {
                SizeError::InvalidToml(format!("line {line_no}: invalid limit `{value}`: {err}"))
            })?;
            active.limit = Some(parsed);
        }
        other => {
            return Err(SizeError::InvalidToml(format!(
                "line {line_no}: unknown field `{other}`"
            )));
        }
    }
    Ok(())
}

fn push_validated_exception(
    raw: RawException,
    seen: &mut BTreeMap<String, ()>,
    out: &mut Vec<SizeException>,
) -> Result<(), SizeError> {
    let Some(path) = raw.path.filter(|p| !p.trim().is_empty()) else {
        return Err(SizeError::InvalidToml(
            "exception entry missing `path`".to_string(),
        ));
    };
    let normalized = normalize_rel_path(Path::new(&path));
    if seen.insert(normalized.clone(), ()).is_some() {
        return Err(SizeError::DuplicatePath { path: normalized });
    }
    let Some(limit) = raw.limit else {
        return Err(SizeError::InvalidToml(format!(
            "{normalized}: exception entry missing `limit`"
        )));
    };
    if limit > EXCEPTION_CEILING {
        return Err(SizeError::LimitAboveCeiling {
            path: normalized,
            limit,
        });
    }
    let reason = raw.reason.unwrap_or_default();
    if reason.trim().is_empty() {
        return Err(SizeError::MissingReason { path: normalized });
    }
    out.push(SizeException {
        path: normalized,
        limit,
        reason,
    });
    Ok(())
}

pub(crate) fn strip_toml_comment(line: &str) -> &str {
    let mut in_string = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_string => escaped = true,
            '"' => in_string = !in_string,
            '#' if !in_string => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_toml_string(value: &str, line_no: usize) -> Result<String, SizeError> {
    let inner = value
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(|| {
            SizeError::InvalidToml(format!("line {line_no}: expected quoted string value"))
        })?;
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('"') => out.push('"'),
            Some('\\') => out.push('\\'),
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => {
                return Err(SizeError::InvalidToml(format!(
                    "line {line_no}: unsupported escape `\\{other}`"
                )));
            }
            None => {
                return Err(SizeError::InvalidToml(format!(
                    "line {line_no}: trailing backslash in string"
                )));
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{
        AIM_LIMIT, EXCEPTION_CEILING, HARD_LIMIT, SizeError, SizeException, check_workspace,
        parse_exceptions,
    };

    fn make_temp_dir(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("vane-xtask-{label}-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parses_valid_size_exceptions_and_normalizes_paths() {
        let toml = r#"
# Comment line
[[exception]]
path = "crates\\vane-ui\\src\\view.rs"
limit = 750
reason = "Single cohesive GPUI view"
"#;
        let parsed = parse_exceptions(toml).expect("valid exceptions");
        assert_eq!(
            parsed,
            vec![SizeException {
                path: "crates/vane-ui/src/view.rs".to_string(),
                limit: 750,
                reason: "Single cohesive GPUI view".to_string(),
            }]
        );
    }

    #[test]
    fn rejects_exception_above_ceiling_or_without_reason() {
        let too_high = format!(
            "[[exception]]\npath = \"crates/a.rs\"\nlimit = {}\nreason = \"big\"\n",
            EXCEPTION_CEILING + 1
        );
        assert!(matches!(
            parse_exceptions(&too_high),
            Err(SizeError::LimitAboveCeiling { .. })
        ));

        let no_reason = "[[exception]]\npath = \"crates/a.rs\"\nlimit = 700\nreason = \"   \"\n";
        assert!(matches!(
            parse_exceptions(no_reason),
            Err(SizeError::MissingReason { .. })
        ));
    }

    #[test]
    fn check_workspace_flags_oversized_file_and_honors_exception() {
        let dir = make_temp_dir("size-check");
        let src_dir = dir.join("crates/demo/src");
        fs::create_dir_all(&src_dir).expect("create crate src");

        let mut big = String::new();
        for i in 0..=HARD_LIMIT {
            big.push_str(&format!("pub const C_{i}: usize = {i};\n"));
        }
        fs::write(src_dir.join("big.rs"), &big).expect("write big.rs");

        // File in tests/ should be skipped even if huge.
        let tests_dir = dir.join("crates/demo/tests");
        fs::create_dir_all(&tests_dir).expect("create tests dir");
        fs::write(tests_dir.join("huge.rs"), &big).expect("write tests/huge.rs");

        let report = check_workspace(&dir).expect("check without exceptions");
        assert_eq!(report.checked_files, 1);
        assert_eq!(report.violations.len(), 1);
        assert_eq!(report.violations[0].path, "crates/demo/src/big.rs");
        assert_eq!(report.violations[0].lines, HARD_LIMIT + 1);

        // Adding a valid exception moves it from violation to aim notice.
        let exc = format!(
            "[[exception]]\npath = \"crates/demo/src/big.rs\"\nlimit = {}\nreason = \"test fixture\"\n",
            HARD_LIMIT + 10
        );
        fs::write(dir.join("size-exceptions.toml"), exc).expect("write exceptions");
        let report_with_exc = check_workspace(&dir).expect("check with exception");
        assert!(report_with_exc.violations.is_empty());
        assert_eq!(report_with_exc.aim_notices.len(), 1);
        assert!(report_with_exc.aim_notices[0].lines > AIM_LIMIT);

        let _ = fs::remove_dir_all(&dir);
    }
}
