//! Vane Settings Workbench frame, navigation rail, and live settings cards.
//!
//! Hosts Theme, Backdrop, Hotkey rebind, Provider toggles, Index status, and
//! corrupt-settings recovery in one responsive frame supporting narrow (`390 px`)
//! and desktop layouts across Deep Water Light and Dark themes.

mod appearance_cards;
mod model;
mod system_cards;
mod titlebar;

#[cfg(test)]
#[path = "tests.rs"]
mod workbench_ui;

use std::sync::Arc;

use gpui_kit::component::Icon;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::theme::Theme as KitTheme;
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, AnyWindowHandle, App, AppContext, Bounds, Context, Entity, EventEmitter,
    FontWeight, Role, SharedString, Subscription, TestSupportExt, TitlebarOptions, Window,
    WindowBackgroundAppearance, WindowBounds, WindowDecorations, WindowOptions, div, px, size,
};

pub use model::{
    CorruptStoreNotice, HOTKEY_PRESETS, HotkeyRebindFeedback, ProviderKind, WorkbenchCommand,
    WorkbenchCommandCallback, WorkbenchIndexStatus, WorkbenchProviderToggles, WorkbenchSection,
    WorkbenchSnapshot, WorkbenchUpdate, backdrop_override_reason_key,
};

use crate::l10n;
use crate::summon::{NativeWindowHandle, extract_native_handle};
use crate::theme::{
    self, Appearance, BackdropPreference, Mode, Palette, SystemAccessibility, ThemeChoice,
    VaneTheme, metrics,
};

/// Configuration for constructing a [`Workbench`] view.
#[derive(Default)]
pub struct WorkbenchConfig {
    /// Initial synchronized settings and status snapshot.
    pub initial: WorkbenchSnapshot,
    /// Optional callback forwarding typed UI commands to `vane-app`.
    pub on_command: Option<WorkbenchCommandCallback>,
}

/// Build standard GPUI `WindowOptions` for Vane's Settings Workbench window.
#[must_use]
pub fn workbench_window_options(cx: &App) -> WindowOptions {
    let bounds = Bounds::centered(
        None,
        size(metrics::WORKBENCH_WIDTH, metrics::WORKBENCH_HEIGHT),
        cx,
    );
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        // The title stays set for the taskbar, Alt+Tab and screen readers; the native caption is
        // hidden because `render_titlebar` draws a themed one inside the window.
        titlebar: Some(TitlebarOptions {
            title: Some(SharedString::from(l10n::text("workbench-title"))),
            appears_transparent: true,
            ..TitlebarOptions::default()
        }),
        window_decorations: Some(WindowDecorations::Client),
        focus: true,
        show: true,
        window_background: WindowBackgroundAppearance::Opaque,
        app_id: Some("vane-settings".to_owned()),
        ..WindowOptions::default()
    }
}

/// Callback run on the UI thread with the native handle of every newly opened Workbench window.
pub type WorkbenchWindowCallback = Arc<dyn Fn(NativeWindowHandle) + Send + Sync>;

/// Single-instance Workbench window tracker owned by the resident controller.
pub(crate) struct WorkbenchWindowSlot {
    snapshot: WorkbenchSnapshot,
    on_command: Option<WorkbenchCommandCallback>,
    on_window_opened: Option<WorkbenchWindowCallback>,
    open_window: Option<(AnyWindowHandle, Entity<Workbench>)>,
}

impl WorkbenchWindowSlot {
    /// Create a slot initialized with startup settings and a command callback.
    pub(crate) fn new(
        snapshot: WorkbenchSnapshot,
        on_command: Option<WorkbenchCommandCallback>,
    ) -> Self {
        Self {
            snapshot,
            on_command,
            on_window_opened: None,
            open_window: None,
        }
    }

    /// Register the host hook that receives each opened window's native handle (window icons).
    pub(crate) fn set_on_window_opened(&mut self, callback: Option<WorkbenchWindowCallback>) {
        self.on_window_opened = callback;
    }

    fn notify_window_opened(&self, handle: AnyWindowHandle, cx: &mut App) {
        let Some(callback) = &self.on_window_opened else {
            return;
        };
        if let Ok(Some(native)) = handle.update(cx, |_, window, _| extract_native_handle(window)) {
            callback(native);
        }
    }

