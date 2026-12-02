//! Pure query parsing, scope resolution, revisions, and stable target IDs.
//!
//! Turns raw launcher input and the selected scope into one typed intent without
//! touching the file system, UI, or operating-system APIs.

use std::fmt;
use std::path::Path;

/// Monotonic revision counter tagging search passes and view updates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Revision(pub u64);

impl Revision {
    /// Return the next strictly greater revision number.
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    /// Raw numeric revision value.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

/// Filter strip above the result list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum Scope {
    /// Combined overview across all name sources.
    #[default]
    All,
    /// Files and folders only.
    Files,
    /// Installed applications only.
    Apps,
    /// Full-text content matches inside files.
    Content,
    /// Open top-level windows only.
    Windows,
    /// Built-in quick actions only.
    Actions,
}

impl Scope {
    /// Strip order; index plus one corresponds to the Alt+digit shortcut.
    pub const ALL: [Self; 6] = [
        Self::All,
        Self::Files,
        Self::Apps,
        Self::Content,
        Self::Windows,
        Self::Actions,
    ];

    /// Stable identifier used for element IDs and serialization.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Files => "files",
            Self::Apps => "apps",
            Self::Content => "content",
            Self::Windows => "windows",
            Self::Actions => "actions",
        }
    }

    /// Resolve a scope from its stable key.
    #[must_use]
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|scope| scope.key() == key)
    }
}

/// Built-in quick commands exposed by the launcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Command {
    /// Lock the active desktop session.
    LockScreen,
    /// Open operating-system settings.
    SystemSettings,
    /// Cycle between color themes.
    CycleTheme,
    /// Toggle translucent backdrop rendering.
    ToggleGlass,
    /// Toggle reduced-motion mode.
    ToggleMotion,
    /// Reconnect to the background index service.
    ReconnectIndex,
    /// Trigger a local folder rescan.
    RescanFiles,
    /// Exit the resident launcher.
    Quit,
}

impl Command {
    /// Stable lowercase identifier for target keys and persistence.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::LockScreen => "lock-screen",
            Self::SystemSettings => "system-settings",
            Self::CycleTheme => "cycle-theme",
            Self::ToggleGlass => "toggle-glass",
            Self::ToggleMotion => "toggle-motion",
            Self::ReconnectIndex => "reconnect-index",
            Self::RescanFiles => "rescan-files",
            Self::Quit => "quit",
        }
    }
}

/// Opaque platform handle identifying an open top-level window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WindowId(pub u64);

/// Snapshot identity and lifetime token for a switchable open top-level window.
///
/// Carried end-to-end inside [`crate::rank::Target::Window`] and
/// [`crate::actions::ActionRequest`] so focus switching never re-resolves by HWND alone
/// and rejects recycled handles even across background catalog refreshes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WindowTarget {
    /// Native top-level window handle (`HWND`).
    pub hwnd: WindowId,
    /// Owning OS process identifier captured when snapshotted.
    pub pid: u32,
    /// Process creation timestamp (100-ns ticks), if readable.
    pub process_start_ticks: Option<u64>,
    /// Normalized lowercase executable image path, if readable.
    pub process_image: Option<String>,
    /// Monotonic lifetime token issued by the window catalog for this window identity.
    pub token: u64,
}

impl WindowTarget {
    /// Construct a handle-only window target (fails closed if dispatched without a catalog token).
    #[must_use]
    pub const fn from_hwnd(hwnd: WindowId) -> Self {
        Self {
            hwnd,
            pid: 0,
            process_start_ticks: None,
            process_image: None,
            token: 0,
        }
    }
}

/// Stable identity for a result row across keystrokes, revisions, and scope switches.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TargetId(String);

impl TargetId {
    /// Wrap a pre-formatted stable identifier string.
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// Borrow the underlying identifier string.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Build a stable target ID for a file or folder path.
    #[must_use]
    pub fn for_path(path: &Path) -> Self {
        Self(format!("path:{}", path.to_string_lossy()))
    }

    /// Build a stable target ID for an installed application.
    #[must_use]
    pub fn for_app(app_key: &str) -> Self {
        Self(format!("app:{app_key}"))
    }

    /// Build a stable target ID for an open window.
    #[must_use]
    pub fn for_window(window: WindowId) -> Self {
        Self(format!("window:{}", window.0))
    }

