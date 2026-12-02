//! Pure typed action model for Vane search results and instant answers.
//!
//! Maps each result kind and target to its valid ordered actions so Enter, Shift+Enter,
//! keyboard shortcuts, the action drawer, and the app dispatcher share one source of truth
//! without depending on GPUI or operating-system APIs.

use crate::instant::Answer;
use crate::query::{Revision, TargetId};
use crate::rank::{Item, Kind, Slot, Target};

/// Typed action available for a selected result row or instant answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActionId {
    /// Open a file, folder, or matched file line in its default handler.
    Open,
    /// Launch an installed Win32 or packaged application.
    Launch,
    /// Bring an open top-level window to foreground focus.
    SwitchWindow,
    /// Execute a built-in launcher command.
    RunCommand,
    /// Copy an instant calculator answer's canonical copy value.
    CopyAnswer,
    /// Copy an instant calculator equation (`input = result`).
    CopyEquation,
    /// Reveal a file, folder, or launchable path in its containing folder.
    RevealInFolder,
    /// Copy the underlying path string as plain text.
    CopyPath,
    /// Copy a file or folder as a file-drop clipboard payload (`CF_HDROP`).
    CopyFile,
    /// Copy the matched content line text.
    CopyLine,
    /// Copy an open window's title text.
    CopyTitle,
}

impl ActionId {
    /// Stable lowercase identifier for element IDs, telemetry, and tests.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Launch => "launch",
            Self::SwitchWindow => "switch-window",
            Self::RunCommand => "run-command",
            Self::CopyAnswer => "copy-answer",
            Self::CopyEquation => "copy-equation",
            Self::RevealInFolder => "reveal-in-folder",
            Self::CopyPath => "copy-path",
            Self::CopyFile => "copy-file",
            Self::CopyLine => "copy-line",
            Self::CopyTitle => "copy-title",
        }
    }

    /// Fluent localization message key for this action's visible label.
    #[must_use]
    pub const fn l10n_key(self, kind: Option<Kind>) -> &'static str {
        match self {
            Self::Open => "action-open",
            Self::Launch => "action-launch",
            Self::SwitchWindow => "action-switch-window",
            Self::RunCommand => "action-run-command",
            Self::CopyAnswer => "action-copy-answer",
            Self::CopyEquation => "action-copy-equation",
            Self::RevealInFolder => "action-reveal-folder",
            Self::CopyPath => "action-copy-path",
            Self::CopyFile if matches!(kind, Some(Kind::Folder)) => "action-copy-folder",
            Self::CopyFile => "action-copy-file",
            Self::CopyLine => "action-copy-line",
            Self::CopyTitle => "action-copy-title",
        }
    }

    /// Fluent localization key for the shortcut keycap displayed at `position` in the drawer.
    #[must_use]
    pub const fn shortcut_l10n_key(self, position: usize) -> Option<&'static str> {
        match (position, self) {
            (0, _) => Some("key-enter"),
            (1, _) => Some("key-shift-enter"),
            (_, Self::CopyPath) => Some("key-copy-path"),
            (_, Self::CopyFile) => Some("key-copy-file"),
            _ => None,
        }
    }

    /// Optional Fluent localization key for the footer confirmation notice after a copy action.
    #[must_use]
    pub const fn copied_notice_l10n_key(self) -> Option<&'static str> {
        match self {
            Self::CopyAnswer => Some("answer-copied"),
            Self::CopyEquation => Some("action-copied-equation"),
            Self::CopyPath => Some("action-copied-path"),
            Self::CopyFile => Some("action-copied-file"),
            Self::CopyLine => Some("action-copied-line"),
            Self::CopyTitle => Some("action-copied-title"),
            Self::Open
            | Self::Launch
            | Self::SwitchWindow
            | Self::RunCommand
            | Self::RevealInFolder => None,
        }
    }
}

