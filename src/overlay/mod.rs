//! Region selection overlay: one layer-shell surface per output, drawn over the frozen
//! screenshot. The theme file is watched while it is open and repaints live.

mod handlers;
mod render;
mod text;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use smithay_client_toolkit::{
    compositor::CompositorState,
    output::OutputState,
    reexports::{
        calloop::{self, EventLoop},
        calloop_wayland_source::WaylandSource,
    },
    registry::RegistryState,
    seat::{
        SeatState,
        pointer::{PointerData, ThemedPointer},
    },
    shell::{
        WaylandSurface,
        wlr_layer::{Anchor, KeyboardInteractivity, Layer, LayerShell, LayerSurface},
    },
    shm::{
        Shm,
        slot::{Buffer, SlotPool},
    },
};
use tiny_skia::Pixmap;
use wayland_client::{
    Connection, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_keyboard, wl_shm, wl_surface},
};

use crate::capture::Screenshot;
use crate::geometry::Rect;
use crate::niri::ipc::Window;
use crate::theme::{Theme, watch};
use render::{Backdrop, Scene};
use text::Text;

#[derive(Debug)]
pub enum Selection {
    /// Output-local logical rectangle.
    Region { output: String, rect: Rect },
    /// Colour picked with `C`, as #rrggbb.
    Color(String),
    Cancelled,
}

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
/// Movement (logical px) below which a press-release is a click, not a drag.
const CLICK_SLOP: f64 = 4.0;

struct Surf {
    output: String,
    shot: usize,
    layer: LayerSurface,
    width: u32,
    height: u32,
    configured: bool,
    dirty: bool,
    frame_pending: bool,
    backdrop: Option<Backdrop>,
    frame: Option<Pixmap>,
    buffer: Option<Buffer>,
}

struct App {
    registry: RegistryState,
    seat: SeatState,
    outputs: OutputState,
    shm: Shm,
    compositor: CompositorState,
    pool: SlotPool,
    surfaces: Vec<Surf>,
    pointer: Option<ThemedPointer<PointerData>>,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    qh: QueueHandle<App>,

    shot: Arc<Screenshot>,
    windows: Vec<Window>,
    theme: Theme,
    theme_path: PathBuf,
    /// Files of the theme's `extends` chain currently watched, and the watcher itself.
    watched: Vec<PathBuf>,
    watcher: Option<notify::RecommendedWatcher>,
    reload_tx: Option<calloop::channel::Sender<()>>,
    text: Text,
    magnifier: bool,

    /// (surface index, x, y)
    cursor: Option<(usize, f64, f64)>,
    drag: Option<(usize, f64, f64)>,
    result: Option<Selection>,
}

