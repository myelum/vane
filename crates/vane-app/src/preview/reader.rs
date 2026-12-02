//! Bounded filesystem and structured item metadata preview reader.
//!
//! Enforces the 16 KiB text buffer cap, 2 MiB `rg:` line-scan cap, pre-open cloud-placeholder
//! and symlink/reparse checks, deferred image metadata cards (v0.2), and cooperative cancel.

use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, ErrorKind, Read};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use vane_core::rank::{Item, Launch, MatchRange, Target, match_ranges_for};
use vane_ui::panel::{
    PreviewBody, PreviewData, PreviewDetail, PreviewDetailKey, PreviewFolderEntry, PreviewItemKind,
    PreviewLine, PreviewNotice, PreviewValue,
};

use crate::local::roots::{PlaceholderDetector, SystemPlaceholderDetector, is_reparse_or_symlink};
use crate::local::{display_path, format_age, format_size};

/// Maximum UTF-8 bytes retained in a text preview buffer (16 KiB).
pub const PREVIEW_MAX_TEXT_BYTES: usize = 16 * 1024;

/// Maximum bytes scanned from the start of a file when locating an `rg:` matched line (2 MiB).
pub const PREVIEW_LINE_SCAN_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum lines stored in a text or `rg:` context preview.
pub const PREVIEW_MAX_LINES: usize = 60;

/// Maximum Unicode scalar characters kept per preview line.
pub const PREVIEW_MAX_LINE_CHARS: usize = 200;

/// Context lines shown before an `rg:` matched line.
pub const PREVIEW_CONTEXT_BEFORE: u64 = 6;

/// Maximum directory entries displayed in a folder preview.
pub const PREVIEW_FOLDER_SHOWN: usize = 12;

/// Maximum directory entries counted before stopping a folder scan.
pub const PREVIEW_FOLDER_COUNTED: usize = 5_000;

const IMAGE_EXTENSIONS: &[&str] = &[
    "avif", "bmp", "gif", "heic", "ico", "jpeg", "jpg", "png", "tif", "tiff", "webp",
];

const BINARY_EXTENSIONS: &[&str] = &[
    "7z", "avi", "class", "dll", "dmg", "dylib", "eot", "exe", "flac", "gz", "iso", "jar", "lib",
    "mkv", "mov", "mp3", "mp4", "o", "obj", "ogg", "otf", "pdb", "pdf", "pyc", "rlib", "rmeta",
    "so", "tar", "ttf", "wasm", "wav", "woff", "woff2", "xz", "zip", "zst",
];

/// Synchronously build a bounded preview payload on a background thread using system detection.
#[must_use]
pub fn load_preview(item: &Item, cancel: &AtomicBool) -> PreviewData {
    load_preview_with_detector(item, &SystemPlaceholderDetector, cancel)
}

/// Synchronously build a bounded preview payload with an explicit cloud-placeholder `detector`.
#[must_use]
pub fn load_preview_with_detector(
    item: &Item,
    detector: &dyn PlaceholderDetector,
    cancel: &AtomicBool,
) -> PreviewData {
    match &item.target {
        Target::Path(path) => load_path_preview(path, None, item, detector, cancel),
        Target::Line { path, line, text } => {
            load_path_preview(path, Some((*line, text.as_str())), item, detector, cancel)
        }
        Target::App(launch) => load_app_preview(item, launch),
        Target::Window(_) => PreviewData {
            body: PreviewBody::Notice(PreviewNotice::Description(item.title.clone())),
            details: vec![
                PreviewDetail {
                    key: PreviewDetailKey::Type,
                    value: PreviewValue::Kind(PreviewItemKind::Window),
                },
                PreviewDetail {
                    key: PreviewDetailKey::Where,
                    value: PreviewValue::Text(item.detail.clone()),
                },
            ],
        },
        Target::Command(_) => PreviewData {
            body: PreviewBody::Notice(PreviewNotice::Description(item.detail.clone())),
            details: vec![PreviewDetail {
                key: PreviewDetailKey::Type,
                value: PreviewValue::Kind(PreviewItemKind::Action),
            }],
        },
    }
}

