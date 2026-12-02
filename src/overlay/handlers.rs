//! Wayland event handlers for the overlay.

use smithay_client_toolkit::{
    compositor::CompositorHandler,
    delegate_compositor, delegate_keyboard, delegate_layer, delegate_output, delegate_pointer, delegate_registry,
    delegate_seat, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        Capability, SeatHandler, SeatState,
        keyboard::{KeyEvent, KeyboardHandler, Keysym, Modifiers, RawModifiers},
        pointer::{CursorIcon, PointerEvent, PointerEventKind, PointerHandler, ThemeSpec},
    },
    shell::wlr_layer::{LayerShellHandler, LayerSurface, LayerSurfaceConfigure},
    shm::{Shm, ShmHandler},
};
use wayland_client::{
    Connection, QueueHandle,
    protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface},
};

use super::editor::{Drag, Hit};
use super::{App, BTN_LEFT, BTN_RIGHT, CLICK_SLOP, Selection};
use crate::annotate::Tool;

impl PointerHandler for App {
    fn pointer_frame(&mut self, conn: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        for ev in events {
            let Some(idx) = self.surface_index(&ev.surface) else { continue };
            let (x, y) = ev.position;
            // During a drag the compositor keeps sending events to the surface where it
            // started, with coordinates beyond its edges: global coordinates handle that.
            let g = self.to_global(idx, x, y);
            if let PointerEventKind::Enter { .. } = ev.kind {
                self.cursor_icon = None; // the cursor image is per surface: set it again
            }
            if self.editor.is_some() {
                self.edit_pointer(&ev.kind, g);
                continue;
            }
            match ev.kind {
                PointerEventKind::Enter { .. } => self.cursor = Some(g),
                PointerEventKind::Leave { .. } => {
                    if self.drag.is_none() && self.cursor.and_then(|c| self.surface_at(c)) == Some(idx) {
                        self.cursor = None;
                    }
                }
                PointerEventKind::Motion { .. } => self.cursor = Some(g),
                PointerEventKind::Press { button: BTN_LEFT, .. } => {
                    self.cursor = Some(g);
                    self.drag = Some(g);
                }
                PointerEventKind::Release { button: BTN_LEFT, .. } => {
                    let Some(start) = self.drag else { continue };
                    self.cursor = Some(g);
                    if (g.0 - start.0).hypot(g.1 - start.1) < CLICK_SLOP {
                        self.drag = None;
                        self.finish_click(g);
                    } else {
                        let rect = self.selection_global();
                        self.drag = None;
                        if let Some(rect) = rect.filter(|r| r.w >= 1.0 && r.h >= 1.0) {
                            self.choose(rect);
                        }
                    }
                }
                // Right click: drop the current drag, or quit when there is none (as in ShareX).
                PointerEventKind::Press { button: BTN_RIGHT, .. } => {
                    if self.drag.take().is_none() {
                        self.result = Some(Selection::Cancelled);
                    }
                }
                _ => {}
            }
        }
        self.update_cursor_icon(conn);
        self.redraw_all();
    }
}

