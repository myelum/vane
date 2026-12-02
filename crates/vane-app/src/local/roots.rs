//! Approved root directories, containment verification, and pre-open cloud placeholder checks.
//!
//! Ensures local walks and `rg:` `in:` scopes never traverse outside configured roots via
//! `..`, symlinks, NTFS junctions, or reparse points, and never hydrate cloud placeholders.

use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use ignore::WalkBuilder;

/// Win32 `FILE_ATTRIBUTE_REPARSE_POINT` (symlinks, NTFS junctions, and cloud reparse points).
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

/// Win32 `FILE_ATTRIBUTE_OFFLINE` (file data is not immediately available locally).
pub const FILE_ATTRIBUTE_OFFLINE: u32 = 0x0000_1000;

/// Win32 `FILE_ATTRIBUTE_RECALL_ON_OPEN` (cloud placeholder hydrated on file open).
pub const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;

/// Win32 `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS` (cloud placeholder hydrated on data read).
pub const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

/// Bitmask of Windows file attributes identifying cloud placeholders that must not be opened.
pub const CLOUD_PLACEHOLDER_MASK: u32 =
    FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS | FILE_ATTRIBUTE_RECALL_ON_OPEN | FILE_ATTRIBUTE_OFFLINE;

#[cfg(windows)]
const _: () = {
    use windows_sys::Win32::Storage::FileSystem as win_fs;
    assert!(FILE_ATTRIBUTE_REPARSE_POINT == win_fs::FILE_ATTRIBUTE_REPARSE_POINT);
    assert!(FILE_ATTRIBUTE_OFFLINE == win_fs::FILE_ATTRIBUTE_OFFLINE);
    assert!(FILE_ATTRIBUTE_RECALL_ON_OPEN == win_fs::FILE_ATTRIBUTE_RECALL_ON_OPEN);
    assert!(FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS == win_fs::FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS);
};

/// Folder names skipped during local fallback walks and content searches.
pub(crate) const SKIPPED_DIR_NAMES: [&str; 7] = [
    "node_modules",
    "target",
    "__pycache__",
    "$RECYCLE.BIN",
    "System Volume Information",
    "AppData",
    "vendor",
];

/// Errors returned when resolving a user-supplied `in:` path against approved roots.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RootError {
    /// No approved roots are configured or reachable on disk.
    #[error("no approved local roots configured")]
    NoRoots,
    /// Supplied path is empty or contains an interior NUL byte.
    #[error("invalid scope path")]
    InvalidPath,
    /// Supplied path does not exist on disk.
    #[error("scope path not found")]
    NotFound,
    /// Canonicalized target lies outside every approved root (traversal or escaped link).
    #[error("scope path escapes approved roots")]
    OutsideApprovedRoots,
}

/// Inspects metadata obtained without opening a file to detect cloud placeholders.
pub trait PlaceholderDetector: Send + Sync {
    /// Return `true` when `path` is a cloud placeholder that must never be opened or hydrated.
    fn is_placeholder(&self, path: &Path, metadata: &Metadata) -> bool;
}

/// Production cloud-placeholder detector backed by Win32 file attributes on Windows.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemPlaceholderDetector;

impl PlaceholderDetector for SystemPlaceholderDetector {
    fn is_placeholder(&self, _path: &Path, metadata: &Metadata) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            has_cloud_placeholder_attr(metadata.file_attributes())
        }
        #[cfg(not(windows))]
        {
            let _ = metadata;
            false
        }
    }
}

/// Return `true` when Win32 `attrs` include any cloud-placeholder or offline bit.
#[must_use]
pub const fn has_cloud_placeholder_attr(attrs: u32) -> bool {
    attrs & CLOUD_PLACEHOLDER_MASK != 0
}

