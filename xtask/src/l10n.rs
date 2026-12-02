//! Enforces Fluent `.ftl` localization syntax and key parity across locales.
//!
//! Gracefully passes before the first locale files land, and strictly enforces
//! valid message syntax, non-empty values, zero duplicates, and exact `en-US`
//! key parity once any `locales/` directory or `.ftl` file exists.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::rust_scan::normalize_rel_path;

const DEFAULT_LOCALE: &str = "en-US";

/// One Fluent localization syntax or parity violation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L10nViolation {
    /// Workspace-relative POSIX path of the offending file or locale directory.
    pub path: String,
    /// Optional 1-based line number for syntax/duplicate errors.
    pub line: Option<usize>,
    /// Human-readable description of the violation.
    pub detail: String,
}

/// Summary of the Fluent `.ftl` localization check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct L10nReport {
    /// Number of `locales/` roots discovered in the workspace.
    pub locale_roots: usize,
    /// Total number of `.ftl` files inspected.
    pub files_checked: usize,
    /// Detected Fluent syntax or parity violations.
    pub violations: Vec<L10nViolation>,
}

/// Check all Fluent `.ftl` files and locale parity under `workspace_root`.
pub fn check_workspace(workspace_root: &Path) -> Result<L10nReport, String> {
    let mut locale_roots = Vec::new();
    let mut stray_ftls = Vec::new();
    discover_locales(
        workspace_root,
        workspace_root,
        &mut locale_roots,
        &mut stray_ftls,
    )
    .map_err(|err| format!("scanning workspace locales: {err}"))?;
    locale_roots.sort();
    stray_ftls.sort();

    let mut report = L10nReport {
        locale_roots: locale_roots.len(),
        files_checked: 0,
        violations: Vec::new(),
    };

    for stray in stray_ftls {
        report.violations.push(L10nViolation {
            path: normalize_rel_path(&stray),
            line: None,
            detail: "Fluent .ftl file must live under a `locales/<locale>/` directory".to_string(),
        });
    }

    for root in &locale_roots {
        check_locale_root(workspace_root, root, &mut report)?;
    }

    Ok(report)
}

fn discover_locales(
    workspace_root: &Path,
    dir: &Path,
    roots: &mut Vec<PathBuf>,
    stray_ftls: &mut Vec<PathBuf>,
) -> io::Result<()> {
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
            if matches!(
                name_str,
                "target"
                    | ".git"
                    | "tests"
                    | "benches"
                    | "examples"
                    | "plans"
                    | "design"
                    | "testing"
                    | ".engram"
            ) {
                continue;
            }
            if name_str == "locales" {
                roots.push(path);
                continue;
            }
            discover_locales(workspace_root, &path, roots, stray_ftls)?;
            continue;
        }
        if file_type.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("ftl")
            && let Ok(rel) = path.strip_prefix(workspace_root)
        {
            stray_ftls.push(rel.to_path_buf());
        }
    }
    Ok(())
}

fn check_locale_root(
    workspace_root: &Path,
    locale_root: &Path,
    report: &mut L10nReport,
) -> Result<(), String> {
    let root_rel = locale_root
        .strip_prefix(workspace_root)
        .map(normalize_rel_path)
        .unwrap_or_else(|_| locale_root.to_string_lossy().into_owned());

    let mut locale_dirs = Vec::new();
    let entries = fs::read_dir(locale_root)
        .map_err(|err| format!("reading {}: {err}", locale_root.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("reading locale entry: {err}"))?;
        let file_type = entry
            .file_type()
            .map_err(|err| format!("inspecting {}: {err}", entry.path().display()))?;
        if file_type.is_dir() {
            locale_dirs.push(entry.path());
        }
    }
    locale_dirs.sort();

    let mut locale_keys: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for locale_dir in &locale_dirs {
        let tag = locale_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        let keys = load_locale_keys(workspace_root, locale_dir, report)?;
        locale_keys.insert(tag, keys);
    }

    let Some(default_keys) = locale_keys.get(DEFAULT_LOCALE) else {
        report.violations.push(L10nViolation {
            path: root_rel,
            line: None,
            detail: format!("locale root is missing default `{DEFAULT_LOCALE}` directory"),
        });
        return Ok(());
    };

    if default_keys.is_empty() {
        report.violations.push(L10nViolation {
            path: format!("{root_rel}/{DEFAULT_LOCALE}"),
            line: None,
            detail: format!("default locale `{DEFAULT_LOCALE}` contains no Fluent keys"),
        });
        return Ok(());
    }

    for (tag, keys) in &locale_keys {
        if tag == DEFAULT_LOCALE {
            continue;
        }
        let loc_path = format!("{root_rel}/{tag}");
        for missing in default_keys.difference(keys) {
            report.violations.push(L10nViolation {
                path: loc_path.clone(),
                line: None,
                detail: format!("missing key `{missing}` present in `{DEFAULT_LOCALE}`"),
            });
        }
        for extra in keys.difference(default_keys) {
            report.violations.push(L10nViolation {
                path: loc_path.clone(),
                line: None,
                detail: format!("extra key `{extra}` not present in `{DEFAULT_LOCALE}`"),
            });
        }
    }

    Ok(())
}

