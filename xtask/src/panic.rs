//! Enforces zero production `unwrap`, `expect`, `panic`, `todo`, and
//! `unimplemented` calls across workspace crates.
//!
//! Excludes `#[cfg(test)]` / `#[test]` items, `tests/` directories, test files,
//! and dedicated dev/test fixture files.

use std::fs;
use std::path::Path;

use crate::rust_scan::{
    ScanMode, collect_rust_files_under, is_ident_byte, normalize_rel_path, scan_rust,
};

/// One prohibited panic/unwrap call found in production Rust code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanicViolation {
    /// Workspace-relative POSIX path where the violation occurred.
    pub path: String,
    /// 1-based line number in the file.
    pub line: usize,
    /// Offending construct (e.g. `.unwrap()`, `.expect()`, `panic!`).
    pub construct: &'static str,
}

/// Summary of the production panic/unwrap static check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanicReport {
    /// Number of product Rust files inspected.
    pub checked_files: usize,
    /// Detected violations in production code.
    pub violations: Vec<PanicViolation>,
}

const PANIC_MACROS: &[(&str, &str)] = &[
    ("panic", "panic!"),
    ("todo", "todo!"),
    ("unimplemented", "unimplemented!"),
];

const PANIC_METHODS: &[(&str, &str)] = &[("unwrap", ".unwrap()"), ("expect", ".expect()")];

/// Check workspace crates under `workspace_root` for production panic/unwrap calls.
pub fn check_workspace(workspace_root: &Path) -> Result<PanicReport, String> {
    let crates_dir = workspace_root.join("crates");
    if !crates_dir.is_dir() {
        return Err(format!(
            "panic check failed: missing crates directory at {}",
            crates_dir.display()
        ));
    }

    let mut files = Vec::new();
    for root_name in ["crates", "xtask"] {
        let dir = workspace_root.join(root_name);
        if dir.is_dir() {
            let found =
                collect_rust_files_under(workspace_root, &dir, &is_excluded_dir, &is_excluded_file)
                    .map_err(|err| format!("scanning {}: {err}", dir.display()))?;
            files.extend(found);
        }
    }
    files.sort();

    let mut report = PanicReport {
        checked_files: 0,
        violations: Vec::new(),
    };

    for rel in files {
        let full = workspace_root.join(&rel);
        let source = fs::read_to_string(&full)
            .map_err(|err| format!("reading {}: {err}", full.display()))?;
        let rel_str = normalize_rel_path(&rel);
        report.checked_files += 1;
        scan_product_file(&rel_str, &source, &mut report.violations);
    }

    Ok(report)
}

fn is_excluded_dir(name: &str) -> bool {
    matches!(
        name,
        "target"
            | "tests"
            | "benches"
            | "examples"
            | ".git"
            | "fixtures"
            | "test_fixtures"
            | "testdata"
    )
}

fn is_excluded_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == "tests.rs"
        || name.ends_with("_tests.rs")
        || name.ends_with("_test.rs")
        || name == "fixtures.rs"
        || name.ends_with("_fixture.rs")
        || name.ends_with("_fixtures.rs")
}

fn scan_product_file(rel_path: &str, source: &str, violations: &mut Vec<PanicViolation>) {
    let mut prev_ended_with_dot = false;
    for line in scan_rust(source, ScanMode::ProductOnly) {
        for &(method, label) in PANIC_METHODS {
            if has_method_call(&line.code, method, prev_ended_with_dot) {
                violations.push(PanicViolation {
                    path: rel_path.to_string(),
                    line: line.line_no,
                    construct: label,
                });
            }
        }
        for &(macro_name, label) in PANIC_MACROS {
            if has_macro_invocation(&line.code, macro_name) {
                violations.push(PanicViolation {
                    path: rel_path.to_string(),
                    line: line.line_no,
                    construct: label,
                });
            }
        }
        let trimmed = line.code.trim_end();
        if !trimmed.is_empty() {
            prev_ended_with_dot = trimmed.ends_with('.');
        }
    }
}