/// Complete drawer specification for one valid action on a selected entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActionSpec {
    /// Typed action identifier.
    pub id: ActionId,
    /// Fluent localization message key for the visible label.
    pub l10n_key: &'static str,
    /// Optional Fluent localization message key for the shortcut keycap badge.
    pub shortcut_l10n_key: Option<&'static str>,
}

/// Concrete snapshot of the selected row or instant answer bound at dispatch time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionTarget {
    /// Ranked result row identified by its stable [`TargetId`].
    Item {
        /// Stable row identity verified before dispatch.
        id: TargetId,
        /// Row category at dispatch time.
        kind: Kind,
        /// Primary row title.
        title: String,
        /// Typed execution target.
        target: Target,
    },
    /// Current-revision instant calculator answer.
    Answer(Answer),
}

impl ActionTarget {
    /// Build an [`ActionTarget`] snapshot from a live [`Slot`].
    #[must_use]
    pub fn from_slot(slot: Slot<'_>) -> Self {
        match slot {
            Slot::Item(item) => Self::Item {
                id: item.id.clone(),
                kind: item.kind,
                title: item.title.clone(),
                target: item.target.clone(),
            },
            Slot::Answer(answer) => Self::Answer(answer.clone()),
        }
    }

    /// Stable [`TargetId`] for item targets, or `None` for instant answers.
    #[must_use]
    pub fn target_id(&self) -> Option<&TargetId> {
        match self {
            Self::Item { id, .. } => Some(id),
            Self::Answer(_) => None,
        }
    }

    /// Result [`Kind`] for item targets, or `None` for instant answers.
    #[must_use]
    pub const fn kind(&self) -> Option<Kind> {
        match self {
            Self::Item { kind, .. } => Some(*kind),
            Self::Answer(_) => None,
        }
    }

    /// Return `true` when `action` is strictly valid for this target.
    #[must_use]
    pub fn is_action_valid(&self, action: ActionId) -> bool {
        match self {
            Self::Item { kind, target, .. } => actions_for_kind_and_target(*kind, target)
                .iter()
                .any(|spec| spec.id == action),
            Self::Answer(_) => actions_for_answer().iter().any(|spec| spec.id == action),
        }
    }
}

/// Shared dispatch payload produced by both `Enter` and action drawer selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionRequest {
    /// Active panel revision verified at dispatch time.
    pub revision: Revision,
    /// Typed action chosen by the user.
    pub action: ActionId,
    /// Concrete target bound to the active selection.
    pub target: ActionTarget,
}

/// Ordered valid actions for a ranked result `item`.
#[must_use]
pub fn actions_for_item(item: &Item) -> Vec<ActionSpec> {
    actions_for_kind_and_target(item.kind, &item.target)
}

/// Ordered valid actions for a current-revision instant calculator answer.
#[must_use]
pub fn actions_for_answer() -> Vec<ActionSpec> {
    build_specs(&[ActionId::CopyAnswer, ActionId::CopyEquation], None)
}

/// Ordered valid actions for any selectable [`Slot`].
#[must_use]
pub fn actions_for_slot(slot: Slot<'_>) -> Vec<ActionSpec> {
    match slot {
        Slot::Item(item) => actions_for_item(item),
        Slot::Answer(_) => actions_for_answer(),
    }
}

/// Primary (`Enter`) action for `slot`, if any.
#[must_use]
pub fn primary_action_for_slot(slot: Slot<'_>) -> Option<ActionSpec> {
    actions_for_slot(slot).into_iter().next()
}

/// Secondary (`Shift+Enter`) action for `slot`, falling back to primary when only one exists.
#[must_use]
pub fn secondary_action_for_slot(slot: Slot<'_>) -> Option<ActionSpec> {
    let actions = actions_for_slot(slot);
    actions.get(1).or_else(|| actions.first()).copied()
}

/// Return `true` when `action` is strictly valid for `item`.
#[must_use]
pub fn is_action_valid_for_item(action: ActionId, item: &Item) -> bool {
    actions_for_item(item).iter().any(|spec| spec.id == action)
}

