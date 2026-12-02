//! In-process `rg:` content search backed by `grep-searcher`, `grep-regex`, and `ignore`.
//!
//! Enforces canonicalized `in:` root containment, regex compilation and DFA size caps,
//! pre-open skips for ignored, binary, oversized, and cloud-placeholder files, block-level
//! cooperative cancellation, a 2.5 s deadline, capped excerpts, and zero pattern logging.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use grep_matcher::Matcher;
use grep_regex::{RegexMatcher, RegexMatcherBuilder};
use grep_searcher::sinks::Lossy;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder};
use vane_core::query::TargetId;
use vane_core::rank::{ContentSummary, Item, Kind, MatchRange, Target, match_ranges_for};

use super::display_path;
use super::roots::{
    ApprovedRoots, PlaceholderDetector, RootError, SystemPlaceholderDetector, build_safe_walker,
    is_reparse_or_symlink,
};

/// Minimum character count required before scanning disk contents.
pub const MIN_CONTENT_PATTERN_CHARS: usize = 2;

/// Maximum UTF-8 byte length accepted for a content search pattern.
pub const MAX_CONTENT_PATTERN_BYTES: usize = 512;

/// Compiled regex program memory cap (1 MiB) to prevent ReDoS/compile blowups.
pub const REGEX_SIZE_LIMIT_BYTES: usize = 1024 * 1024;

/// Regex DFA cache memory cap (2 MiB) to bound memory use during scanning.
pub const REGEX_DFA_SIZE_LIMIT_BYTES: usize = 2 * 1024 * 1024;

/// Maximum AST nesting depth permitted in user regular expressions.
pub const REGEX_NEST_LIMIT: u32 = 64;

/// Maximum directory depth searched by `rg:`.
pub const CONTENT_MAX_DEPTH: usize = 8;

/// Maximum file size eligible for in-process content scanning (2 MiB).
pub const MAX_CONTENT_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum total line matches returned by one `rg:` search.
pub const MAX_CONTENT_HITS: usize = 60;

/// Maximum line matches recorded from a single file.
pub const MAX_CONTENT_HITS_PER_FILE: usize = 5;

/// Wall-clock deadline for one `rg:` search pass (2.5 s).
pub const CONTENT_DEADLINE: Duration = Duration::from_millis(2_500);

/// Maximum character count preserved for a stored matched line.
pub const MAX_LINE_CHARS: usize = 512;

/// Maximum visible character count in a displayed excerpt.
pub const MAX_EXCERPT_CHARS: usize = 120;

const EXCERPT_LEAD_CHARS: usize = 48;
const MAX_LINE_SPANS: usize = 16;

/// Known binary extensions skipped before opening to avoid wasted I/O.
const BINARY_EXTENSIONS: &[&str] = &[
    "7z", "avi", "bmp", "class", "dll", "dmg", "dylib", "eot", "exe", "flac", "gif", "gz", "ico",
    "iso", "jar", "jpeg", "jpg", "lib", "mkv", "mov", "mp3", "mp4", "o", "obj", "ogg", "otf",
    "pdb", "pdf", "png", "pyc", "rlib", "rmeta", "so", "tar", "ttf", "wasm", "wav", "webp", "woff",
    "woff2", "xz", "zip", "zst",
];

/// Tunable bounds for in-process content search (defaults match the F10 contract).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentConfig {
    /// Maximum directory traversal depth.
    pub max_depth: usize,
    /// Maximum file size scanned in bytes.
    pub max_file_bytes: u64,
    /// Maximum total hits across all files.
    pub max_hits: usize,
    /// Maximum hits recorded per file.
    pub per_file_hits: usize,
    /// Wall-clock deadline for one content search.
    pub deadline: Duration,
    /// Maximum pattern length in UTF-8 bytes.
    pub max_pattern_bytes: usize,
    /// Maximum compiled regex size in bytes.
    pub regex_size_limit: usize,
    /// Maximum regex DFA size in bytes.
    pub regex_dfa_size_limit: usize,
}

impl Default for ContentConfig {
    fn default() -> Self {
        Self {
            max_depth: CONTENT_MAX_DEPTH,
            max_file_bytes: MAX_CONTENT_FILE_BYTES,
            max_hits: MAX_CONTENT_HITS,
            per_file_hits: MAX_CONTENT_HITS_PER_FILE,
            deadline: CONTENT_DEADLINE,
            max_pattern_bytes: MAX_CONTENT_PATTERN_BYTES,
            regex_size_limit: REGEX_SIZE_LIMIT_BYTES,
            regex_dfa_size_limit: REGEX_DFA_SIZE_LIMIT_BYTES,
        }
    }
}