fn load_locale_keys(
    workspace_root: &Path,
    locale_dir: &Path,
    report: &mut L10nReport,
) -> Result<BTreeSet<String>, String> {
    let mut ftl_files = Vec::new();
    collect_ftl_files(locale_dir, &mut ftl_files)
        .map_err(|err| format!("scanning {}: {err}", locale_dir.display()))?;
    ftl_files.sort();

    let mut seen: BTreeMap<String, (String, usize)> = BTreeMap::new();
    for file in ftl_files {
        let rel = file
            .strip_prefix(workspace_root)
            .map(normalize_rel_path)
            .unwrap_or_else(|_| file.to_string_lossy().into_owned());
        let source = fs::read_to_string(&file)
            .map_err(|err| format!("reading {}: {err}", file.display()))?;
        report.files_checked += 1;
        parse_ftl_file(&rel, &source, &mut seen, &mut report.violations);
    }

    Ok(seen.into_keys().collect())
}

fn collect_ftl_files(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            collect_ftl_files(&path, out)?;
        } else if file_type.is_file() && path.extension().and_then(|e| e.to_str()) == Some("ftl") {
            out.push(path);
        }
    }
    Ok(())
}

struct ActiveEntry {
    id: String,
    line: usize,
    has_value: bool,
    pending_attr: Option<(String, usize, bool)>,
}

fn parse_ftl_file(
    rel_path: &str,
    source: &str,
    seen: &mut BTreeMap<String, (String, usize)>,
    violations: &mut Vec<L10nViolation>,
) {
    let mut active: Option<ActiveEntry> = None;

    for (idx, raw_line) in source.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let is_indented = raw_line.starts_with(' ') || raw_line.starts_with('\t');
        if is_indented {
            handle_indented_line(rel_path, line_no, trimmed, &mut active, seen, violations);
            continue;
        }
        finalize_entry(rel_path, active.take(), violations);
        active = parse_top_level_entry(rel_path, line_no, raw_line, seen, violations);
    }

    finalize_entry(rel_path, active.take(), violations);
}

fn parse_top_level_entry(
    rel_path: &str,
    line_no: usize,
    raw_line: &str,
    seen: &mut BTreeMap<String, (String, usize)>,
    violations: &mut Vec<L10nViolation>,
) -> Option<ActiveEntry> {
    let Some((lhs, rhs)) = raw_line.split_once('=') else {
        violations.push(L10nViolation {
            path: rel_path.to_string(),
            line: Some(line_no),
            detail: format!(
                "unparsable Fluent line (missing `=`): `{}`",
                raw_line.trim()
            ),
        });
        return None;
    };
    let key = lhs.trim();
    if !is_valid_ftl_key(key) {
        violations.push(L10nViolation {
            path: rel_path.to_string(),
            line: Some(line_no),
            detail: format!("invalid Fluent identifier `{key}`"),
        });
        return None;
    }
    if let Some((prev_path, prev_line)) =
        seen.insert(key.to_string(), (rel_path.to_string(), line_no))
    {
        violations.push(L10nViolation {
            path: rel_path.to_string(),
            line: Some(line_no),
            detail: format!(
                "duplicate Fluent key `{key}` (first defined at {prev_path}:{prev_line})"
            ),
        });
    }
    Some(ActiveEntry {
        id: key.to_string(),
        line: line_no,
        has_value: !rhs.trim().is_empty(),
        pending_attr: None,
    })
}

fn handle_indented_line(
    rel_path: &str,
    line_no: usize,
    trimmed: &str,
    active: &mut Option<ActiveEntry>,
    seen: &mut BTreeMap<String, (String, usize)>,
    violations: &mut Vec<L10nViolation>,
) {
    let Some(entry) = active.as_mut() else {
        violations.push(L10nViolation {
            path: rel_path.to_string(),
            line: Some(line_no),
            detail: format!("unexpected indented line outside message: `{trimmed}`"),
        });
        return;
    };
    if let Some(rest) = trimmed.strip_prefix('.') {
        finalize_attr(rel_path, entry.pending_attr.take(), violations);
        let Some((lhs, rhs)) = rest.split_once('=') else {
            violations.push(L10nViolation {
                path: rel_path.to_string(),
                line: Some(line_no),
                detail: format!("unparsable Fluent attribute (missing `=`): `{trimmed}`"),
            });
            return;
        };
        let attr_name = lhs.trim();
        if !is_valid_ftl_ident(attr_name) {
            violations.push(L10nViolation {
                path: rel_path.to_string(),
                line: Some(line_no),
                detail: format!("invalid Fluent attribute identifier `.{attr_name}`"),
            });
            return;
        }
        let full_key = format!("{}.{attr_name}", entry.id);
        if let Some((prev_path, prev_line)) =
            seen.insert(full_key.clone(), (rel_path.to_string(), line_no))
        {
            violations.push(L10nViolation {
                path: rel_path.to_string(),
                line: Some(line_no),
                detail: format!(
                    "duplicate Fluent attribute `{full_key}` (first defined at {prev_path}:{prev_line})"
                ),
            });
        }
        entry.has_value = true;
        entry.pending_attr = Some((full_key, line_no, !rhs.trim().is_empty()));
        return;
    }

    if let Some((_, _, attr_has_val)) = entry.pending_attr.as_mut() {
        *attr_has_val = true;
    } else {
        entry.has_value = true;
    }
}

