//! Local fallback file search, in-process `rg:` content search, and provider routing.
//!
//! Coordinates `navo-index` with bounded local-root fallback coverage, enforces canonicalized
//! root containment and cloud-placeholder skipping before open, and exposes in-process ripgrep
//! line matching without spawning subprocesses.

pub mod content;
pub mod files;
pub mod roots;
pub mod router;

use std::path::Path;
use std::time::SystemTime;

use vane_core::verbatim::display_text;

pub use content::{
    CONTENT_DEADLINE, CONTENT_MAX_DEPTH, ContentConfig, ContentQuery, ContentReply, ContentStatus,
    LineHit, MAX_CONTENT_FILE_BYTES, MAX_CONTENT_HITS, MAX_CONTENT_HITS_PER_FILE,
    MAX_CONTENT_PATTERN_BYTES, MAX_EXCERPT_CHARS, MAX_LINE_CHARS, MIN_CONTENT_PATTERN_CHARS,
    REGEX_DFA_SIZE_LIMIT_BYTES, REGEX_SIZE_LIMIT_BYTES,
};
pub use files::{
    FileHit, LOCAL_CACHE_BUDGET_BYTES, LOCAL_MAX_DEPTH, LOCAL_SEARCH_LIMIT, LOCAL_WALK_DEADLINE,
    LocalFiles, LocalWalkConfig, WalkSummary, fill_metadata, hits_to_items,
};
pub use roots::{
    ApprovedRoots, CLOUD_PLACEHOLDER_MASK, FILE_ATTRIBUTE_OFFLINE,
    FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
    FILE_ATTRIBUTE_REPARSE_POINT, PlaceholderDetector, RootError, SystemPlaceholderDetector,
    has_cloud_placeholder_attr, has_reparse_point_attr, is_reparse_or_symlink, root_contains,
};
pub use router::{CoverageStatus, FileRouter, FileSearchReply, FileSource};

/// Human-readable folder path (abbreviates `$HOME` as `~` on Unix; Windows verbatim `\\?\`
/// prefixes are stripped so rows and `Location` show the plain `C:\...` or `\\server\share` form).
#[must_use]
pub fn display_path(path: &Path) -> String {
    let text = display_text(path);
    if cfg!(windows) {
        return text;
    }
    match std::env::var("HOME") {
        Ok(home) if !home.is_empty() && text.starts_with(&home) => {
            format!("~{}", &text[home.len()..])
        }
        _ => text,
    }
}

/// Compact human-readable byte size (`B`, `KB`, `MB`, `GB`).
#[must_use]
pub(crate) fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * KB;
    const GB: u64 = 1024 * MB;
    if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{} KB", bytes / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Compact relative age label (`now`, `5m`, `2h`, `3d`).
#[must_use]
pub(crate) fn format_age(modified: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(modified).unwrap_or_default().as_secs();
    if secs < 60 {
        "now".to_owned()
    } else if secs < 3_600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3_600)
    } else {
        format!("{}d", secs / 86_400)
    }
}
