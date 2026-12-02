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

use super::{App, BTN_LEFT, BTN_RIGHT, CLICK_SLOP, Selection};

impl PointerHandler for App {
    fn pointer_frame(&mut self, conn: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        for ev in events {
            let Some(idx) = self.surface_index(&ev.surface) else { continue };
            let (x, y) = ev.position;
            // During a drag the compositor keeps sending events to the surface where it
            // started, with coordinates beyond its edges: global coordinates handle that.
            let g = self.to_global(idx, x, y);
            match ev.kind {
                PointerEventKind::Enter { .. } => {
                    if let Some(p) = &self.pointer {
                        let _ = p.set_cursor(conn, CursorIcon::Crosshair);
                    }
                    self.cursor = Some(g);
                }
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
                            self.result = Some(Selection::Area(rect));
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
        self.redraw_all();
    }
}

impl KeyboardHandler for App {
    fn press_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, ev: KeyEvent) {
        let cursor_out = self.cursor.and_then(|c| self.surface_at(c)).unwrap_or(0);
        let letter = latin_letter(&ev);
        match (ev.keysym, letter) {
            (Keysym::Escape, _) => self.result = Some(Selection::Cancelled),
            (Keysym::Return | Keysym::KP_Enter, _) | (_, Some('f')) => {
                self.result = Some(Selection::Area(self.output_rect(cursor_out)));
            }
            (_, Some('c')) => {
                if let Some((x, y)) = self.local_cursor(cursor_out) {
                    let idx = cursor_out;
                    let shot = &self.shot.outputs[self.surfaces[idx].shot];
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

    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32, _: &[u32], _: &[Keysym]) {}
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {}
    fn repeat_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {}
    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {}
    fn update_modifiers(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: Modifiers, _: RawModifiers, _: u32) {}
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