    /// Build a stable target ID for a built-in command.
    #[must_use]
    pub fn for_command(command: Command) -> Self {
        Self(format!("cmd:{}", command.key()))
    }

    /// Build a stable target ID for a matched line inside a file.
    #[must_use]
    pub fn for_line(path: &Path, line: u64) -> Self {
        Self(format!("line:{}:{line}", path.to_string_lossy()))
    }
}

impl fmt::Display for TargetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for TargetId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl From<String> for TargetId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for TargetId {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

/// Typed interpretation of the user's input and selected scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    /// Blank query in the `All` scope: show recent items and starters.
    Browse,
    /// Search names of files, apps, windows, and actions within `scope`.
    Find {
        /// Active scope for composing results.
        scope: Scope,
        /// Trimmed search term (may be empty for non-`All` scopes).
        term: String,
    },
    /// Explicit instant calculation (`= <expression>`).
    Calculate {
        /// Expression text after the leading `=`.
        expression: String,
    },
    /// Content search inside files (`rg:` / `in:` prefix or `Scope::Content`).
    Contents {
        /// Literal substring or regular expression pattern.
        pattern: String,
        /// `true` when delimited with `/.../`.
        regex: bool,
    },
}

/// Canonical key deciding whether changing input or scope requires a fresh provider search.
///
/// Switching between name scopes (`All`, `Files`, `Apps`, `Windows`, `Actions`) with the
/// same term preserves the same `QueryKey`, so cached rows are recomposed without re-searching.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum QueryKey {
    /// Blank `All` browse state.
    Browse,
    /// Name search across all non-content sources for one normalized term.
    Find(String),
    /// Explicit calculation mode for one expression.
    Calculate(String),
    /// Content search for one pattern and regex flag.
    Contents {
        /// Pattern to search for.
        pattern: String,
        /// Whether `pattern` is interpreted as a regular expression.
        regex: bool,
    },
}

impl QueryKey {
    /// Derive the cache/dispatch key for a parsed `Intent`.
    #[must_use]
    pub fn of(intent: &Intent) -> Self {
        match intent {
            Intent::Browse => Self::Browse,
            Intent::Find { term, .. } => Self::Find(term.clone()),
            Intent::Calculate { expression } => Self::Calculate(expression.clone()),
            Intent::Contents { pattern, regex } => Self::Contents {
                pattern: pattern.clone(),
                regex: *regex,
            },
        }
    }
}

/// Parse raw launcher text and the selected scope into one typed `Intent`.
///
/// Explicit prefixes (`=`, `rg:`, `in:`, `> `) override the selected scope strip.
#[must_use]
pub fn parse(raw: &str, scope: Scope) -> Intent {
    let text = raw.trim_start();
    if let Some(expression) = text.strip_prefix('=') {
        return Intent::Calculate {
            expression: expression.trim().to_owned(),
        };
    }
    if let Some(rest) = text
        .strip_prefix("rg:")
        .or_else(|| text.strip_prefix("in:"))
    {
        return parse_contents(rest);
    }
    if let Some(rest) = text.strip_prefix("> ") {
        return make_find(Scope::Actions, rest);
    }
    if scope == Scope::Content {
        return parse_contents(text);
    }
    let term = text.trim_end();
    if term.is_empty() && scope == Scope::All {
        return Intent::Browse;
    }
    make_find(scope, term)
}

/// Scope strip entry currently in effect (prefixes win over the clicked scope).
#[must_use]
pub const fn effective_scope(intent: &Intent, selected: Scope) -> Scope {
    match intent {
        Intent::Browse | Intent::Calculate { .. } => selected,
        Intent::Find { scope, .. } => *scope,
        Intent::Contents { .. } => Scope::Content,
    }
}

fn make_find(scope: Scope, term: &str) -> Intent {
    Intent::Find {
        scope,
        term: term.trim().to_owned(),
    }
}

/// `/.../` selects regular-expression mode; anything else is literal text.
fn parse_contents(rest: &str) -> Intent {
    let trimmed = rest.trim();
    if trimmed.len() > 2
        && let Some(inner) = trimmed.strip_prefix('/').and_then(|s| s.strip_suffix('/'))
    {
        return Intent::Contents {
            pattern: inner.to_owned(),
            regex: true,
        };
    }
    Intent::Contents {
        pattern: trimmed.to_owned(),
        regex: false,
    }
}