fn has_method_call(code: &str, method: &str, prev_ended_with_dot: bool) -> bool {
    let bytes = code.as_bytes();
    let mut start = 0;
    while let Some(pos) = code[start..].find(method) {
        let abs = start + pos;
        let end = abs + method.len();
        let left_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            let before = code[..abs].trim_end();
            let has_dot = before.ends_with('.') || (before.is_empty() && prev_ended_with_dot);
            let after = code[end..].trim_start();
            if has_dot && after.starts_with('(') {
                return true;
            }
        }
        start = end;
    }
    false
}

fn has_macro_invocation(code: &str, name: &str) -> bool {
    let bytes = code.as_bytes();
    let mut start = 0;
    while let Some(pos) = code[start..].find(name) {
        let abs = start + pos;
        let end = abs + name.len();
        let bounded = (abs == 0 || !is_ident_byte(bytes[abs - 1]))
            && (end == bytes.len() || !is_ident_byte(bytes[end]));
        if bounded && starts_macro_bang(&code[end..]) {
            return true;
        }
        start = end;
    }
    false
}

fn starts_macro_bang(after_name: &str) -> bool {
    let Some(after_bang) = after_name.trim_start().strip_prefix('!') else {
        return false;
    };
    let delim = after_bang.trim_start();
    delim.starts_with('(') || delim.starts_with('[') || delim.starts_with('{')
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::check_workspace;

    fn make_temp_workspace(label: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("vane-panic-{label}-{}-{stamp}", std::process::id()));
        fs::create_dir_all(dir.join("crates/vane-core/src")).expect("create core src");
        dir
    }

    #[test]
    fn clean_production_code_with_tests_and_fixtures_passes() {
        let dir = make_temp_workspace("clean");
        fs::write(
            dir.join("crates/vane-core/src/lib.rs"),
            "#[expect(clippy::cast_possible_truncation, reason = \"safe\")]\n\
             pub fn safe(v: Option<u32>) -> u32 {\n\
                 // .unwrap() and panic!() in comments are ignored\n\
                 let _msg = \"never call .expect() or todo!()\";\n\
                 v.unwrap_or(0)\n\
             }\n\
             #[cfg(test)]\n\
             mod tests {\n\
                 #[test]\n\
                 fn allows_test_unwrap() {\n\
                     assert_eq!(Some(1).unwrap(), 1);\n\
                     let _ = Some(2).expect(\"ok in test\");\n\
                 }\n\
             }\n",
        )
        .expect("write clean lib.rs");
        fs::create_dir_all(dir.join("crates/vane-core/src/fixtures")).expect("create fixtures");
        fs::write(
            dir.join("crates/vane-core/src/fixtures/sample.rs"),
            "pub fn fixture() { Some(1).unwrap(); }\n",
        )
        .expect("write fixture");

        let report = check_workspace(&dir).expect("clean panic check");
        assert!(
            report.violations.is_empty(),
            "expected no violations, got: {:?}",
            report.violations
        );
        assert_eq!(report.checked_files, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_production_unwrap_expect_panic_todo_and_unimplemented() {
        let dir = make_temp_workspace("bad");
        fs::write(
            dir.join("crates/vane-core/src/lib.rs"),
            "pub fn bad(v: Option<u32>) -> u32 {\n\
                 let _a = v.unwrap();\n\
                 let _b = v.expect(\"boom\");\n\
                 if _a == 0 { panic!(\"zero\"); }\n\
                 if _b == 1 { todo!(); }\n\
                 unimplemented!(\"later\")\n\
             }\n",
        )
        .expect("write bad lib.rs");

        let report = check_workspace(&dir).expect("panic check report");
        assert_eq!(
            report.violations.len(),
            5,
            "expected 5 violations (unwrap, expect, panic, todo, unimplemented), got: {:?}",
            report.violations
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
