//! Plugin panes: a plugin entry point running in a pseudo-terminal, drawn
//! from a vt100 emulator into the frame (herdr-style "a pane is a terminal").

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use tt_git_plugin::manifest::{Dimension, PaneSpec, Placement};
use tt_git_plugin::runtime::{CommandRequest, HostEnv, plugin_env, resolve_program};

use crate::action::Action;
use crate::editor::EditorLaunch;
use crate::jobs::Ctx;
use crate::keymap::{KeyCode, KeyCombo, KeyModifiers};

pub type PaneId = u64;

/// The `plugin_id` of panes tt-git opens itself rather than for a plugin.
pub const BUILTIN: &str = "tt-git";

/// The `entrypoint` of the pane a terminal editor runs in.
pub const EDITOR_PANE: &str = "editor";

/// What a pane running the user's editor keeps besides the terminal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditorRun {
    /// The editor's name, for messages.
    pub program: String,
    /// The release key was pressed once: pressing it again stops the editor.
    pub stop_armed: bool,
    /// tt-git stopped it.
    pub stopped: bool,
}

/// Who a pane belongs to and where it goes.
struct PaneMeta {
    plugin_id: String,
    entrypoint: String,
    title: String,
    placement: Placement,
    width: Option<Dimension>,
    height: Option<Dimension>,
}

/// Lines the emulator keeps after they scroll off. Panes only ever show the
/// live screen (nothing scrolls back), so none are kept.
const SCROLLBACK: usize = 0;

pub struct PtyPane {
    pub id: PaneId,
    pub plugin_id: String,
    pub entrypoint: String,
    pub title: String,
    pub placement: Placement,
    pub width: Option<Dimension>,
    pub height: Option<Dimension>,
    /// A popup fills the area above the help bar instead of its own size.
    pub zoomed: bool,
    parser: Arc<Mutex<vt100::Parser>>,
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
    master: Box<dyn MasterPty + Send>,
    killer: Box<dyn portable_pty::ChildKiller + Send + Sync>,
    size: (u16, u16),
    /// A `PaneOutput` was sent and the app hasn't handled it yet, so more
    /// output needn't send another (one redraw shows it all).
    output_pending: Arc<AtomicBool>,
    /// Set once the process ended; the text describes how.
    pub exited: Option<String>,
    /// The process's exit code, once it ended with one (not by a signal).
    exit_code: Arc<Mutex<Option<i32>>>,
    /// Set when the pane runs the user's editor.
    pub editor: Option<EditorRun>,
}

impl std::fmt::Debug for PtyPane {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PtyPane")
            .field("id", &self.id)
            .field("plugin_id", &self.plugin_id)
            .field("entrypoint", &self.entrypoint)
            .field("placement", &self.placement)
            .finish()
    }
}

/// tt-git has no tabs or zoom; those placements open as overlays.
fn effective_placement(p: Placement) -> Placement {
    match p {
        Placement::Tab | Placement::Zoomed => Placement::Overlay,
        other => other,
    }
}

