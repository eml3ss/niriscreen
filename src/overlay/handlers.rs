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

use super::editor::{CURSOR_KEY, Drag, Hit, MOVE_KEY, Mode, RESIZE_KEY, SELECT_KEY};
use super::{App, BTN_LEFT, BTN_RIGHT, CLICK_SLOP, Selection};
use crate::annotate::Tool;
use crate::geometry::Rect;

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
            if !matches!(ev.kind, PointerEventKind::Leave { .. }) {
                self.screen_cursor = Some(g);
            }
            // Ctrl + drag moves the zoomed picture around.
            let on_zoomed = self.zoom.is_some_and(|(z, _)| self.output_rect(z).contains(g));
            match (&ev.kind, self.panning) {
                (PointerEventKind::Press { button: BTN_LEFT, .. }, None) if self.mods.ctrl && on_zoomed => {
                    self.panning = Some(g);
                    self.update_cursor_icon(conn);
                    continue;
                }
                (PointerEventKind::Motion { .. }, Some(from)) => {
                    self.panning = Some(g);
                    self.pan(from, g);
                    continue;
                }
                (PointerEventKind::Release { button: BTN_LEFT, .. }, Some(_)) => {
                    self.panning = None;
                    self.update_cursor_icon(conn);
                    continue;
                }
                _ => {}
            }
            // Ctrl + wheel zooms the picture at the pointer.
            if let PointerEventKind::Axis { vertical, .. } = &ev.kind
                && self.mods.ctrl
            {
                let steps = if vertical.discrete != 0 { vertical.discrete as f64 } else { vertical.absolute / 15.0 };
                if steps != 0.0 {
                    self.zoom_at(g, Some(ZOOM_STEP.powf(-steps))); // wheel up: closer
                    self.update_cursor_icon(conn);
                }
                continue;
            }
            // Where the pointer is in the picture (not the same as on screen when zoomed).
            let c = self.to_content(g);
            // The toolbar and drawing tools get the event first; otherwise it selects.
            if self.toolbar_pointer(&ev.kind, g, c) {
                continue;
            }
            match ev.kind {
                // Selecting, the wheel sizes the magnifier.
                PointerEventKind::Axis { vertical, .. } if !self.tool_mode() && self.theme.magnifier.enabled => {
                    self.scrolled += if vertical.discrete != 0 { vertical.discrete as f64 } else { vertical.absolute / 15.0 };
                    while self.scrolled.abs() >= 1.0 {
                        self.magnifier = super::render::magnifier_step(self.magnifier, self.magnifier_last, self.theme.magnifier.zoom, self.scrolled < 0.0);
                        self.magnifier_last = self.magnifier.unwrap_or(self.magnifier_last);
                        self.scrolled -= self.scrolled.signum();
                    }
                }
                PointerEventKind::Enter { .. } => self.cursor = Some(c),
                PointerEventKind::Leave { .. } => {
                    if self.drag.is_none() && self.cursor.and_then(|c| self.surface_at(c)) == Some(idx) {
                        self.cursor = None;
                        self.screen_cursor = None;
                    }
                }
                PointerEventKind::Motion { .. } => self.cursor = Some(c),
                PointerEventKind::Press { button: BTN_LEFT, .. } => {
                    self.cursor = Some(c);
                    self.drag = Some(c);
                }
                PointerEventKind::Release { button: BTN_LEFT, .. } => {
                    let Some(start) = self.drag else { continue };
                    self.cursor = Some(c);
                    if (c.0 - start.0).hypot(c.1 - start.1) < CLICK_SLOP {
                        self.drag = None;
                        self.finish_click(c);
                    } else {
                        let rect = self.selection_global();
                        self.drag = None;
                        if let Some(rect) = rect.filter(|r| r.w >= 1.0 && r.h >= 1.0) {
                            self.choose(rect);
                        }
                    }
                }
                // Right click: drop the current drag, or quit when there is none.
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
    /// Toolbar clicks and drags, and drawing with a tool. Returns true when the event was
    /// used here; false leaves it to region selection.
    fn toolbar_pointer(&mut self, kind: &PointerEventKind, g: (f64, f64), c: (f64, f64)) -> bool {
        let accent = self.theme.accent;
        let selecting = self.drag.is_some();
        let outputs: Vec<Rect> = (0..self.surfaces.len()).map(|i| self.output_rect(i)).collect();
        let Some(e) = self.editor.as_mut() else { return false };
        let tb = e.toolbar();
        match kind {
            PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                self.cursor = Some(c);
                match e.drag {
                    Some(Drag::Toolbar { grab }) => e.move_toolbar(grab, g, &outputs),
                    Some(Drag::Draw) => e.draw_to(c, self.mods.shift, self.mods.alt),
                    Some(Drag::Shape { .. }) => e.move_to(c),
                    Some(Drag::Resize { .. }) => e.resize_to(c, self.mods.shift),
                    // While dragging out a region the toolbar does not react.
                    None => {
                        e.hover = if selecting { None } else { e.hit(&tb, g) };
                        let shapes = matches!(e.mode, Mode::Move | Mode::Resize) && e.hover.is_none();
                        e.hover_shape = if shapes {
                            e.shape_at(c, &self.text)
                        } else if e.mode == Mode::Draw(Tool::Cut) && e.hover.is_none() {
                            e.cut_at(c) // a piece cut earlier can be grabbed again
                        } else {
                            None
                        };
                    }
                }
                false // selection still tracks the cursor
            }
            PointerEventKind::Leave { .. } => {
                e.hover = None;
                false
            }
            PointerEventKind::Press { button: BTN_LEFT, .. } => {
                if let Some(hit) = e.hit(&tb, g) {
                    match hit {
                        Hit::Grip => e.start_toolbar_drag(&tb, g),
                        Hit::Panel => {}
                        Hit::Select => e.pick(Mode::Select),
                        Hit::Move => e.pick(Mode::Move),
                        Hit::Resize => e.pick(Mode::Resize),
                        Hit::Tool(t) => e.pick(Mode::Draw(t)),
                        Hit::Swatch(i) => {
                            e.swatch = i;
                            let c = e.color(accent);
                            if let Some(t) = &mut e.typing {
                                t.color = c;
                            }
                        }
                        Hit::Cursor => {
                            self.toggle_cursor();
                            return true;
                        }
                        Hit::Undo => e.undo(),
                        Hit::Redo => e.redo(),
                        Hit::Close => self.result = Some(Selection::Cancelled),
                    }
                    true
                } else if e.mode == Mode::Move {
                    if let Some(idx) = e.shape_at(c, &self.text) {
                        e.begin_move(idx, c);
                    }
                    true
                } else if e.mode == Mode::Resize {
                    if let Some(idx) = e.shape_at(c, &self.text) {
                        e.begin_resize(idx, c, &self.text);
                    }
                    true
                } else if let Some(idx) = e.cut_at(c).filter(|_| e.mode == Mode::Draw(Tool::Cut)) {
                    e.begin_move(idx, c); // drag the cut piece
                    true
                } else if let Some(tool) = e.tool() {
                    e.begin(c, accent);
                    // The smart eraser fills with the colour under the click; a cut fills
                    // its hole with the colour where it starts.
                    if matches!(tool, Tool::Eraser | Tool::Cut) {
                        let picked = pixel_at(&self.shot, c);
                        match (picked, &mut e.drawing) {
                            (Some(c), Some(a)) => a.color = c,
                            _ => {
                                e.drawing = None;
                                e.drag = None;
                            }
                        }
                    }
                    true
                } else {
                    false
                }
            }
            PointerEventKind::Release { button: BTN_LEFT, .. } => match e.drag.take() {
                Some(Drag::Draw) => {
                    e.end_draw();
                    true
                }
                Some(Drag::Toolbar { .. }) => true,
                Some(d @ (Drag::Shape { .. } | Drag::Resize { .. })) => {
                    e.drag = Some(d);
                    e.end_move();
                    true
                }
                None => false,
            },
            // Right click while drawing drops the shape; otherwise it is selection's.
            PointerEventKind::Press { button: BTN_RIGHT, .. } => {
                if e.drawing.take().is_some() {
                    e.drag = None;
                    true
                } else {
                    false
                }
            }
            PointerEventKind::Axis { vertical, .. } if e.tool().is_some() => {
                let steps = if vertical.discrete != 0 { vertical.discrete as f64 } else { vertical.absolute.signum() };
                if steps != 0.0 {
                    e.adjust_size(-steps); // wheel up: bigger
                }
                true
            }
            _ => false,
        }
    }

    /// Cursor image for what a click would do.
    fn update_cursor_icon(&mut self, conn: &Connection) {
        let grab = self.mods.ctrl && self.zoom.is_some();
        let icon = match &self.editor {
            _ if self.panning.is_some() => CursorIcon::Grabbing,
            _ if grab => CursorIcon::Grab,
            Some(e) => match (e.drag, e.hover, e.mode) {
                (Some(Drag::Toolbar { .. } | Drag::Shape { .. }), _, _) => CursorIcon::Grabbing,
                (Some(Drag::Resize { anchor, corner, .. }), _, _) => resize_cursor(anchor, corner),
                (_, Some(Hit::Grip), _) => CursorIcon::Grab,
                (_, Some(Hit::Panel), _) => CursorIcon::Default,
                (_, Some(_), _) => CursorIcon::Pointer,
                (_, None, Mode::Move | Mode::Draw(Tool::Cut)) if e.hover_shape.is_some() => CursorIcon::Grab,
                (_, None, Mode::Move) => CursorIcon::Default,
                (_, None, Mode::Resize) => match (e.hover_shape.and_then(|i| e.annotations.get(i)), self.cursor) {
                    (Some(a), Some(p)) => {
                        let f = a.frame(&self.text);
                        let (cx, cy) = (f.x + f.w / 2.0, f.y + f.h / 2.0);
                        // The grabbed corner is the one nearest the pointer.
                        resize_cursor((cx, cy), (if p.0 < cx { cx - 1.0 } else { cx + 1.0 }, if p.1 < cy { cy - 1.0 } else { cy + 1.0 }))
                    }
                    _ => CursorIcon::Default,
                },
                (_, None, Mode::Draw(Tool::Text)) => CursorIcon::Text,
                _ => CursorIcon::Crosshair,
            },
            None => CursorIcon::Crosshair,
        };
        if self.cursor_icon != Some(icon) {
            if let Some(p) = &self.pointer {
                if p.set_cursor(conn, icon).is_ok() {
                    self.cursor_icon = Some(icon);
                }
            }
        }
    }

    /// Toolbar keys: text typing, undo/redo, tool letters. Returns true when used.
    fn toolbar_key(&mut self, ev: &KeyEvent, letter: Option<char>) -> bool {
        let ctrl = self.mods.ctrl;
        let shift = self.mods.shift;
        let Some(e) = self.editor.as_mut() else { return false };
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
            return true;
        }
        match letter {
            Some('z') if ctrl && shift => e.redo(),
            Some('z') if ctrl => e.undo(),
            Some('y') if ctrl => e.redo(),
            Some(SELECT_KEY) if !ctrl => e.pick(Mode::Select),
            Some(MOVE_KEY) if !ctrl => e.pick(Mode::Move),
            Some(RESIZE_KEY) if !ctrl => e.pick(Mode::Resize),
            Some(CURSOR_KEY) if !ctrl => self.toggle_cursor(),
            Some(l) if !ctrl => match Tool::ALL.iter().copied().find(|t| t.key() == l) {
                Some(t) => e.pick(Mode::Draw(t)),
                None => return false,
            },
            _ => return false,
        }
        true
    }
}