    /// Open the Workbench window or bring the existing window to the front.
    pub(crate) fn open_or_focus(&mut self, cx: &mut App) {
        if let Some((handle, entity)) = self.open_window.clone() {
            let update = WorkbenchUpdate::SyncSnapshot(self.snapshot.clone());
            if sync_and_activate(handle, &entity, update, cx) {
                return;
            }
            self.open_window = None;
        }

        // Probe live index status on Workbench open rather than initially asserting "offline".
        if let Some(cb) = &self.on_command {
            cb(WorkbenchCommand::RefreshIndexStatus);
        }

        let config = WorkbenchConfig {
            initial: self.snapshot.clone(),
            on_command: self.on_command.clone(),
        };
        let options = workbench_window_options(cx);
        match gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| Workbench::new(config, window, cx))
        }) {
            Ok((handle, entity)) => {
                self.notify_window_opened(handle, cx);
                self.open_window = Some((handle, entity));
            }
            Err(error) => {
                tracing::warn!(%error, "could not open Vane Settings Workbench window");
            }
        }
    }

    /// Cache `update` in the latest snapshot and forward it to the open window, if any.
    pub(crate) fn apply_update(&mut self, update: WorkbenchUpdate, cx: &mut App) {
        apply_update_to_snapshot(&mut self.snapshot, &update);
        if let Some((handle, entity)) = self.open_window.clone() {
            let res = handle.update(cx, |_, window, cx| {
                entity.update(cx, |wb, cx| wb.apply_update(update, window, cx));
            });
            if res.is_err() {
                self.open_window = None;
            }
        }
    }

    /// Update only OS accessibility flags in the cached snapshot and open window.
    pub(crate) fn update_accessibility(
        &mut self,
        accessibility: SystemAccessibility,
        cx: &mut App,
    ) {
        self.apply_update(WorkbenchUpdate::Accessibility(accessibility), cx);
    }

    /// Update appearance in the cached snapshot and open window.
    pub(crate) fn update_appearance(&mut self, appearance: Appearance, cx: &mut App) {
        self.apply_update(WorkbenchUpdate::Appearance(appearance), cx);
    }
}

/// GPUI Settings Workbench view.
pub struct Workbench {
    pub(super) state: WorkbenchSnapshot,
    section: WorkbenchSection,
    pub(super) hotkey_input: Entity<InputState>,
    on_command: Option<WorkbenchCommandCallback>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<WorkbenchCommand> for Workbench {}

impl Workbench {
    /// Create a new Settings Workbench view initialized from `config`.
    pub fn new(config: WorkbenchConfig, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let placeholder = l10n::text("workbench-hotkey-placeholder");
        let hotkey_input = cx.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        let subscriptions = vec![
            cx.subscribe_in(
                &hotkey_input,
                window,
                |this, _, event: &InputEvent, _, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.submit_custom_hotkey(cx);
                    }
                },
            ),
            cx.observe_window_appearance(window, |this, window, cx| {
                this.apply_appearance(window, cx);
            }),
        ];

