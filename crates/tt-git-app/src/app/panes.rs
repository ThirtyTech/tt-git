//! Plugin panes in the layout: overlays and popups float over everything
//! and take all keys; split panes replace the details pane.

use serde_json::{Value, json};
use tt_git_plugin::manifest::{Dimension, Placement};

use super::{App, Zoom};
use crate::keymap::KeyCombo;
use crate::panes::PaneId;
use crate::pty_pane::{self, PtyPane};

/// Optional overrides when opening a pane (from the API/CLI).
#[derive(Debug, Clone, Default)]
pub struct PaneRequest {
    pub placement: Option<Placement>,
    pub width: Option<Dimension>,
    pub height: Option<Dimension>,
    pub env: Vec<(String, String)>,
    pub focus: bool,
}

impl App {
    /// Starts a plugin's `[[panes]]` entry point. Returns the pane id.
    pub fn open_pane(
        &mut self,
        plugin_id: &str,
        entrypoint: &str,
        req: PaneRequest,
    ) -> Result<pty_pane::PaneId, String> {
        let context = self.invocation_context("pane");
        let state = self.plugins.as_ref().ok_or("plugins are not enabled")?;
        let (mut spec, command) = state
            .host
            .pane(plugin_id, entrypoint, context)
            .map_err(|e| e.to_string())?;
        if let Some(w) = req.width {
            spec.width = Some(w);
        }
        if let Some(h) = req.height {
            spec.height = Some(h);
        }
        let placement = req.placement.unwrap_or(spec.placement);
        if placement == Placement::Popup && self.panes.iter().any(|p| p.placement == Placement::Popup) {
            return Err("ui_busy: another popup is open".into());
        }
        let host_env = state.host.runner().host();
        // Sizes the PTY from the main or details rect, in cells of `cell_size`.
        let (main, details) = self.layout_rects;
        let target = match placement {
            Placement::Split => details,
            _ => main,
        };
        let (rows, cols) = crate::view::terminal::pty_size(target, self.cell_size);
        let id = self.next_pane_id;
        self.next_pane_id += 1;
        let pane = PtyPane::spawn(
            id,
            &spec,
            Some(placement),
            &command,
            &host_env,
            &req.env,
            rows,
            cols,
            self.ctx.clone(),
        )?;
        if pane.placement == Placement::Split {
            // One split at a time: it takes the details pane's place.
            self.unzoom_split_pane();
            self.panes.retain(|p| p.placement != Placement::Split);
            self.details_open = true;
            if req.focus {
                self.focus = PaneId::Details;
            }
        }
        self.panes.push(pane);
        Ok(id)
    }

    pub fn close_pane(&mut self, id: pty_pane::PaneId) -> bool {
        self.editor_pane_closing(id);
        if self.panes.iter().any(|p| p.id == id && p.placement == Placement::Split) {
            self.unzoom_split_pane();
        }
        let before = self.panes.len();
        self.panes.retain(|p| p.id != id);
        // A split pane may have been covering details.
        self.flush_details();
        before != self.panes.len()
    }

    /// How big a character cell is in the units of the areas
    /// [`set_layout`](App::set_layout) gets: 1×1 (the default) for terminal
    /// cells, the font's cell in pixels for the GUI. New panes' PTYs are
    /// sized with it.
    pub fn set_cell_size(&mut self, width: u16, height: u16) {
        self.cell_size = (width.max(1), height.max(1));
    }

    pub fn plugin_panes(&self) -> &[PtyPane] {
        &self.panes
    }

    pub fn plugin_panes_mut(&mut self) -> &mut [PtyPane] {
        &mut self.panes
    }

    /// Screen text of a pane (tests, `plugin.pane.screen`).
    pub fn pane_screen(&self, id: pty_pane::PaneId) -> Option<String> {
        self.panes.iter().find(|p| p.id == id).map(PtyPane::screen_text)
    }

    fn top_modal_pane(&mut self) -> Option<&mut PtyPane> {
        self.panes.iter_mut().rev().find(|p| p.is_modal())
    }

    /// The plugin pane split in place of details, if there is one.
    pub fn split_pane(&mut self) -> Option<&mut PtyPane> {
        self.panes.iter_mut().find(|p| p.placement == Placement::Split)
    }