fn finalize_entry(rel_path: &str, entry: Option<ActiveEntry>, violations: &mut Vec<L10nViolation>) {
    let Some(entry) = entry else {
        return;
    };
    finalize_attr(rel_path, entry.pending_attr, violations);
    if !entry.has_value {
        violations.push(L10nViolation {
            path: rel_path.to_string(),
            line: Some(entry.line),
            detail: format!("Fluent entry `{}` has an empty value", entry.id),
        });
    }
}

fn finalize_attr(
    rel_path: &str,
    attr: Option<(String, usize, bool)>,
    violations: &mut Vec<L10nViolation>,
) {
    if let Some((key, line, has_value)) = attr
        && !has_value
    {
        violations.push(L10nViolation {
            path: rel_path.to_string(),
            line: Some(line),
            detail: format!("Fluent attribute `{key}` has an empty value"),
        });
    }
}

fn is_valid_ftl_key(key: &str) -> bool {
    let ident = key.strip_prefix('-').unwrap_or(key);
    is_valid_ftl_ident(ident)
}

fn is_valid_ftl_ident(ident: &str) -> bool {
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphabetic() && chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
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
            std::env::temp_dir().join(format!("vane-l10n-{label}-{}-{stamp}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn passes_when_no_locale_files_exist_yet() {
        let dir = make_temp_workspace("empty");
        fs::create_dir_all(dir.join("crates/vane-ui/src")).expect("create src");
        let report = check_workspace(&dir).expect("empty l10n check");
        assert_eq!(report.locale_roots, 0);
        assert_eq!(report.files_checked, 0);
        assert!(report.violations.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn passes_on_valid_matching_locales() {
        let dir = make_temp_workspace("valid");
        fs::create_dir_all(dir.join("crates/vane-ui/locales/en-US")).expect("create en-US");
        fs::create_dir_all(dir.join("crates/vane-ui/locales/ro-RO")).expect("create ro-RO");
        fs::write(
            dir.join("crates/vane-ui/locales/en-US/main.ftl"),
            "# Search panel strings\n-app-name = Vane\nsearch-placeholder = Search files and apps\n    .aria-label = Search input\nempty-state =\n    No matching results\n",
        )
        .expect("write en-US main.ftl");
        fs::write(
            dir.join("crates/vane-ui/locales/ro-RO/main.ftl"),
            "-app-name = Vane\nsearch-placeholder = Cauta fisiere si aplicatii\n    .aria-label = Camp de cautare\nempty-state =\n    Niciun rezultat gasit\n",
        )
        .expect("write ro-RO main.ftl");

        let report = check_workspace(&dir).expect("valid l10n check");
        assert!(
            report.violations.is_empty(),
            "expected no violations, got: {:?}",
            report.violations
        );
        assert_eq!(report.locale_roots, 1);
        assert_eq!(report.files_checked, 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_mismatched_duplicate_empty_and_unparsable_ftl_keys() {
        let dir = make_temp_workspace("invalid");
        fs::create_dir_all(dir.join("crates/vane-ui/locales/en-US")).expect("create en-US");
        fs::create_dir_all(dir.join("crates/vane-ui/locales/ro-RO")).expect("create ro-RO");
        fs::write(
            dir.join("crates/vane-ui/locales/en-US/main.ftl"),
            "search-title = Search\nsearch-title = Duplicate\nempty-value =\nbad line without equals\n",
        )
        .expect("write bad en-US");
        fs::write(
            dir.join("crates/vane-ui/locales/ro-RO/main.ftl"),
            "extra-only = Extra\n",
        )
        .expect("write mismatched ro-RO");

        let report = check_workspace(&dir).expect("l10n report");
        assert!(
            report.violations.len() >= 5,
            "expected duplicate, empty, unparsable, missing, and extra key violations, got: {:?}",
            report.violations
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