        let mut wb = Self {
            state: config.initial,
            section: WorkbenchSection::All,
            hotkey_input,
            on_command: config.on_command,
            _subscriptions: subscriptions,
        };
        wb.apply_appearance(window, cx);
        wb
    }

    /// Borrow the latest synchronized Workbench state snapshot.
    #[must_use]
    pub const fn state(&self) -> &WorkbenchSnapshot {
        &self.state
    }

    /// Active Workbench rail section.
    #[must_use]
    pub const fn section(&self) -> WorkbenchSection {
        self.section
    }

    /// Switch the active rail section.
    pub fn set_section(&mut self, section: WorkbenchSection, cx: &mut Context<Self>) {
        if self.section != section {
            self.section = section;
            cx.notify();
        }
    }

    /// Select a theme polarity, update live tokens immediately, and persist via callback.
    pub fn select_theme(
        &mut self,
        choice: ThemeChoice,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.appearance.choice = choice;
        self.apply_appearance(window, cx);
        self.emit_command(WorkbenchCommand::SetTheme(choice), cx);
    }

    /// Select a preferred backdrop material, refresh live tokens, and persist via callback.
    pub fn select_backdrop(
        &mut self,
        backdrop: BackdropPreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.appearance.backdrop = backdrop;
        self.apply_appearance(window, cx);
        self.emit_command(WorkbenchCommand::SetBackdrop(backdrop), cx);
    }

    /// Toggle user reduced-motion preference and persist via callback.
    pub fn toggle_reduce_motion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = !self.state.appearance.user_reduce_motion;
        self.state.appearance.user_reduce_motion = next;
        self.apply_appearance(window, cx);
        self.emit_command(WorkbenchCommand::SetReduceMotion(next), cx);
    }

    /// Request a transactional global shortcut rebind without mutating `active_hotkey` early.
    pub fn request_rebind(&mut self, chord: String, cx: &mut Context<Self>) {
        let trimmed = chord.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        self.emit_command(WorkbenchCommand::RebindHotkey(trimmed), cx);
    }

    /// Submit the custom hotkey chord typed in the Hotkey card input field.
    pub fn submit_custom_hotkey(&mut self, cx: &mut Context<Self>) {
        let value = self.hotkey_input.read(cx).value().to_string();
        self.request_rebind(value, cx);
    }

    /// Toggle one search provider on or off and emit its persistence command.
    pub fn toggle_provider(&mut self, provider: ProviderKind, cx: &mut Context<Self>) {
        let next = !self.state.providers.is_enabled(provider);
        self.state.providers.set(provider, next);
        cx.notify();
        self.emit_command(
            WorkbenchCommand::ToggleProvider {
                provider,
                enabled: next,
            },
            cx,
        );
    }

    /// Request an immediate index status refresh or reconnect.
    pub fn refresh_index_status(&mut self, cx: &mut Context<Self>) {
        self.emit_command(WorkbenchCommand::RefreshIndexStatus, cx);
    }

    /// Request explicit recovery saving clean defaults over a corrupt `launch.toml`.
    pub fn recover_corrupt_store(&mut self, cx: &mut Context<Self>) {
        self.emit_command(WorkbenchCommand::RecoverCorruptStore, cx);
    }

    /// Apply a live state update pushed from `vane-app`.
    pub fn apply_update(
        &mut self,
        update: WorkbenchUpdate,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let appearance_changed = matches!(
            update,
            WorkbenchUpdate::SyncSnapshot(_)
                | WorkbenchUpdate::Appearance(_)
                | WorkbenchUpdate::Accessibility(_)
        );
        apply_update_to_snapshot(&mut self.state, &update);
        if appearance_changed {
            self.apply_appearance(window, cx);
        } else {
            cx.notify();
        }
    }

    fn apply_appearance(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mode = self.state.appearance.mode(Mode::of(window.appearance()));
        let glass = self.state.appearance.glass_active();
        theme::apply(mode, glass, cx);
        cx.set_reduce_motion(self.state.appearance.reduce_motion_active());
        cx.notify();
    }

    fn emit_command(&self, command: WorkbenchCommand, cx: &mut Context<Self>) {
        if let Some(cb) = &self.on_command {
            cb(command.clone());
        }
        cx.emit(command);
    }

    fn render_header(&self, palette: &Palette) -> AnyElement {
        div()
            .id("workbench-header")
            .flex_none()
            .px(px(16.0))
            .py(px(10.0))
            .bg(palette.chrome)
            .border_b_1()
            .border_color(palette.hairline)
            .text_size(metrics::TEXT_SMALL)
            .text_color(palette.muted)
            .child(l10n::text("workbench-subtitle"))
            .test_support()
            .into_any_element()
    }

    fn render_rail(&self, narrow: bool, palette: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let items: Vec<AnyElement> = WorkbenchSection::ALL
            .into_iter()
            .map(|section| self.render_rail_item(section, narrow, palette, cx))
            .collect();

        if narrow {
            return div()
                .id("workbench-rail")
                .role(Role::TabList)
                .flex_none()
                .px(px(8.0))
                .py(px(6.0))
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(4.0))
                .bg(palette.chrome)
                .border_b_1()
                .border_color(palette.hairline)
                .children(items)
                .test_support()
                .into_any_element();
        }

        div()
            .id("workbench-rail")
            .role(Role::TabList)
            .w(metrics::WORKBENCH_RAIL_WIDTH)
            .flex_none()
            .p(px(10.0))
            .flex()
            .flex_col()
            .gap(px(4.0))
            .rounded_bl(metrics::RADIUS)
            .bg(palette.chrome)
            .border_r_1()
            .border_color(palette.hairline)
            .children(items)
            .test_support()
            .into_any_element()
    }

    fn render_rail_item(
        &self,
        section: WorkbenchSection,
        narrow: bool,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let active = self.section == section;
        let label = l10n::text(section.l10n_key());
        let hover = palette.hover;

        div()
            .id(section.id())
            .role(Role::Tab)
            .aria_selected(active)
            .aria_label(SharedString::from(label.clone()))
            .h(if narrow { px(26.0) } else { px(32.0) })
            .px(if narrow { px(8.0) } else { px(10.0) })
            .flex()
            .items_center()
            .gap(px(6.0))
            .rounded(metrics::RADIUS_SM)
            .cursor_pointer()
            .text_size(if narrow {
                metrics::TEXT_TINY
            } else {
                metrics::TEXT_SMALL
            })
            .map(|item| {
                if active {
                    item.bg(palette.amber_wash)
                        .text_color(palette.text)
                        .font_weight(FontWeight::SEMIBOLD)
                } else {
                    item.text_color(palette.muted).hover(move |s| s.bg(hover))
                }
            })
            .on_click(cx.listener(move |this, _, _, cx| this.set_section(section, cx)))
            .children((!narrow).then(|| {
                Icon::new(section.icon())
                    .size(px(14.0))
                    .text_color(if active { palette.amber } else { palette.muted })
            }))
            .child(label)
            .test_support()
            .into_any_element()
    }

    fn render_content(
        &self,
        narrow: bool,
        palette: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut children: Vec<AnyElement> = Vec::new();
        if let Some(corrupt) = &self.state.corrupt_store {
            children.push(appearance_cards::render_corrupt_banner(
                corrupt, palette, cx,
            ));
        }
        if let Some(err) = &self.state.persistence_error {
            children.push(appearance_cards::render_persistence_error(err, palette));
        }
        if self.section.shows(WorkbenchSection::Appearance) {
            children.push(appearance_cards::render_theme_card(self, narrow, cx));
            children.push(appearance_cards::render_backdrop_card(self, cx));
        }
        if self.section.shows(WorkbenchSection::Hotkey) {
            children.push(system_cards::render_hotkey_card(self, narrow, cx));
        }
        if self.section.shows(WorkbenchSection::Providers) {
            children.push(system_cards::render_providers_card(self, narrow, cx));
        }
        if self.section.shows(WorkbenchSection::Index) {
            children.push(system_cards::render_index_card(self, cx));
        }

        div()
            .id("workbench-content")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_y_scroll()
            .p(if narrow { px(10.0) } else { px(16.0) })
            .flex()
            .flex_col()
            .gap(px(12.0))
            .map(|pane| {
                if narrow {
                    pane.rounded_b(metrics::RADIUS)
                } else {
                    pane.rounded_br(metrics::RADIUS)
                }
            })
            .bg(palette.pane)
            .children(children)
            .test_support()
            .into_any_element()
    }
}