impl PtyPane {
    /// Starts `req` in a new PTY of `rows` x `cols`. Output and exit are
    /// reported to the app as `PaneOutput` / `PaneExited` actions.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        id: PaneId,
        spec: &PaneSpec,
        placement: Option<Placement>,
        req: &CommandRequest,
        host: &HostEnv,
        extra_env: &[(String, String)],
        rows: u16,
        cols: u16,
        ctx: Ctx,
    ) -> Result<Self, String> {
        let (program, args) = req.argv.split_first().ok_or("pane command is empty")?;
        let mut cmd = CommandBuilder::new(resolve_program(program, &req.plugin_root));
        cmd.args(args);
        cmd.cwd(&req.plugin_root);
        cmd.env("TERM", "xterm-256color");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        // Host-managed variables last so they win.
        for (k, v) in plugin_env(host, req) {
            cmd.env(k, v);
        }
        let meta = PaneMeta {
            plugin_id: req.plugin_id.clone(),
            entrypoint: spec.id.clone(),
            title: spec.title.clone(),
            placement: effective_placement(placement.unwrap_or(spec.placement)),
            width: spec.width.clone(),
            height: spec.height.clone(),
        };
        Self::start(id, cmd, program, meta, rows, cols, ctx)
    }

    /// Starts `argv` in `cwd` as a split pane titled `title`, for tt-git's
    /// own use (the agent). It reports as plugin [`BUILTIN`].
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_command(
        id: PaneId,
        entrypoint: &str,
        title: &str,
        argv: &[String],
        cwd: &std::path::Path,
        rows: u16,
        cols: u16,
        ctx: Ctx,
    ) -> Result<Self, String> {
        let (program, args) = argv.split_first().ok_or("pane command is empty")?;
        let mut cmd = CommandBuilder::new(program);
        cmd.args(args);
        cmd.cwd(cwd);
        cmd.env("TERM", "xterm-256color");
        let meta = PaneMeta {
            plugin_id: BUILTIN.into(),
            entrypoint: entrypoint.into(),
            title: title.into(),
            placement: Placement::Split,
            width: None,
            height: None,
        };
        Self::start(id, cmd, program, meta, rows, cols, ctx)
    }

    /// Starts a terminal editor in an overlay pane, for a front end that
    /// can't hand it its own terminal. It reports as plugin [`BUILTIN`],
    /// entry point [`EDITOR_PANE`].
    pub fn spawn_editor(id: PaneId, launch: &EditorLaunch, rows: u16, cols: u16, ctx: Ctx) -> Result<Self, String> {
        let mut cmd = CommandBuilder::new(resolve_program(&launch.program, &launch.cwd));
        cmd.args(&launch.args);
        cmd.cwd(&launch.cwd);
        cmd.env("TERM", "xterm-256color");
        let name = std::path::Path::new(&launch.program)
            .file_name()
            .map_or_else(|| launch.program.clone(), |n| n.to_string_lossy().into_owned());
        // Files under the repo are shown relative to it.
        let root = format!("{}{}", launch.cwd.display(), std::path::MAIN_SEPARATOR);
        let title = std::iter::once(name.as_str())
            .chain(launch.args.iter().map(|a| a.strip_prefix(&root).unwrap_or(a)))
            .collect::<Vec<_>>()
            .join(" ");
        let meta = PaneMeta {
            plugin_id: BUILTIN.into(),
            entrypoint: EDITOR_PANE.into(),
            title,
            placement: Placement::Overlay,
            width: None,
            height: None,
        };
        let mut pane = Self::start(id, cmd, &launch.program, meta, rows, cols, ctx).map_err(|e| {
            format!(
                "couldn't start `{}` (from {}): {e}. Set [editor] command in config.toml.",
                launch.program, launch.from
            )
        })?;
        pane.editor = Some(EditorRun {
            program: name,
            ..Default::default()
        });
        Ok(pane)
    }

    #[allow(clippy::too_many_arguments)]
    fn start(
        id: PaneId,
        cmd: CommandBuilder,
        program: &str,
        meta: PaneMeta,
        rows: u16,
        cols: u16,
        ctx: Ctx,
    ) -> Result<Self, String> {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("could not open a pty: {e}"))?;
        let mut child = pty
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("could not start {program:?}: {e}"))?;
        let killer = child.clone_killer();
        drop(pty.slave);
        let mut reader = pty.master.try_clone_reader().map_err(|e| e.to_string())?;
        let writer = Arc::new(Mutex::new(pty.master.take_writer().map_err(|e| e.to_string())?));
        let parser = Arc::new(Mutex::new(vt100::Parser::new(rows.max(1), cols.max(1), SCROLLBACK)));

        let p = parser.clone();
        let w = writer.clone();
        let output_pending = Arc::new(AtomicBool::new(false));
        let pending = output_pending.clone();
        let exit_ctx = ctx.clone();
        let exit_code = Arc::new(Mutex::new(None));
        let code = exit_code.clone();
        std::thread::Builder::new()
            .name("tt-git-pane-reader".into())
            .spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let chunk = &buf[..n];
                            let mut parser = p.lock().unwrap_or_else(|e| e.into_inner());
                            parser.process(chunk);
                            // Answer cursor-position queries like a real terminal;
                            // ConPTY sends one at startup and waits for the reply.
                            if contains(chunk, b"[6n") {
                                let (r, c) = parser.screen().cursor_position();
                                let reply = format!("[{};{}R", r + 1, c + 1);
                                let mut w = w.lock().unwrap_or_else(|e| e.into_inner());
                                let _ = w.write_all(reply.as_bytes());
                                let _ = w.flush();
                            }
                            drop(parser);
                            // AcqRel pairs with `take_output`, so the redraw it
                            // leads to sees everything processed above.
                            if !pending.swap(true, Ordering::AcqRel) {
                                ctx.emit(Action::PaneOutput(id));
                            }
                        }
                    }
                }
            })
            .map_err(|e| e.to_string())?;

        // Exit is detected by waiting on the child: ConPTY keeps the output
        // pipe open after the process ends, so EOF alone is not enough.
        std::thread::Builder::new()
            .name("tt-git-pane-wait".into())
            .stack_size(crate::IO_THREAD_STACK)
            .spawn(move || {
                let status = child.wait();
                if let Ok(s) = &status
                    && s.signal().is_none()
                {
                    // As `std::process::ExitStatus::code` reads it.
                    *code.lock().unwrap_or_else(|e| e.into_inner()) = Some(s.exit_code() as i32);
                }
                let status = match status {
                    Ok(s) if s.success() => "process exited".to_string(),
                    Ok(s) => format!("process exited with code {}", s.exit_code()),
                    Err(e) => format!("process ended: {e}"),
                };
                exit_ctx.emit(Action::PaneExited { id, status });
            })
            .map_err(|e| e.to_string())?;

        Ok(Self {
            id,
            plugin_id: meta.plugin_id,
            entrypoint: meta.entrypoint,
            title: meta.title,
            placement: meta.placement,
            width: meta.width,
            height: meta.height,
            zoomed: false,
            parser,
            writer,
            master: pty.master,
            killer,
            size: (rows, cols),
            output_pending,
            exited: None,
            exit_code,
            editor: None,
        })
    }

    /// Notes that the app handled this pane's `PaneOutput`: output after
    /// this sends a new one. Call before drawing.
    pub fn take_output(&self) {
        self.output_pending.swap(false, Ordering::AcqRel);
    }

    pub fn is_modal(&self) -> bool {
        matches!(self.placement, Placement::Overlay | Placement::Popup)
    }

    /// The emulator, for drawing its screen.
    pub fn lock_parser(&self) -> std::sync::MutexGuard<'_, vt100::Parser> {
        self.parser.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The emulated screen as plain text (for tests and the API).
    pub fn screen_text(&self) -> String {
        self.parser
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .screen()
            .contents()
    }

    pub fn send_key(&mut self, key: KeyCombo) {
        let app_cursor = self
            .parser
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .screen()
            .application_cursor();
        let bytes = encode_key(key, app_cursor);
        if !bytes.is_empty() {
            self.send_bytes(&bytes);
        }
    }

    /// Sends `event` to the program, encoded as it asked for, if it asked
    /// for mouse reports (an editor with its mouse on). Returns whether it
    /// was sent; when not, the front end treats the mouse as its own.
    pub fn send_mouse(&mut self, event: PtyMouse) -> bool {
        let (mode, encoding) = {
            let parser = self.parser.lock().unwrap_or_else(|e| e.into_inner());
            let screen = parser.screen();
            (screen.mouse_protocol_mode(), screen.mouse_protocol_encoding())
        };
        match encode_mouse(event, mode, encoding) {
            Some(bytes) => {
                self.send_bytes(&bytes);
                true
            }
            None => false,
        }
    }

    /// Whether the program asked for mouse reports.
    pub fn wants_mouse(&self) -> bool {
        let parser = self.parser.lock().unwrap_or_else(|e| e.into_inner());
        parser.screen().mouse_protocol_mode() != vt100::MouseProtocolMode::None
    }

    pub fn send_bytes(&mut self, bytes: &[u8]) {
        let mut w = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let _ = w.write_all(bytes);
        let _ = w.flush();
    }

    /// Records how the process ended.
    pub fn mark_exited(&mut self, status: String) {
        self.exited = Some(status);
    }

    /// The process's exit code, once it has ended with one. None while it
    /// runs, and for a process ended by a signal.
    pub fn exit_code(&self) -> Option<i32> {
        *self.exit_code.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn kill(&mut self) {
        if self.exited.is_none() {
            let _ = self.killer.kill();
        }
    }

    /// The pseudo-terminal's size: rows, then columns.
    pub fn size(&self) -> (u16, u16) {
        self.size
    }

    /// Resizes the pseudo-terminal and its screen to `rows` by `cols`.
    pub fn resize(&mut self, rows: u16, cols: u16) {
        if (rows, cols) == self.size || rows == 0 || cols == 0 {
            return;
        }
        self.size = (rows, cols);
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
        self.parser
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .screen_mut()
            .set_size(rows, cols);
    }
}

