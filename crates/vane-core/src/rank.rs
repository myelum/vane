//! Pure fuzzy ranking, Unicode match ranges, deterministic tie-breaking, and scope composition.
//!
//! Uses `nucleo-matcher` for scoring with small exact, prefix, and recency boosts so
//! every provider shares one predictable ordering without touching UI or OS APIs.

use std::cmp::{Ordering, Reverse};
use std::collections::HashSet;
use std::ops::Range;
use std::path::PathBuf;

use nucleo_matcher::pattern::{AtomKind, CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str};

use crate::instant::Answer;
use crate::query::{Command, Intent, Scope, TargetId, WindowTarget, effective_scope};

/// Default per-source row cap so scope counts can display `200+`.
pub const SOURCE_CAP: usize = 200;

const RECENT_SHOWN: usize = 6;
const EXACT_BONUS: u32 = 240;
const PREFIX_BONUS: u32 = 120;
const RECENT_BONUS: u32 = 60;
const KEYWORD_SCORE: u32 = 24;

/// Result groups in their tie-break display order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Section {
    /// Recently opened items shown in browse mode.
    Recent,
    /// Installed applications.
    Apps,
    /// Matched directories.
    Folders,
    /// Matched files.
    Files,
    /// Matched lines inside files (`rg:`).
    Contents,
    /// Open top-level windows.
    Windows,
    /// Built-in quick actions.
    Actions,
}

/// Visual and behavioral category for one result row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// Directory row.
    Folder,
    /// Regular file row.
    File,
    /// Launchable application row.
    App,
    /// Switchable top-level window row.
    Window,
    /// Built-in command row.
    Action,
    /// Matched text line inside a file.
    Line,
}

/// Typed description of how an application is launched without a shell command string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// Direct executable path and argument vector.
    Program {
        /// Executable path.
        program: PathBuf,
        /// Explicit argument list.
        args: Vec<String>,
    },
    /// Platform shortcut file (`.lnk`).
    Shortcut(PathBuf),
    /// Packaged application identifier (`AppUserModelId`).
    AppUserModelId(String),
}

/// Typed target acted on by primary Enter and secondary drawer actions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// File or directory path.
    Path(PathBuf),
    /// Installed application.
    App(Launch),
    /// Open top-level window carrying full snapshot identity and catalog lifetime token.
    Window(WindowTarget),
    /// Built-in launcher command.
    Command(Command),
    /// Specific matched line inside a file.
    Line {
        /// File containing the matched line.
        path: PathBuf,
        /// 1-based line number.
        line: u64,
        /// Excerpt of the matched line.
        text: String,
    },
}

/// Contiguous matched slice inside a title in both Unicode scalar and UTF-8 byte coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchRange {
    /// Contiguous Unicode scalar (`char`) range `[start..end)`.
    pub chars: Range<usize>,
    /// Contiguous UTF-8 byte range `[start..end)` guaranteed to lie on char boundaries.
    pub bytes: Range<usize>,
}

/// Title match score together with matched scalar indices and contiguous highlight ranges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scored {
    /// Combined fuzzy and boost score (higher is better).
    pub score: u32,
    /// Sorted, deduplicated matched Unicode scalar (`char`) indices in the title.
    pub matches: Vec<usize>,
    /// Contiguous character and UTF-8 byte highlight ranges in the title.
    pub match_ranges: Vec<MatchRange>,
}

/// One ranked result row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// Stable identity across keystrokes, revisions, and scope changes.
    pub id: TargetId,
    /// Row category deciding icon, actions, and preview.
    pub kind: Kind,
    /// Primary label highlighted with `match_ranges`.
    pub title: String,
    /// Secondary subtitle (parent folder, app description, or window owner).
    pub detail: String,
    /// Matched Unicode scalar positions in `title`.
    pub matches: Vec<usize>,
    /// Contiguous matched character and UTF-8 byte ranges in `title`.
    pub match_ranges: Vec<MatchRange>,
    /// Right-aligned metadata badge.
    pub badge: String,
    /// Deterministic ranking score.
    pub score: u32,
    /// Typed launch/open/switch target.
    pub target: Target,
}