impl Render for Workbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let palette = VaneTheme::get(cx).palette;
        let ui_font = KitTheme::global(cx).font_family.clone();
        let narrow = window.viewport_size().width < metrics::WORKBENCH_NARROW_THRESHOLD;

        let body = if narrow {
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .flex_col()
                .child(self.render_rail(true, &palette, cx))
                .child(self.render_content(true, &palette, cx))
        } else {
            div()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .flex()
                .flex_row()
                .child(self.render_rail(false, &palette, cx))
                .child(self.render_content(false, &palette, cx))
        };

        div()
            .id("vane-workbench")
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(palette.panel)
            .map(|root| {
                if window.is_maximized() {
                    root
                } else {
                    root.rounded(metrics::RADIUS)
                }
            })
            .font_family(ui_font)
            .text_size(metrics::TEXT_BODY)
            .text_color(palette.text)
            .child(titlebar::render_titlebar(&palette, window))
            .child(self.render_header(&palette))
            .child(body)
            .test_support()
    }
}

fn sync_and_activate(
    handle: AnyWindowHandle,
    entity: &Entity<Workbench>,
    update: WorkbenchUpdate,
    cx: &mut App,
) -> bool {
    handle
        .update(cx, |_, window, cx| {
            entity.update(cx, |wb, cx| wb.apply_update(update, window, cx));
            window.activate_window();
        })
        .is_ok()
}

fn apply_update_to_snapshot(snapshot: &mut WorkbenchSnapshot, update: &WorkbenchUpdate) {
    match update {
        WorkbenchUpdate::SyncSnapshot(next) => *snapshot = next.clone(),
        WorkbenchUpdate::Appearance(appearance) => snapshot.appearance = *appearance,
        WorkbenchUpdate::Accessibility(a11y) => {
            snapshot.appearance = snapshot.appearance.with_accessibility(*a11y);
        }
        WorkbenchUpdate::HotkeyResult { active, feedback } => {
            snapshot.active_hotkey.clone_from(active);
            snapshot.hotkey_feedback = feedback.clone();
        }
        WorkbenchUpdate::Providers(providers) => snapshot.providers = *providers,
        WorkbenchUpdate::IndexStatus(status) => snapshot.index_status = status.clone(),
        WorkbenchUpdate::CorruptStoreCleared => snapshot.corrupt_store = None,
        WorkbenchUpdate::PersistenceError(err) => snapshot.persistence_error.clone_from(err),
    }
}
