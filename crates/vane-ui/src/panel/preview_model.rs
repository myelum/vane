//! Pure preview payload types, buffer accounting, and path elision for Precision Split.
//!
//! Kept free of GPUI rendering code so `vane-app` can construct bounded previews on a
//! background worker and hand them to `vane-ui` without UI-thread I/O.

use vane_core::query::{Revision, TargetId};
use vane_core::rank::{Item, MatchRange};

/// One numbered line inside a bounded text or `rg:` content preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewLine {
    /// 1-based line number in the source file.
    pub number: u64,
    /// Tab-expanded, length-capped line text.
    pub text: String,
    /// Validated UTF-8 byte ranges highlighted within `text` (for `rg:` matches).
    pub highlight_ranges: Vec<MatchRange>,
}

/// One child entry shown in a bounded directory preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewFolderEntry {
    /// Child file or folder name.
    pub name: String,
    /// `true` when the child entry is a directory.
    pub is_dir: bool,
}

/// Localized non-text preview state or plain item description.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewNotice {
    /// Selected file is 0 bytes.
    EmptyFile,
    /// Selected directory contains no entries.
    EmptyFolder,
    /// Selected file contains NUL bytes or a known binary extension.
    BinaryFile,
    /// Selected raster image file (thumbnails deferred to v0.2).
    ImageDeferred,
    /// Cloud placeholder skipped before open so it is never hydrated.
    CloudPlaceholder,
    /// Symbolic link, junction, or reparse point skipped before open.
    SymlinkSkipped,
    /// Operating system denied read access.
    NoAccess,
    /// Target path no longer exists on disk.
    Missing,
    /// Plain descriptive subtitle for apps, windows, or actions.
    Description(String),
}

/// Primary content body rendered inside the preview pane well.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewBody {
    /// Bounded text or `rg:` context lines (`<= 16 KiB` total text buffer).
    Text {
        /// Numbered lines displayed in monospace system font.
        lines: Vec<PreviewLine>,
        /// Optional 1-based line number highlighted as the matched `rg:` line.
        highlight_line: Option<u64>,
        /// `true` when the source file exceeded the preview byte or line cap.
        truncated: bool,
    },
    /// Bounded directory listing.
    Folder {
        /// Sorted child entries (folders first).
        entries: Vec<PreviewFolderEntry>,
        /// Count of additional entries beyond `entries`.
        more: usize,
    },
    /// Calm localized notice or item description.
    Notice(PreviewNotice),
}

/// Semantic metadata row label localized via Fluent `.ftl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewDetailKey {
    /// Item kind or file type.
    Type,
    /// 1-based matched line number.
    Line,
    /// Human-readable byte size.
    Size,
    /// Child entry count for folders.
    Items,
    /// Relative modification age.
    Modified,
    /// Parent folder path (middle-elided when long).
    Location,
    /// Executable command or app identifier.
    Runs,
    /// Owning process or window source.
    Where,
    /// Calculator input expression.
    Expression,
}

/// Semantic item category localized via Fluent `.ftl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewItemKind {
    /// Generic file without an extension.
    File,
    /// Directory.
    Folder,
    /// Generic image without an extension.
    Image,
    /// Installed application.
    App,
    /// Open top-level window.
    Window,
    /// Built-in launcher command.
    Action,
}

/// Metadata value rendered in the preview details grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewValue {
    /// Localized item category.
    Kind(PreviewItemKind),
    /// File type label derived from uppercase extension (e.g. `"MD"`).
    FileExtension(String),
    /// Image type label derived from uppercase extension (e.g. `"PNG"`).
    ImageExtension(String),
    /// Numeric count formatted with thousands separators.
    Count(u64),
    /// Folder path elided in the middle to fit the preview column.
    Path(String),
    /// Plain formatted text (size, age, command line, expression).
    Text(String),
}

/// One label/value metadata pair displayed in the preview details grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewDetail {
    /// Semantic label key.
    pub key: PreviewDetailKey,
    /// Structured metadata value.
    pub value: PreviewValue,
}

/// Complete bounded preview payload for one selected result row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewData {
    /// Bounded content body.
    pub body: PreviewBody,
    /// Structured metadata rows shown in the details grid.
    pub details: Vec<PreviewDetail>,
}

impl PreviewData {
    /// Total UTF-8 string bytes currently retained by this preview buffer.
    #[must_use]
    pub fn buffer_bytes(&self) -> usize {
        let body_bytes = match &self.body {
            PreviewBody::Text { lines, .. } => lines.iter().map(|line| line.text.len()).sum(),
            PreviewBody::Folder { entries, .. } => {
                entries.iter().map(|entry| entry.name.len()).sum()
            }
            PreviewBody::Notice(PreviewNotice::Description(text)) => text.len(),
            PreviewBody::Notice(_) => 0,
        };
        let detail_bytes: usize = self
            .details
            .iter()
            .map(|detail| match &detail.value {
                PreviewValue::FileExtension(s)
                | PreviewValue::ImageExtension(s)
                | PreviewValue::Path(s)
                | PreviewValue::Text(s) => s.len(),
                PreviewValue::Kind(_) | PreviewValue::Count(_) => 0,
            })
            .sum();
        body_bytes + detail_bytes
    }
}

/// Revision- and target-tagged async preview reply delivered to [`super::Panel`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewReply {
    /// Monotonic preview revision that initiated this load.
    pub revision: Revision,
    /// Stable `TargetId` of the inspected result row.
    pub target_id: TargetId,
    /// Bounded preview content and metadata.
    pub data: PreviewData,
}

/// Request emitted by [`super::Panel`] when selection changes or when the panel hides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewRequest {
    /// Load a bounded preview asynchronously off the UI thread.
    Load {
        /// Monotonic preview revision tag.
        revision: Revision,
        /// Selected result item to inspect.
        item: Box<Item>,
    },
    /// Cancel any in-flight preview load and drop buffered replies immediately.
    Clear {
        /// Monotonic preview revision invalidating older replies.
        revision: Revision,
    },
}

/// Elide the middle of `path` to at most `max_chars` Unicode scalars while keeping start and tail.
#[must_use]
pub fn middle_path(path: &str, max_chars: usize) -> String {
    let chars: Vec<char> = path.chars().collect();
    if chars.len() <= max_chars || max_chars < 5 {
        return path.to_owned();
    }
    let keep = max_chars - 1;
    let head_len = keep / 2;
    let tail_len = keep - head_len;
    let mut out = String::with_capacity(path.len());
    out.extend(&chars[..head_len]);
    out.push('…');
    out.extend(&chars[chars.len() - tail_len..]);
    out
}