impl Item {
    /// Underlying file or folder path for this row, when one exists.
    #[must_use]
    pub fn path(&self) -> Option<&PathBuf> {
        match &self.target {
            Target::Path(path) | Target::Line { path, .. } => Some(path),
            Target::App(Launch::Shortcut(path)) => Some(path),
            Target::App(Launch::Program { program, .. }) => program
                .parent()
                .is_some_and(|folder| !folder.as_os_str().is_empty())
                .then_some(program),
            Target::App(Launch::AppUserModelId(_)) | Target::Window(_) | Target::Command(_) => None,
        }
    }
}

/// One labelled section of ranked rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    /// Section heading identity.
    pub section: Section,
    /// Ranked rows within this section.
    pub items: Vec<Item>,
}

/// Complete display payload composed for one query and scope.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Results {
    /// Optional instant calculator answer displayed above the list.
    pub answer: Option<Answer>,
    /// Ordered non-empty result groups.
    pub groups: Vec<Group>,
}

/// One selectable entry in the flattened result list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot<'a> {
    /// Instant answer card at index 0 when present.
    Answer(&'a Answer),
    /// Regular result row.
    Item(&'a Item),
}

impl Results {
    /// Total number of selectable entries (answer card plus all rows).
    #[must_use]
    pub fn len(&self) -> usize {
        usize::from(self.answer.is_some())
            + self
                .groups
                .iter()
                .map(|group| group.items.len())
                .sum::<usize>()
    }

    /// `true` when there is neither an instant answer nor any result rows.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Selectable entry at flattened `index`, placing the answer card first.
    #[must_use]
    pub fn slot(&self, index: usize) -> Option<Slot<'_>> {
        let mut cursor = index;
        if let Some(answer) = &self.answer {
            if cursor == 0 {
                return Some(Slot::Answer(answer));
            }
            cursor -= 1;
        }
        self.groups
            .iter()
            .flat_map(|group| group.items.iter())
            .nth(cursor)
            .map(Slot::Item)
    }

    /// Flattened index of the row with stable target `id`, if still present.
    #[must_use]
    pub fn index_of(&self, id: &TargetId) -> Option<usize> {
        let offset = usize::from(self.answer.is_some());
        self.groups
            .iter()
            .flat_map(|group| group.items.iter())
            .position(|item| &item.id == id)
            .map(|at| at + offset)
    }
}

/// Aggregate counts for a content search pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentSummary {
    /// Total matched lines returned.
    pub hits: usize,
    /// Number of files inspected.
    pub files_searched: usize,
    /// `true` when the search stopped at its hit or deadline cap.
    pub truncated: bool,
}

/// Complete unscoped results gathered for one `QueryKey`, ready for instant scope recomposition.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Found {
    /// Optional instant calculator answer.
    pub answer: Option<Answer>,
    /// Recent items for browse mode.
    pub recent: Vec<Item>,
    /// Ranked application rows.
    pub apps: Vec<Item>,
    /// Ranked folder rows.
    pub folders: Vec<Item>,
    /// Ranked file rows.
    pub files: Vec<Item>,
    /// Ranked content-match line rows.
    pub lines: Vec<Item>,
    /// Ranked open-window rows.
    pub windows: Vec<Item>,
    /// Ranked built-in command rows.
    pub actions: Vec<Item>,
    /// Content search counters when a content search ran.
    pub content: Option<ContentSummary>,
}

/// Unscored cached candidate fed into `rank_candidates`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Stable target identity preserved on the ranked `Item`.
    pub id: TargetId,
    /// Target section bucket.
    pub section: Section,
    /// Row kind.
    pub kind: Kind,
    /// Title matched and highlighted against the query.
    pub title: String,
    /// Secondary subtitle text.
    pub detail: String,
    /// Optional hidden search keywords (app description, command synonyms).
    pub keywords: String,
    /// Metadata badge text.
    pub badge: String,
    /// Typed target executed when activated.
    pub target: Target,
}