    /// A mouse event over pane `id`'s screen, for the program in it when it
    /// asked for mouse reports (an editor with its mouse on). Only the
    /// topmost floating pane takes it while one floats. A press on the
    /// split pane focuses it, as a click on details would. Returns whether
    /// the program took it; when not, the front end treats it as its own.
    pub fn pty_mouse(&mut self, id: pty_pane::PaneId, event: pty_pane::PtyMouse) -> bool {
        let top = self.panes.iter().rposition(PtyPane::is_modal);
        let Some(i) = self.panes.iter().position(|p| p.id == id) else {
            return false;
        };
        if top.is_some_and(|top| top != i) || self.modal.is_some() || self.error.is_some() || self.show_help {
            return false;
        }
        let split = self.panes[i].placement == Placement::Split;
        if !self.panes[i].send_mouse(event) {
            return false;
        }
        if split && event.action == pty_pane::PtyMouseAction::Press {
            self.focus = PaneId::Details;
        }
        self.dirty = true;
        true
    }

    pub fn has_split_pane(&self) -> bool {
        self.panes.iter().any(|p| p.placement == Placement::Split)
    }

    fn is_release_key(&self, key: KeyCombo) -> bool {
        self.release_keys.contains(&key)
    }

    /// Makes the focused split or popup pane fill the area above the help
    /// bar, or puts it back. Returns false when neither has the keys: an
    /// overlay fills it already.
    fn toggle_pane_zoom(&mut self) -> bool {
        if let Some(pane) = self.top_modal_pane() {
            let popup = pane.placement == Placement::Popup;
            pane.zoomed ^= popup;
            return popup;
        }
        if self.focus != PaneId::Details || !self.has_split_pane() {
            return false;
        }
        if !self.unzoom_split_pane() {
            let before = match self.zoom {
                Zoom::Full(PaneId::Details) => {
                    self.set_zoom(Zoom::Off);
                    return true;
                }
                // Another pane fullscreen would hide this one again.
                Zoom::Full(_) => Zoom::Off,
                zoom => zoom,
            };
            self.set_zoom(Zoom::Full(PaneId::Details));
            self.zoom_before_pane = Some(before);
        }
        true
    }

    /// Goes back to the zoom from before a split pane's zoom key. Returns
    /// whether there was one.
    pub(super) fn unzoom_split_pane(&mut self) -> bool {
        let before = self.zoom_before_pane.take();
        if let Some(zoom) = before {
            self.set_zoom(zoom);
        }
        before.is_some()
    }

    /// Routes a key to a focused plugin pane. Returns whether it was taken.
    pub(super) fn pane_key(&mut self, key: KeyCombo) -> bool {
        if self.editor_pane_key(key) {
            return true;
        }
        if self.pane_zoom_keys.contains(&key) && self.toggle_pane_zoom() {
            return true;
        }
        let release = self.is_release_key(key);
        if let Some(pane) = self.top_modal_pane() {
            let id = pane.id;
            if release || pane.exited.is_some() {
                self.close_pane(id);
            } else {
                pane.send_key(key);
            }
            return true;
        }
        if self.focus == PaneId::Details && self.has_split_pane() {
            let pane = self.split_pane().expect("checked");
            let (id, exited) = (pane.id, pane.exited.is_some());
            if release {
                if exited {
                    self.close_pane(id);
                }
                self.unzoom_split_pane();
                self.focus = PaneId::Graph;
                self.settle_focus(PaneId::Details);
                self.refresh_details(false);
            } else if exited {
                // Any key dismisses a finished split pane.
                self.close_pane(id);
            } else {
                self.split_pane().expect("checked").send_key(key);
            }
            return true;
        }
        false
    }

    /// A pane produced output; the next frame shows it.
    pub(super) fn pane_output(&mut self, id: pty_pane::PaneId) {
        if let Some(pane) = self.panes.iter().find(|p| p.id == id) {
            pane.take_output();
        }
    }

    pub(super) fn pane_exited(&mut self, id: pty_pane::PaneId, status: String) {
        if self.editor_pane_exited(id) {
            return;
        }
        let agent = self.is_agent_pane(id);
        let Some(pane) = self.panes.iter_mut().find(|p| p.id == id) else {
            return;
        };
        pane.mark_exited(status);
        let why = pane.exited.clone().unwrap_or_default();
        let title = pane.title.clone();
        if pane.is_modal() {
            self.close_pane(id);
        }
        self.notice = Some(format!("{title}: {why}"));
        if agent {
            // It may have staged, committed or resolved files.
            self.update(crate::action::Action::Refresh);
        }
    }