/// Typed `rg:` content search request with optional `in:` scope path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentQuery {
    /// Literal substring or regular expression pattern.
    pub pattern: String,
    /// `true` when `pattern` is evaluated as a regular expression.
    pub regex: bool,
    /// Optional `in:` directory or file scope checked against approved roots.
    pub scope_path: Option<PathBuf>,
}

impl ContentQuery {
    /// Construct a query directly without parsing `in:` modifiers from `pattern`.
    #[must_use]
    pub fn new(pattern: impl Into<String>, regex: bool) -> Self {
        Self {
            pattern: pattern.into(),
            regex,
            scope_path: None,
        }
    }

    /// Attach an `in:` scope path to this query.
    #[must_use]
    pub fn with_scope_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.scope_path = Some(path.into());
        self
    }

    /// Parse raw `Intent::Contents` fields, extracting an optional `in:<path>` modifier.
    #[must_use]
    pub fn parse(raw_pattern: &str, regex: bool) -> Self {
        if regex {
            return Self::new(raw_pattern.trim(), true);
        }
        let (pattern_part, scope_path) = extract_in_clause(raw_pattern.trim());
        let trimmed = pattern_part.trim();
        if trimmed.len() > 2
            && let Some(inner) = trimmed.strip_prefix('/').and_then(|s| s.strip_suffix('/'))
        {
            return Self {
                pattern: inner.to_owned(),
                regex: true,
                scope_path,
            };
        }
        Self {
            pattern: trimmed.to_owned(),
            regex: false,
            scope_path,
        }
    }
}

/// Outcome classification for one `rg:` content search pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContentStatus {
    /// Search completed normally (possibly truncated at the hit or deadline cap).
    #[default]
    Ok,
    /// Pattern was shorter than [`MIN_CONTENT_PATTERN_CHARS`].
    TooShort,
    /// Pattern exceeded the configured UTF-8 byte ceiling.
    PatternTooLong,
    /// Regular expression failed to compile or exceeded regex/DFA size limits.
    InvalidPattern,
    /// Requested `in:` path escaped or lay outside approved roots.
    PathOutsideRoots,
    /// Requested `in:` path did not exist or no approved roots were reachable.
    PathNotFound,
    /// Search was cancelled cooperatively before completion.
    Cancelled,
}

/// One matched line inside a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineHit {
    /// Canonical path of the matched file.
    pub path: PathBuf,
    /// 1-based line number.
    pub line: u64,
    /// Capped raw line text (without trailing CR/LF).
    pub text: String,
    /// Windowed display excerpt with leading indentation removed.
    pub excerpt: String,
    /// Matched Unicode scalar positions in [`Self::excerpt`].
    pub matches: Vec<usize>,
    /// Contiguous character and UTF-8 byte highlight ranges in [`Self::excerpt`].
    pub match_ranges: Vec<MatchRange>,
}

/// Aggregate result of one in-process `rg:` content search.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContentReply {
    /// Matched lines in walk order (at most [`MAX_CONTENT_HITS`]).
    pub hits: Vec<LineHit>,
    /// Number of files actually opened and scanned.
    pub files_searched: usize,
    /// Number of candidate files skipped pre-open (placeholder, binary, oversized, or symlink).
    pub files_skipped: usize,
    /// `true` when stopped early by hit cap or deadline.
    pub truncated: bool,
    /// Completion or validation status.
    pub status: ContentStatus,
}

impl ContentReply {
    /// Convert counters into `vane_core::rank::ContentSummary`.
    #[must_use]
    pub fn summary(&self) -> ContentSummary {
        ContentSummary {
            hits: self.hits.len(),
            files_searched: self.files_searched,
            truncated: self.truncated,
        }
    }
}

/// Search `roots` in-process using default F10 limits and system placeholder detection.
#[must_use]
pub fn search(roots: &ApprovedRoots, query: &ContentQuery, cancel: &AtomicBool) -> ContentReply {
    search_with_config(
        roots,
        query,
        ContentConfig::default(),
        Arc::new(SystemPlaceholderDetector),
        cancel,
    )
}