/// Reusable fuzzy pattern matcher compiled once per query term.
pub struct Ranker {
    matcher: Matcher,
    pattern: Pattern,
    lowered: String,
    chars: Vec<char>,
    indices: Vec<u32>,
}

impl Ranker {
    /// Compile a literal fuzzy pattern for `term` (special characters are never query syntax).
    #[must_use]
    pub fn new(term: &str) -> Self {
        Self {
            matcher: Matcher::new(Config::DEFAULT),
            pattern: Pattern::new(
                term,
                CaseMatching::Smart,
                Normalization::Smart,
                AtomKind::Fuzzy,
            ),
            lowered: term.trim().to_lowercase(),
            chars: Vec::new(),
            indices: Vec::new(),
        }
    }

    /// `true` when the trimmed query term is empty.
    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.lowered.is_empty()
    }

    /// Score `title`; returns `None` when it does not match. Blank terms match everything with 0.
    #[must_use]
    pub fn title(&mut self, title: &str) -> Option<Scored> {
        if self.is_blank() {
            return Some(Scored {
                score: 0,
                matches: Vec::new(),
                match_ranges: Vec::new(),
            });
        }
        self.indices.clear();
        let haystack = Utf32Str::new(title, &mut self.chars);
        let raw_score = self
            .pattern
            .indices(haystack, &mut self.matcher, &mut self.indices)?;
        self.indices.sort_unstable();
        self.indices.dedup();
        let matches: Vec<usize> = self
            .indices
            .iter()
            .filter_map(|&at| usize::try_from(at).ok())
            .collect();
        let match_ranges = match_ranges_for(title, &matches);
        Some(Scored {
            score: raw_score.saturating_add(self.bonus(title)),
            matches,
            match_ranges,
        })
    }

    /// Score by `title`, falling back to hidden `keywords` with no highlight and lower rank.
    #[must_use]
    pub fn title_or_keywords(&mut self, title: &str, keywords: &str) -> Option<Scored> {
        if let Some(found) = self.title(title) {
            return Some(found);
        }
        if keywords.is_empty() {
            return None;
        }
        let haystack = Utf32Str::new(keywords, &mut self.chars);
        let word_prefix = keywords
            .to_lowercase()
            .split_whitespace()
            .any(|word| word.starts_with(&self.lowered));
        let fuzzy = self.pattern.score(haystack, &mut self.matcher).is_some();
        (word_prefix && fuzzy).then(|| Scored {
            score: KEYWORD_SCORE,
            matches: Vec::new(),
            match_ranges: Vec::new(),
        })
    }

    fn bonus(&self, title: &str) -> u32 {
        let lowered = title.to_lowercase();
        let stem = lowered
            .rsplit_once('.')
            .map_or(lowered.as_str(), |(stem, _)| stem);
        if lowered == self.lowered || stem == self.lowered {
            EXACT_BONUS
        } else if lowered.starts_with(&self.lowered) {
            PREFIX_BONUS
        } else {
            0
        }
    }
}

/// Convert sorted Unicode scalar indices into contiguous character and UTF-8 byte ranges.
#[must_use]
pub fn match_ranges_for(text: &str, char_indices: &[usize]) -> Vec<MatchRange> {
    if char_indices.is_empty() {
        return Vec::new();
    }
    let mut ranges: Vec<MatchRange> = Vec::new();
    let mut cursor = 0usize;
    for (char_pos, (byte_start, ch)) in text.char_indices().enumerate() {
        while cursor < char_indices.len() && char_indices[cursor] < char_pos {
            cursor += 1;
        }
        if cursor >= char_indices.len() {
            break;
        }
        if char_indices[cursor] == char_pos {
            append_match_char(&mut ranges, char_pos, byte_start, ch.len_utf8());
            cursor += 1;
        }
    }
    ranges
}

