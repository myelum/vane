//! Enforces public repository hygiene across tracked workspace files.
//!
//! Rejects forbidden internal names, host mount paths, worktree paths, and
//! internal decision IDs while self-exempting only `#[cfg(test)]` blocks inside
//! `xtask/src/`.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::rust_scan::{is_ident_byte, normalize_rel_path, product_raw_lines};

/// One repo hygiene violation found in a workspace file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathViolation {
    /// Workspace-relative POSIX path where the violation occurred.
    pub path: String,
    /// 1-based line number in the file.
    pub line: usize,
    /// Matched forbidden token or decision ID.
    pub matched: String,
    /// Rule name that triggered the violation.
    pub rule: &'static str,
}

/// Summary of the workspace repo hygiene check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathReport {
    /// Number of workspace text files inspected.
    pub checked_files: usize,
    /// Detected repo hygiene violations.
    pub violations: Vec<PathViolation>,
}

const FORBIDDEN_LITERALS: &[(&str, &str)] = &[
    (concat!("side", "wise"), "internal-name"),
    (concat!("navo-", "shell"), "internal-crate"),
    (concat!("navo_", "shell"), "internal-crate"),
    (concat!("/m", "nt/"), "host-path"),
];

const WORKTREE_MARKER: &str = concat!(".cr", "ew");

const BINARY_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "ico", "bmp", "webp", "ttf", "otf", "woff", "woff2", "zst", "gz",
    "zip", "exe", "dll", "pdb", "so", "dylib", "rlib", "rmeta", "bin",
];

/// Scan workspace files under `workspace_root` for forbidden strings and IDs.
pub fn check_workspace(workspace_root: &Path) -> Result<PathReport, String> {
    let ignored_root_dirs = load_ignored_root_dirs(workspace_root)?;
    let mut files = Vec::new();
    walk_workspace(
        workspace_root,
        workspace_root,
        &ignored_root_dirs,
        &mut files,
    )
    .map_err(|err| format!("scanning workspace files: {err}"))?;
    files.sort();

    let mut report = PathReport {
        checked_files: 0,
        violations: Vec::new(),
    };

    for rel in files {
        let full = workspace_root.join(&rel);
        let Ok(bytes) = fs::read(&full) else {
            return Err(format!("reading {}", full.display()));
        };
        if bytes.iter().take(8192).any(|&b| b == 0) {
            continue;
        }
        let Ok(content) = String::from_utf8(bytes) else {
            continue;
        };

        let rel_str = normalize_rel_path(&rel);
        report.checked_files += 1;

        if is_xtask_rust_source(&rel_str) {
            for (line_no, line) in product_raw_lines(&content) {
                scan_line(&rel_str, line_no, line, &mut report.violations);
            }
        } else {
            for (idx, line) in content.lines().enumerate() {
                scan_line(&rel_str, idx + 1, line, &mut report.violations);
            }
        }
    }

    Ok(report)
}

fn load_ignored_root_dirs(workspace_root: &Path) -> Result<BTreeSet<String>, String> {
    let mut dirs = BTreeSet::from([
        ".git".to_string(),
        "target".to_string(),
        "node_modules".to_string(),
        "vm-dist".to_string(),
    ]);
    let gitignore = workspace_root.join(".gitignore");
    if !gitignore.is_file() {
        return Ok(dirs);
    }
    let raw = fs::read_to_string(&gitignore)
        .map_err(|err| format!("reading {}: {err}", gitignore.display()))?;
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
            continue;
        }
        if let Some(dir_entry) = trimmed.strip_suffix('/') {
            let clean = dir_entry.trim_start_matches('/');
            if !clean.is_empty() && !clean.contains('/') && !clean.contains('*') {
                dirs.insert(clean.to_string());
            }
        }
    }
    Ok(dirs)
}

fn walk_workspace(
    root: &Path,
    dir: &Path,
    ignored_root_dirs: &BTreeSet<String>,
    out: &mut Vec<PathBuf>,
) -> io::Result<()> {
    let is_root = dir == root;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_str().unwrap_or_default();
        if file_type.is_dir() {
            if matches!(name_str, ".git" | "target")
                || (is_root && ignored_root_dirs.contains(name_str))
            {
                continue;
            }
            walk_workspace(root, &path, ignored_root_dirs, out)?;
            continue;
        }
        if !file_type.is_file() || is_skipped_file(name_str, &path) {
            continue;
        }
        if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_path_buf());
        }
    }
    Ok(())
}

fn is_skipped_file(name: &str, path: &Path) -> bool {
    if name == ".git"
        || name.ends_with(".log")
        || name == ".env"
        || name.starts_with(".env.")
        || name == ".DS_Store"
        || name == "Thumbs.db"
    {
        return true;
    }
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            BINARY_EXTENSIONS
                .iter()
                .any(|bin| ext.eq_ignore_ascii_case(bin))
        })
}

fn is_xtask_rust_source(rel_path: &str) -> bool {
    rel_path.starts_with("xtask/src/") && rel_path.ends_with(".rs")
}