/// Search `roots` in-process with custom limits and placeholder detector (used by tests).
#[must_use]
pub fn search_with_config(
    roots: &ApprovedRoots,
    query: &ContentQuery,
    config: ContentConfig,
    detector: Arc<dyn PlaceholderDetector>,
    cancel: &AtomicBool,
) -> ContentReply {
    if cancel.load(Ordering::Acquire) {
        return ContentReply {
            status: ContentStatus::Cancelled,
            ..ContentReply::default()
        };
    }
    if query.pattern.chars().count() < MIN_CONTENT_PATTERN_CHARS {
        return ContentReply {
            status: ContentStatus::TooShort,
            ..ContentReply::default()
        };
    }
    if query.pattern.len() > config.max_pattern_bytes {
        return ContentReply {
            status: ContentStatus::PatternTooLong,
            ..ContentReply::default()
        };
    }

    let search_roots = match resolve_search_roots(roots, query.scope_path.as_deref()) {
        Ok(resolved) => resolved,
        Err(status) => {
            return ContentReply {
                status,
                ..ContentReply::default()
            };
        }
    };

    let Ok(matcher) = build_matcher(&query.pattern, query.regex, config) else {
        return ContentReply {
            status: ContentStatus::InvalidPattern,
            ..ContentReply::default()
        };
    };

    let deadline = Instant::now() + config.deadline;
    let mut searcher = SearcherBuilder::new()
        .line_number(true)
        .binary_detection(BinaryDetection::quit(0))
        .build();
    let mut reply = ContentReply::default();
    let mut ctx = ScanContext {
        searcher: &mut searcher,
        matcher: &matcher,
        detector: detector.as_ref(),
        config,
        deadline,
        cancel,
    };

    for root in &search_roots {
        if !scan_root(root, &mut ctx, Arc::clone(&detector), &mut reply) {
            break;
        }
    }

    if reply.hits.len() > config.max_hits {
        reply.hits.truncate(config.max_hits);
        reply.truncated = true;
    }
    tracing::debug!(
        files_searched = reply.files_searched,
        files_skipped = reply.files_skipped,
        hits = reply.hits.len(),
        truncated = reply.truncated,
        status = ?reply.status,
        "in-process content search completed"
    );
    reply
}

struct ScanContext<'a> {
    searcher: &'a mut Searcher,
    matcher: &'a RegexMatcher,
    detector: &'a dyn PlaceholderDetector,
    config: ContentConfig,
    deadline: Instant,
    cancel: &'a AtomicBool,
}

fn scan_root(
    root: &Path,
    ctx: &mut ScanContext<'_>,
    detector: Arc<dyn PlaceholderDetector>,
    reply: &mut ContentReply,
) -> bool {
    if root.is_file() {
        return scan_single_file(root, ctx, reply);
    }
    let walker = build_safe_walker(root, ctx.config.max_depth, detector);
    for entry in walker.build().flatten() {
        if ctx.cancel.load(Ordering::Acquire) {
            reply.status = ContentStatus::Cancelled;
            return false;
        }
        if Instant::now() >= ctx.deadline || reply.hits.len() >= ctx.config.max_hits {
            reply.truncated = true;
            return false;
        }
        if entry.file_type().is_some_and(|kind| kind.is_file())
            && !scan_single_file(entry.path(), ctx, reply)
        {
            return false;
        }
    }
    true
}

fn scan_single_file(path: &Path, ctx: &mut ScanContext<'_>, reply: &mut ContentReply) -> bool {
    if ctx.cancel.load(Ordering::Acquire) {
        reply.status = ContentStatus::Cancelled;
        return false;
    }
    if Instant::now() >= ctx.deadline || reply.hits.len() >= ctx.config.max_hits {
        reply.truncated = true;
        return false;
    }
    if has_binary_extension(path) {
        reply.files_skipped += 1;
        return true;
    }
    let Ok(lstat) = fs::symlink_metadata(path) else {
        reply.files_skipped += 1;
        return true;
    };
    if !lstat.is_file()
        || is_reparse_or_symlink(&lstat)
        || ctx.detector.is_placeholder(path, &lstat)
        || lstat.len() > ctx.config.max_file_bytes
    {
        reply.files_skipped += 1;
        return true;
    }
    let Ok(file) = File::open(path) else {
        reply.files_skipped += 1;
        return true;
    };
    let Ok(meta) = file.metadata() else {
        reply.files_skipped += 1;
        return true;
    };
    if !meta.is_file() || meta.len() > ctx.config.max_file_bytes {
        reply.files_skipped += 1;
        return true;
    }

    reply.files_searched += 1;
    search_opened_file(path, file, ctx, reply)
}