fn load_app_preview(item: &Item, launch: &Launch) -> PreviewData {
    let (runs, location) = match launch {
        Launch::Program { program, args } => {
            let name = program.file_name().map_or_else(
                || program.to_string_lossy().into_owned(),
                |n| n.to_string_lossy().into_owned(),
            );
            let cmd = std::iter::once(name)
                .chain(args.iter().cloned())
                .collect::<Vec<_>>()
                .join(" ");
            (Some(cmd), program.parent())
        }
        Launch::Shortcut(path) => (Some(item.title.clone()), path.parent()),
        Launch::AppUserModelId(aumid) => (Some(aumid.clone()), None),
    };
    let mut details = vec![PreviewDetail {
        key: PreviewDetailKey::Type,
        value: PreviewValue::Kind(PreviewItemKind::App),
    }];
    if let Some(runs) = runs.filter(|s| !s.is_empty()) {
        details.push(PreviewDetail {
            key: PreviewDetailKey::Runs,
            value: PreviewValue::Text(runs),
        });
    }
    if let Some(parent) = location.filter(|p| !p.as_os_str().is_empty()) {
        details.push(PreviewDetail {
            key: PreviewDetailKey::Location,
            value: PreviewValue::Path(display_path(parent)),
        });
    }
    PreviewData {
        body: PreviewBody::Notice(PreviewNotice::Description(item.detail.clone())),
        details,
    }
}

fn load_path_preview(
    path: &Path,
    line_hit: Option<(u64, &str)>,
    item: &Item,
    detector: &dyn PlaceholderDetector,
    cancel: &AtomicBool,
) -> PreviewData {
    let lstat = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) => {
            let notice = if error.kind() == ErrorKind::PermissionDenied {
                PreviewNotice::NoAccess
            } else {
                PreviewNotice::Missing
            };
            return PreviewData {
                body: PreviewBody::Notice(notice),
                details: Vec::new(),
            };
        }
    };

    if detector.is_placeholder(path, &lstat) {
        return PreviewData {
            body: PreviewBody::Notice(PreviewNotice::CloudPlaceholder),
            details: file_details(path, &lstat, line_hit.map(|(n, _)| n)),
        };
    }

    if is_reparse_or_symlink(&lstat) {
        return PreviewData {
            body: PreviewBody::Notice(PreviewNotice::SymlinkSkipped),
            details: file_details(path, &lstat, line_hit.map(|(n, _)| n)),
        };
    }

    if lstat.is_dir() {
        return load_folder_preview(path, &lstat, cancel);
    }

    let details = file_details(path, &lstat, line_hit.map(|(n, _)| n));
    if line_hit.is_none() && is_image_extension(path) {
        return PreviewData {
            body: PreviewBody::Notice(PreviewNotice::ImageDeferred),
            details,
        };
    }
    if is_binary_extension(path) {
        return PreviewData {
            body: PreviewBody::Notice(PreviewNotice::BinaryFile),
            details,
        };
    }

    let body = load_text_body(path, &lstat, line_hit, item, cancel);
    PreviewData { body, details }
}

