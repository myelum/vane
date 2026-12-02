//! Fluent `.ftl` localization bundle loader for `vane-ui`.
//!
//! Embeds the `en-US` Fluent resource and formats messages with `{ $arg }` interpolation
//! so user-facing copy lives strictly in `.ftl` files without duplicating strings in Rust.

use std::collections::HashMap;
use std::sync::LazyLock;

const EN_US_FTL: &str = include_str!("../locales/en-US/vane.ftl");

static DEFAULT_BUNDLE: LazyLock<Bundle> = LazyLock::new(|| Bundle::parse(EN_US_FTL));

/// Parsed Fluent key-to-pattern message catalog.
#[derive(Debug, Clone)]
pub struct Bundle {
    messages: HashMap<String, String>,
}

impl Bundle {
    /// Parse Fluent `.ftl` source into a lookup table of message keys and patterns.
    #[must_use]
    pub fn parse(source: &str) -> Self {
        let mut messages = HashMap::new();
        let mut current_key: Option<String> = None;
        let mut current_val = String::new();

        for raw_line in source.lines() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let is_indented = raw_line.starts_with(' ') || raw_line.starts_with('\t');
            if is_indented {
                append_indented(trimmed, &mut current_key, &mut current_val, &mut messages);
                continue;
            }
            flush_entry(&mut current_key, &mut current_val, &mut messages);
            if let Some((lhs, rhs)) = raw_line.split_once('=')
                && let key = lhs.trim()
                && !key.is_empty()
            {
                current_key = Some(key.to_owned());
                current_val.push_str(rhs.trim());
            }
        }
        flush_entry(&mut current_key, &mut current_val, &mut messages);
        Self { messages }
    }

    /// Look up the raw pattern for `key`.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.messages.get(key).map(String::as_str)
    }

    /// Resolve `key` into a plain localized string, falling back to `key` if missing.
    #[must_use]
    pub fn text(&self, key: &str) -> String {
        self.get(key).unwrap_or(key).to_owned()
    }

    /// Resolve `key` and substitute `{ $name }` placeholders from `args`.
    #[must_use]
    pub fn format(&self, key: &str, args: &[(&str, &str)]) -> String {
        let mut rendered = self.text(key);
        for &(name, value) in args {
            let spaced = format!("{{ ${name} }}");
            let compact = format!("{{${name}}}");
            rendered = rendered.replace(&spaced, value).replace(&compact, value);
        }
        rendered
    }

    /// Total number of message entries loaded in this bundle.
    #[must_use]
    pub fn len(&self) -> usize {
        self.messages.len()
    }

    /// `true` when no messages were parsed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.messages.is_empty()
    }
}

fn append_indented(
    trimmed: &str,
    current_key: &mut Option<String>,
    current_val: &mut String,
    messages: &mut HashMap<String, String>,
) {
    if let Some(attr) = trimmed.strip_prefix('.')
        && let Some((lhs, rhs)) = attr.split_once('=')
        && let Some(parent) = current_key.as_deref()
    {
        let attr_key = format!("{parent}.{}", lhs.trim());
        messages.insert(attr_key, rhs.trim().to_owned());
        return;
    }
    if current_key.is_some() {
        if !current_val.is_empty() {
            current_val.push('\n');
        }
        current_val.push_str(trimmed);
    }
}

fn flush_entry(
    current_key: &mut Option<String>,
    current_val: &mut String,
    messages: &mut HashMap<String, String>,
) {
    if let Some(key) = current_key.take() {
        let value = std::mem::take(current_val);
        if !value.is_empty() {
            messages.insert(key, value);
        }
    }
}

/// Access the default embedded `en-US` localization bundle.
#[must_use]
pub fn bundle() -> &'static Bundle {
    &DEFAULT_BUNDLE
}

/// Resolve a localized string without arguments from the default `en-US` bundle.
#[must_use]
pub fn text(key: &str) -> String {
    bundle().text(key)
}

/// Resolve a localized string with `{ $name }` arguments from the default `en-US` bundle.
#[must_use]
pub fn format(key: &str, args: &[(&str, &str)]) -> String {
    bundle().format(key, args)
}

#[cfg(test)]
mod tests {
    use super::{Bundle, bundle, format, text};

    #[test]
    fn default_bundle_contains_required_panel_keys() {
        let b = bundle();
        assert!(!b.is_empty());
        for key in [
            "search-placeholder-all",
            "search-clear",
            "scope-all",
            "scope-files",
            "scope-apps",
            "scope-content",
            "scope-windows",
            "scope-actions",
            "section-recent",
            "section-apps",
            "section-folders",
            "section-files",
            "section-content",
            "section-windows",
            "section-actions",
            "answer-kind-math",
            "answer-kind-units",
            "answer-copy-hint",
            "answer-superseded-hint",
            "answer-copied",
            "empty-browse-title",
            "empty-no-results-title",
        ] {
            let val = b.get(key).unwrap_or_default();
            assert!(!val.is_empty(), "missing or empty l10n key: {key}");
        }
        assert_eq!(text("scope-all"), "All");
        assert_eq!(
            format("status-index-building", &[("percent", "42")]),
            "Indexing · 42%"
        );
    }

    #[test]
    fn parser_handles_multiline_values_and_attributes() {
        let sample = "# comment\ngreeting = Hello { $who }\n    .aria-label = Welcome\nmulti =\n    Line one\n    Line two\n";
        let parsed = Bundle::parse(sample);
        assert_eq!(parsed.format("greeting", &[("who", "Vane")]), "Hello Vane");
        assert_eq!(parsed.get("greeting.aria-label"), Some("Welcome"));
        assert_eq!(parsed.get("multi"), Some("Line one\nLine two"));
    }
}
