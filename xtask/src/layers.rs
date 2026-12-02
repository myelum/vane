//! Enforces crate layering boundaries across the Vane workspace.
//!
//! Keeps `vane-core` free of GPUI and OS/platform dependencies or imports, and
//! restricts direct `gpui-kit` usage to `vane-ui`.

use std::fs;
use std::path::Path;

use crate::rust_scan::{
    ScanMode, collect_rust_files_under, is_ident_byte, normalize_rel_path, scan_rust,
};
use crate::size::strip_toml_comment;

/// One layering boundary violation found in a manifest or Rust source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerViolation {
    /// Workspace-relative POSIX path where the violation occurred.
    pub path: String,
    /// 1-based line number in the file.
    pub line: usize,
    /// Human-readable description of the prohibited dependency or import.
    pub detail: String,
}

/// Summary of the workspace layer boundary check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerReport {
    /// Number of manifests and Rust source files inspected.
    pub checked_files: usize,
    /// Detected layer boundary violations.
    pub violations: Vec<LayerViolation>,
}

const CORE_FORBIDDEN_CRATES: &[&str] = &[
    "gpui",
    "gpui_kit",
    "gpui_kit_assets",
    "windows",
    "windows_sys",
    "windows_core",
    "windows_result",
    "winapi",
    "winreg",
    "winit",
    "vane_ui",
    "vane_app",
    concat!("navo_", "shell"),
];

const CORE_FORBIDDEN_CRATE_PREFIXES: &[&str] = &["gpui_", "windows_"];
const CORE_FORBIDDEN_STD_MODS: &[&str] = &["fs", "process", "net", "os"];
const UI_ONLY_CRATES: &[&str] = &["gpui_kit", "gpui_kit_assets"];

/// Check crate dependency and import layer boundaries under `workspace_root`.
pub fn check_workspace(workspace_root: &Path) -> Result<LayerReport, String> {
    let crates_dir = workspace_root.join("crates");
    if !crates_dir.is_dir() {
        return Err(format!(
            "layers check failed: missing crates directory at {}",
            crates_dir.display()
        ));
    }

    let mut crate_dirs = Vec::new();
    let entries = fs::read_dir(&crates_dir)
        .map_err(|err| format!("reading {}: {err}", crates_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("reading crates entry: {err}"))?;
        let file_type = entry
            .file_type()
            .map_err(|err| format!("inspecting {}: {err}", entry.path().display()))?;
        if file_type.is_dir() && entry.path().join("Cargo.toml").is_file() {
            crate_dirs.push(entry.path());
        }
    }
    crate_dirs.sort();

    if !crate_dirs
        .iter()
        .any(|dir| dir.file_name().and_then(|n| n.to_str()) == Some("vane-core"))
    {
        return Err("layers check failed: missing crates/vane-core/Cargo.toml".to_string());
    }

    let mut report = LayerReport {
        checked_files: 0,
        violations: Vec::new(),
    };

    for crate_dir in &crate_dirs {
        let crate_name = crate_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        check_crate(workspace_root, crate_dir, crate_name, &mut report)?;
    }

    Ok(report)
}

fn check_crate(
    workspace_root: &Path,
    crate_dir: &Path,
    crate_name: &str,
    report: &mut LayerReport,
) -> Result<(), String> {
    let manifest = crate_dir.join("Cargo.toml");
    let manifest_rel = manifest
        .strip_prefix(workspace_root)
        .map(normalize_rel_path)
        .unwrap_or_else(|_| manifest.to_string_lossy().into_owned());
    let manifest_raw = fs::read_to_string(&manifest)
        .map_err(|err| format!("reading {}: {err}", manifest.display()))?;
    report.checked_files += 1;
    check_manifest(
        &manifest_rel,
        &manifest_raw,
        crate_name,
        &mut report.violations,
    );

    let src_dir = crate_dir.join("src");
    let files = collect_rust_files_under(
        workspace_root,
        &src_dir,
        &|name| matches!(name, "target" | ".git"),
        &|_| false,
    )
    .map_err(|err| format!("scanning {}: {err}", src_dir.display()))?;

    for rel in files {
        let full = workspace_root.join(&rel);
        let source = fs::read_to_string(&full)
            .map_err(|err| format!("reading {}: {err}", full.display()))?;
        let rel_str = normalize_rel_path(&rel);
        report.checked_files += 1;
        check_rust_source(&rel_str, &source, crate_name, &mut report.violations);
    }

    Ok(())
}