pub fn select(shot: Arc<Screenshot>, windows: Vec<Window>, theme_path: &Path) -> Result<Selection> {
    let theme = Theme::load(theme_path).unwrap_or_else(|e| {
        eprintln!("niriscreen: {e:#}; using the default theme");
        Theme::default()
    });
    let text = Text::load(&theme.font.family)?;

    let conn = Connection::connect_to_env().context("connecting to Wayland")?;
    let (globals, mut queue) = registry_queue_init::<App>(&conn)?;
    let qh = queue.handle();
    let compositor = CompositorState::bind(&globals, &qh).context("no wl_compositor")?;
    let layer_shell = LayerShell::bind(&globals, &qh).context("compositor has no wlr-layer-shell")?;
    let shm = Shm::bind(&globals, &qh).context("no wl_shm")?;
    let pool = SlotPool::new(1920 * 1080 * 4, &shm)?;

    let mut app = App {
        registry: RegistryState::new(&globals),
        seat: SeatState::new(&globals, &qh),
        outputs: OutputState::new(&globals, &qh),
        shm,
        compositor,
        pool,
        surfaces: Vec::new(),
        pointer: None,
        keyboard: None,
        qh: qh.clone(),
        shot,
        windows,
        theme,
        theme_path: theme_path.to_path_buf(),
        watched: Vec::new(),
        watcher: None,
        reload_tx: None,
        text,
        magnifier: true,
        cursor: None,
        drag: None,
        result: None,
    };
    queue.roundtrip(&mut app)?;
    queue.roundtrip(&mut app)?;

    for output in app.outputs.outputs().collect::<Vec<_>>() {
        let Some(name) = app.outputs.info(&output).and_then(|i| i.name) else { continue };
        let Some(shot) = app.shot.outputs.iter().position(|o| o.name == name) else { continue };
        let surface = app.compositor.create_surface(&qh);
        let layer = layer_shell.create_layer_surface(&qh, surface, Layer::Overlay, Some("niriscreen"), Some(&output));
        layer.set_anchor(Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        layer.set_size(0, 0);
        layer.commit();
        app.surfaces.push(Surf {
            output: name,
            shot,
            layer,
            width: 0,
            height: 0,
            configured: false,
            dirty: true,
            frame_pending: false,
            backdrop: None,
            frame: None,
            buffer: None,
        });
    }
    if app.surfaces.is_empty() {
        return Err(anyhow!("no outputs to show the overlay on"));
    }

    let mut event_loop: EventLoop<App> = EventLoop::try_new()?;
    WaylandSource::new(conn.clone(), queue).insert(event_loop.handle()).map_err(|e| anyhow!("{e}"))?;

    // Live theme: watcher thread → channel → reload on the event loop.
    let (tx, rx) = calloop::channel::channel::<()>();
    event_loop
        .handle()
        .insert_source(rx, |ev, _, app: &mut App| {
            if let calloop::channel::Event::Msg(()) = ev {
                app.reload_theme();
            }
        })
        .map_err(|e| anyhow!("{e}"))?;
    app.reload_tx = Some(tx);
    app.rewatch();

    while app.result.is_none() {
        event_loop.dispatch(None, &mut app)?;
    }
    let result = app.result.take().unwrap();
    // Unmap right away so the overlay is gone before encoding/clipboard work starts.
    for s in &app.surfaces {
        s.layer.wl_surface().attach(None, 0, 0);
        s.layer.commit();
    }
    conn.flush()?;
    Ok(result)
}

impl App {
    /// (Re)starts watching every file of the theme chain; `extends` may have changed.
    fn rewatch(&mut self) {
        let files = Theme::files(&self.theme_path);
        if files == self.watched && self.watcher.is_some() {
            return;
        }
        let Some(tx) = self.reload_tx.clone() else { return };
        self.watcher = watch::watch_files(&files, move || {
            let _ = tx.send(());
        })
        .map_err(|e| eprintln!("niriscreen: theme will not live-reload: {e:#}"))
        .ok();
        self.watched = files;
    }

    fn reload_theme(&mut self) {
        self.rewatch();
        match Theme::load(&self.theme_path) {
            Ok(theme) => {
                if theme.font.family != self.text.family() {
                    match Text::load(&theme.font.family) {
                        Ok(t) => self.text = t,
                        Err(e) => eprintln!("niriscreen: {e:#}"),
                    }
                }
                self.theme = theme;
                for s in &mut self.surfaces {
                    s.backdrop = None; // dim layer depends on the theme
                }
                self.redraw_all();
            }
            // Mid-edit files are often briefly invalid: keep the current theme.
            Err(e) => eprintln!("niriscreen: theme not applied: {e:#}"),
        }
    }

    fn surface_index(&self, surface: &wl_surface::WlSurface) -> Option<usize> {
        self.surfaces.iter().position(|s| s.layer.wl_surface() == surface)
    }

    fn redraw_all(&mut self) {
        for i in 0..self.surfaces.len() {
            self.surfaces[i].dirty = true;
            self.draw(i);
        }
    }

    fn hover(&self, idx: usize) -> Option<&Window> {
        let (ci, x, y) = self.cursor?;
        if ci != idx || self.drag.is_some() {
            return None;
        }
        let out = &self.surfaces[idx].output;
        self.windows.iter().find(|w| &w.output == out && w.rect.contains((x, y)))
    }

    fn selection(&self, idx: usize) -> Option<Rect> {
        let (di, sx, sy) = self.drag?;
        let (ci, x, y) = self.cursor?;
        if di != idx {
            return None;
        }
        // Cursor on another output while dragging: clamp to this one.
        let s = &self.surfaces[idx];
        let (x, y) = if ci == idx { (x, y) } else { (x.clamp(0.0, s.width as f64), y.clamp(0.0, s.height as f64)) };
        Some(Rect::from_points((sx, sy), (x, y)))
    }

    fn draw(&mut self, idx: usize) {
        let s = &self.surfaces[idx];
        if !s.configured || s.width == 0 || s.height == 0 {
            return;
        }
        if s.frame_pending {
            self.surfaces[idx].dirty = true;
            return;
        }
        let (w, h) = (s.width, s.height);
        let shot = &self.shot.outputs[s.shot];

        if self.surfaces[idx].backdrop.is_none() {
            self.surfaces[idx].backdrop = Some(Backdrop::new(shot, w, h, &self.theme));
        }
        let mut frame = match self.surfaces[idx].frame.take() {
            Some(f) if f.width() == w && f.height() == h => f,
            _ => Pixmap::new(w, h).unwrap(),
        };

        let cursor = self.cursor.filter(|c| c.0 == idx).map(|c| (c.1, c.2));
        let scene = Scene {
            theme: &self.theme,
            text: &self.text,
            backdrop: self.surfaces[idx].backdrop.as_ref().unwrap(),
            shot,
            cursor,
            selection: self.selection(idx),
            hover: self.hover(idx),
            magnifier: self.magnifier,
        };
        render::draw(&scene, &mut frame);

        let stride = w as i32 * 4;
        let (buffer, canvas) = match self.pool.create_buffer(w as i32, h as i32, stride, wl_shm::Format::Argb8888) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("niriscreen: buffer: {e}");
                return;
            }
        };
        canvas.copy_from_slice(frame.data());

        let s = &mut self.surfaces[idx];
        let surface = s.layer.wl_surface();
        surface.damage_buffer(0, 0, w as i32, h as i32);
        surface.frame(&self.qh, surface.clone());
        buffer.attach_to(surface).ok();
        s.layer.commit();
        s.buffer = Some(buffer);
        s.frame = Some(frame);
        s.frame_pending = true;
        s.dirty = false;
    }

    fn finish_click(&mut self, idx: usize, x: f64, y: f64) {
        let out = self.surfaces[idx].output.clone();
        let rect = match self.windows.iter().find(|w| w.output == out && w.rect.contains((x, y))) {
            Some(w) => w.rect,
            None => self.full(idx),
        };
        self.result = Some(Selection::Region { output: out, rect });
    }

    fn full(&self, idx: usize) -> Rect {
        let s = &self.surfaces[idx];
        Rect::new(0.0, 0.0, s.width as f64, s.height as f64)
    }
}
