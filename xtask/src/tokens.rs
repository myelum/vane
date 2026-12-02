//! Enforces semantic color token usage inside `crates/vane-ui/src/`.
//!
//! Rejects hardcoded color literals (`rgb(`, `rgba(`, `hsla(`, `hsl(`, `#RRGGBB`)
//! outside designated theme token definition modules and `#[cfg(test)]` blocks.

use std::fs;
use std::path::Path;

use crate::rust_scan::{
    ScanMode, collect_rust_files_under, is_ident_byte, normalize_rel_path, scan_rust,
};

/// One hardcoded color literal violation found in UI source code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenViolation {
    /// Workspace-relative POSIX path where the violation occurred.
    pub path: String,
    /// 1-based line number in the file.
    pub line: usize,
    /// Offending color literal token or pattern.
    pub token: String,
}

/// Summary of the UI semantic color token check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenReport {
    /// Number of non-exempt UI Rust files inspected.
    pub checked_files: usize,
    /// Detected hardcoded color violations.
    pub violations: Vec<TokenViolation>,
}

const COLOR_CALLS: &[&str] = &["rgb", "rgba", "hsla", "hsl"];

/// Check `crates/vane-ui/src/` for hardcoded color literals.
pub fn check_workspace(workspace_root: &Path) -> Result<TokenReport, String> {
    let ui_src = workspace_root.join("crates/vane-ui/src");
    if !ui_src.is_dir() {
        return Err(format!(
            "tokens check failed: missing UI source directory at {}",
            ui_src.display()
        ));
    }

    let files = collect_rust_files_under(
        workspace_root,
        &ui_src,
        &|name| matches!(name, "target" | "tests" | "benches" | "examples" | ".git"),
        &is_test_rust_file,
    )
    .map_err(|err| format!("scanning {}: {err}", ui_src.display()))?;

    let mut report = TokenReport {
        checked_files: 0,
        violations: Vec::new(),
    };

    for rel in files {
        let rel_str = normalize_rel_path(&rel);
        if is_theme_token_definition(&rel_str) {
            continue;
        }
        let full = workspace_root.join(&rel);
        let source = fs::read_to_string(&full)
            .map_err(|err| format!("reading {}: {err}", full.display()))?;
        report.checked_files += 1;
        scan_ui_file(&rel_str, &source, &mut report.violations);
    }

    Ok(report)
}

fn is_test_rust_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name == "tests.rs" || name.ends_with("_tests.rs") || name.ends_with("_test.rs")
}

fn is_theme_token_definition(rel_path: &str) -> bool {
    rel_path == "crates/vane-ui/src/tokens.rs"
        || rel_path.starts_with("crates/vane-ui/src/tokens/")
        || rel_path == "crates/vane-ui/src/theme/palette.rs"
        || rel_path.starts_with("crates/vane-ui/src/theme/palette/")
        || rel_path == "crates/vane-ui/src/theme/tokens.rs"
        || rel_path.starts_with("crates/vane-ui/src/theme/tokens/")
}

fn scan_ui_file(rel_path: &str, source: &str, violations: &mut Vec<TokenViolation>) {
    for line in scan_rust(source, ScanMode::ProductOnly) {
        for &call in COLOR_CALLS {
            if has_color_call(&line.code, call) {
                violations.push(TokenViolation {
                    path: rel_path.to_string(),
                    line: line.line_no,
                    token: format!("{call}(...)"),
                });
            }
        }
        for literal in &line.strings {
            if let Some(hex) = find_hex_color(literal) {
                violations.push(TokenViolation {
                    path: rel_path.to_string(),
                    line: line.line_no,
                    token: hex,
                });
            }
        }
    }
}

fn has_color_call(code: &str, name: &str) -> bool {
    let bytes = code.as_bytes();
    let mut start = 0;
    while let Some(pos) = code[start..].find(name) {
        let abs = start + pos;
        let end = abs + name.len();
        let left_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        if left_ok {
            let after = code[end..].trim_start();
            if after.starts_with('(') {
                return true;
            }
        }
        start = end;
    }
    false
}

fn find_hex_color(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix('#')
        && matches!(rest.len(), 3 | 4 | 6 | 8)
        && rest.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Some(trimmed.to_string());
    }

    let bytes = text.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] != b'#' {
            idx += 1;
            continue;
        }
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let mut end = idx + 1;
        while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
            end += 1;
        }
        let digit_len = end - (idx + 1);
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok && matches!(digit_len, 6 | 8) {
            return Some(text[idx..end].to_string());
        }
        idx = end.max(idx + 1);
    }
    None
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
        let dir = std::env::temp_dir().join(format!(
            "vane-tokens-{label}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir_all(dir.join("crates/vane-ui/src/theme")).expect("create theme dir");
        fs::create_dir_all(dir.join("crates/vane-ui/src/view")).expect("create view dir");
        // Palette module is exempt from raw color bans.
        fs::write(
            dir.join("crates/vane-ui/src/theme/palette.rs"),
            "pub const ACCENT: &str = \"#f59e0b\";\npub fn base() { let _ = rgb(0x0f172a); }\n",
        )
        .expect("write palette.rs");
        fs::write(
            dir.join("crates/vane-ui/src/view/panel.rs"),
            "pub fn render() {\n    // rgb(0x112233) in comment is ignored\n    let _ = \"semantic.surface\";\n}\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn allows_test_color() { let _ = rgba(0x11223344); }\n}\n",
        )
        .expect("write clean panel.rs");
        dir
    }

    #[test]
    fn clean_ui_with_exempt_palette_passes_token_check() {
        let dir = make_temp_workspace("clean");
        let report = check_workspace(&dir).expect("clean token check");
        assert!(
            report.violations.is_empty(),
            "expected no violations, got: {:?}",
            report.violations
        );
        assert_eq!(report.checked_files, 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_hardcoded_rgb_rgba_hsla_and_hex_in_ui_views() {
        let dir = make_temp_workspace("bad");
        fs::write(
            dir.join("crates/vane-ui/src/view/panel.rs"),
            "pub fn bad() {\n    let a = rgb(0x1e293b);\n    let b = gpui::rgba(0x1e293bff);\n    let c = hsla(0.5, 0.5, 0.5, 1.0);\n    let d = \"#1e293b\";\n}\n",
        )
        .expect("write bad panel.rs");

        let report = check_workspace(&dir).expect("token check report");
        assert_eq!(
            report.violations.len(),
            4,
            "expected 4 color violations, got: {:?}",
            report.violations
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