fn search_opened_file(
    path: &Path,
    file: File,
    ctx: &mut ScanContext<'_>,
    reply: &mut ContentReply,
) -> bool {
    let reader = CancelDeadlineReader {
        inner: file,
        cancel: ctx.cancel,
        deadline: ctx.deadline,
    };
    let mut per_file = 0usize;
    let remaining_total = ctx.config.max_hits.saturating_sub(reply.hits.len());
    let file_cap = ctx.config.per_file_hits.min(remaining_total);
    if file_cap == 0 {
        reply.truncated = true;
        return false;
    }

    let matcher = ctx.matcher;
    let cancel = ctx.cancel;
    let deadline = ctx.deadline;
    let sink = Lossy(|number, line: &str| {
        if cancel.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Ok(false);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let found_spans = find_spans(matcher, trimmed);
        let (excerpt_text, matches) = build_excerpt(trimmed, &found_spans);
        let match_ranges = match_ranges_for(&excerpt_text, &matches);
        reply.hits.push(LineHit {
            path: path.to_path_buf(),
            line: number,
            text: trimmed.chars().take(MAX_LINE_CHARS).collect(),
            excerpt: excerpt_text,
            matches,
            match_ranges,
        });
        per_file += 1;
        Ok(per_file < file_cap)
    });

    if let Err(error) = ctx.searcher.search_reader(matcher, reader, sink) {
        match error.kind() {
            ErrorKind::Interrupted if ctx.cancel.load(Ordering::Acquire) => {
                reply.status = ContentStatus::Cancelled;
                return false;
            }
            ErrorKind::TimedOut => {
                reply.truncated = true;
                return false;
            }
            _ => {
                tracing::trace!(kind = ?error.kind(), "skipped unreadable file during content scan");
            }
        }
    }

    if ctx.cancel.load(Ordering::Acquire) {
        reply.status = ContentStatus::Cancelled;
        return false;
    }
    if reply.hits.len() >= ctx.config.max_hits || Instant::now() >= ctx.deadline {
        reply.truncated = true;
        return false;
    }
    true
}

struct CancelDeadlineReader<'a, R> {
    inner: R,
    cancel: &'a AtomicBool,
    deadline: Instant,
}

impl<R: Read> Read for CancelDeadlineReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(ErrorKind::Interrupted, "search cancelled"));
        }
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(ErrorKind::TimedOut, "search deadline"));
        }
        self.inner.read(buf)
    }
}

fn resolve_search_roots(
    roots: &ApprovedRoots,
    scope_path: Option<&Path>,
) -> Result<Vec<PathBuf>, ContentStatus> {
    if let Some(raw_scope) = scope_path {
        let canonical = roots.resolve_in_path(raw_scope).map_err(map_root_error)?;
        return Ok(vec![canonical]);
    }
    if roots.is_empty() {
        return Err(ContentStatus::PathNotFound);
    }
    Ok(roots.as_slice().to_vec())
}

const fn map_root_error(error: RootError) -> ContentStatus {
    match error {
        RootError::OutsideApprovedRoots | RootError::InvalidPath => ContentStatus::PathOutsideRoots,
        RootError::NotFound | RootError::NoRoots => ContentStatus::PathNotFound,
    }
}

fn build_matcher(
    pattern: &str,
    regex: bool,
    config: ContentConfig,
) -> Result<RegexMatcher, grep_regex::Error> {
    RegexMatcherBuilder::new()
        .case_smart(true)
        .fixed_strings(!regex)
        .size_limit(config.regex_size_limit)
        .dfa_size_limit(config.regex_dfa_size_limit)
        .nest_limit(REGEX_NEST_LIMIT)
        .build(pattern)
}

fn find_spans(matcher: &RegexMatcher, line: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let result = matcher.find_iter(line.as_bytes(), |found| {
        spans.push((found.start(), found.end()));
        spans.len() < MAX_LINE_SPANS
    });
    if result.is_err() {
        spans.clear();
    }
    spans
}