    /// The key that leaves a plugin pane, displayed.
    pub fn release_hint(&self) -> String {
        self.release_keys.first().map(ToString::to_string).unwrap_or_default()
    }

    /// The key that zooms a plugin pane, displayed; empty when none is set.
    pub fn pane_zoom_hint(&self) -> String {
        self.pane_zoom_keys.first().map(ToString::to_string).unwrap_or_default()
    }

    /// `plugin.pane.*` and `popup.close` socket methods.
    pub(super) fn pane_api(&mut self, method: &str, params: &Value) -> Result<Value, (&'static str, String)> {
        let id_param = || {
            params
                .get("pane_id")
                .and_then(Value::as_u64)
                .ok_or(("invalid_params", "pane_id is required".to_string()))
        };
        match method {
            "plugin.pane.open" => {
                let plugin_id = params
                    .get("plugin_id")
                    .and_then(Value::as_str)
                    .ok_or(("invalid_params", "plugin_id is required".into()))?
                    .to_string();
                let entrypoint = params
                    .get("entrypoint")
                    .and_then(Value::as_str)
                    .ok_or(("invalid_params", "entrypoint is required".into()))?
                    .to_string();
                let placement = match params.get("placement") {
                    Some(v) if !v.is_null() => Some(
                        serde_json::from_value(v.clone()).map_err(|e| ("invalid_params", format!("placement: {e}")))?,
                    ),
                    _ => None,
                };
                let dim = |key: &str| -> Result<Option<Dimension>, (&'static str, String)> {
                    match params.get(key) {
                        Some(v) if !v.is_null() => serde_json::from_value(v.clone())
                            .map(Some)
                            .map_err(|e| ("invalid_params", format!("{key}: {e}"))),
                        _ => Ok(None),
                    }
                };
                let env = params
                    .get("env")
                    .and_then(Value::as_object)
                    .map(|m| {
                        m.iter()
                            .filter_map(|(k, v)| v.as_str().map(|v| (k.clone(), v.to_string())))
                            .collect()
                    })
                    .unwrap_or_default();
                let req = PaneRequest {
                    placement,
                    width: dim("width")?,
                    height: dim("height")?,
                    env,
                    focus: params.get("focus").and_then(Value::as_bool).unwrap_or(true),
                };
                let id = self.open_pane(&plugin_id, &entrypoint, req).map_err(|e| {
                    let code = if e.starts_with("ui_busy") {
                        "ui_busy"
                    } else {
                        "plugin_pane_failed"
                    };
                    (code, e)
                })?;
                Ok(json!({ "pane_id": id }))
            }
            "plugin.pane.focus" => {
                let id = id_param()?;
                let pane = self
                    .panes
                    .iter()
                    .find(|p| p.id == id)
                    .ok_or(("plugin_pane_not_found", format!("no pane {id}")))?;
                if pane.placement == Placement::Split {
                    self.focus = PaneId::Details;
                }
                Ok(json!({}))
            }
            "plugin.pane.close" => {
                let id = id_param()?;
                if self.close_pane(id) {
                    Ok(json!({}))
                } else {
                    Err(("plugin_pane_not_found", format!("no pane {id}")))
                }
            }
            "plugin.pane.screen" => {
                let id = id_param()?;
                let text = self
                    .pane_screen(id)
                    .ok_or(("plugin_pane_not_found", format!("no pane {id}")))?;
                Ok(json!({ "text": text }))
            }
            "plugin.pane.list" => Ok(Value::Array(
                self.panes
                    .iter()
                    .map(|p| {
                        json!({
                            "pane_id": p.id,
                            "plugin_id": p.plugin_id,
                            "entrypoint": p.entrypoint,
                            "placement": p.placement,
                            "exited": p.exited,
                        })
                    })
                    .collect(),
            )),
            _ => {
                // popup.close
                let popup = self
                    .panes
                    .iter()
                    .find(|p| p.placement == Placement::Popup)
                    .map(|p| p.id);
                match popup {
                    Some(id) => {
                        self.close_pane(id);
                        Ok(json!({ "closed": id }))
                    }
                    None => Ok(json!({ "closed": null })),
                }
            }
        }
    }
}
