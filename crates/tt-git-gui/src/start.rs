//! The start window, shown when `tt-git-gui` starts outside a repository:
//! the repositories opened recently, and a button for the folder picker.
//! Opening one opens its window ([`crate::windows`]) and closes this one.

use std::path::{Path, PathBuf};

use gpui::component::{Root, TitleBar, h_flex};
use gpui::{
    App, AppContext, Bounds, Context, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyDownEvent,
    MouseButton, ParentElement, Render, StatefulInteractiveElement, Styled, Window, WindowBounds, WindowHandle,
    WindowOptions, div, px, size,
};
use tt_git_app::theme::Theme;
use tt_git_app::view::StyleRole;
use tt_git_core::{GitCli, GitError, Repo};

use crate::font::MonoFont;
use crate::theme::GuiTheme;
use crate::{window_state, windows};

/// The start window's size.
const SIZE: (f32, f32) = (720., 480.);

/// A recent repository, as the list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recent {
    pub path: PathBuf,
    /// The folder is gone (or isn't a folder any more).
    pub missing: bool,
}

/// The start window's view.
pub struct StartView {
    recent: Vec<Recent>,
    selected: usize,
    /// What went wrong opening the last one (shown above the list).
    error: Option<String>,
    theme: GuiTheme,
    font: MonoFont,
    focus: FocusHandle,
}

/// Opens the start window, with `error` above the list (why tt-git didn't
/// open a repository right away, say).
pub fn open(error: Option<String>, cx: &mut App) -> gpui::Result<WindowHandle<Root>> {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(SIZE.0), px(SIZE.1)),
            cx,
        ))),
        titlebar: Some(crate::menus::bar::titlebar_options("tt-git".into())),
        app_owns_titlebar_drag: true,
        icon: crate::menus::icon::window_icon(),
        app_id: Some(crate::app_id::APP_ID.into()),
        ..Default::default()
    };
    let recent = window_state::state(cx)
        .recent
        .into_iter()
        .map(|path| Recent {
            missing: !path.is_dir(),
            path,
        })
        .collect();
    cx.open_window(options, |window, cx| {
        let view = cx.new(|cx| StartView::new(recent, error, window, cx));
        cx.new(|cx| Root::new(view, window, cx))
    })
}

/// Shows the folder picker over the start window `start`, as its Open
/// folder… button does (`tt-git-gui --open-repository`).
pub fn pick(start: WindowHandle<Root>, cx: &mut App) {
    let _ = start.update(cx, |root, window, cx| {
        if let Ok(view) = root.view().clone().downcast::<StartView>() {
            view.update(cx, |view, cx| view.browse(window, cx));
        }
    });
}

/// Whether the recent repository at `path` is gone for good: its folder is
/// missing, or git says it isn't in a repository.
fn gone(path: &Path) -> bool {
    !path.is_dir() || matches!(Repo::discover(path, &GitCli::new(path)), Err(GitError::NotARepo(_)))
}

/// The start windows that are open.
pub fn windows(cx: &mut App) -> Vec<WindowHandle<Root>> {
    cx.windows()
        .into_iter()
        .filter_map(|w| w.downcast::<Root>())
        .filter(|w| {
            w.update(cx, |root, _, _| root.view().clone().downcast::<StartView>().is_ok())
                .unwrap_or(false)
        })
        .collect()
}

/// Shows `error` above the start window `start`'s list and brings it
/// forward.
pub fn show_error(start: WindowHandle<Root>, error: String, cx: &mut App) {
    let _ = start.update(cx, |root, window, cx| {
        if let Ok(view) = root.view().clone().downcast::<StartView>() {
            view.update(cx, |view, cx| {
                view.error = Some(error);
                cx.notify();
            });
        }
        window.activate_window();
    });
}

impl StartView {
    fn new(recent: Vec<Recent>, error: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let theme = GuiTheme::new(&Theme::default());
        let font = MonoFont::new(cx);
        theme.apply_to_components(&font, crate::look::style(cx), cx);
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let selected = recent.iter().position(|r| !r.missing).unwrap_or(0);
        Self {
            recent,
            selected,
            error,
            theme,
            font,
            focus,
        }
    }

