//! Input methods (IME): text composed with an input method (Japanese,
//! Chinese, Korean, the emoji panel) reaches the app as typed characters.
//!
//! While the app [takes text](tt_git_app::App::takes_text) (a prompt, the
//! palette, the filter panel, the help search, a pane's filter or search),
//! the [shell](crate::shell::Shell) registers itself as the window's input
//! handler. The text an input method is still composing (its *marked*
//! text) stays here in [`Ime`], drawn in a box at the bottom left of the
//! main area, where the system's candidate window opens beside it. Once
//! it's committed, each character goes to the app as a key press of that
//! character ([`keys_for`]), as a plain key press would.
//!
//! Plain key presses still arrive as key events ([`crate::keys`]): the
//! platforms send keys to the input method first only while it composes
//! or, on macOS, while an input source that composes is active.

use std::ops::Range;

use gpui::{
    AnyElement, Bounds, ElementInputHandler, Entity, EntityInputHandler, FocusHandle, InteractiveElement, IntoElement,
    ParentElement, Pixels, Styled, UTF16Selection, canvas, div, point, size,
};
use tt_git_app::keymap::KeyCombo;

use crate::font::MonoFont;
use crate::ui::Ui;

/// The id the composition box is drawn with.
pub const COMPOSING: &str = "ime-composing";

/// What the input method is composing.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Ime {
    /// The marked text, never empty when set.
    marked: Option<String>,
    /// Where the input method's selection is in it, in UTF-16 units.
    selected: Option<Range<usize>>,
}

impl Ime {
    pub fn marked(&self) -> Option<&str> {
        self.marked.as_deref()
    }

    /// The input method is composing `text`, with `selected` picked out.
    /// Empty text ends the composition, committing nothing.
    pub fn mark(&mut self, text: &str, selected: Option<Range<usize>>) {
        if text.is_empty() {
            *self = Self::default();
        } else {
            self.marked = Some(text.to_string());
            self.selected = selected;
        }
    }

    /// Ends the composition, giving back what it had.
    pub fn take(&mut self) -> Option<String> {
        self.selected = None;
        self.marked.take()
    }

    pub fn len_utf16(&self) -> usize {
        self.marked.as_deref().map_or(0, |m| m.encode_utf16().count())
    }

    /// The marked range, while composing.
    pub fn marked_range(&self) -> Option<Range<usize>> {
        self.marked.as_ref().map(|_| 0..self.len_utf16())
    }

    /// The marked text in `range` (UTF-16), and `range` clamped to it.
    pub fn text_for(&self, range: Range<usize>) -> (String, Range<usize>) {
        let units: Vec<u16> = self.marked.as_deref().unwrap_or_default().encode_utf16().collect();
        let end = range.end.min(units.len());
        let start = range.start.min(end);
        (String::from_utf16_lossy(&units[start..end]), start..end)
    }

    /// The input method's selection, or the caret after the marked text.
    pub fn selection(&self) -> UTF16Selection {
        let len = self.len_utf16();
        UTF16Selection {
            range: self.selected.clone().unwrap_or(len..len),
            reversed: false,
        }
    }
}

/// The key presses that type `text`: one per character, leaving out
/// control characters (a committed newline or tab isn't typed text here).
pub fn keys_for(text: &str) -> Vec<KeyCombo> {
    text.chars().filter(|c| !c.is_control()).map(KeyCombo::char).collect()
}

/// Where the candidate window goes for `range` of the marked text, in a
/// box at `origin`: under those columns (a monospaced font, so one column
/// a character).
pub fn bounds_for(range: Range<usize>, origin: Bounds<Pixels>, font: &MonoFont) -> Bounds<Pixels> {
    let x = origin.origin.x + font.cell_width * range.start as f32;
    let w = font.cell_width * range.end.saturating_sub(range.start).max(1) as f32;
    Bounds::new(point(x, origin.origin.y), size(w, font.line_height))
}