/// Build a capped display excerpt windowed around the first match with matched scalar positions.
///
/// Runs in O(excerpt length) time and memory even on multi-megabyte single-line files.
#[must_use]
pub fn build_excerpt(line: &str, spans: &[(usize, usize)]) -> (String, Vec<usize>) {
    let lead_byte = line.len().saturating_sub(line.trim_start().len());
    let first_byte = spans.iter().map(|&(start, _)| start).min();
    let start_byte = pick_excerpt_start_byte(line, lead_byte, first_byte);
    let cut_front = start_byte > lead_byte;

    let mut text = String::new();
    let mut matches = Vec::new();
    let mut pos = 0usize;
    if cut_front {
        text.push('…');
        pos = 1;
    }

    let tail = &line[start_byte..];
    let mut iter = tail.char_indices();
    for (rel_byte, ch) in (&mut iter).take(MAX_EXCERPT_CHARS) {
        let abs_byte = start_byte + rel_byte;
        if spans
            .iter()
            .any(|&(start, end)| abs_byte >= start && abs_byte < end)
        {
            matches.push(pos);
        }
        text.push(if ch == '\t' { ' ' } else { ch });
        pos += 1;
    }
    if iter.next().is_some() {
        text.push('…');
    }

    let trimmed_len = text.trim_end().len();
    text.truncate(trimmed_len);
    let trimmed_chars = text.chars().count();
    matches.retain(|&idx| idx < trimmed_chars);
    (text, matches)
}

fn pick_excerpt_start_byte(line: &str, lead_byte: usize, first_byte: Option<usize>) -> usize {
    let Some(first) = first_byte else {
        return lead_byte;
    };
    if first <= lead_byte || !line.is_char_boundary(first) {
        return lead_byte;
    }
    let prefix = &line[lead_byte..first];
    if prefix.chars().take(EXCERPT_LEAD_CHARS + 1).count() <= EXCERPT_LEAD_CHARS {
        return lead_byte;
    }
    let back = EXCERPT_LEAD_CHARS / 2;
    prefix
        .char_indices()
        .rev()
        .nth(back.saturating_sub(1))
        .map_or(lead_byte, |(rel, _)| lead_byte + rel)
}

/// Convert [`LineHit`] rows into ranked [`Item`] entries for `SearchPatch::Lines`.
#[must_use]
pub fn to_items(hits: &[LineHit]) -> Vec<Item> {
    hits.iter()
        .map(|hit| {
            let name = hit
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let folder = hit.path.parent().map(display_path).unwrap_or_default();
            Item {
                id: TargetId::for_line(&hit.path, hit.line),
                kind: Kind::Line,
                title: hit.excerpt.clone(),
                detail: format!("{name}:{} · {folder}", hit.line),
                matches: hit.matches.clone(),
                match_ranges: hit.match_ranges.clone(),
                badge: format!("L{}", hit.line),
                score: 0,
                target: Target::Line {
                    path: hit.path.clone(),
                    line: hit.line,
                    text: hit.text.clone(),
                },
            }
        })
        .collect()
}

fn has_binary_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            BINARY_EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
}

fn extract_in_clause(raw: &str) -> (String, Option<PathBuf>) {
    if let Some((scope, rest)) = take_leading_in_clause(raw) {
        return (rest.to_owned(), Some(scope));
    }
    if let Some((rest, scope)) = take_trailing_in_clause(raw) {
        return (rest.to_owned(), Some(scope));
    }
    (raw.to_owned(), None)
}

fn take_leading_in_clause(raw: &str) -> Option<(PathBuf, &str)> {
    let after = raw.strip_prefix("in:")?;
    if let Some(quoted) = after.strip_prefix('"') {
        let end = quoted.find('"')?;
        let path_str = &quoted[..end];
        let rest = quoted[end + 1..].trim_start();
        if path_str.is_empty() || rest.is_empty() {
            return None;
        }
        return Some((PathBuf::from(path_str), rest));
    }
    let split = after.find(char::is_whitespace)?;
    let path_str = &after[..split];
    let rest = after[split..].trim_start();
    if path_str.is_empty() || rest.is_empty() {
        return None;
    }
    Some((PathBuf::from(path_str), rest))
}

fn take_trailing_in_clause(raw: &str) -> Option<(&str, PathBuf)> {
    let idx = raw.rfind(" in:")?;
    let head = raw[..idx].trim_end();
    let after = raw[idx + 4..].trim();
    if head.is_empty() || after.is_empty() {
        return None;
    }
    if let Some(inner) = after.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        if inner.is_empty() {
            return None;
        }
        return Some((head, PathBuf::from(inner)));
    }
    if after.contains(char::is_whitespace) {
        return None;
    }
    Some((head, PathBuf::from(after)))
}