    pub fn recent(&self) -> &[Recent] {
        &self.recent
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Opens the recent repository at `index`, or shows why it didn't open.
    /// One whose folder is gone, or isn't a repository any more, is dropped
    /// from the list (and from what's remembered). Any other failure (git
    /// not found, say) leaves it there to try again.
    pub fn open_recent(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.recent.get(index).map(|r| r.path.clone()) else {
            return;
        };
        match windows::open_path(&path, cx) {
            Ok(_) => window.remove_window(),
            Err(e) => {
                if gone(&path) {
                    window_state::forget_repo(&path, cx);
                    self.recent.remove(index);
                    self.selected = self.selected.min(self.recent.len().saturating_sub(1));
                }
                self.error = Some(e);
                cx.notify();
            }
        }
    }

    /// Asks for a folder with the platform's picker and opens it.
    pub fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        let start = window.window_handle();
        windows::pick_repos(cx, move |result, cx| match result {
            Ok(0) => {}
            Ok(_) => {
                let _ = start.update(cx, |_, window, _| window.remove_window());
            }
            Err(e) => {
                let _ = this.update(cx, |view, cx| {
                    view.error = Some(e);
                    cx.notify();
                });
            }
        });
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let k = &event.keystroke;
        let plain = !k.modifiers.control && !k.modifiers.alt && !k.modifiers.platform;
        match k.key.as_str() {
            "down" | "j" if plain => self.step(1),
            "up" | "k" if plain => self.step(-1),
            "enter" => self.open_recent(self.selected, window, cx),
            "o" if plain || k.modifiers.control || k.modifiers.platform => self.browse(window, cx),
            "q" | "escape" if plain => window.remove_window(),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn step(&mut self, by: isize) {
        if self.recent.is_empty() {
            return;
        }
        let last = self.recent.len() as isize - 1;
        self.selected = (self.selected as isize + by).clamp(0, last) as usize;
    }
}

impl Focusable for StartView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for StartView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let muted = theme.fg(StyleRole::Muted);
        let picked = theme.bg(StyleRole::Selected).unwrap_or(theme.fg(StyleRole::Border));
        let picked_fg = theme.role(StyleRole::Selected).color.unwrap_or(theme.foreground);
        let rows = self.recent.iter().enumerate().map(|(i, r)| {
            let mut row = div()
                .id(("recent", i))
                .px_2()
                .w_full()
                .cursor_pointer()
                .child(display_path(&r.path) + if r.missing { "  (missing)" } else { "" })
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |view, _, window, cx| {
                        view.selected = i;
                        view.open_recent(i, window, cx);
                    }),
                );
            if r.missing {
                row = row.text_color(muted);
            }
            if i == self.selected {
                row = row.bg(picked).text_color(picked_fg);
            }
            row
        });
        let empty = self
            .recent
            .is_empty()
            .then(|| div().px_2().text_color(muted).child("No repositories opened yet."));
        // GNOME on Wayland draws no title bar, so the window draws its own
        // (as the repository windows do, menus::bar).
        let title_bar = TitleBar::new()
            .bg(theme.background)
            .border_color(theme.fg(StyleRole::Border))
            .child(
                h_flex()
                    .gap_2()
                    .children(crate::menus::icon::title_icon())
                    .child(div().text_color(theme.fg(StyleRole::Title)).child("tt-git")),
            )
            .child(div());
        let body = div()
            .id("start-body")
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .child(
                div()
                    .text_color(theme.fg(StyleRole::TitleFocused))
                    .child("Open a repository"),
            )
            .children(
                self.error
                    .clone()
                    .map(|e| div().text_color(theme.fg(StyleRole::Error)).child(e)),
            )
            .child(
                div()
                    .id("browse")
                    .px_2()
                    .border_1()
                    .border_color(theme.fg(StyleRole::BorderFocused))
                    .cursor_pointer()
                    .child("Open folder…  (o)")
                    .on_click(cx.listener(|view, _, window, cx| view.browse(window, cx))),
            )
            .child(div().text_color(theme.fg(StyleRole::Title)).child("Recent"))
            .child(
                div()
                    .id("recent")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows)
                    .children(empty),
            )
            .child(
                div()
                    .text_color(muted)
                    .child("enter open · ↑↓ pick · o browse · q close"),
            );
        div()
            .id("start")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.foreground)
            .font_family(self.font.family.clone())
            .text_size(self.font.size)
            .line_height(self.font.line_height)
            .child(title_bar)
            .child(body)
    }
}

/// `path` for people: `~` for the home folder, without Windows' `\\?\`.
fn display_path(path: &Path) -> String {
    let text = path.display().to_string();
    let text = text.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(text);
    match tt_git_core::paths::home_dir()
        .and_then(|home| Path::new(&text).strip_prefix(home).ok().map(Path::to_path_buf))
    {
        Some(rest) if rest.as_os_str().is_empty() => "~".into(),
        Some(rest) => format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display()),
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, VisualTestContext};

    #[gpui::test]
    fn the_title_bar_starts_with_the_app_icon(cx: &mut TestAppContext) {
        let window = cx.update(|cx| {
            crate::init(cx);
            super::open(None, cx).expect("start window opens")
        });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let icon = cx.debug_bounds("title icon").expect("icon drawn");
        assert_eq!(icon.size, gpui::size(gpui::px(16.), gpui::px(16.)));
        assert!(icon.bottom() <= gpui::component::TITLE_BAR_HEIGHT, "{icon:?}");
    }

    #[test]
    fn only_a_missing_folder_or_one_outside_a_repo_is_gone() {
        let sb = tt_git_testkit::Sandbox::new();
        assert!(!super::gone(sb.path()));
        let outside = tempfile::tempdir().unwrap();
        assert!(super::gone(outside.path()));
        assert!(super::gone(&outside.path().join("deleted")));
    }
}
