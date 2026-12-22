//! Conversions between tt-git's own types and crossterm's and ratatui's.
//! Plain functions rather than `From`, so they keep working once the types
//! live in a crate of their own.

use crossterm::event::{KeyCode as TermKeyCode, KeyEvent, KeyModifiers as TermModifiers};

use crate::geom;
use crate::keymap::{KeyCode, KeyCombo, KeyModifiers};

/// A key press from the terminal, normalized as [`KeyCombo::new`] does.
pub fn key_combo(key: &KeyEvent) -> KeyCombo {
    let code = match key.code {
        TermKeyCode::Backspace => KeyCode::Backspace,
        TermKeyCode::Enter => KeyCode::Enter,
        TermKeyCode::Left => KeyCode::Left,
        TermKeyCode::Right => KeyCode::Right,
        TermKeyCode::Up => KeyCode::Up,
        TermKeyCode::Down => KeyCode::Down,
        TermKeyCode::Home => KeyCode::Home,
        TermKeyCode::End => KeyCode::End,
        TermKeyCode::PageUp => KeyCode::PageUp,
        TermKeyCode::PageDown => KeyCode::PageDown,
        TermKeyCode::Tab => KeyCode::Tab,
        TermKeyCode::BackTab => KeyCode::BackTab,
        TermKeyCode::Delete => KeyCode::Delete,
        TermKeyCode::Insert => KeyCode::Insert,
        TermKeyCode::F(n) => KeyCode::F(n),
        TermKeyCode::Char(c) if !cfg!(windows) && key.modifiers == TermModifiers::CONTROL => {
            KeyCode::Char(unix_ctrl_char(c))
        }
        TermKeyCode::Char(c) => KeyCode::Char(c),
        TermKeyCode::Esc => KeyCode::Esc,
        _ => KeyCode::Null,
    };
    let mut modifiers = KeyModifiers::NONE;
    for (term, ours) in [
        (TermModifiers::SHIFT, KeyModifiers::SHIFT),
        (TermModifiers::CONTROL, KeyModifiers::CONTROL),
        (TermModifiers::ALT, KeyModifiers::ALT),
    ] {
        if key.modifiers.contains(term) {
            modifiers.insert(ours);
        }
    }
    KeyCombo::new(code, modifiers)
}

/// The key behind a ctrl+digit from a Unix terminal. ctrl+\ and ctrl+] send
/// the same bytes as ctrl+4 and ctrl+5, and crossterm reports the digits.
fn unix_ctrl_char(c: char) -> char {
    match c {
        '4' => '\\',
        '5' => ']',
        c => c,
    }
}

pub fn rect(r: geom::Rect) -> ratatui::layout::Rect {
    ratatui::layout::Rect::new(r.x, r.y, r.width, r.height)
}

pub fn geom_rect(r: ratatui::layout::Rect) -> geom::Rect {
    geom::Rect::new(r.x, r.y, r.width, r.height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_keys_for_plugin_panes_arrive_as_they_are_written() {
        // What crossterm reports for the bytes 0x1c and 0x1d on Unix; Windows
        // reports the keys themselves.
        let (leave, zoom) = if cfg!(windows) { ('\\', ']') } else { ('4', '5') };
        let pressed = |c| key_combo(&KeyEvent::new(TermKeyCode::Char(c), TermModifiers::CONTROL));
        assert_eq!(pressed(leave), "ctrl+\\".parse().unwrap());
        assert_eq!(pressed(zoom), "ctrl+]".parse().unwrap());
    }

    #[test]
    fn unix_ctrl_digits_are_the_keys_that_share_their_bytes() {
        assert_eq!(['4', '5', '6', 'a'].map(unix_ctrl_char), ['\\', ']', '6', 'a']);
    }
}