fn append_match_char(
    ranges: &mut Vec<MatchRange>,
    char_pos: usize,
    byte_start: usize,
    utf8_len: usize,
) {
    let char_end = char_pos + 1;
    let byte_end = byte_start + utf8_len;
    if let Some(last) = ranges.last_mut()
        && last.chars.end == char_pos
    {
        last.chars.end = char_end;
        last.bytes.end = byte_end;
    } else {
        ranges.push(MatchRange {
            chars: char_pos..char_end,
            bytes: byte_start..byte_end,
        });
    }
}

/// Total deterministic ordering for ranked rows independent of input permutation.
///
/// Orders by higher score, shorter character length, case-insensitive ASCII title,
/// exact title, and finally stable `TargetId`.
#[must_use]
pub fn compare_items(a: &Item, b: &Item) -> Ordering {
    b.score
        .cmp(&a.score)
        .then_with(|| char_len(&a.title).cmp(&char_len(&b.title)))
        .then_with(|| cmp_ascii_folded(&a.title, &b.title))
        .then_with(|| a.title.cmp(&b.title))
        .then_with(|| a.id.cmp(&b.id))
}

/// Deterministically sort `items` best-first and truncate to `limit`.
pub fn sort_and_cap(items: &mut Vec<Item>, limit: usize) {
    items.sort_by(compare_items);
    items.truncate(limit);
}

/// Raise rows present in `recent_ids` without overriding an exact title match.
pub fn boost_recent(items: &mut [Item], recent_ids: &[TargetId]) {
    if recent_ids.is_empty() {
        return;
    }
    let recent: HashSet<&TargetId> = recent_ids.iter().collect();
    for item in items.iter_mut() {
        if recent.contains(&item.id) {
            item.score = item.score.saturating_add(RECENT_BONUS);
        }
    }
}

/// Drop empty groups and order remaining groups by best score, breaking ties by declared order.
#[must_use]
pub fn order_groups(mut groups: Vec<Group>) -> Vec<Group> {
    groups.retain(|group| !group.items.is_empty());
    groups.sort_by_key(|group| {
        let best = group.items.iter().map(|item| item.score).max().unwrap_or(0);
        (Reverse(best), declared_rank(group.section))
    });
    groups
}

/// Compose the visible `Results` for `scope` from a cached `Found` snapshot.
#[must_use]
pub fn compose(found: &Found, intent: &Intent, scope: Scope) -> Results {
    if *intent == Intent::Browse {
        let recent = make_group(Section::Recent, &found.recent, RECENT_SHOWN);
        return Results {
            answer: None,
            groups: order_groups(vec![recent]),
        };
    }
    let active_scope = effective_scope(intent, scope);
    let groups = match active_scope {
        Scope::All => order_groups(vec![
            make_group(Section::Apps, &found.apps, 4),
            make_group(Section::Folders, &found.folders, 3),
            make_group(Section::Files, &found.files, 6),
            make_group(Section::Windows, &found.windows, 3),
            make_group(Section::Actions, &found.actions, 3),
        ]),
        Scope::Files => order_groups(vec![
            make_group(Section::Folders, &found.folders, 20),
            make_group(Section::Files, &found.files, 60),
        ]),
        Scope::Apps => order_groups(vec![make_group(Section::Apps, &found.apps, 60)]),
        Scope::Content => order_groups(vec![make_group(Section::Contents, &found.lines, 60)]),
        Scope::Windows => order_groups(vec![make_group(Section::Windows, &found.windows, 60)]),
        Scope::Actions => order_groups(vec![make_group(Section::Actions, &found.actions, 20)]),
    };
    let show_answer = matches!(intent, Intent::Calculate { .. }) || active_scope == Scope::All;
    Results {
        answer: found.answer.clone().filter(|_| show_answer),
        groups,
    }
}