/// The composition box, also the element the input handler is registered
/// with, so its bounds are where the candidate window opens.
pub fn render<V: EntityInputHandler>(view: Entity<V>, ime: &Ime, focus: &FocusHandle, ui: &Ui) -> AnyElement {
    let focus = focus.clone();
    let register = canvas(
        |_, _, _| {},
        move |bounds, _, window, cx| {
            window.handle_input(&focus, ElementInputHandler::new(bounds, view.clone()), cx);
        },
    )
    .absolute()
    .size_full();
    let theme = &ui.theme;
    div()
        .id(COMPOSING)
        .absolute()
        .bottom_0()
        .left_0()
        .min_w(ui.font.cell_width)
        .h(ui.font.line_height)
        .child(register)
        .child(ui.measure(COMPOSING))
        .children(ime.marked().map(|text| {
            div()
                .bg(theme.surfaces.raised)
                .text_color(theme.foreground)
                .underline()
                .child(text.to_string())
        }))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;
    use tt_git_app::modal::Modal;
    use tt_git_testkit::Sandbox;

    use super::*;
    use crate::testing::Gui;

    fn composing(gui: &Gui) -> Option<Bounds<Pixels>> {
        gui.shell
            .read_with(&gui.cx, |shell, _| shell.ui().measures.this_frame(COMPOSING))
    }

    fn prompt_input(gui: &Gui) -> Option<String> {
        gui.read(|app| match app.modal() {
            Some(Modal::Prompt { input, .. }) => Some(input.clone()),
            _ => None,
        })
    }

    #[gpui::test]
    fn an_input_method_types_into_a_prompt(cx: &mut TestAppContext) {
        let sb = Sandbox::new();
        sb.commit_file("a.txt", "a", "first");
        let mut gui = Gui::open(cx, &sb);
        // In the graph keys are commands: no input handler, no box.
        assert!(!gui.read(|app| app.takes_text()));
        assert!(composing(&gui).is_none());

        gui.keystrokes("n");
        gui.draw();
        assert!(gui.read(|app| app.takes_text()));
        assert!(composing(&gui).is_some(), "the box the candidate window opens beside");

        // Composing stays in the shell until it's committed.
        gui.shell.update_in(&mut gui.cx, |shell, window, cx| {
            shell.replace_and_mark_text_in_range(None, "にほん", None, window, cx);
            assert_eq!(shell.marked_text_range(window, cx), Some(0..3));
        });
        assert_eq!(prompt_input(&gui).as_deref(), Some(""));
        gui.shell.update_in(&mut gui.cx, |shell, window, cx| {
            shell.replace_text_in_range(None, "日本", window, cx);
            assert_eq!(shell.marked_text_range(window, cx), None);
        });
        assert_eq!(prompt_input(&gui).as_deref(), Some("日本"));

        // Accepting a composition as it stands types it too.
        gui.shell.update_in(&mut gui.cx, |shell, window, cx| {
            shell.replace_and_mark_text_in_range(None, "ご", None, window, cx);
            shell.unmark_text(window, cx);
        });
        assert_eq!(prompt_input(&gui).as_deref(), Some("日本ご"));

        // Closed, the composition box goes.
        gui.press("escape").draw();
        assert!(composing(&gui).is_none());
    }

    #[test]
    fn marked_text_and_its_ranges_are_in_utf16() {
        let mut ime = Ime::default();
        assert_eq!(ime.marked_range(), None);
        assert_eq!(ime.selection().range, 0..0);
        ime.mark("にほ😀", None);
        // The emoji is two UTF-16 units.
        assert_eq!(ime.marked_range(), Some(0..4));
        assert_eq!(ime.selection().range, 4..4);
        assert_eq!(ime.text_for(1..9), ("ほ😀".to_string(), 1..4));
        ime.mark("に", Some(0..1));
        assert_eq!(ime.selection().range, 0..1);
        assert_eq!(ime.take().as_deref(), Some("に"));
        assert_eq!(ime.marked(), None);
        ime.mark("x", None);
        ime.mark("", None);
        assert_eq!(ime.marked(), None, "empty text ends it");
    }

    #[test]
    fn committed_text_types_each_character() {
        assert_eq!(keys_for("日本"), vec![KeyCombo::char('日'), KeyCombo::char('本')]);
        assert_eq!(keys_for("a\nb\t"), vec![KeyCombo::char('a'), KeyCombo::char('b')]);
    }
}
