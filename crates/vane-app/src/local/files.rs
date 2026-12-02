//! Bounded local file-system fallback walker and cache.
//!
//! Walks only configured approved roots up to depth 6, 4 seconds, and a 4 MiB cache budget,
//! checks cancellation cooperatively at directory boundaries, skips junctions/reparse points
//! and cloud placeholders before opening, and supports instant cache eviction on index recovery.

use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime};

use vane_core::query::{FileTerms, TargetId};
use vane_core::rank::{Item, Kind, Ranker, Target, sort_and_cap};

use super::roots::{
    ApprovedRoots, PlaceholderDetector, SystemPlaceholderDetector, build_safe_walker,
    is_reparse_or_symlink,
};
use super::{display_path, format_age, format_size};

/// Default maximum directory depth for local fallback walks.
pub const LOCAL_MAX_DEPTH: usize = 6;

/// Default wall-clock deadline for one local fallback walk.
pub const LOCAL_WALK_DEADLINE: Duration = Duration::from_secs(4);

/// Default memory budget for cached local walk entries (4 MiB).
pub const LOCAL_CACHE_BUDGET_BYTES: usize = 4 * 1024 * 1024;

/// Default maximum number of hits returned from a local name query.
pub const LOCAL_SEARCH_LIMIT: usize = 200;

const CANCEL_STRIDE: usize = 256;
const STAT_ROWS: usize = 40;
const STAT_BUDGET: Duration = Duration::from_millis(30);

/// Tunable bounds for [`LocalFiles`] (defaults enforce depth 6, 4 s, 4 MiB).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalWalkConfig {
    /// Maximum directory traversal depth below each approved root.
    pub max_depth: usize,
    /// Wall-clock deadline for one walk pass.
    pub deadline: Duration,
    /// Approximate memory ceiling for cached entries in bytes.
    pub cache_budget_bytes: usize,
}

impl Default for LocalWalkConfig {
    fn default() -> Self {
        Self {
            max_depth: LOCAL_MAX_DEPTH,
            deadline: LOCAL_WALK_DEADLINE,
            cache_budget_bytes: LOCAL_CACHE_BUDGET_BYTES,
        }
    }
}

/// Summary of one local walk attempt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WalkSummary {
    /// Number of entries currently cached after the walk.
    pub entries: usize,
    /// Approximate cached memory footprint in bytes.
    pub cached_bytes: usize,
    /// `true` when the walk stopped early due to the deadline or 4 MiB budget.
    pub truncated: bool,
    /// `true` when the walk stopped early due to cooperative cancellation.
    pub cancelled: bool,
}

/// One file or folder hit produced by either the index service or local fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHit {
    /// Absolute entry path.
    pub path: PathBuf,
    /// `true` for directories, `false` for regular files.
    pub is_dir: bool,
    /// Optional byte size for regular files.
    pub size: Option<u64>,
    /// Optional modification timestamp.
    pub modified: Option<SystemTime>,
}

#[derive(Debug, Clone)]
struct LocalEntry {
    path: PathBuf,
    name: String,
    is_dir: bool,
}

impl LocalEntry {
    fn approx_bytes(&self) -> usize {
        size_of::<Self>()
            .saturating_add(self.path.as_os_str().len())
            .saturating_add(self.name.len())
    }
}

#[derive(Debug, Default)]
struct Cache {
    entries: Vec<LocalEntry>,
    bytes: usize,
    truncated: bool,
    complete: bool,
}

/// Bounded in-memory local file cache restricted to [`ApprovedRoots`].
pub struct LocalFiles {
    roots: ApprovedRoots,
    config: LocalWalkConfig,
    detector: Arc<dyn PlaceholderDetector>,
    cache: RwLock<Cache>,
    walk_lock: Mutex<()>,
    walk_count: AtomicUsize,
}

impl LocalFiles {
    /// Create a local walker over `roots` with default limits (depth 6, 4 s, 4 MiB).
    #[must_use]
    pub fn new(roots: ApprovedRoots) -> Self {
        Self::with_config(
            roots,
            LocalWalkConfig::default(),
            Arc::new(SystemPlaceholderDetector),
        )
    }

    /// Create a local walker over the user's home folder with default limits.
    #[must_use]
    pub fn home() -> Self {
        Self::new(ApprovedRoots::home())
    }

    /// Create a local walker with custom bounds and placeholder detector (used by tests).
    #[must_use]
    pub fn with_config(
        roots: ApprovedRoots,
        config: LocalWalkConfig,
        detector: Arc<dyn PlaceholderDetector>,
    ) -> Self {
        Self {
            roots,
            config,
            detector,
            cache: RwLock::new(Cache::default()),
            walk_lock: Mutex::new(()),
            walk_count: AtomicUsize::new(0),
        }
    }

