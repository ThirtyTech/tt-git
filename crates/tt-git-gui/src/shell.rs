//! [`Shell`]: the window's view. It draws the app as the TUI's `draw_app`
//! does (the panes in their layout, the help bar, then what opens over
//! them), sends it the keys, and reports where the panes went.

use std::cell::Cell;
use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, Context, DispatchPhase, Entity, EntityInputHandler, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Pixels, Point, PromptLevel, Render, ScrollDelta,
    ScrollWheelEvent, Styled, Subscription, UTF16Selection, Window, canvas, div, prelude::FluentBuilder as _,
};
use tt_git_app::Action;
use tt_git_app::config::Alert;
use tt_git_app::geom::Rect;
use tt_git_app::keymap::Command;
use tt_git_app::layout::{Placed, Split};
use tt_git_app::panes::PaneId;

use crate::dialogs::{self, DialogCx};
use crate::font::MonoFont;
use crate::frame::frame_id;
use crate::ime::{self, Ime};
use crate::menus::{self, About, CheckForUpdates, Quit, RunCommand};
use crate::model::{AppEvent, AppModel};
use crate::panes::{self, PaneCx};
use crate::rows::WHEEL_STEP_LINES;
use crate::theme::GuiTheme;
use crate::ui::{Measures, Ui};
use crate::{CONTEXT, help_bar, keys, layout, terminal};

/// The id the area under the help bar is measured as.
pub const MAIN: &str = "main";

/// What ctrl+wheel movement adds up under, until it makes a zoom step.
const ZOOM_WHEEL: &str = "zoom-wheel";

/// What the window's font is made from: when any of it changes, the font
/// is measured again.
#[derive(Debug, Clone, PartialEq)]
struct FontKey {
    zoom: u16,
    /// The style sets the line height.
    style: crate::look::UiStyle,
    font: crate::font::UiFont,
    /// The family the font picker has highlighted while it's open
    /// (`Some(None)` for the default).
    preview: Option<Option<String>>,
}

impl FontKey {
    fn now(model: &Entity<AppModel>, cx: &App) -> Self {
        Self {
            zoom: crate::zoom::percent(cx),
            style: crate::look::style(cx),
            font: crate::font::ui_font(cx),
            preview: model.read(cx).app().font_preview().map(|f| f.map(str::to_string)),
        }
    }
}

/// The window's root view, around an [`AppModel`].
pub struct Shell {
    model: Entity<AppModel>,
    ui: Ui,
    focus: FocusHandle,
    /// The window title last set.
    title: String,
    /// What `ui.font` was made from.
    font_key: FontKey,
    /// The window's taskbar button (Windows) or launcher (Linux): progress
    /// and the badge, which on macOS goes to the Dock.
    taskbar: crate::taskbar::Taskbar,
    /// What an input method is composing.
    ime: Ime,
    /// Whether [`may_close`]'s question is open.
    asking: Rc<Cell<bool>>,
    _subscriptions: Vec<Subscription>,
}