/// Return `true` when `action` is strictly valid for `slot`.
#[must_use]
pub fn is_action_valid_for_slot(action: ActionId, slot: Slot<'_>) -> bool {
    actions_for_slot(slot).iter().any(|spec| spec.id == action)
}

fn actions_for_kind_and_target(kind: Kind, target: &Target) -> Vec<ActionSpec> {
    let ids: &[ActionId] = match kind {
        Kind::File | Kind::Folder => &[
            ActionId::Open,
            ActionId::RevealInFolder,
            ActionId::CopyPath,
            ActionId::CopyFile,
        ],
        Kind::Line => &[
            ActionId::Open,
            ActionId::RevealInFolder,
            ActionId::CopyPath,
            ActionId::CopyLine,
        ],
        Kind::App => {
            if target_has_path(target) {
                &[
                    ActionId::Launch,
                    ActionId::RevealInFolder,
                    ActionId::CopyPath,
                ]
            } else {
                &[ActionId::Launch]
            }
        }
        Kind::Window => &[ActionId::SwitchWindow, ActionId::CopyTitle],
        Kind::Action => &[ActionId::RunCommand],
    };
    build_specs(ids, Some(kind))
}

fn target_has_path(target: &Target) -> bool {
    match target {
        Target::Path(_) | Target::Line { .. } => true,
        Target::App(crate::rank::Launch::Shortcut(_)) => true,
        Target::App(crate::rank::Launch::Program { program, .. }) => program
            .parent()
            .is_some_and(|folder| !folder.as_os_str().is_empty()),
        Target::App(crate::rank::Launch::AppUserModelId(_))
        | Target::Window(_)
        | Target::Command(_) => false,
    }
}

fn build_specs(ids: &[ActionId], kind: Option<Kind>) -> Vec<ActionSpec> {
    ids.iter()
        .enumerate()
        .map(|(position, &id)| ActionSpec {
            id,
            l10n_key: id.l10n_key(kind),
            shortcut_l10n_key: id.shortcut_l10n_key(position),
        })
        .collect()
}

#[cfg(test)]
mod actions_drawer {
    use std::path::PathBuf;

    use super::{
        ActionId, ActionTarget, actions_for_answer, actions_for_item, actions_for_slot,
        is_action_valid_for_item, primary_action_for_slot, secondary_action_for_slot,
    };
    use crate::instant::{Answer, AnswerKind};
    use crate::query::{Command, TargetId, WindowId, WindowTarget};
    use crate::rank::{Item, Kind, Launch, Slot, Target};

    fn make_item(kind: Kind, target: Target) -> Item {
        Item {
            id: TargetId::new("test-item"),
            kind,
            title: "Sample".to_owned(),
            detail: String::new(),
            matches: Vec::new(),
            match_ranges: Vec::new(),
            badge: String::new(),
            score: 100,
            target,
        }
    }

    #[test]
    fn file_and_folder_offer_open_reveal_copy_path_and_copy_file() {
        let file = make_item(Kind::File, Target::Path(PathBuf::from("docs/spec.md")));
        let file_actions = actions_for_item(&file);
        let ids: Vec<ActionId> = file_actions.iter().map(|spec| spec.id).collect();
        assert_eq!(
            ids,
            vec![
                ActionId::Open,
                ActionId::RevealInFolder,
                ActionId::CopyPath,
                ActionId::CopyFile,
            ]
        );
        assert_eq!(file_actions[0].shortcut_l10n_key, Some("key-enter"));
        assert_eq!(file_actions[1].shortcut_l10n_key, Some("key-shift-enter"));
        assert_eq!(file_actions[2].shortcut_l10n_key, Some("key-copy-path"));
        assert_eq!(file_actions[3].shortcut_l10n_key, Some("key-copy-file"));
        assert_eq!(file_actions[3].l10n_key, "action-copy-file");
        assert!(!is_action_valid_for_item(ActionId::SwitchWindow, &file));

        let folder = make_item(Kind::Folder, Target::Path(PathBuf::from("docs")));
        let folder_actions = actions_for_item(&folder);
        assert_eq!(folder_actions[3].id, ActionId::CopyFile);
        assert_eq!(folder_actions[3].l10n_key, "action-copy-folder");
    }