/// Count badge for one scope tab: `(capped_count, has_more)`.
#[must_use]
pub fn count(found: &Found, intent: &Intent, scope: Scope) -> Option<(usize, bool)> {
    let searched = match intent {
        Intent::Browse | Intent::Calculate { .. } => false,
        Intent::Find { .. } => scope != Scope::Content,
        Intent::Contents { .. } => scope == Scope::Content,
    };
    if !searched {
        return None;
    }
    let length = match scope {
        Scope::All => {
            found.apps.len()
                + found.folders.len()
                + found.files.len()
                + found.windows.len()
                + found.actions.len()
        }
        Scope::Files => found.folders.len() + found.files.len(),
        Scope::Apps => found.apps.len(),
        Scope::Content => found.lines.len(),
        Scope::Windows => found.windows.len(),
        Scope::Actions => found.actions.len(),
    };
    let more = match scope {
        Scope::Content => found.content.is_some_and(|summary| summary.truncated),
        _ => length >= SOURCE_CAP,
    };
    Some((length.min(SOURCE_CAP), more))
}

/// Score, boost, and deterministically rank a cached slice of `Candidate` rows into `Found`.
#[must_use]
pub fn rank_candidates(
    term: &str,
    candidates: &[Candidate],
    recent_ids: &[TargetId],
    per_section_limit: usize,
) -> Found {
    let mut ranker = Ranker::new(term);
    let mut found = Found::default();
    for candidate in candidates {
        let Some(scored) = ranker.title_or_keywords(&candidate.title, &candidate.keywords) else {
            continue;
        };
        let item = Item {
            id: candidate.id.clone(),
            kind: candidate.kind,
            title: candidate.title.clone(),
            detail: candidate.detail.clone(),
            matches: scored.matches,
            match_ranges: scored.match_ranges,
            badge: candidate.badge.clone(),
            score: scored.score,
            target: candidate.target.clone(),
        };
        push_to_section(&mut found, candidate.section, item);
    }
    finalize_buckets(&mut found, recent_ids, per_section_limit);
    found
}

fn push_to_section(found: &mut Found, section: Section, item: Item) {
    match section {
        Section::Recent => found.recent.push(item),
        Section::Apps => found.apps.push(item),
        Section::Folders => found.folders.push(item),
        Section::Files => found.files.push(item),
        Section::Contents => found.lines.push(item),
        Section::Windows => found.windows.push(item),
        Section::Actions => found.actions.push(item),
    }
}

fn finalize_buckets(found: &mut Found, recent_ids: &[TargetId], limit: usize) {
    for bucket in [
        &mut found.recent,
        &mut found.apps,
        &mut found.folders,
        &mut found.files,
        &mut found.lines,
        &mut found.windows,
        &mut found.actions,
    ] {
        boost_recent(bucket, recent_ids);
        sort_and_cap(bucket, limit);
    }
}

fn make_group(section: Section, items: &[Item], limit: usize) -> Group {
    Group {
        section,
        items: items.iter().take(limit).cloned().collect(),
    }
}

const fn declared_rank(section: Section) -> u8 {
    match section {
        Section::Recent => 0,
        Section::Apps => 1,
        Section::Folders => 2,
        Section::Files => 3,
        Section::Contents => 4,
        Section::Windows => 5,
        Section::Actions => 6,
    }
}

fn char_len(text: &str) -> usize {
    if text.is_ascii() {
        text.len()
    } else {
        text.chars().count()
    }
}

fn cmp_ascii_folded(a: &str, b: &str) -> Ordering {
    let mut left = a.bytes().map(|byte| byte.to_ascii_lowercase());
    let mut right = b.bytes().map(|byte| byte.to_ascii_lowercase());
    loop {
        match (left.next(), right.next()) {
            (Some(l), Some(r)) => match l.cmp(&r) {
                Ordering::Equal => continue,
                non_eq => return non_eq,
            },
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
        }
    }
}