impl Shell {
    pub fn new(model: Entity<AppModel>, font: MonoFont, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let theme = GuiTheme::new(model.read(cx).app().theme());
        theme.apply_to_components(&font, crate::look::style(cx), cx);
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let subscriptions = vec![
            cx.observe(&model, |_, _, cx| cx.notify()),
            cx.subscribe_in(&model, window, |shell, model, event, window, cx| match event {
                AppEvent::Quit => {
                    // Opening another worktree quits the app and starts a
                    // new one there.
                    if let Some(repo) = model.update(cx, |m, _| m.app_mut().take_reopen())
                        && let Err(e) = crate::windows::open_repo(repo, cx)
                    {
                        tracing::error!("{e}");
                    }
                    window.remove_window();
                }
                AppEvent::CheckForUpdates => {
                    crate::update::check(window.window_handle(), model.downgrade(), cx);
                }
                AppEvent::NewCommits(new) => {
                    let ui = &model.read(cx).app().config().ui;
                    let (badge, popup) = (ui.alerts_on(Alert::Badge), ui.alerts_on(Alert::Popup));
                    if badge {
                        shell.taskbar.new_commits(window, new, cx);
                    }
                    if popup {
                        crate::notify::new_commits(new, model, window, cx);
                    }
                }
                AppEvent::TestNotification => crate::notify::test(model, cx),
                AppEvent::OpenRepository => {
                    let model = model.downgrade();
                    crate::windows::pick_repos(cx, move |result, cx| match result {
                        // The picker didn't open: type the path instead.
                        Err(e) if crate::windows::is_picker_error(&e) => crate::start::type_path(e, cx),
                        Err(e) => {
                            let _ = model.update(cx, |m, cx| m.send(tt_git_app::Action::Error(e), cx));
                        }
                        Ok(_) => {}
                    });
                }
                AppEvent::JobProgress(progress) => shell.taskbar.progress(window, *progress, cx),
                AppEvent::RepoAlert(alert) => shell.taskbar.alert(window, *alert, cx),
            }),
            cx.observe_window_bounds(window, |shell, window, cx| {
                crate::window_state::remember_window(window, cx);
                shell.model.update(cx, |m, cx| m.resized(cx));
            }),
            // C1: the active window's menus are the app's.
            cx.observe_window_activation(window, |_, _, cx| cx.notify()),
            // Focused, the new commits on the taskbar's badge are seen.
            cx.observe_window_activation(window, |shell, window, cx| shell.taskbar.activated(window, cx)),
            // Closed, it's off the launcher, its part of the Dock's badge
            // goes, and the other windows' taskbar badges are sent again.
            {
                let id = window.window_handle().window_id();
                cx.on_release(move |_, cx| {
                    crate::launcher_entry::forget(id, cx);
                    crate::dock::set_badge(id, None, cx);
                    crate::taskbar::forget(id, cx);
                })
            },
            cx.observe_global::<crate::zoom::UiZoom>(|_, cx| cx.notify()),
            cx.observe_global::<crate::font::UiFont>(|_, cx| cx.notify()),
            cx.observe_global::<crate::look::UiLook>(|_, cx| cx.notify()),
            cx.observe_global::<crate::notify::UiAlerts>(|shell, cx| {
                let settings = crate::notify::shared_settings(cx);
                shell.model.update(cx, |m, cx| {
                    if let Some(settings) = settings {
                        m.app_mut().set_alert_settings(settings);
                    }
                    cx.notify();
                });
            }),
        ];
        let font_key = FontKey::now(&model, cx);
        let style = font_key.style;
        let asking = ask_before_closing(&model, window, cx);
        if model.read(cx).app().config().ui.notifications {
            crate::notify::ask_permission(cx);
        }
        // Where it opened counts too, if it's never moved.
        crate::window_state::remember_window(window, cx);
        Self {
            ui: Ui {
                theme: Rc::new(theme),
                font: Rc::new(font),
                style,
                measures: Measures::default(),
                model: model.downgrade(),
            },
            model,
            focus,
            title: String::new(),
            font_key,
            taskbar: Default::default(),
            ime: Ime::default(),
            asking,
            _subscriptions: subscriptions,
        }
    }

    pub fn model(&self) -> &Entity<AppModel> {
        &self.model
    }

    /// The badge the window's icon shows.
    #[cfg(test)]
    pub fn badge(&self) -> Option<crate::taskbar::Badge> {
        self.taskbar.badge()
    }

    /// What the views draw with.
    pub fn ui(&self) -> &Ui {
        &self.ui
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // An open menu (menus::bar) or context menu has the keys: the app
        // waits until it closes.
        if !self.focus.is_focused(window) {
            return;
        }
        // ctrl+c (cmd+c on macOS) copies text selected with the mouse, or
        // the error popup's message, rather than quitting, as in a terminal.
        let keystroke = &event.keystroke;
        if keystroke.key == "c"
            && keystroke.modifiers.secondary()
            && !keystroke.modifiers.shift
            && !keystroke.modifiers.alt
            && self.model.read(cx).app().can_copy_selection()
        {
            cx.stop_propagation();
            self.model.update(cx, |m, cx| m.send(Action::CopySelection, cx));
            return;
        }
        if let Some(key) = keys::key_combo(&event.keystroke, event.prefer_character_input) {
            cx.stop_propagation();
            self.model.update(cx, |m, cx| m.key(key, cx));
        }
    }