    #[test]
    fn apps_and_windows_only_offer_valid_actions() {
        let shortcut_app = make_item(
            Kind::App,
            Target::App(Launch::Shortcut(PathBuf::from("C:/Apps/Editor.lnk"))),
        );
        let shortcut_ids: Vec<ActionId> = actions_for_item(&shortcut_app)
            .iter()
            .map(|spec| spec.id)
            .collect();
        assert_eq!(
            shortcut_ids,
            vec![
                ActionId::Launch,
                ActionId::RevealInFolder,
                ActionId::CopyPath
            ]
        );
        assert!(!is_action_valid_for_item(ActionId::CopyFile, &shortcut_app));

        let packaged_app = make_item(
            Kind::App,
            Target::App(Launch::AppUserModelId("Vendor.App_123!App".into())),
        );
        let packaged_ids: Vec<ActionId> = actions_for_item(&packaged_app)
            .iter()
            .map(|spec| spec.id)
            .collect();
        assert_eq!(packaged_ids, vec![ActionId::Launch]);
        assert!(!is_action_valid_for_item(
            ActionId::RevealInFolder,
            &packaged_app
        ));

        let window = make_item(
            Kind::Window,
            Target::Window(WindowTarget::from_hwnd(WindowId(77))),
        );
        let window_ids: Vec<ActionId> = actions_for_item(&window)
            .iter()
            .map(|spec| spec.id)
            .collect();
        assert_eq!(
            window_ids,
            vec![ActionId::SwitchWindow, ActionId::CopyTitle]
        );
        assert!(!is_action_valid_for_item(ActionId::CopyPath, &window));
    }

    #[test]
    fn lines_commands_and_answers_only_offer_valid_actions() {
        let line = make_item(
            Kind::Line,
            Target::Line {
                path: PathBuf::from("src/lib.rs"),
                line: 42,
                text: "pub fn main()".into(),
            },
        );
        let line_ids: Vec<ActionId> = actions_for_item(&line).iter().map(|spec| spec.id).collect();
        assert_eq!(
            line_ids,
            vec![
                ActionId::Open,
                ActionId::RevealInFolder,
                ActionId::CopyPath,
                ActionId::CopyLine,
            ]
        );

        let command = make_item(Kind::Action, Target::Command(Command::CycleTheme));
        let cmd_ids: Vec<ActionId> = actions_for_item(&command)
            .iter()
            .map(|spec| spec.id)
            .collect();
        assert_eq!(cmd_ids, vec![ActionId::RunCommand]);
        assert_eq!(
            primary_action_for_slot(Slot::Item(&command)).map(|s| s.id),
            Some(ActionId::RunCommand)
        );
        assert_eq!(
            secondary_action_for_slot(Slot::Item(&command)).map(|s| s.id),
            Some(ActionId::RunCommand)
        );

        let answer = Answer {
            kind: AnswerKind::Math,
            input: "6 * 7".into(),
            result: "42".into(),
            copy: "42".into(),
            alternates: Vec::new(),
        };
        let answer_ids: Vec<ActionId> = actions_for_answer().iter().map(|spec| spec.id).collect();
        assert_eq!(
            answer_ids,
            vec![ActionId::CopyAnswer, ActionId::CopyEquation]
        );
        assert_eq!(
            actions_for_slot(Slot::Answer(&answer))
                .iter()
                .map(|s| s.id)
                .collect::<Vec<_>>(),
            vec![ActionId::CopyAnswer, ActionId::CopyEquation]
        );
        assert!(ActionTarget::Answer(answer.clone()).is_action_valid(ActionId::CopyAnswer));
        assert!(!ActionTarget::Answer(answer).is_action_valid(ActionId::CopyFile));
    }
}