fn load_folder_preview(path: &Path, meta: &Metadata, cancel: &AtomicBool) -> PreviewData {
    let mut details = common_details(path, PreviewValue::Kind(PreviewItemKind::Folder), meta);
    let Ok(read) = fs::read_dir(path) else {
        return PreviewData {
            body: PreviewBody::Notice(PreviewNotice::NoAccess),
            details,
        };
    };

    let mut entries: Vec<PreviewFolderEntry> = Vec::new();
    for entry in read.flatten().take(PREVIEW_FOLDER_COUNTED) {
        if cancel.load(Ordering::Acquire) {
            break;
        }
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        entries.push(PreviewFolderEntry {
            name: entry.file_name().to_string_lossy().into_owned(),
            is_dir,
        });
    }

    details.insert(
        1,
        PreviewDetail {
            key: PreviewDetailKey::Items,
            value: PreviewValue::Count(entries.len() as u64),
        },
    );
    if entries.is_empty() {
        return PreviewData {
            body: PreviewBody::Notice(PreviewNotice::EmptyFolder),
            details,
        };
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    let more = entries.len().saturating_sub(PREVIEW_FOLDER_SHOWN);
    entries.truncate(PREVIEW_FOLDER_SHOWN);
    PreviewData {
        body: PreviewBody::Folder { entries, more },
        details,
    }
}

fn load_text_body(
    path: &Path,
    meta: &Metadata,
    line_hit: Option<(u64, &str)>,
    item: &Item,
    cancel: &AtomicBool,
) -> PreviewBody {
    let Ok(file) = File::open(path) else {
        return PreviewBody::Notice(PreviewNotice::NoAccess);
    };
    let highlight = line_hit.map(|(n, _)| n);
    let first_line = highlight.map_or(1, |n| n.saturating_sub(PREVIEW_CONTEXT_BEFORE).max(1));
    let scan_budget = if highlight.is_some() {
        PREVIEW_LINE_SCAN_BYTES
    } else {
        PREVIEW_MAX_TEXT_BYTES as u64
    };
    let mut buf_reader = BufReader::new(CancelReader {
        inner: file.take(scan_budget),
        cancel,
    });
    let mut raw = Vec::new();
    let mut lines = Vec::new();
    let mut stored_bytes = 0usize;
    let mut truncated = meta.len() > scan_budget;
    let mut line_no = 0u64;

    while lines.len() < PREVIEW_MAX_LINES && !cancel.load(Ordering::Acquire) {
        raw.clear();
        match buf_reader.read_until(b'\n', &mut raw) {
            Ok(0) | Err(_) => break,
            Ok(_) => line_no += 1,
        }
        if raw.contains(&0) {
            return PreviewBody::Notice(PreviewNotice::BinaryFile);
        }
        if line_no < first_line {
            continue;
        }
        let cleaned = clean_line(&raw);
        if stored_bytes + cleaned.len() > PREVIEW_MAX_TEXT_BYTES {
            truncated = true;
            break;
        }
        stored_bytes += cleaned.len();
        let highlight_ranges = if Some(line_no) == highlight {
            find_line_highlight_ranges(&cleaned, item)
        } else {
            Vec::new()
        };
        lines.push(PreviewLine {
            number: line_no,
            text: cleaned,
            highlight_ranges,
        });
    }

    if lines.len() >= PREVIEW_MAX_LINES && meta.len() > stored_bytes as u64 {
        truncated = true;
    }
    finalize_text_lines(lines, highlight, line_hit, item, truncated)
}

fn finalize_text_lines(
    lines: Vec<PreviewLine>,
    highlight: Option<u64>,
    line_hit: Option<(u64, &str)>,
    item: &Item,
    truncated: bool,
) -> PreviewBody {
    if !lines.is_empty() {
        return PreviewBody::Text {
            lines,
            highlight_line: highlight,
            truncated,
        };
    }
    if let Some((hit_no, hit_text)) = line_hit {
        let cleaned = clean_line(hit_text.as_bytes());
        let highlight_ranges = find_line_highlight_ranges(&cleaned, item);
        return PreviewBody::Text {
            lines: vec![PreviewLine {
                number: hit_no,
                text: cleaned,
                highlight_ranges,
            }],
            highlight_line: Some(hit_no),
            truncated: true,
        };
    }
    PreviewBody::Notice(PreviewNotice::EmptyFile)
}

struct CancelReader<'a, R> {
    inner: R,
    cancel: &'a AtomicBool,
}

impl<R: Read> Read for CancelReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Acquire) {
            return Err(io::Error::new(ErrorKind::Interrupted, "preview cancelled"));
        }
        self.inner.read(buf)
    }
}