#[cfg(test)]
mod rank_and_calc {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use super::{
        Candidate, Found, Group, Item, Kind, MatchRange, Ranker, Results, SOURCE_CAP, Section,
        Slot, Target, boost_recent, compose, order_groups, rank_candidates, sort_and_cap,
    };
    use crate::instant::{Answer, AnswerKind};
    use crate::query::{Intent, Scope, TargetId};

    fn make_item(id: &str, title: &str, score: u32) -> Item {
        Item {
            id: TargetId::new(id),
            kind: Kind::File,
            title: title.to_owned(),
            detail: String::new(),
            matches: Vec::new(),
            match_ranges: Vec::new(),
            badge: String::new(),
            score,
            target: Target::Path(PathBuf::from(id)),
        }
    }

    #[test]
    fn equal_scores_tiebreak_deterministically_across_permutations() {
        let base = vec![
            make_item("path:/b/notes.md", "notes.md", 100),
            make_item("path:/a/notes.md", "notes.md", 100),
            make_item("path:/c/Notes.md", "Notes.md", 100),
            make_item("path:/d/note.md", "note.md", 100),
            make_item("path:/e/alpha.md", "alpha.md", 100),
        ];

        let mut forward = base.clone();
        let mut reversed = base.clone();
        reversed.reverse();
        let mut rotated = base;
        rotated.rotate_left(2);

        sort_and_cap(&mut forward, 10);
        sort_and_cap(&mut reversed, 10);
        sort_and_cap(&mut rotated, 10);

        assert_eq!(forward, reversed);
        assert_eq!(forward, rotated);

        let ordered_ids: Vec<&str> = forward.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(
            ordered_ids,
            vec![
                "path:/d/note.md",
                "path:/e/alpha.md",
                "path:/c/Notes.md",
                "path:/a/notes.md",
                "path:/b/notes.md",
            ]
        );
    }

    #[test]
    fn unicode_match_ranges_align_char_and_utf8_byte_offsets() {
        let title = "Café 東京 🦀 résumé.md";
        let mut ranker = Ranker::new("café");
        let scored = ranker.title(title).expect("unicode prefix should match");
        assert_eq!(
            scored.match_ranges,
            vec![MatchRange {
                chars: 0..4,
                bytes: 0..5,
            }]
        );
        assert_eq!(&title[scored.match_ranges[0].bytes.clone()], "Café");

        let mut kanji = Ranker::new("東京");
        let kanji_scored = kanji.title(title).expect("cjk chars should match");
        assert_eq!(kanji_scored.match_ranges.len(), 1);
        let range = &kanji_scored.match_ranges[0];
        assert_eq!(range.chars, 5..7);
        assert_eq!(&title[range.bytes.clone()], "東京");

        let scattered_title = "Café résumé";
        let mut scattered = Ranker::new("cr");
        let scattered_scored = scattered
            .title(scattered_title)
            .expect("scattered unicode match");
        assert_eq!(scattered_scored.match_ranges.len(), 2);
        assert_eq!(
            &scattered_title[scattered_scored.match_ranges[0].bytes.clone()],
            "C"
        );
        assert_eq!(
            &scattered_title[scattered_scored.match_ranges[1].bytes.clone()],
            "r"
        );
        for part in &scattered_scored.match_ranges {
            assert!(scattered_title.is_char_boundary(part.bytes.start));
            assert!(scattered_title.is_char_boundary(part.bytes.end));
            assert!(!part.chars.is_empty());
        }
    }