    /// C1: a menu item runs its command as its key would.
    fn run_command(&mut self, action: &RunCommand, _: &mut Window, cx: &mut Context<Self>) {
        tracing::debug!(command = ?action.0, "menu");
        self.model.update(cx, |m, cx| m.send(Action::Command(action.0), cx));
    }

    /// C1: the app menu's About opens the About dialog, as the palette's
    /// About does.
    fn about(&mut self, _: &About, _: &mut Window, cx: &mut Context<Self>) {
        self.model
            .update(cx, |m, cx| m.send(Action::Command(Command::About), cx));
    }

    /// The app menu's Check for Updates.
    fn check_for_updates(&mut self, _: &CheckForUpdates, window: &mut Window, cx: &mut Context<Self>) {
        crate::update::check(window.window_handle(), self.model.downgrade(), cx);
    }

    /// The app menu's Quit: closes this window, as the quit key does, and
    /// leaves the others open. Asks first while a terminal editor runs in
    /// it, as closing it does.
    pub(crate) fn quit(&mut self, _: &Quit, window: &mut Window, cx: &mut Context<Self>) {
        if may_close(&self.model, &self.asking, window, cx) {
            self.model
                .update(cx, |m, cx| m.send(Action::Command(Command::Quit), cx));
        }
    }

    /// Picks up a new [zoom](crate::zoom), [style](crate::look),
    /// [font](crate::font::UiFont) or font the picker is previewing: the
    /// font to match, and gpui-component's theme with it.
    fn sync_font(&mut self, cx: &mut Context<Self>) {
        let key = FontKey::now(&self.model, cx);
        if key != self.font_key {
            let font = match &key.preview {
                Some(family) => MonoFont::with_family(family.as_deref(), cx),
                None => MonoFont::new(cx),
            };
            self.ui.theme.apply_to_components(&font, key.style, cx);
            self.ui.font = Rc::new(font);
            self.ui.style = key.style;
            self.font_key = key;
        }
    }

    /// Picks up a theme the app switched to (the theme picker, a theme
    /// file changing).
    fn sync_theme(&mut self, cx: &mut Context<Self>) {
        let app_theme = self.model.read(cx).app().theme();
        if app_theme != self.ui.theme.app_theme() {
            let theme = GuiTheme::new(app_theme);
            theme.apply_to_components(&self.ui.font, self.ui.style, cx);
            self.ui.theme = Rc::new(theme);
        }
    }
}

/// Closing the window while a terminal editor runs in it (which would
/// end the editor and lose what it hasn't saved) asks first. Returns the
/// flag [`may_close`] keeps while it asks.
fn ask_before_closing(model: &Entity<AppModel>, window: &mut Window, cx: &mut Context<Shell>) -> Rc<Cell<bool>> {
    let model = model.downgrade();
    let asking = Rc::new(Cell::new(false));
    let flag = asking.clone();
    window.on_window_should_close(cx, move |window, cx| match model.upgrade() {
        Some(model) => may_close(&model, &flag, window, cx),
        None => true,
    });
    asking
}