    /// Approved canonical roots owned by this walker.
    #[must_use]
    pub fn roots(&self) -> &ApprovedRoots {
        &self.roots
    }

    /// Configured placeholder detector shared with metadata and content checks.
    #[must_use]
    pub fn placeholder_detector(&self) -> Arc<dyn PlaceholderDetector> {
        Arc::clone(&self.detector)
    }

    /// Number of completed or attempted walks performed since creation.
    #[must_use]
    pub fn walk_count(&self) -> usize {
        self.walk_count.load(Ordering::Acquire)
    }

    /// Current number of entries retained in the local cache.
    #[must_use]
    pub fn cached_entry_count(&self) -> usize {
        self.cache
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .entries
            .len()
    }

    /// Current approximate byte size retained in the local cache.
    #[must_use]
    pub fn cached_bytes(&self) -> usize {
        self.cache
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .bytes
    }

    /// Evict all cached local walk entries and release backing capacity (called on index recovery).
    pub fn evict_cache(&self) {
        let _guard = self
            .walk_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut cache = self.cache.write().unwrap_or_else(PoisonError::into_inner);
        cache.entries.clear();
        cache.entries.shrink_to_fit();
        cache.bytes = 0;
        cache.truncated = false;
        cache.complete = false;
    }

    /// Populate the local cache once if not already complete, checking `cancel` at directory boundaries.
    pub fn ensure_walked(&self, cancel: &AtomicBool) -> WalkSummary {
        {
            let cache = self.cache.read().unwrap_or_else(PoisonError::into_inner);
            if cache.complete {
                return WalkSummary {
                    entries: cache.entries.len(),
                    cached_bytes: cache.bytes,
                    truncated: cache.truncated,
                    cancelled: false,
                };
            }
        }
        if cancel.load(Ordering::Acquire) {
            return WalkSummary {
                cancelled: true,
                ..WalkSummary::default()
            };
        }

        let _walk_guard = self
            .walk_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        {
            let cache = self.cache.read().unwrap_or_else(PoisonError::into_inner);
            if cache.complete {
                return WalkSummary {
                    entries: cache.entries.len(),
                    cached_bytes: cache.bytes,
                    truncated: cache.truncated,
                    cancelled: false,
                };
            }
        }
        self.run_walk(cancel)
    }

    /// Rank cached local entries against `terms`, honoring cooperative `cancel`.
    #[must_use]
    pub fn search(&self, terms: &FileTerms, limit: usize, cancel: &AtomicBool) -> Vec<FileHit> {
        if terms.is_empty() || limit == 0 || cancel.load(Ordering::Acquire) {
            return Vec::new();
        }
        let text = terms.text();
        let by_path = text.contains(['/', '\\']);
        let mut ranker = Ranker::new(&text);
        let cache = self.cache.read().unwrap_or_else(PoisonError::into_inner);
        let mut scored: Vec<(u32, &LocalEntry)> = Vec::new();

        for (index, entry) in cache.entries.iter().enumerate() {
            if index % CANCEL_STRIDE == 0 && cancel.load(Ordering::Acquire) {
                return Vec::new();
            }
            if !terms.extensions.is_empty() && !has_extension(&entry.path, &terms.extensions) {
                continue;
            }
            let matched = if by_path {
                ranker.title(&entry.path.to_string_lossy())
            } else {
                ranker.title(&entry.name)
            };
            if let Some(found) = matched {
                let depth = u32::try_from(entry.path.components().count()).unwrap_or(0);
                scored.push((found.score.saturating_sub(depth), entry));
            }
        }

        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.name.len().cmp(&b.1.name.len()))
                .then_with(|| a.1.path.cmp(&b.1.path))
        });

        scored
            .into_iter()
            .take(limit)
            .map(|(_, entry)| FileHit {
                path: entry.path.clone(),
                is_dir: entry.is_dir,
                size: None,
                modified: None,
            })
            .collect()
    }

    fn run_walk(&self, cancel: &AtomicBool) -> WalkSummary {
        self.walk_count.fetch_add(1, Ordering::AcqRel);
        let started = Instant::now();
        let mut acc = WalkAccumulator::default();

        for root in self.roots.as_slice() {
            if !self.walk_one_root(root, started, cancel, &mut acc) {
                break;
            }
        }

        let summary = WalkSummary {
            entries: acc.entries.len(),
            cached_bytes: acc.used_bytes,
            truncated: acc.truncated,
            cancelled: acc.cancelled,
        };
        if !acc.cancelled {
            // Vec doubling can leave up to half the buffer unused; the cache lives for the whole
            // hidden lifetime, so give that slack back before publishing it.
            acc.entries.shrink_to_fit();
            let mut cache = self.cache.write().unwrap_or_else(PoisonError::into_inner);
            cache.entries = acc.entries;
            cache.bytes = acc.used_bytes;
            cache.truncated = acc.truncated;
            cache.complete = true;
        }
        summary
    }

    fn walk_one_root(
        &self,
        root: &Path,
        started: Instant,
        cancel: &AtomicBool,
        acc: &mut WalkAccumulator,
    ) -> bool {
        if cancel.load(Ordering::Acquire) {
            acc.cancelled = true;
            return false;
        }
        let walker = build_safe_walker(root, self.config.max_depth, Arc::clone(&self.detector));
        for entry in walker.build().flatten() {
            if cancel.load(Ordering::Acquire) {
                acc.cancelled = true;
                return false;
            }
            if started.elapsed() >= self.config.deadline {
                acc.truncated = true;
                return false;
            }
            if entry.depth() == 0 {
                continue;
            }
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            let item = LocalEntry {
                name: entry.file_name().to_string_lossy().into_owned(),
                path: entry.into_path(),
                is_dir,
            };
            let cost = item.approx_bytes();
            if acc.used_bytes.saturating_add(cost) > self.config.cache_budget_bytes {
                acc.truncated = true;
                return false;
            }
            acc.used_bytes = acc.used_bytes.saturating_add(cost);
            acc.entries.push(item);
        }
        true
    }
}