fn scan_line(rel_path: &str, line_no: usize, line: &str, violations: &mut Vec<PathViolation>) {
    let lower = line.to_ascii_lowercase();
    for &(needle, rule) in FORBIDDEN_LITERALS {
        if lower.contains(needle) {
            violations.push(PathViolation {
                path: rel_path.to_string(),
                line: line_no,
                matched: needle.to_string(),
                rule,
            });
        }
    }
    if contains_worktree_marker(&lower) {
        violations.push(PathViolation {
            path: rel_path.to_string(),
            line: line_no,
            matched: WORKTREE_MARKER.to_string(),
            rule: "worktree-path",
        });
    }
    for decision_id in find_decision_ids(line) {
        violations.push(PathViolation {
            path: rel_path.to_string(),
            line: line_no,
            matched: decision_id,
            rule: "decision-id",
        });
    }
}

fn contains_worktree_marker(lower_line: &str) -> bool {
    let bytes = lower_line.as_bytes();
    let mut start = 0;
    while let Some(pos) = lower_line[start..].find(WORKTREE_MARKER) {
        let abs = start + pos;
        let end = abs + WORKTREE_MARKER.len();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if right_ok {
            return true;
        }
        start = end;
    }
    false
}

/// Match internal decision IDs matching `\bD\d{2,4}[a-z]?\b`.
fn find_decision_ids(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut matches = Vec::new();
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] != b'D' {
            idx += 1;
            continue;
        }
        let left_boundary = idx == 0 || !is_ident_byte(bytes[idx - 1]);
        if !left_boundary {
            idx += 1;
            continue;
        }
        let mut end = idx + 1;
        while end < bytes.len() && bytes[end].is_ascii_digit() {
            end += 1;
        }
        let digits = end - (idx + 1);
        if !(2..=4).contains(&digits) {
            idx += 1;
            continue;
        }
        if end < bytes.len() && bytes[end].is_ascii_lowercase() {
            end += 1;
        }
        let right_boundary = end == bytes.len() || !is_ident_byte(bytes[end]);
        if right_boundary {
            matches.push(line[idx..end].to_string());
            idx = end;
        } else {
            idx += 1;
        }
    }
    matches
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
            std::env::temp_dir().join(format!("vane-paths-{label}-{}-{stamp}", std::process::id()));
        fs::create_dir_all(dir.join("crates/vane-core/src")).expect("create core src");
        fs::write(dir.join(".gitignore"), "target/\n/plans/\n").expect("write .gitignore");
        dir
    }

    #[test]
    fn clean_workspace_and_gitignored_plans_pass_paths_check() {
        let dir = make_temp_workspace("clean");
        fs::write(
            dir.join("crates/vane-core/src/lib.rs"),
            "// D1 and D3D11 are fine; no forbidden names.\npub const OK: &str = \"vane\";\n",
        )
        .expect("write clean lib.rs");
        // Worktree `.git` pointer files must be skipped.
        fs::write(
            dir.join(".git"),
            "gitdir: /mnt/Sabrent/homelab/vane/.git/worktrees/vane-f3\n",
        )
        .expect("write .git file");
        // Gitignored plans/ should be skipped.
        fs::create_dir_all(dir.join("plans")).expect("create plans");
        fs::write(
            dir.join("plans/notes.md"),
            "sidewise navo-shell /mnt/Sabrent .crew D136a\n",
        )
        .expect("write ignored plan");
        // xtask test fixtures inside #[cfg(test)] are exempt.
        fs::create_dir_all(dir.join("xtask/src")).expect("create xtask src");
        fs::write(
            dir.join("xtask/src/example.rs"),
            "pub fn ok() {}\n#[cfg(test)]\nmod tests {\n    const SAMPLE: &str = \"sidewise D136a /mnt/x\";\n}\n",
        )
        .expect("write xtask example");

        let report = check_workspace(&dir).expect("clean paths check");
        assert!(
            report.violations.is_empty(),
            "expected no violations, got: {:?}",
            report.violations
        );
        assert!(report.checked_files >= 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_forbidden_strings_and_decision_ids_in_tracked_files() {
        let dir = make_temp_workspace("bad");
        fs::write(
            dir.join("crates/vane-core/src/lib.rs"),
            "// Reference to Sidewise and navo-shell\n\
             pub const A: &str = \"/mnt/Sabrent/homelab/.crew/vane\";\n\
             // See decision D136a and D162.\n",
        )
        .expect("write leaking lib.rs");

        let report = check_workspace(&dir).expect("paths check report");
        assert!(
            report.violations.len() >= 6,
            "expected >= 6 violations (sidewise, navo-shell, /mnt/, .crew, D136a, D162), got: {:?}",
            report.violations
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_leaks_inside_crate_tests_and_xtask_non_test_code() {
        let dir = make_temp_workspace("strict");
        fs::write(
            dir.join("crates/vane-core/src/lib.rs"),
            "#[cfg(test)]\nmod tests { const LEAK: &str = \"D136a\"; }\n",
        )
        .expect("write crate test leak");
        fs::create_dir_all(dir.join("xtask/src")).expect("create xtask src");
        fs::write(
            dir.join("xtask/src/leak.rs"),
            "pub const LEAK: &str = \"sidewise\";\n",
        )
        .expect("write xtask product leak");

        let report = check_workspace(&dir).expect("strict paths report");
        assert_eq!(
            report.violations.len(),
            2,
            "expected leaks in crate tests and xtask non-test code to fail, got: {:?}",
            report.violations
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