impl KeyboardHandler for App {
    fn press_key(&mut self, conn: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, ev: KeyEvent) {
        let letter = latin_letter(&ev);
        if self.stats.is_some() {
            eprintln!(
                "niriscreen: key {:?} raw {} letter {letter:?} ctrl {} shift {}",
                ev.keysym, ev.raw_code, self.mods.ctrl, self.mods.shift
            );
        }
        if self.mods.ctrl && self.zoom_key(&ev) {
            self.update_cursor_icon(conn);
            return;
        }
        if self.toolbar_key(&ev, letter) {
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
            }
            (_, Some('c')) => {
                if let Some(c) = self.cursor.and_then(|p| pixel_at(&self.shot, p)) {
                    self.result = Some(Selection::Color(c.hex()));
                }
            }
            (_, Some('m')) => {
                self.magnifier = if self.magnifier.is_some() { None } else { Some(self.magnifier_last) };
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

    fn update_modifiers(&mut self, conn: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, m: Modifiers, _: RawModifiers, _: u32) {
        let changed = m.shift != self.mods.shift || m.alt != self.mods.alt;
        let ctrl_changed = m.ctrl != self.mods.ctrl;
        self.mods = m;
        if ctrl_changed {
            self.start_gpu(); // a zoom is likely next
            self.update_cursor_icon(conn);
        }
        // Shift / Alt turn a stroke straight or snapped (and back), or a resize
        // proportional, without moving the pointer.
        if let (true, Some(c), Some(e)) = (changed, self.cursor, self.editor.as_mut()) {
            match e.drag {
                Some(Drag::Draw) => e.draw_to(c, m.shift, m.alt),
                Some(Drag::Resize { .. }) => e.resize_to(c, m.shift),
                _ => return,
            }
            self.redraw_all();
        }
    }

    fn enter(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32, _: &[u32], _: &[Keysym]) {}
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: &wl_surface::WlSurface, _: u32) {}
    fn release_key(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_keyboard::WlKeyboard, _: u32, _: KeyEvent) {}
}

/// Zoom factor of one wheel notch or Ctrl+= / Ctrl+-.
const ZOOM_STEP: f64 = 1.25;

impl App {
    /// Ctrl+= / Ctrl++ zoom in, Ctrl+- out, Ctrl+0 back to 1:1, at the pointer (or the
    /// middle of the focused output when the pointer is elsewhere). Matched by keysym or
    /// by physical key, so any layout works.
    fn zoom_key(&mut self, ev: &KeyEvent) -> bool {
        // evdev codes: 11 `0`, 12 `-`, 13 `=`, 74 keypad -, 78 keypad +, 82 keypad 0.
        let factor = match (ev.keysym, ev.raw_code) {
            (Keysym::equal | Keysym::plus | Keysym::KP_Add, _) | (_, 13 | 78) => Some(ZOOM_STEP),
            (Keysym::minus | Keysym::underscore | Keysym::KP_Subtract, _) | (_, 12 | 74) => Some(1.0 / ZOOM_STEP),
            (Keysym::_0 | Keysym::parenright | Keysym::KP_0 | Keysym::KP_Insert, _) | (_, 11 | 82) => None,
            _ => return false,
        };
        let at = self.screen_cursor.or_else(|| {
            let idx = self.zoom.map(|z| z.0).unwrap_or(0);
            let o = self.output_rect(idx);
            Some((o.x + o.w / 2.0, o.y + o.h / 2.0))
        });
        if let Some(at) = at {
            self.zoom_at(at, factor);
        }
        true
    }
}

/// Colour of the frozen screen at a global point.
fn pixel_at(shot: &crate::capture::Screenshot, p: (f64, f64)) -> Option<crate::theme::Color> {
    let o = shot.outputs.iter().find(|o| o.logical.contains(p))?;
    let s = o.scale();
    let px = o.image.pixel(((p.0 - o.logical.x) * s).floor() as i64, ((p.1 - o.logical.y) * s).floor() as i64)?;
    Some(crate::theme::Color::rgb(px[2], px[1], px[0]))
}

/// Diagonal resize cursor for dragging `corner` away from `anchor`.
fn resize_cursor(anchor: (f64, f64), corner: (f64, f64)) -> CursorIcon {
    if (corner.0 < anchor.0) == (corner.1 < anchor.1) { CursorIcon::NwseResize } else { CursorIcon::NeswResize }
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
        let mut resized = false;
        if (w, h) != (s.width, s.height) {
            s.backdrop = None;
            s.bufs.clear();
            s.painted = None;
            resized = s.canvas.is_some();
        }
        s.width = w;
        s.height = h;
        s.configured = true;
        s.frame_pending = false;
        s.dirty = true;
        if let (true, Some(gpu), Some(old)) = (resized, &self.gpu, s.canvas.take()) {
            gpu.release(old);
            s.shown = None;
            match gpu.canvas(smithay_client_toolkit::shell::WaylandSurface::wl_surface(&s.layer), w, h) {
                Ok(c) => s.canvas = Some(c),
                Err(e) => {
                    eprintln!("niriscreen: drawing on the graphics card: {e:#}");
                    self.result = Some(Selection::Cancelled);
                    return;
                }
            }
        }
        self.draw(idx);
    }
}

impl CompositorHandler for App {
    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, surface: &wl_surface::WlSurface, _: u32) {
        if let Some(idx) = self.surface_index(surface) {
            self.surfaces[idx].frame_pending = false;
            self.bench_frame(idx);
            if self.zoom_anim.as_ref().is_some_and(|a| a.idx == idx) {
                self.step_zoom();
            }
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