impl Drop for PtyPane {
    fn drop(&mut self) {
        self.kill();
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// A mouse button, as a terminal reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtyButton {
    Left,
    Middle,
    Right,
    WheelUp,
    WheelDown,
}

/// What the button did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PtyMouseAction {
    Press,
    Release,
    /// Moved with the button held.
    Drag,
}

/// A mouse event over a pseudo-terminal's screen, at a cell counted from
/// 0 at the top left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtyMouse {
    pub button: PtyButton,
    pub action: PtyMouseAction,
    pub col: u16,
    pub row: u16,
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
}

/// The bytes a terminal sends for `event` in `mode` and `encoding`, or
/// `None` when the mode doesn't report it (or none is on).
pub fn encode_mouse(
    event: PtyMouse,
    mode: vt100::MouseProtocolMode,
    encoding: vt100::MouseProtocolEncoding,
) -> Option<Vec<u8>> {
    use vt100::{MouseProtocolEncoding as Enc, MouseProtocolMode as Mode};
    let wheel = matches!(event.button, PtyButton::WheelUp | PtyButton::WheelDown);
    let reported = match (mode, event.action) {
        (Mode::None, _) => false,
        (_, PtyMouseAction::Press) => true,
        // The wheel only presses.
        (_, PtyMouseAction::Release) if wheel => false,
        (Mode::Press, PtyMouseAction::Release) => false,
        (_, PtyMouseAction::Release) => true,
        (Mode::ButtonMotion | Mode::AnyMotion, PtyMouseAction::Drag) => !wheel,
        (_, PtyMouseAction::Drag) => false,
    };
    if !reported {
        return None;
    }
    let mut code: u32 = match event.button {
        PtyButton::Left => 0,
        PtyButton::Middle => 1,
        PtyButton::Right => 2,
        PtyButton::WheelUp => 64,
        PtyButton::WheelDown => 65,
    };
    if event.shift {
        code += 4;
    }
    if event.alt {
        code += 8;
    }
    if event.ctrl {
        code += 16;
    }
    if event.action == PtyMouseAction::Drag {
        code += 32;
    }
    let (x, y) = (u32::from(event.col) + 1, u32::from(event.row) + 1);
    let release = event.action == PtyMouseAction::Release;
    match encoding {
        Enc::Sgr => {
            let end = if release { 'm' } else { 'M' };
            Some(format!("\x1b[<{code};{x};{y}{end}").into_bytes())
        }
        Enc::Default | Enc::Utf8 => {
            // The old encodings can't say which button came up.
            if release {
                code = (code & !0b11) | 3;
            }
            let mut out = b"\x1b[M".to_vec();
            for n in [code, x, y] {
                let v = n + 32;
                if encoding == Enc::Default {
                    // One byte each: past column 223 it can't be said.
                    out.push(u8::try_from(v).ok()?);
                } else {
                    let mut buf = [0; 4];
                    out.extend_from_slice(char::from_u32(v)?.encode_utf8(&mut buf).as_bytes());
                }
            }
            Some(out)
        }
    }
}

