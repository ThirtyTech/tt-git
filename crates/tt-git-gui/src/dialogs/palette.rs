//! The command palette and the pickers (`Modal::Palette`): what's typed,
//! and the entries that match it, the highlighted one picked out.
//!
//! It takes the mouse: a click on an entry runs it (as `enter` would), a
//! click outside closes it, and the wheel moves the highlight. Each goes
//! to the app as a `MouseTarget::Palette`.

use gpui::{
    AnyElement, App, BoxShadow, InteractiveElement, IntoElement, MouseButton, MouseDownEvent, ParentElement,
    ScrollDelta, ScrollWheelEvent, Styled, Window, div, point, px, rems,
};
use tt_git_app::mouse::{MouseInput, MouseKind, MouseTarget, PaletteSpot};
use tt_git_app::view::dialogs::DialogLook;
use tt_git_app::view::{StyleRole, TextSpan};

use super::DialogCx;
use super::prompt::{blank, dialog_box, layer, list_row, screen_cols, single_line, title};
use crate::rows::WHEEL_STEP_LINES;
use crate::ui::Ui;

/// The id the palette is measured as.
pub const ID: &str = "dialog:palette";

/// The id the entries are measured as.
pub const ROWS: &str = "dialog:palette:rows";

pub fn render(cx: &mut DialogCx) -> AnyElement {
    let ui = cx.ui;
    let Some(view) = cx.app.modal().and_then(|m| m.palette_view(screen_cols(ui))) else {
        return div().into_any_element();
    };
    let look = DialogLook::Normal;
    let mut list = div()
        .id(ROWS)
        .relative()
        .flex()
        .flex_col()
        .h(ui.font.line_height * view.list_rows as f32)
        .child(ui.measure(ROWS));
    if let Some(empty) = view.empty {
        list = list.child(single_line(ui, &[TextSpan::new(empty, StyleRole::Muted)]));
    }
    list = list.children(view.rows.iter().enumerate().map(|(n, row)| {
        div()
            .id(("palette-row", n))
            .on_mouse_down(MouseButton::Left, click(ui, PaletteSpot::Row(n)))
            .child(list_row(ui, row))
    }));
    let input = single_line(ui, &view.input);
    // Native: what's typed in a field, in the focus colors.
    let input = if ui.native() {
        let s = &ui.theme.surfaces;
        div()
            .flex_none()
            .flex()
            .items_center()
            .h(ui.font.line_height * 1.5)
            .px(rems(0.5))
            .rounded(rems(0.5))
            .border_1()
            .border_color(s.focus_border)
            .bg(s.card)
            .shadow(vec![BoxShadow {
                color: s.ring,
                offset: point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: px(3.),
                inset: false,
            }])
            .child(input)
    } else {
        input
    };
    let dialog = dialog_box(ui, ID, look, view.width, title(ui, view.title, look).element())
        .on_mouse_down(MouseButton::Left, click(ui, PaletteSpot::Nothing))
        .on_scroll_wheel(wheel(ui))
        .child(input)
        .child(blank(ui))
        .child(list);
    layer(ui, dialog)
        .on_mouse_down(MouseButton::Left, click(ui, PaletteSpot::Outside))
        .into_any_element()
}

/// Sends a click on `spot` to the app, and nothing behind it.
fn click(ui: &Ui, spot: PaletteSpot) -> impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static {
    let ui = ui.clone();
    move |ev, _, cx| {
        cx.stop_propagation();
        ui.send_mouse(
            MouseInput {
                kind: MouseKind::Click,
                ctrl: ev.modifiers.control,
                target: MouseTarget::Palette(spot),
            },
            cx,
        );
    }
}