#[derive(Default)]
struct WalkAccumulator {
    entries: Vec<LocalEntry>,
    used_bytes: usize,
    truncated: bool,
    cancelled: bool,
}

/// Populate size and modification time for the first rows using non-following `symlink_metadata`,
/// skipping reparse points and cloud placeholders without opening files.
pub fn fill_metadata(hits: &mut [FileHit], detector: &dyn PlaceholderDetector) {
    let started = Instant::now();
    for hit in hits.iter_mut().take(STAT_ROWS) {
        if started.elapsed() >= STAT_BUDGET {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(&hit.path) else {
            continue;
        };
        if is_reparse_or_symlink(&meta) || detector.is_placeholder(&hit.path, &meta) {
            continue;
        }
        hit.is_dir = meta.is_dir();
        hit.size = (!meta.is_dir()).then_some(meta.len());
        hit.modified = meta.modified().ok();
    }
}

/// Convert file hits into deterministically ranked `(folders, files)` rows with Unicode match ranges.
#[must_use]
pub fn hits_to_items(
    hits: &[FileHit],
    terms: &FileTerms,
    now: SystemTime,
) -> (Vec<Item>, Vec<Item>) {
    let mut ranker = Ranker::new(&terms.text());
    let mut folders = Vec::new();
    let mut files = Vec::new();
    for (position, hit) in hits.iter().enumerate() {
        let name = hit
            .path
            .file_name()
            .map_or_else(|| hit.path.to_string_lossy(), |n| n.to_string_lossy())
            .into_owned();
        let fallback_score = u32::try_from(hits.len().saturating_sub(position)).unwrap_or(0);
        let (score, matches, match_ranges) = ranker.title(&name).map_or_else(
            || (fallback_score, Vec::new(), Vec::new()),
            |scored| (scored.score, scored.matches, scored.match_ranges),
        );
        let detail = hit.path.parent().map(display_path).unwrap_or_default();
        let badge = format_badge(hit, now);
        let item = Item {
            id: TargetId::for_path(&hit.path),
            kind: if hit.is_dir { Kind::Folder } else { Kind::File },
            title: name,
            detail,
            matches,
            match_ranges,
            badge,
            score,
            target: Target::Path(hit.path.clone()),
        };
        if hit.is_dir {
            folders.push(item);
        } else {
            files.push(item);
        }
    }
    sort_and_cap(&mut folders, LOCAL_SEARCH_LIMIT);
    sort_and_cap(&mut files, LOCAL_SEARCH_LIMIT);
    (folders, files)
}

fn format_badge(hit: &FileHit, now: SystemTime) -> String {
    match (hit.size, hit.modified) {
        (Some(size), Some(modified)) => {
            format!("{} · {}", format_size(size), format_age(modified, now))
        }
        (Some(size), None) => format_size(size),
        (None, Some(modified)) => format_age(modified, now),
        (None, None) => String::new(),
    }
}

fn has_extension(path: &Path, wanted: &[String]) -> bool {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .is_some_and(|ext| wanted.contains(&ext))
}