/// The bytes a terminal sends for a key press.
pub fn encode_key(key: KeyCombo, application_cursor: bool) -> Vec<u8> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let arrow = |c: u8| {
        if application_cursor {
            vec![0x1b, b'O', c]
        } else {
            vec![0x1b, b'[', c]
        }
    };
    let mut out = match key.code {
        KeyCode::Char(c) if ctrl => {
            let lower = c.to_ascii_lowercase();
            match lower {
                'a'..='z' => vec![lower as u8 - b'a' + 1],
                ' ' | '@' | '2' => vec![0],
                '[' | '3' => vec![0x1b],
                '\\' | '4' => vec![0x1c],
                ']' | '5' => vec![0x1d],
                '^' | '6' => vec![0x1e],
                '_' | '7' | '/' => vec![0x1f],
                _ => c.to_string().into_bytes(),
            }
        }
        KeyCode::Char(c) => c.to_string().into_bytes(),
        KeyCode::Enter => vec![b'\r'],
        KeyCode::Tab => vec![b'\t'],
        KeyCode::BackTab => b"\x1b[Z".to_vec(),
        KeyCode::Backspace => vec![0x7f],
        KeyCode::Esc => vec![0x1b],
        KeyCode::Up => arrow(b'A'),
        KeyCode::Down => arrow(b'B'),
        KeyCode::Right => arrow(b'C'),
        KeyCode::Left => arrow(b'D'),
        KeyCode::Home => b"\x1b[H".to_vec(),
        KeyCode::End => b"\x1b[F".to_vec(),
        KeyCode::PageUp => b"\x1b[5~".to_vec(),
        KeyCode::PageDown => b"\x1b[6~".to_vec(),
        KeyCode::Insert => b"\x1b[2~".to_vec(),
        KeyCode::Delete => b"\x1b[3~".to_vec(),
        KeyCode::F(n @ 1..=4) => vec![0x1b, b'O', b'P' + (n - 1)],
        KeyCode::F(n) => {
            let code = match n {
                5 => 15,
                6 => 17,
                7 => 18,
                8 => 19,
                9 => 20,
                10 => 21,
                11 => 23,
                12 => 24,
                _ => return Vec::new(),
            };
            format!("\x1b[{code}~").into_bytes()
        }
        _ => Vec::new(),
    };
    if alt && !out.is_empty() {
        out.insert(0, 0x1b);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mouse(button: PtyButton, action: PtyMouseAction, col: u16, row: u16) -> PtyMouse {
        PtyMouse {
            button,
            action,
            col,
            row,
            shift: false,
            alt: false,
            ctrl: false,
        }
    }

    #[test]
    fn mouse_reports_follow_the_mode_and_encoding() {
        use vt100::{MouseProtocolEncoding as Enc, MouseProtocolMode as Mode};
        let press = mouse(PtyButton::Left, PtyMouseAction::Press, 4, 2);
        let release = mouse(PtyButton::Left, PtyMouseAction::Release, 4, 2);
        let drag = mouse(PtyButton::Left, PtyMouseAction::Drag, 5, 2);
        let wheel = mouse(PtyButton::WheelDown, PtyMouseAction::Press, 0, 0);
        let sgr = |e, m| encode_mouse(e, m, Enc::Sgr).map(|b| String::from_utf8(b).unwrap());

        assert_eq!(sgr(press, Mode::None), None, "off: the front end keeps it");
        assert_eq!(sgr(press, Mode::PressRelease).as_deref(), Some("\x1b[<0;5;3M"));
        assert_eq!(sgr(release, Mode::PressRelease).as_deref(), Some("\x1b[<0;5;3m"));
        assert_eq!(sgr(release, Mode::Press), None);
        assert_eq!(sgr(drag, Mode::PressRelease), None);
        assert_eq!(sgr(drag, Mode::ButtonMotion).as_deref(), Some("\x1b[<32;6;3M"));
        assert_eq!(sgr(wheel, Mode::Press).as_deref(), Some("\x1b[<65;1;1M"));
        let ctrl = PtyMouse { ctrl: true, ..press };
        assert_eq!(sgr(ctrl, Mode::Press).as_deref(), Some("\x1b[<16;5;3M"));

        // The old encoding: 32 + each, and release as button 3.
        assert_eq!(
            encode_mouse(press, Mode::PressRelease, Enc::Default),
            Some(vec![0x1b, b'[', b'M', 32, 37, 35])
        );
        assert_eq!(
            encode_mouse(release, Mode::PressRelease, Enc::Default),
            Some(vec![0x1b, b'[', b'M', 35, 37, 35])
        );
        let far = mouse(PtyButton::Left, PtyMouseAction::Press, 300, 0);
        assert_eq!(encode_mouse(far, Mode::Press, Enc::Default), None, "too far for a byte");
        assert!(encode_mouse(far, Mode::Press, Enc::Utf8).is_some());
    }

    fn k(s: &str) -> KeyCombo {
        s.parse().unwrap()
    }

    #[test]
    fn encodes_keys() {
        assert_eq!(encode_key(k("a"), false), b"a");
        assert_eq!(encode_key(k("A"), false), b"A");
        assert_eq!(encode_key(KeyCombo::char('é'), false), "é".as_bytes());
        assert_eq!(encode_key(k("ctrl+c"), false), [3]);
        assert_eq!(encode_key(k("ctrl+\\"), false), [0x1c]);
        assert_eq!(encode_key(k("alt+x"), false), b"\x1bx");
        assert_eq!(encode_key(k("enter"), false), b"\r");
        assert_eq!(encode_key(k("backspace"), false), [0x7f]);
        assert_eq!(encode_key(k("up"), false), b"\x1b[A");
        assert_eq!(encode_key(k("up"), true), b"\x1bOA");
        assert_eq!(encode_key(k("shift+tab"), false), b"\x1b[Z");
        assert_eq!(encode_key(k("f1"), false), b"\x1bOP");
        assert_eq!(encode_key(k("f5"), false), b"\x1b[15~");
        assert_eq!(encode_key(k("pagedown"), false), b"\x1b[6~");
    }
}