/// Whether the window can close now. While a terminal editor runs in it,
/// no: it asks (once at a time, which `asking` keeps track of), and closes
/// the window itself if the answer is to.
fn may_close(model: &Entity<AppModel>, asking: &Rc<Cell<bool>>, window: &mut Window, cx: &mut App) -> bool {
    if !model.read(cx).app().editor_running() {
        return true;
    }
    if asking.replace(true) {
        return false;
    }
    let answer = window.prompt(
        PromptLevel::Warning,
        "An editor is still running",
        Some("Closing the window stops it, and anything it hasn't saved is lost."),
        &[CLOSE, "Cancel"],
        cx,
    );
    let (asking, handle) = (asking.clone(), window.window_handle());
    cx.spawn(async move |cx| {
        let close = answer.await == Ok(0);
        asking.set(false);
        if close {
            tracing::info!("closing the window with its editor running");
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
    })
    .detach();
    false
}

/// The button that closes the window anyway.
pub const CLOSE: &str = "Close";

/// The window's input handler while the app takes text (see [`ime`]):
/// the "document" is only what the input method is composing; committed
/// text goes to the app as key presses.
impl EntityInputHandler for Shell {
    fn text_for_range(
        &mut self,
        range: std::ops::Range<usize>,
        adjusted: &mut Option<std::ops::Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let (text, range) = self.ime.text_for(range);
        *adjusted = Some(range);
        Some(text)
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        Some(self.ime.selection())
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<std::ops::Range<usize>> {
        self.ime.marked_range()
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        // What was composed is accepted as it stands.
        if let Some(text) = self.ime.take() {
            self.type_text(&text, cx);
        }
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        _: Option<std::ops::Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Committed: it replaces the composition, if there is one.
        self.ime.take();
        self.type_text(text, cx);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _: Option<std::ops::Range<usize>>,
        text: &str,
        selected: Option<std::ops::Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ime.mark(text, selected);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range: std::ops::Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        Some(ime::bounds_for(range, element_bounds, &self.ui.font))
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }

    fn accepts_text_input(&self, _: &mut Window, cx: &mut Context<Self>) -> bool {
        self.model.read(cx).app().takes_text()
    }
}

impl Shell {
    /// Types `text` into the app, a key press a character.
    fn type_text(&mut self, text: &str, cx: &mut Context<Self>) {
        let keys = ime::keys_for(text);
        if !keys.is_empty() {
            self.model
                .update(cx, |m, cx| keys.into_iter().for_each(|k| m.key(k, cx)));
        }
    }
}

impl Focusable for Shell {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Shell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_theme(cx);
        self.sync_font(cx);
        let ui = self.ui.clone();
        ui.measures.begin_frame();
        let title = self.model.read(cx).app().window_title();
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }

        // Native: room around each pane, which makes the gutters between
        // them, and as much again along the window's edges.
        let pad = if ui.native() {
            crate::look::half(crate::look::GUTTER).to_pixels(window.rem_size())
        } else {
            gpui::px(0.)
        };
        let (main, help, overlays, shown, menu_specs, takes_text) = self.model.update(cx, |model, _| {
            let app = model.app_mut();
            let menu_specs = menus::build(app);
            app.begin_frame();
            let focus = app.focus();
            let placed = layout::placed(app);
            let shown = placed.as_ref().map(layout::panes).unwrap_or_default();
            let main = match (&placed, ui.measures.get(MAIN)) {
                (Some(placed), Some(bounds)) => {
                    Some(layout::render(placed, inset(bounds.size, pad), pad, &mut |pane| {
                        let mut cx = PaneCx {
                            app: &mut *app,
                            ui: &ui,
                            pane,
                            focused: focus == pane,
                        };
                        if pane == PaneId::Details
                            && let Some(split) = terminal::split(&mut cx)
                        {
                            return split;
                        }
                        panes::render(&mut cx)
                    }))
                }
                // Measured first, so the panes start at the right size.
                _ => None,
            };
            let help = help_bar::render(app, &ui);
            let mut cx = DialogCx { app, ui: &ui };
            let mut overlays: Vec<AnyElement> = Vec::new();
            overlays.extend(dialogs::help(&mut cx));
            overlays.extend(terminal::floating(&mut cx));
            overlays.extend(dialogs::modal(&mut cx));
            overlays.extend(dialogs::error(&mut cx));
            let takes_text = cx.app.takes_text();
            (main, help, overlays, shown, menu_specs, takes_text)
        });
        // An input method types into the text being typed, and only there.
        if !takes_text {
            self.ime = Ime::default();
        }
        let composing = takes_text.then(|| ime::render(cx.entity(), &self.ime, &self.focus, &ui));
        // C1: the menus, native for the active window and drawn in its
        // title bar.
        let id = window.window_handle().window_id();
        if cx.active_window().is_none_or(|w| w.window_id() == id) {
            menus::install(&menu_specs, cx);
        }
        let title_bar = menus::bar::title_bar(&ui, &menu_specs, &self.title, &self.focus);

        let report = {
            let (model, measures) = (self.model.clone(), ui.measures.clone());
            canvas(
                move |_, _, cx| report_layout(&model, &measures, &shown, cx),
                |_, _, _, _| {},
            )
            .absolute()
            .size_0()
        };
        let theme = &ui.theme;
        div()
            .id("tt-git")
            .key_context(CONTEXT)
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .on_action(cx.listener(Self::run_command))
            .on_action(cx.listener(Self::about))
            .on_action(cx.listener(Self::check_for_updates))
            .on_action(cx.listener(Self::quit))
            .size_full()
            .flex()
            .flex_col()
            .bg(if ui.native() {
                theme.surfaces.ground
            } else {
                theme.background
            })
            .text_color(theme.foreground)
            .font_family(ui.font.family.clone())
            .text_size(ui.font.size)
            .line_height(ui.font.line_height)
            .map(crate::look::with_fallbacks)
            .child(title_bar)
            .child(
                div()
                    .id(MAIN)
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(ui.measure(MAIN))
                    .children(main.map(|main| div().size_full().p(pad).child(main)))
                    .children(overlays)
                    .children(composing),
            )
            .child(help)
            // Last, so the panes have measured themselves by the time it
            // runs.
            .child(report)
            .child(ctrl_wheel_zooms(&self.model, &ui))
    }
}