    #[test]
    fn exact_beats_prefix_beats_scattered_and_recent_boost_works() {
        let mut ranker = Ranker::new("note");
        let exact = ranker.title("note.txt").expect("exact").score;
        let prefix = ranker.title("notebook.md").expect("prefix").score;
        let scattered = ranker
            .title("nightly-output-table-e.csv")
            .expect("scattered")
            .score;
        assert!(exact > prefix, "{exact} > {prefix}");
        assert!(prefix > scattered, "{prefix} > {scattered}");
        assert!(ranker.title("zzz").is_none());

        let mut rows = vec![
            make_item("old", "old", 100),
            make_item("used", "used", 90),
            make_item("tail", "tail", 1),
        ];
        boost_recent(&mut rows, &[TargetId::new("used")]);
        sort_and_cap(&mut rows, 2);
        let ids: Vec<&str> = rows.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, vec!["used", "old"]);
    }

    #[test]
    fn answer_slot_is_first_and_groups_order_by_best_hit() {
        let groups = order_groups(vec![
            Group {
                section: Section::Files,
                items: vec![make_item("a", "a", 50)],
            },
            Group {
                section: Section::Apps,
                items: Vec::new(),
            },
            Group {
                section: Section::Actions,
                items: vec![make_item("b", "b", 90)],
            },
        ]);
        let results = Results {
            answer: Some(Answer {
                kind: AnswerKind::Math,
                input: "1+1".into(),
                result: "2".into(),
                copy: "2".into(),
                alternates: Vec::new(),
            }),
            groups,
        };
        assert_eq!(results.len(), 3);
        assert!(matches!(results.slot(0), Some(Slot::Answer(_))));
        assert_eq!(results.index_of(&TargetId::new("b")), Some(1));
        assert_eq!(results.index_of(&TargetId::new("a")), Some(2));
    }

    #[test]
    fn five_thousand_cached_items_rank_fast_and_deterministically() {
        let mut candidates = Vec::with_capacity(5_000);
        for index in 0..5_000usize {
            let (section, kind, title) = match index {
                0 => (Section::Apps, Kind::App, "Vane Launcher".to_owned()),
                1 => (Section::Files, Kind::File, "vane.toml".to_owned()),
                2 => (Section::Files, Kind::File, "café-vane-notes.md".to_owned()),
                _ if index % 7 == 0 => (
                    Section::Files,
                    Kind::File,
                    format!("project-vane-report-{index:04}.md"),
                ),
                _ if index % 11 == 0 => (
                    Section::Folders,
                    Kind::Folder,
                    format!("archive-folder-{index:04}"),
                ),
                _ => (
                    Section::Files,
                    Kind::File,
                    format!("document-entry-{index:04}.txt"),
                ),
            };
            let id = TargetId::new(format!("item:{index:04}"));
            candidates.push(Candidate {
                id,
                section,
                kind,
                title,
                detail: format!("dir/{index:04}"),
                keywords: String::new(),
                badge: String::new(),
                target: Target::Path(PathBuf::from(format!("dir/{index:04}"))),
            });
        }

        let mut reversed = candidates.clone();
        reversed.reverse();

        let started = Instant::now();
        let ranked_forward: Found = rank_candidates("vane", &candidates, &[], SOURCE_CAP);
        let elapsed = started.elapsed();
        let ranked_reversed: Found = rank_candidates("vane", &reversed, &[], SOURCE_CAP);

        assert_eq!(
            ranked_forward, ranked_reversed,
            "5k ranking must be permutation-independent"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "5k cached ranking exceeded budget: {elapsed:?}"
        );
        assert_eq!(ranked_forward.files[0].title, "vane.toml");
        assert_eq!(ranked_forward.apps[0].title, "Vane Launcher");

        for item in ranked_forward
            .files
            .iter()
            .chain(ranked_forward.apps.iter())
        {
            for range in &item.match_ranges {
                assert!(
                    item.title.is_char_boundary(range.bytes.start)
                        && item.title.is_char_boundary(range.bytes.end),
                    "invalid utf-8 range {:?} for {}",
                    range,
                    item.title
                );
            }
        }

        let intent = Intent::Find {
            scope: Scope::All,
            term: "vane".to_owned(),
        };
        let composed = compose(&ranked_forward, &intent, Scope::All);
        assert!(!composed.is_empty());
    }
}