fn check_manifest(
    rel_path: &str,
    source: &str,
    crate_name: &str,
    violations: &mut Vec<LayerViolation>,
) {
    let mut in_dep_section = false;
    let mut subtable_dep: Option<String> = None;

    for (idx, raw_line) in source.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let section = line.trim_matches(|c| c == '[' || c == ']').trim();
            let (is_dep, named) = parse_dep_section_header(section);
            in_dep_section = is_dep;
            subtable_dep = named;
            if let Some(dep_name) = subtable_dep.as_deref() {
                check_dep_name(rel_path, line_no, crate_name, dep_name, violations);
            }
            continue;
        }
        if !in_dep_section {
            continue;
        }
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        let key = lhs.trim();
        if subtable_dep.is_some() {
            if key == "package"
                && let Some(pkg) = parse_quoted(rhs.trim())
            {
                check_dep_name(rel_path, line_no, crate_name, pkg, violations);
            }
            continue;
        }
        let dep_key = key
            .split('.')
            .next()
            .unwrap_or(key)
            .trim()
            .trim_matches('"');
        check_dep_name(rel_path, line_no, crate_name, dep_key, violations);
        if let Some(pkg) = extract_inline_package(rhs) {
            check_dep_name(rel_path, line_no, crate_name, pkg, violations);
        }
    }
}

fn parse_dep_section_header(section: &str) -> (bool, Option<String>) {
    let segments: Vec<&str> = section.split('.').map(str::trim).collect();
    for (idx, seg) in segments.iter().enumerate() {
        if matches!(
            *seg,
            "dependencies" | "dev-dependencies" | "build-dependencies"
        ) {
            let named = segments
                .get(idx + 1)
                .map(|s| s.trim_matches('"').trim_matches('\'').to_string());
            return (true, named);
        }
    }
    (false, None)
}

fn check_dep_name(
    rel_path: &str,
    line_no: usize,
    crate_name: &str,
    dep_name: &str,
    violations: &mut Vec<LayerViolation>,
) {
    let normalized = dep_name.replace('-', "_");
    if crate_name == "vane-core" && is_forbidden_core_crate(&normalized) {
        violations.push(LayerViolation {
            path: rel_path.to_string(),
            line: line_no,
            detail: format!("vane-core must not depend on `{dep_name}`"),
        });
    } else if crate_name != "vane-ui" && UI_ONLY_CRATES.contains(&normalized.as_str()) {
        violations.push(LayerViolation {
            path: rel_path.to_string(),
            line: line_no,
            detail: format!("only vane-ui may depend directly on `{dep_name}`"),
        });
    }
}

fn is_forbidden_core_crate(normalized: &str) -> bool {
    CORE_FORBIDDEN_CRATES.contains(&normalized)
        || CORE_FORBIDDEN_CRATE_PREFIXES
            .iter()
            .any(|prefix| normalized.starts_with(prefix))
}

fn check_rust_source(
    rel_path: &str,
    source: &str,
    crate_name: &str,
    violations: &mut Vec<LayerViolation>,
) {
    let scanned = scan_rust(source, ScanMode::AllCode);
    if crate_name == "vane-core" {
        check_core_imports(rel_path, &scanned, violations);
    } else if crate_name != "vane-ui" {
        check_non_ui_imports(rel_path, &scanned, violations);
    }
}

fn check_non_ui_imports(
    rel_path: &str,
    lines: &[crate::rust_scan::ScannedLine],
    violations: &mut Vec<LayerViolation>,
) {
    for line in lines {
        for &crate_id in UI_ONLY_CRATES {
            if has_crate_reference(&line.code, crate_id) {
                violations.push(LayerViolation {
                    path: rel_path.to_string(),
                    line: line.line_no,
                    detail: format!("only vane-ui may import `{crate_id}` directly"),
                });
            }
        }
    }
}

fn check_core_imports(
    rel_path: &str,
    lines: &[crate::rust_scan::ScannedLine],
    violations: &mut Vec<LayerViolation>,
) {
    for line in lines {
        for &crate_id in CORE_FORBIDDEN_CRATES {
            if has_crate_reference(&line.code, crate_id) {
                violations.push(LayerViolation {
                    path: rel_path.to_string(),
                    line: line.line_no,
                    detail: format!("vane-core must not import `{crate_id}`"),
                });
            }
        }
        for prefix in CORE_FORBIDDEN_CRATE_PREFIXES {
            if let Some(matched) = find_prefixed_crate_reference(&line.code, prefix)
                && !CORE_FORBIDDEN_CRATES.contains(&matched.as_str())
            {
                violations.push(LayerViolation {
                    path: rel_path.to_string(),
                    line: line.line_no,
                    detail: format!("vane-core must not import `{matched}`"),
                });
            }
        }
        for &std_mod in CORE_FORBIDDEN_STD_MODS {
            let direct = format!("std::{std_mod}");
            if has_path_token(&line.code, &direct) {
                violations.push(LayerViolation {
                    path: rel_path.to_string(),
                    line: line.line_no,
                    detail: format!("vane-core must not use `{direct}`"),
                });
            }
        }
    }
    check_grouped_std_uses(rel_path, lines, violations);
}