/// Return `true` when Win32 `attrs` mark a reparse point (junction, symlink, or cloud stub).
#[must_use]
pub const fn has_reparse_point_attr(attrs: u32) -> bool {
    attrs & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Return `true` when `metadata` (from `symlink_metadata`) represents a symlink or reparse point.
#[must_use]
pub fn is_reparse_or_symlink(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_type().is_symlink() || has_reparse_point_attr(metadata.file_attributes())
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

/// Canonicalized set of configured local roots enforced across walks and `rg:` `in:` queries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApprovedRoots {
    canonical: Vec<PathBuf>,
}

impl ApprovedRoots {
    /// Build approved roots by canonicalizing existing directories and deduplicating them.
    #[must_use]
    pub fn new<I, P>(roots: I) -> Self
    where
        I: IntoIterator<Item = P>,
        P: AsRef<Path>,
    {
        let mut canonical: Vec<PathBuf> = Vec::new();
        for root in roots {
            let Ok(resolved) = fs::canonicalize(root.as_ref()) else {
                continue;
            };
            if !resolved.is_dir() {
                continue;
            }
            if !canonical
                .iter()
                .any(|existing| paths_equal(existing.as_path(), &resolved))
            {
                canonical.push(resolved);
            }
        }
        Self { canonical }
    }

    /// Default single-root set pointing at the current user's home directory.
    #[must_use]
    pub fn home() -> Self {
        let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
        Self::new(std::env::var_os(var).map(PathBuf::from))
    }

    /// Canonical approved root directories.
    #[must_use]
    pub fn as_slice(&self) -> &[PathBuf] {
        &self.canonical
    }

    /// Number of reachable approved roots.
    #[must_use]
    pub fn len(&self) -> usize {
        self.canonical.len()
    }

    /// `true` when no reachable approved root exists.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.canonical.is_empty()
    }

    /// Return `true` when `canonical_path` is equal to or strictly inside any approved root.
    #[must_use]
    pub fn contains_canonical(&self, canonical_path: &Path) -> bool {
        self.canonical
            .iter()
            .any(|root| root_contains(root, canonical_path))
    }

    /// Canonicalize a user-supplied `in:` path and verify it stays inside an approved root.
    ///
    /// Relative paths are resolved against approved roots; any `..` traversal or symlink/junction
    /// resolving outside approved roots fails closed with [`RootError::OutsideApprovedRoots`].
    pub fn resolve_in_path(&self, raw: &Path) -> Result<PathBuf, RootError> {
        if self.canonical.is_empty() {
            return Err(RootError::NoRoots);
        }
        validate_raw_path(raw)?;

        if raw.is_absolute() {
            return self.resolve_absolute_in_path(raw);
        }
        self.resolve_relative_in_path(raw)
    }

    fn resolve_absolute_in_path(&self, raw: &Path) -> Result<PathBuf, RootError> {
        let canonical = fs::canonicalize(raw).map_err(|_| {
            if has_parent_component(raw) {
                RootError::OutsideApprovedRoots
            } else {
                RootError::NotFound
            }
        })?;
        if self.contains_canonical(&canonical) {
            Ok(canonical)
        } else {
            Err(RootError::OutsideApprovedRoots)
        }
    }

    fn resolve_relative_in_path(&self, raw: &Path) -> Result<PathBuf, RootError> {
        let mut saw_escape = false;
        for root in &self.canonical {
            let candidate = root.join(raw);
            let Ok(canonical) = fs::canonicalize(&candidate) else {
                continue;
            };
            if root_contains(root, &canonical) {
                return Ok(canonical);
            }
            saw_escape = true;
        }
        if saw_escape || has_parent_component(raw) {
            Err(RootError::OutsideApprovedRoots)
        } else {
            Err(RootError::NotFound)
        }
    }
}

/// Build a non-following `WalkBuilder` for one canonical `root` that skips noise directories,
/// symlinks/junctions/reparse points, and cloud placeholders before descending or opening.
pub(crate) fn build_safe_walker(
    root: &Path,
    max_depth: usize,
    detector: Arc<dyn PlaceholderDetector>,
) -> WalkBuilder {
    let canonical_root = root.to_path_buf();
    let mut builder = WalkBuilder::new(root);
    builder
        .max_depth(Some(max_depth))
        .follow_links(false)
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            if entry.path_is_symlink() {
                return false;
            }
            if is_skipped_dir_name(entry.file_name()) {
                return false;
            }
            if !root_contains(&canonical_root, entry.path()) {
                return false;
            }
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                return false;
            };
            if is_reparse_or_symlink(&meta) {
                return false;
            }
            !detector.is_placeholder(entry.path(), &meta)
        });
    builder
}

/// Return `true` when `path` is equal to or a descendant of `root` at a component boundary.
#[must_use]
pub fn root_contains(root: &Path, path: &Path) -> bool {
    #[cfg(windows)]
    {
        let mut root_parts = root.components();
        let mut path_parts = path.components();
        loop {
            match (root_parts.next(), path_parts.next()) {
                (None, _) => return true,
                (Some(_), None) => return false,
                (Some(r), Some(p)) if components_equal_win(r, p) => continue,
                (Some(_), Some(_)) => return false,
            }
        }
    }
    #[cfg(not(windows))]
    {
        path.starts_with(root)
    }
}

/// Return `true` when `name` matches a launcher noise directory skipped by local walkers.
#[must_use]
pub(crate) fn is_skipped_dir_name(name: &OsStr) -> bool {
    let text = name.to_string_lossy();
    SKIPPED_DIR_NAMES
        .iter()
        .any(|skipped| skipped.eq_ignore_ascii_case(text.as_ref()))
}

fn validate_raw_path(raw: &Path) -> Result<(), RootError> {
    let os = raw.as_os_str();
    if os.is_empty() {
        return Err(RootError::InvalidPath);
    }
    if os.to_string_lossy().contains('\0') {
        return Err(RootError::InvalidPath);
    }
    Ok(())
}

fn has_parent_component(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, Component::ParentDir))
}

fn paths_equal(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        root_contains(a, b) && root_contains(b, a)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

#[cfg(windows)]
fn components_equal_win(a: Component<'_>, b: Component<'_>) -> bool {
    a.as_os_str()
        .to_string_lossy()
        .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
}