/// `size` less `pad` on every side.
fn inset(size: gpui::Size<Pixels>, pad: Pixels) -> gpui::Size<Pixels> {
    gpui::size(
        (size.width - pad * 2.).max(gpui::px(0.)),
        (size.height - pad * 2.).max(gpui::px(0.)),
    )
}

/// ctrl+wheel zooms, as in a browser, wherever the pointer is: it's taken
/// before the panes see it, as the zoom keys would be.
fn ctrl_wheel_zooms(model: &Entity<AppModel>, ui: &Ui) -> impl IntoElement + use<> {
    let (model, ui) = (model.clone(), ui.clone());
    canvas(
        |_, _, _| {},
        move |_, _, window, _| {
            let (model, ui) = (model.clone(), ui.clone());
            window.on_mouse_event(move |ev: &ScrollWheelEvent, phase, _, cx| {
                if phase != DispatchPhase::Capture || !ev.modifiers.control {
                    return;
                }
                cx.stop_propagation();
                let lines = match ev.delta {
                    ScrollDelta::Lines(d) => d.y,
                    ScrollDelta::Pixels(d) => d.y / ui.font.line_height,
                };
                let steps = ui.measures.wheel_steps(&ZOOM_WHEEL.into(), lines, WHEEL_STEP_LINES);
                let cmd = if steps > 0 { Command::ZoomIn } else { Command::ZoomOut };
                for _ in 0..steps.unsigned_abs() {
                    model.update(cx, |m, cx| m.send(Action::Command(cmd), cx));
                }
            });
        },
    )
    .absolute()
    .size_0()
}

/// Tells the app where this frame drew each pane, the main area, and
/// where details is (or would be once opened), as `draw_app` does.
fn report_layout(model: &Entity<AppModel>, measures: &Measures, shown: &[PaneId], cx: &mut App) {
    let Some(main) = measures.this_frame(MAIN) else {
        return;
    };
    let panes: Vec<(PaneId, Rect)> = shown
        .iter()
        .filter_map(|&p| measures.this_frame(&frame_id(p)).map(|b| (p, rect(b))))
        .collect();
    model.update(cx, |model, _| {
        let app = model.app_mut();
        let details = panes
            .iter()
            .find(|(p, _)| *p == PaneId::Details)
            .map(|(_, r)| *r)
            .or_else(|| {
                let placed = layout::placed_with_details(app)?;
                area_of(&placed, main, PaneId::Details).map(rect)
            })
            .unwrap_or_else(|| rect(main));
        app.set_layout(panes, rect(main), details);
    });
}