#[derive(Default)]
struct StdGroupState {
    in_group: bool,
    brace_depth: usize,
    token: String,
}

impl StdGroupState {
    fn scan_line(
        &mut self,
        rel_path: &str,
        line_no: usize,
        code: &str,
        out: &mut Vec<LayerViolation>,
    ) {
        let bytes = code.as_bytes();
        let mut idx = 0;
        while idx < bytes.len() {
            if !self.in_group {
                idx = self.try_enter_group(code, bytes, idx);
                continue;
            }
            self.consume_char(rel_path, line_no, bytes[idx] as char, out);
            idx += 1;
        }
        if self.in_group && self.brace_depth == 1 {
            self.token.push(' ');
        }
    }

    fn try_enter_group(&mut self, code: &str, bytes: &[u8], idx: usize) -> usize {
        let at_std =
            code[idx..].starts_with("std::") && (idx == 0 || !is_ident_byte(bytes[idx - 1]));
        if !at_std {
            return idx + 1;
        }
        let after = &code[idx + 5..];
        if !after.trim_start().starts_with('{') {
            return idx + 1;
        }
        let skip = after.find('{').unwrap_or(0);
        self.in_group = true;
        self.brace_depth = 1;
        self.token.clear();
        idx + 5 + skip + 1
    }

    fn flush_token(&mut self, rel_path: &str, line_no: usize, out: &mut Vec<LayerViolation>) {
        if self.brace_depth == 1 {
            check_std_group_token(rel_path, line_no, &self.token, out);
            self.token.clear();
        }
    }

    fn consume_char(
        &mut self,
        rel_path: &str,
        line_no: usize,
        ch: char,
        out: &mut Vec<LayerViolation>,
    ) {
        match ch {
            '{' => {
                self.flush_token(rel_path, line_no, out);
                self.brace_depth += 1;
            }
            '}' => {
                self.flush_token(rel_path, line_no, out);
                if self.brace_depth == 1 {
                    self.in_group = false;
                }
                self.brace_depth -= 1;
            }
            ',' if self.brace_depth == 1 => self.flush_token(rel_path, line_no, out),
            _ if self.brace_depth == 1 => self.token.push(ch),
            _ => {}
        }
    }
}

fn check_grouped_std_uses(
    rel_path: &str,
    lines: &[crate::rust_scan::ScannedLine],
    violations: &mut Vec<LayerViolation>,
) {
    let mut state = StdGroupState::default();
    for line in lines {
        state.scan_line(rel_path, line.line_no, &line.code, violations);
    }
}

fn check_std_group_token(
    rel_path: &str,
    line_no: usize,
    raw_item: &str,
    violations: &mut Vec<LayerViolation>,
) {
    let head = raw_item
        .trim()
        .split("::")
        .next()
        .unwrap_or_default()
        .split_whitespace()
        .next()
        .unwrap_or_default();
    if CORE_FORBIDDEN_STD_MODS.contains(&head) {
        violations.push(LayerViolation {
            path: rel_path.to_string(),
            line: line_no,
            detail: format!("vane-core must not import `std::{head}`"),
        });
    }
}

fn find_bounded_token(
    code: &str,
    needle: &str,
    mut predicate: impl FnMut(usize, usize) -> bool,
) -> bool {
    let bytes = code.as_bytes();
    let mut start = 0;
    while let Some(pos) = code[start..].find(needle) {
        let abs = start + pos;
        let end = abs + needle.len();
        let left_ok = abs == 0 || !is_ident_byte(bytes[abs - 1]);
        let right_ok = end == bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok && predicate(abs, end) {
            return true;
        }
        start = end;
    }
    false
}

fn has_crate_reference(code: &str, crate_id: &str) -> bool {
    find_bounded_token(code, crate_id, |abs, end| {
        is_crate_usage_context(code, abs, end)
    })
}

fn has_path_token(code: &str, path_token: &str) -> bool {
    find_bounded_token(code, path_token, |_, _| true)
}

fn find_prefixed_crate_reference(code: &str, prefix: &str) -> Option<String> {
    let bytes = code.as_bytes();
    let mut start = 0;
    while let Some(pos) = code[start..].find(prefix) {
        let abs = start + pos;
        let mut end = abs + prefix.len();
        if abs == 0 || !is_ident_byte(bytes[abs - 1]) {
            while end < bytes.len() && is_ident_byte(bytes[end]) {
                end += 1;
            }
            if is_crate_usage_context(code, abs, end) {
                return Some(code[abs..end].to_string());
            }
        }
        start = end;
    }
    None
}