/// Parsed file-name search terms split into words and `ext:` extension filters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileTerms {
    /// Plain words matched against file and folder names.
    pub words: Vec<String>,
    /// Lowercase file extensions without leading dots (from `ext:`).
    pub extensions: Vec<String>,
}

impl FileTerms {
    /// Split `term` into search words and `ext:` extension modifiers.
    #[must_use]
    pub fn parse(term: &str) -> Self {
        let mut terms = Self::default();
        for word in term.split_whitespace() {
            match word.strip_prefix("ext:") {
                Some(list) => terms.extensions.extend(
                    list.split([';', ','])
                        .map(|ext| ext.trim_start_matches('.').to_lowercase())
                        .filter(|ext| !ext.is_empty()),
                ),
                None => terms.words.push(word.to_owned()),
            }
        }
        terms
    }

    /// `true` when neither search words nor extension filters were provided.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.words.is_empty() && self.extensions.is_empty()
    }

    /// Join the non-extension words back into a single query string for highlighting.
    #[must_use]
    pub fn text(&self) -> String {
        self.words.join(" ")
    }
}

#[cfg(test)]
mod rank_and_calc {
    use std::path::Path;

    use super::{
        Command, FileTerms, Intent, QueryKey, Revision, Scope, TargetId, WindowId, effective_scope,
        parse,
    };

    #[test]
    fn empty_query_browses_only_in_all_scope() {
        assert_eq!(parse("   ", Scope::All), Intent::Browse);
        assert_eq!(
            parse("", Scope::Apps),
            Intent::Find {
                scope: Scope::Apps,
                term: String::new(),
            }
        );
    }

    #[test]
    fn prefixes_override_selected_scope_and_parse_regex() {
        assert_eq!(
            parse("= 1920 * 1080 / 16", Scope::Files),
            Intent::Calculate {
                expression: "1920 * 1080 / 16".into(),
            }
        );
        let rg = parse("rg: /fn \\w+/", Scope::All);
        assert_eq!(
            rg,
            Intent::Contents {
                pattern: "fn \\w+".into(),
                regex: true,
            }
        );
        assert_eq!(effective_scope(&rg, Scope::All), Scope::Content);
        assert_eq!(
            parse("in: TODO", Scope::Files),
            Intent::Contents {
                pattern: "TODO".into(),
                regex: false,
            }
        );
        assert_eq!(
            parse("> theme", Scope::Files),
            Intent::Find {
                scope: Scope::Actions,
                term: "theme".into(),
            }
        );
        assert_eq!(
            parse("/etc/hosts", Scope::Content),
            Intent::Contents {
                pattern: "/etc/hosts".into(),
                regex: false,
            }
        );
    }

    #[test]
    fn scope_round_trip_and_query_key_stability() {
        for scope in Scope::ALL {
            assert_eq!(Scope::from_key(scope.key()), Some(scope));
        }
        assert_eq!(Scope::from_key("missing"), None);

        let all = parse("report", Scope::All);
        let files = parse("report", Scope::Files);
        let content = parse("report", Scope::Content);
        assert_eq!(QueryKey::of(&all), QueryKey::of(&files));
        assert_ne!(QueryKey::of(&all), QueryKey::of(&content));
    }

    #[test]
    fn file_terms_and_stable_target_ids() {
        let terms = FileTerms::parse("q4 review ext:md;.PDF,rs");
        assert_eq!(terms.words, ["q4", "review"]);
        assert_eq!(terms.extensions, ["md", "pdf", "rs"]);
        assert_eq!(terms.text(), "q4 review");
        assert!(FileTerms::parse("  ").is_empty());

        assert_eq!(
            TargetId::for_path(Path::new("docs/plan.md")).as_str(),
            "path:docs/plan.md"
        );
        assert_eq!(TargetId::for_app("editor").as_str(), "app:editor");
        assert_eq!(TargetId::for_window(WindowId(42)).as_str(), "window:42");
        assert_eq!(
            TargetId::for_command(Command::CycleTheme).as_str(),
            "cmd:cycle-theme"
        );
        assert_eq!(
            TargetId::for_line(Path::new("src/lib.rs"), 12).as_str(),
            "line:src/lib.rs:12"
        );
        assert_eq!(Revision(0).next(), Revision(1));
    }
}