/// Where `pane` goes in `placed` laid out in `bounds` at the config's
/// sizes (for a pane that isn't drawn, so has no measured place).
fn area_of(placed: &Placed, bounds: Bounds<Pixels>, pane: PaneId) -> Option<Bounds<Pixels>> {
    match placed {
        Placed::Pane(p) => (*p == pane).then_some(bounds),
        Placed::Split(split, children) => {
            let total: f32 = children.iter().map(|(w, _)| f32::from(*w)).sum::<f32>().max(1.);
            let mut origin = bounds.origin;
            for (weight, child) in children {
                let share = f32::from(*weight) / total;
                let size = match split {
                    Split::Rows => gpui::size(bounds.size.width, bounds.size.height * share),
                    Split::Columns => gpui::size(bounds.size.width * share, bounds.size.height),
                };
                if let Some(found) = area_of(child, Bounds { origin, size }, pane) {
                    return Some(found);
                }
                match split {
                    Split::Rows => origin.y += size.height,
                    Split::Columns => origin.x += size.width,
                }
            }
            None
        }
    }
}

/// `bounds` in the app's terms: whole logical pixels.
pub fn rect(bounds: Bounds<Pixels>) -> Rect {
    let px = |p: Pixels| f32::from(p).round().clamp(0., f32::from(u16::MAX)) as u16;
    Rect::new(
        px(bounds.origin.x),
        px(bounds.origin.y),
        px(bounds.size.width),
        px(bounds.size.height),
    )
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use tt_git_app::panes::PaneId;
    use tt_git_testkit::Sandbox;

    use crate::testing::Gui;

    fn sandbox() -> Sandbox {
        let sb = Sandbox::new();
        sb.commit_file("a.txt", "a", "first");
        sb.commit_file("b.txt", "b", "second");
        sb
    }

    #[gpui::test]
    fn the_window_opens_on_the_repo(cx: &mut TestAppContext) {
        let sb = sandbox();
        let mut gui = Gui::open(cx, &sb);
        assert!(gui.is_open());
        assert_eq!(gui.cx.window_title().as_deref(), Some("repo"));
        assert_eq!(gui.read(|app| app.focus()), PaneId::Graph);
    }

    #[gpui::test]
    fn a_key_typed_at_once_lands_in_the_dialog_the_last_one_opened(cx: &mut TestAppContext) {
        let sb = sandbox();
        let mut gui = Gui::open(cx, &sb);
        // `n` opens the new-branch prompt through an action; `x` follows
        // before any task runs, as fast typing does.
        for key in ["n", "x"] {
            let combo = key.parse().unwrap();
            gui.model.update(&mut gui.cx, |model, cx| model.key(combo, cx));
        }
        let input = gui.read(|app| match app.modal() {
            Some(tt_git_app::modal::Modal::Prompt { input, .. }) => Some(input.clone()),
            _ => None,
        });
        assert_eq!(input.as_deref(), Some("x"), "x went to the prompt, not the graph");
    }

    #[gpui::test]
    fn keys_reach_the_keymap(cx: &mut TestAppContext) {
        let sb = sandbox();
        let mut gui = Gui::open(cx, &sb);
        // Through GPUI's own key dispatch: tab isn't taken by gpui-component.
        gui.keystrokes("tab");
        assert_eq!(gui.read(|app| app.focus()), PaneId::Status);
        gui.keystrokes("tab");
        assert_eq!(gui.read(|app| app.focus()), PaneId::Branches);
        gui.keystrokes("shift-tab shift-tab");
        assert_eq!(gui.read(|app| app.focus()), PaneId::Graph);
        gui.keystrokes("j");
        assert_eq!(gui.read(|app| app.graph().selected_index()), 1);
        gui.keystrokes("?");
        assert!(gui.read(|app| app.shows_help()), "? opens the keys");
        gui.keystrokes("escape");
        assert!(!gui.read(|app| app.shows_help()));
    }

    #[gpui::test]
    fn focus_moves_by_where_panes_were_drawn(cx: &mut TestAppContext) {
        let sb = sandbox();
        let mut gui = Gui::open(cx, &sb);
        // ctrl+j/l move by the rects the shell reported.
        gui.press("ctrl+j");
        assert_eq!(gui.read(|app| app.focus()), PaneId::Status);
        gui.press("ctrl+l");
        assert_eq!(gui.read(|app| app.focus()), PaneId::Branches);
        gui.press("ctrl+k");
        assert_eq!(gui.read(|app| app.focus()), PaneId::Graph);
    }

    #[gpui::test]
    fn set_layout_gets_the_pane_rects(cx: &mut TestAppContext) {
        let sb = sandbox();
        let mut gui = Gui::open(cx, &sb);
        let (areas, main) = gui.read(|app| (app.pane_areas().to_vec(), app.main_area()));
        let panes: Vec<PaneId> = areas.iter().map(|(p, _)| *p).collect();
        assert_eq!(panes, [PaneId::Graph, PaneId::Status, PaneId::Branches]);
        let rect = |p| areas.iter().find(|(q, _)| *q == p).unwrap().1;
        let (graph, status, branches) = (rect(PaneId::Graph), rect(PaneId::Status), rect(PaneId::Branches));
        // The default layout: graph over status and branches, side by side,
        // in pixels inside the area above the help bar.
        assert!(main.width > 1000 && main.height > 500, "{main:?}");
        // Native: less the gutters, 8 px at 100% either side.
        assert!(
            graph.width >= main.width - 18 && graph.height > status.height,
            "{graph:?}"
        );
        assert!(
            status.y >= graph.bottom() - 1 && branches.y == status.y,
            "{status:?} {branches:?}"
        );
        assert!(status.right() <= branches.x + 1, "{status:?} {branches:?}");
        assert!(main.bottom() >= status.bottom(), "{main:?} {status:?}");

        // Opening details puts it in their place.
        gui.press("space");
        let panes: Vec<PaneId> = gui.read(|app| app.pane_areas().iter().map(|(p, _)| *p).collect());
        assert_eq!(panes, [PaneId::Graph, PaneId::Details]);
    }

    #[gpui::test]
    fn quitting_closes_the_window(cx: &mut TestAppContext) {
        let sb = sandbox();
        let mut gui = Gui::open(cx, &sb);
        gui.press("q");
        assert!(!gui.is_open());
    }

    #[gpui::test]
    fn a_closed_window_stops_its_api_socket(cx: &mut TestAppContext) {
        use tt_git_testkit::SandboxPlugins;
        let sb = sandbox();
        let mut gui = Gui::open(cx, &sb);
        let address = gui.model.update(&mut gui.cx, |m, _| {
            let app = m.app_mut();
            app.enable_plugins(tt_git_app::app::PluginOptions {
                dirs: sb.plugin_dirs(),
                bin_path: None,
                socket: true,
                extra_env: sb.env(),
            });
            // Plugins (and the socket) start with the app.
            app.start();
            app.socket_address().map(str::to_string)
        });
        let address = address.expect("listening");
        let ping = |address: &str| tt_git_plugin::socket::call(address, "repo.info", serde_json::Value::Null);
        // Answered on the window's own thread: let it run while waiting.
        let asked = std::thread::spawn({
            let address = address.clone();
            move || ping(&address)
        });
        while !asked.is_finished() {
            gui.draw();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(asked.join().unwrap().is_ok(), "answers while the window is open");

        gui.press("q");
        assert!(!gui.is_open());
        // The harness holds the app too: let go of it, as a closed window does.
        let model = gui.model.downgrade();
        drop(gui);
        cx.run_until_parked();
        // Entities are let go of when effects flush, after an update.
        cx.update(|_| {});
        assert!(
            cx.update(|_| model.upgrade().is_none()),
            "the app is dropped with its window"
        );
        let start = std::time::Instant::now();
        while ping(&address).is_ok() {
            assert!(start.elapsed() < std::time::Duration::from_secs(5), "still listening");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