fn is_crate_usage_context(code: &str, start: usize, end: usize) -> bool {
    let before = code[..start].trim_end();
    let after = code[end..].trim_start();
    after.starts_with("::")
        || before.ends_with("use")
        || before.ends_with("extern crate")
        || before.ends_with("::")
}

fn parse_quoted(value: &str) -> Option<&str> {
    value.strip_prefix('"')?.strip_suffix('"')
}

fn extract_inline_package(rhs: &str) -> Option<&str> {
    let idx = rhs.find("package")?;
    let after = rhs[idx + "package".len()..].trim_start();
    let after_eq = after.strip_prefix('=')?.trim_start();
    let quote_start = after_eq.strip_prefix('"')?;
    let end = quote_start.find('"')?;
    Some(&quote_start[..end])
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
            "vane-layers-{label}-{}-{stamp}",
            std::process::id()
        ));
        fs::create_dir_all(dir.join("crates/vane-core/src")).expect("create core src");
        fs::create_dir_all(dir.join("crates/vane-ui/src")).expect("create ui src");
        fs::create_dir_all(dir.join("crates/vane-app/src")).expect("create app src");
        fs::write(
            dir.join("crates/vane-core/Cargo.toml"),
            "[package]\nname = \"vane-core\"\n",
        )
        .expect("write core Cargo.toml");
        fs::write(
            dir.join("crates/vane-ui/Cargo.toml"),
            "[package]\nname = \"vane-ui\"\n[dependencies]\ngpui-kit = \"=0.9.1\"\nvane-core = { path = \"../vane-core\" }\n",
        )
        .expect("write ui Cargo.toml");
        fs::write(
            dir.join("crates/vane-app/Cargo.toml"),
            "[package]\nname = \"vane-app\"\n[dependencies]\nvane-core = { path = \"../vane-core\" }\nvane-ui = { path = \"../vane-ui\" }\n",
        )
        .expect("write app Cargo.toml");
        fs::write(
            dir.join("crates/vane-core/src/lib.rs"),
            "pub fn pure_add(a: i32, b: i32) -> i32 { a + b }\n",
        )
        .expect("write core lib.rs");
        fs::write(
            dir.join("crates/vane-ui/src/lib.rs"),
            "use gpui_kit::AssetSource;\npub fn ui() {}\n",
        )
        .expect("write ui lib.rs");
        fs::write(dir.join("crates/vane-app/src/main.rs"), "fn main() {}\n")
            .expect("write app main.rs");
        dir
    }

    #[test]
    fn clean_workspace_passes_layer_check() {
        let dir = make_temp_workspace("clean");
        let report = check_workspace(&dir).expect("clean workspace check");
        assert!(
            report.violations.is_empty(),
            "expected no violations, got: {:?}",
            report.violations
        );
        assert!(report.checked_files >= 6);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_core_gpui_and_os_dependencies_and_imports() {
        let dir = make_temp_workspace("bad-core");
        fs::write(
            dir.join("crates/vane-core/Cargo.toml"),
            "[package]\nname = \"vane-core\"\n[dependencies]\ngpui-kit = \"=0.9.1\"\nwindows-sys = \"0.59\"\n",
        )
        .expect("write bad core Cargo.toml");
        fs::write(
            dir.join("crates/vane-core/src/lib.rs"),
            "use std::{fs, net::TcpStream};\nuse gpui_pre_windows::Window;\npub fn leak() { let _ = std::process::Command::new(\"x\"); }\n",
        )
        .expect("write bad core lib.rs");

        let report = check_workspace(&dir).expect("layer check should return report");
        assert!(
            report.violations.len() >= 5,
            "expected >= 5 layer violations for core, got: {:?}",
            report.violations
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_direct_gpui_kit_in_vane_app() {
        let dir = make_temp_workspace("bad-app");
        fs::write(
            dir.join("crates/vane-app/Cargo.toml"),
            "[package]\nname = \"vane-app\"\n[dependencies]\ngpui-kit = \"=0.9.1\"\n",
        )
        .expect("write bad app Cargo.toml");
        fs::write(
            dir.join("crates/vane-app/src/main.rs"),
            "use gpui_kit::assets::Assets;\nfn main() {}\n",
        )
        .expect("write bad app main.rs");

        let report = check_workspace(&dir).expect("layer check should return report");
        assert!(
            report.violations.len() >= 2,
            "expected >= 2 gpui-kit violations in vane-app, got: {:?}",
            report.violations
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