impl App {
    /// Pointer input in edit mode (global coordinates).
    fn edit_pointer(&mut self, kind: &PointerEventKind, g: (f64, f64)) {
        let outputs = self.output_rects();
        let accent = self.theme.accent;
        let radius = (self.theme.handle_size as f64).max(6.0) + 3.0;
        let Some(e) = self.editor.as_mut() else { return };
        let tb = e.toolbar(&outputs);
        match kind {
            PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                self.cursor = Some(g);
                match e.drag {
                    Some(Drag::Toolbar { grab }) => e.move_toolbar(grab, g),
                    Some(Drag::Resize { handle, orig }) => e.resize(handle, orig, g),
                    Some(Drag::Move { grab, orig }) => e.move_sel(grab, orig, g),
                    Some(Drag::Draw) => e.draw_to(g),
                    None => e.hover = e.hit(&tb, g),
                }
            }
            PointerEventKind::Leave { .. } => e.hover = None,
            PointerEventKind::Press { button: BTN_LEFT, .. } => {
                if let Some(hit) = e.hit(&tb, g) {
                    match hit {
                        Hit::Grip => e.start_toolbar_drag(&tb, g),
                        Hit::Tool(t) => {
                            e.commit_text();
                            e.tool = if e.tool == Some(t) { None } else { Some(t) };
                        }
                        Hit::Swatch(i) => {
                            e.swatch = i;
                            let c = e.color(accent);
                            if let Some(t) = &mut e.typing {
                                t.color = c;
                            }
                        }
                        Hit::Undo => e.undo(),
                        Hit::Redo => e.redo(),
                        Hit::Copy => self.finish_edit(true),
                        Hit::Done => self.finish_edit(false),
                        Hit::Close => self.result = Some(Selection::Cancelled),
                    }
                } else if let Some(handle) = e.handle_at(g, radius) {
                    e.commit_text();
                    e.drag = Some(Drag::Resize { handle, orig: e.sel });
                } else if e.tool.is_some() {
                    e.begin(g, accent);
                } else if e.sel.contains(g) {
                    e.drag = Some(Drag::Move { grab: g, orig: e.sel });
                }
            }
            PointerEventKind::Release { button: BTN_LEFT, .. } => {
                if let Some(Drag::Draw) = e.drag {
                    e.end_draw();
                }
                e.drag = None;
            }
            // Right click: cancel the shape being drawn, otherwise select again.
            PointerEventKind::Press { button: BTN_RIGHT, .. } => {
                if e.drawing.take().is_some() {
                    e.drag = None;
                } else {
                    self.editor = None;
                    self.drag = None;
                }
            }
            PointerEventKind::Axis { vertical, .. } => {
                let steps = if vertical.discrete != 0 { vertical.discrete as f64 } else { vertical.absolute.signum() };
                if steps != 0.0 {
                    e.adjust_size(-steps); // wheel up: bigger
                }
            }
            _ => {}
        }
    }

    /// Cursor image for what a click would do.
    fn update_cursor_icon(&mut self, conn: &Connection) {
        let icon = match (&self.editor, self.cursor) {
            (Some(e), Some(g)) => {
                let radius = (self.theme.handle_size as f64).max(6.0) + 3.0;
                let handle_icon = |h: usize| {
                    [
                        CursorIcon::NwResize,
                        CursorIcon::NResize,
                        CursorIcon::NeResize,
                        CursorIcon::EResize,
                        CursorIcon::SeResize,
                        CursorIcon::SResize,
                        CursorIcon::SwResize,
                        CursorIcon::WResize,
                    ][h]
                };
                match e.drag {
                    Some(Drag::Toolbar { .. }) => CursorIcon::Grabbing,
                    Some(Drag::Resize { handle, .. }) => handle_icon(handle),
                    Some(Drag::Move { .. }) => CursorIcon::Move,
                    Some(Drag::Draw) => CursorIcon::Crosshair,
                    None => match e.hover {
                        Some(Hit::Grip) => CursorIcon::Grab,
                        Some(_) => CursorIcon::Pointer,
                        None => match e.handle_at(g, radius) {
                            Some(h) => handle_icon(h),
                            None => match e.tool {
                                Some(Tool::Text) => CursorIcon::Text,
                                Some(_) => CursorIcon::Crosshair,
                                None if e.sel.contains(g) => CursorIcon::Move,
                                None => CursorIcon::Default,
                            },
                        },
                    },
                }
            }
            _ => CursorIcon::Crosshair,
        };
        if self.cursor_icon != Some(icon) {
            if let Some(p) = &self.pointer {
                if p.set_cursor(conn, icon).is_ok() {
                    self.cursor_icon = Some(icon);
                }
            }
        }
    }

    /// Keyboard input in edit mode.
    fn edit_key(&mut self, ev: &KeyEvent, letter: Option<char>) {
        let ctrl = self.mods.ctrl;
        let shift = self.mods.shift;
        let Some(e) = self.editor.as_mut() else { return };
        if e.typing.is_some() {
            match ev.keysym {
                Keysym::Escape => e.typing = None,
                Keysym::Return | Keysym::KP_Enter => e.commit_text(),
                Keysym::BackSpace => e.backspace(),
                _ => {
                    if let Some(t) = ev.utf8.as_deref().filter(|t| !ctrl && !t.chars().any(char::is_control)) {
                        e.type_char(t);
                    }
                }
            }
            return;
        }
        match (ev.keysym, letter) {
            (Keysym::Escape, _) => self.result = Some(Selection::Cancelled),
            (Keysym::Return | Keysym::KP_Enter, _) => self.finish_edit(false),
            (_, Some('z')) if ctrl && shift => e.redo(),
            (_, Some('z')) if ctrl => e.undo(),
            (_, Some('y')) if ctrl => e.redo(),
            (_, Some('c')) if ctrl => self.finish_edit(true),
            (_, Some(l)) if !ctrl => {
                if let Some(t) = Tool::ALL.iter().copied().find(|t| t.key() == l) {
                    e.tool = if e.tool == Some(t) { None } else { Some(t) };
                }
            }
            _ => {}
        }
    }
}

impl KeyboardHandler for App {
    fn press_key(&mut self, conn: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, ev: KeyEvent) {
        let letter = latin_letter(&ev);
        if self.editor.is_some() {
            self.edit_key(&ev, letter);
            self.update_cursor_icon(conn);
            self.redraw_all();
            return;
        }
        let cursor_out = self.cursor.and_then(|c| self.surface_at(c)).unwrap_or(0);
        match (ev.keysym, letter) {
            (Keysym::Escape, _) => self.result = Some(Selection::Cancelled),
            (Keysym::Return | Keysym::KP_Enter, _) | (_, Some('f')) => {
                let rect = self.output_rect(cursor_out);
                self.choose(rect);
                self.update_cursor_icon(conn);
                self.redraw_all();
            }
            (_, Some('c')) => {
                if let Some((x, y)) = self.local_cursor(cursor_out) {
                    let shot = &self.shot.outputs[self.surfaces[cursor_out].shot];
                    let s = shot.scale();
                    if let Some(p) = shot.image.pixel((x * s).floor() as i64, (y * s).floor() as i64) {
                        let hex = crate::theme::Color::rgb(p[2], p[1], p[0]).hex();
                        self.result = Some(Selection::Color(hex));
                    }
                }
            }
            (_, Some('m')) => {
                self.magnifier = !self.magnifier;
                self.redraw_all();
            }
            _ => {}
        }
    }