fn clean_line(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let trimmed = text.trim_end_matches(['\r', '\n']).replace('\t', "    ");
    trimmed.chars().take(PREVIEW_MAX_LINE_CHARS).collect()
}

fn find_line_highlight_ranges(line_text: &str, item: &Item) -> Vec<MatchRange> {
    let tokens = extract_matched_tokens(&item.title, &item.match_ranges);
    if tokens.is_empty() || line_text.is_empty() {
        return Vec::new();
    }
    let lowered_line = line_text.to_lowercase();
    let mut byte_spans: Vec<(usize, usize)> = Vec::new();
    for token in &tokens {
        let needle = token.to_lowercase();
        if !needle.is_empty() {
            collect_literal_spans(&lowered_line, &needle, &mut byte_spans);
        }
    }
    if byte_spans.is_empty() {
        return Vec::new();
    }
    let mut char_indices = Vec::new();
    for (char_pos, (byte_start, _)) in lowered_line.char_indices().enumerate() {
        if byte_spans
            .iter()
            .any(|&(start, end)| byte_start >= start && byte_start < end)
        {
            char_indices.push(char_pos);
        }
    }
    match_ranges_for(line_text, &char_indices)
}

fn extract_matched_tokens<'a>(title: &'a str, ranges: &[MatchRange]) -> Vec<&'a str> {
    let mut tokens: Vec<&'a str> = Vec::new();
    for range in ranges {
        let start = range.bytes.start;
        let end = range.bytes.end;
        if start < end
            && end <= title.len()
            && title.is_char_boundary(start)
            && title.is_char_boundary(end)
        {
            let slice = &title[start..end];
            if !slice.is_empty() && !tokens.contains(&slice) {
                tokens.push(slice);
            }
        }
    }
    tokens
}

fn collect_literal_spans(haystack: &str, needle: &str, out: &mut Vec<(usize, usize)>) {
    let mut offset = 0usize;
    while let Some(rel) = haystack[offset..].find(needle) {
        let start = offset + rel;
        let end = start + needle.len();
        out.push((start, end));
        offset = end;
        if out.len() >= 16 {
            break;
        }
    }
}

fn file_details(path: &Path, meta: &Metadata, line: Option<u64>) -> Vec<PreviewDetail> {
    let kind = match extension(path) {
        Some(ext) if is_image_ext_str(&ext) => PreviewValue::ImageExtension(ext),
        Some(ext) => PreviewValue::FileExtension(ext),
        None => PreviewValue::Kind(PreviewItemKind::File),
    };
    let mut details = common_details(path, kind, meta);
    if let Some(line_no) = line {
        details.insert(
            1,
            PreviewDetail {
                key: PreviewDetailKey::Line,
                value: PreviewValue::Count(line_no),
            },
        );
    }
    details
}

fn common_details(path: &Path, kind: PreviewValue, meta: &Metadata) -> Vec<PreviewDetail> {
    let mut details = vec![PreviewDetail {
        key: PreviewDetailKey::Type,
        value: kind,
    }];
    if !meta.is_dir() {
        details.push(PreviewDetail {
            key: PreviewDetailKey::Size,
            value: PreviewValue::Text(format_size(meta.len())),
        });
    }
    if let Ok(modified) = meta.modified() {
        details.push(PreviewDetail {
            key: PreviewDetailKey::Modified,
            value: PreviewValue::Text(format_age(modified, SystemTime::now())),
        });
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        details.push(PreviewDetail {
            key: PreviewDetailKey::Location,
            value: PreviewValue::Path(display_path(parent)),
        });
    }
    details
}

fn extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .filter(|ext| !ext.is_empty())
}

fn is_image_ext_str(ext: &str) -> bool {
    IMAGE_EXTENSIONS.contains(&ext)
}

fn is_image_extension(path: &Path) -> bool {
    extension(path).is_some_and(|ext| is_image_ext_str(&ext))
}

fn is_binary_extension(path: &Path) -> bool {
    extension(path).is_some_and(|ext| BINARY_EXTENSIONS.contains(&ext.as_str()))
}