/// Turns the wheel into steps of the highlight.
fn wheel(ui: &Ui) -> impl Fn(&ScrollWheelEvent, &mut Window, &mut App) + 'static {
    let ui = ui.clone();
    move |ev, _, cx| {
        cx.stop_propagation();
        let lines = match ev.delta {
            ScrollDelta::Lines(d) => d.y,
            ScrollDelta::Pixels(d) => d.y / ui.font.line_height,
        };
        let steps = ui.measures.wheel_steps(&ID.into(), lines, WHEEL_STEP_LINES);
        let kind = if steps > 0 {
            MouseKind::ScrollUp
        } else {
            MouseKind::ScrollDown
        };
        for _ in 0..steps.unsigned_abs() {
            ui.send_mouse(
                MouseInput {
                    kind,
                    ctrl: ev.modifiers.control,
                    target: MouseTarget::Palette(PaletteSpot::Nothing),
                },
                cx,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext};
    use tt_git_app::modal::Modal;
    use tt_git_app::view::dialogs::line_text;
    use tt_git_testkit::Sandbox;

    use super::*;
    use crate::dialogs::prompt::tests::{drawn, drawn_cols};
    use crate::testing::Gui;

    fn labels(gui: &Gui) -> Vec<String> {
        gui.read(|app| {
            let view = app.modal().unwrap().palette_view(200).unwrap();
            view.rows.iter().map(|r| line_text(&r.spans)).collect()
        })
    }

    #[gpui::test]
    fn the_palette_narrows_to_what_is_typed(cx: &mut TestAppContext) {
        let sb = Sandbox::new();
        sb.commit_file("a.txt", "a", "first");
        let mut gui = Gui::open(cx, &sb);
        gui.keystrokes("ctrl-p");
        assert!(matches!(
            gui.read(|app| app.modal().cloned()),
            Some(Modal::Palette { .. })
        ));
        assert_eq!(drawn_cols(&gui, ID), 70);
        let all = labels(&gui).len();
        assert!(all > 3, "{all} commands");
        let tall = drawn(&gui, ID).unwrap().size.height;

        gui.keystrokes("f e t c h");
        let shown = labels(&gui);
        assert!(!shown.is_empty() && shown.len() < all, "{shown:?}");
        assert!(shown[0].to_lowercase().contains("fetch"), "{shown:?}");
        assert!(
            drawn(&gui, ID).unwrap().size.height < tall,
            "shorter with fewer entries"
        );

        gui.keystrokes("z z z");
        assert!(labels(&gui).is_empty());
        assert!(drawn(&gui, ID).is_some(), "still drawn, saying no matches");

        gui.keystrokes("escape");
        assert!(gui.read(|app| app.modal().is_none()));
        assert!(drawn(&gui, ID).is_none());
    }

    #[gpui::test]
    fn enter_runs_the_highlighted_command(cx: &mut TestAppContext) {
        let sb = Sandbox::new();
        sb.commit_file("a.txt", "a", "first");
        let mut gui = Gui::open(cx, &sb);
        gui.keystrokes("ctrl-p");
        for c in "help".chars() {
            gui.press(&c.to_string());
        }
        let picked = gui.read(|app| {
            let view = app.modal().unwrap().palette_view(200).unwrap();
            view.rows.iter().find(|r| r.picked).map(|r| line_text(&r.spans))
        });
        assert!(picked.is_some_and(|l| l.to_lowercase().contains("help")));
        gui.keystrokes("enter");
        assert!(
            gui.read(|app| app.modal().is_none() && app.shows_help()),
            "the keys popup opened"
        );
    }

    fn selected(gui: &Gui) -> Option<usize> {
        gui.read(|app| match app.modal() {
            Some(Modal::Palette { selected, .. }) => Some(*selected),
            _ => None,
        })
    }

    fn click_at(gui: &mut Gui, at: gpui::Point<gpui::Pixels>) {
        gui.cx.simulate_click(at, Modifiers::none());
        gui.wait_idle();
    }

    #[gpui::test]
    fn the_palette_takes_the_mouse(cx: &mut TestAppContext) {
        let sb = Sandbox::new();
        sb.commit_file("a.txt", "a", "first");
        let mut gui = Gui::open(cx, &sb);
        let line = gui.shell.read_with(&gui.cx, |shell, _| shell.ui().font.line_height);

        // The wheel moves the highlight.
        gui.keystrokes("ctrl-p");
        assert_eq!(selected(&gui), Some(0));
        let rows = drawn(&gui, ROWS).unwrap();
        gui.cx.simulate_event(gpui::ScrollWheelEvent {
            position: rows.center(),
            delta: ScrollDelta::Lines(point(0., -WHEEL_STEP_LINES)),
            ..Default::default()
        });
        gui.wait_idle();
        assert_eq!(selected(&gui), Some(1), "down a step");

        // A click outside closes it.
        let palette = drawn(&gui, ID).unwrap();
        click_at(&mut gui, point(palette.left() - px(20.), palette.top()));
        assert!(gui.read(|app| app.modal().is_none()));

        // A click on an entry runs it: the second of "help" matches.
        gui.keystrokes("ctrl-p");
        for c in "help".chars() {
            gui.press(&c.to_string());
        }
        let first = labels(&gui)[0].to_lowercase();
        assert!(first.contains("help"), "{first}");
        let rows = drawn(&gui, ROWS).unwrap();
        click_at(&mut gui, point(rows.center().x, rows.top() + line / 2.));
        assert!(
            gui.read(|app| app.modal().is_none() && app.shows_help()),
            "the keys popup opened"
        );
    }
}