    fn repeat_key(&mut self, conn: &Connection, qh: &QueueHandle<Self>, kb: &wl_keyboard::WlKeyboard, serial: u32, ev: KeyEvent) {
        // Held keys repeat only while typing text (Backspace, letters).
        if self.editor.as_ref().is_some_and(|e| e.typing.is_some()) {
            self.press_key(conn, qh, kb, serial, ev);
        }
    }

    fn update_modifiers(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, m: Modifiers, _: RawModifiers, _: u32) {
        self.mods = m;
    }

    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32, _: &[u32], _: &[Keysym]) {}
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {}
    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {}
}

/// The letter an overlay shortcut means, whatever the active layout. A Latin keysym is
/// used as is, so layouts like Dvorak follow the key labels. Otherwise (Russian and other
/// non-Latin layouts) the physical key is read in QWERTY positions, as niri does for its
/// own binds: the key labelled С/C copies a colour in both layouts.
fn latin_letter(ev: &KeyEvent) -> Option<char> {
    let sym = ev.keysym.raw();
    if let Some(c) = char::from_u32(sym).filter(|c| c.is_ascii_alphabetic()) {
        return Some(c.to_ascii_lowercase());
    }
    // evdev codes of the letter rows (linux/input-event-codes.h).
    const ROWS: [(u32, &str); 3] = [(16, "qwertyuiop"), (30, "asdfghjkl"), (44, "zxcvbnm")];
    ROWS.iter().find_map(|&(start, letters)| {
        let i = ev.raw_code.checked_sub(start)? as usize;
        letters.chars().nth(i)
    })
}

impl SeatHandler for App {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat
    }

    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, cap: Capability) {
        if cap == Capability::Keyboard && self.keyboard.is_none() {
            self.keyboard = self.seat.get_keyboard(qh, &seat, None).ok();
        }
        if cap == Capability::Pointer && self.pointer.is_none() {
            let cursor_surface = self.compositor.create_surface(qh);
            self.pointer = self
                .seat
                .get_pointer_with_theme(qh, &seat, self.shm.wl_shm(), cursor_surface, ThemeSpec::default())
                .ok();
        }
    }

    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, cap: Capability) {
        if cap == Capability::Keyboard {
            if let Some(k) = self.keyboard.take() {
                k.release();
            }
        }
        if cap == Capability::Pointer {
            self.pointer = None;
        }
    }

    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl LayerShellHandler for App {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.result = Some(Selection::Cancelled);
    }

    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, layer: &LayerSurface, cfg: LayerSurfaceConfigure, _: u32) {
        let Some(idx) = self.surfaces.iter().position(|s| &s.layer == layer) else { return };
        let s = &mut self.surfaces[idx];
        let (w, h) = cfg.new_size;
        if (w, h) != (s.width, s.height) {
            s.backdrop = None;
            s.bufs.clear();
            s.painted = None;
        }
        s.width = w;
        s.height = h;
        s.configured = true;
        s.frame_pending = false;
        s.dirty = true;
        self.draw(idx);
    }
}

impl CompositorHandler for App {
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        if let Some(idx) = self.surface_index(surface) {
            self.surfaces[idx].frame_pending = false;
            if self.surfaces[idx].dirty {
                self.draw(idx);
            }
        }
    }

    fn scale_factor_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: i32) {}
    fn transform_changed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: wl_output::Transform) {}
    fn surface_enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
    fn surface_leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: &wl_output::WlOutput) {}
}

impl OutputHandler for App {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for App {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for App {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState, SeatState];
}

delegate_compositor!(App);
delegate_output!(App);
delegate_shm!(App);
delegate_seat!(App);
delegate_keyboard!(App);
delegate_pointer!(App);
delegate_layer!(App);
delegate_registry!(App);

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(keysym: Keysym, raw_code: u32) -> KeyEvent {
        KeyEvent { time: 0, raw_code, keysym, utf8: None }
    }

    #[test]
    fn letters_do_not_depend_on_layout() {
        // KEY_C = 46, KEY_F = 33, KEY_M = 50.
        assert_eq!(latin_letter(&ev(Keysym::c, 46)), Some('c'));
        assert_eq!(latin_letter(&ev(Keysym::C, 46)), Some('c'));
        assert_eq!(latin_letter(&ev(Keysym::Cyrillic_es, 46)), Some('c'));
        assert_eq!(latin_letter(&ev(Keysym::Cyrillic_a, 33)), Some('f'));
        assert_eq!(latin_letter(&ev(Keysym::Cyrillic_softsign, 50)), Some('m'));
        // Dvorak: the physical C key types 'j', and that is what counts.
        assert_eq!(latin_letter(&ev(Keysym::j, 46)), Some('j'));
        assert_eq!(latin_letter(&ev(Keysym::Escape, 1)), None);
    }
}
