//! The overlay's frames on the graphics card (EGL + OpenGL ES 3).
//!
//! The screenshot is uploaded once; a shader zooms, pans and dims it. The CPU only
//! paints what lies above the picture (drawings, toolbar, labels) into a transparent
//! layer, of which just the changed parts are uploaded. A zoom step then costs next to
//! nothing, where the shm path resamples the whole picture and has the compositor upload
//! all 8 MB of it for every frame.
//!
//! Starting EGL takes a while, so it happens on a thread, and only when Ctrl goes down
//! (every zoom starts with it) or a drawing tool is picked: plain screenshots never wait
//! for it or pay for it.
//! Without a usable driver the overlay stays on the shm path.

use anyhow::{Context as _, Result, anyhow, bail};
use glow::HasContext;
use khronos_egl as egl;
use tiny_skia::Pixmap;
use wayland_client::{Connection, Proxy, protocol::wl_surface::WlSurface};
use wayland_egl::WlEglSurface;

use super::render::{IRect, View};
use crate::capture::Image;
use crate::theme::Color;

const EGL_PLATFORM_WAYLAND: egl::Enum = 0x31D8;

const VERTEX: &str = "#version 300 es
void main() {
    // One triangle covering the screen.
    gl_Position = vec4(gl_VertexID == 1 ? 3.0 : -1.0, gl_VertexID == 2 ? 3.0 : -1.0, 0.0, 1.0);
}";

/// Matches `render::Backdrop::set_view` pixel for pixel (give or take one rounding step).
const FRAGMENT: &str = "#version 300 es
precision highp float;
precision highp int;
uniform sampler2D shot;
uniform sampler2D ui;
uniform vec2 size;    // surface
uniform vec2 offset;  // of the zoomed picture
uniform float scale;  // surface pixels per screenshot pixel
uniform bool crisp;   // whole pixels instead of a smooth resample
uniform vec4 reveal;  // x0, y0, x1, y1: not dimmed
uniform vec4 dim;
out vec4 color;
void main() {
    vec2 at = vec2(gl_FragCoord.x, size.y - gl_FragCoord.y);
    ivec2 last = textureSize(shot, 0) - 1;
    vec2 p = (at - offset) / scale;
    vec3 c;
    if (crisp) {
        c = texelFetch(shot, clamp(ivec2(floor(p)), ivec2(0), last), 0).bgr;
    } else {
        p = max(p - 0.5, 0.0);
        ivec2 a = min(ivec2(p), last);
        ivec2 b = min(a + 1, last);
        vec2 f = min(p - vec2(a), 1.0);
        c = mix(mix(texelFetch(shot, a, 0), texelFetch(shot, ivec2(b.x, a.y), 0), f.x),
                mix(texelFetch(shot, ivec2(a.x, b.y), 0), texelFetch(shot, b, 0), f.x), f.y).bgr;
    }
    bool bright = all(greaterThanEqual(at, reveal.xy)) && all(lessThan(at, reveal.zw));
    if (!bright) c = mix(c, dim.rgb, dim.a);
    vec4 over = texelFetch(ui, ivec2(at), 0).bgra;
    color = vec4(over.rgb + c * (1.0 - over.a), 1.0);
}";

pub(super) struct Gpu {
    egl: egl::DynamicInstance<egl::EGL1_5>,
    display: egl::Display,
    config: egl::Config,
    context: egl::Context,
    gl: glow::Context,
    program: glow::Program,
    vao: glow::VertexArray,
    /// The display belongs to this connection: it must not close first.
    _conn: Option<Connection>,
}

// SAFETY: built on one thread and handed over whole; `new` leaves the context current
// nowhere, so the receiving thread may take it.
unsafe impl Send for Gpu {}

/// Textures of one output, and its window once it has one.
pub(super) struct Canvas {
    window: Option<(WlEglSurface, egl::Surface)>,
    shot: glow::Texture,
    /// Which image `shot` holds (its pixels' address).
    shot_of: usize,
    shot_width: u32,
    ui: glow::Texture,
    /// The layer above the picture, as uploaded to `ui`.
    pub layer: Pixmap,
}

/// What the shader needs besides the textures.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Background {
    pub view: View,
    pub reveal: Option<IRect>,
    pub dim: Color,
}

impl Gpu {
    /// Slow (tens of milliseconds): meant for a thread.
    pub fn new(conn: &Connection) -> Result<Gpu> {
        // SAFETY: the display pointer stays valid: the connection is kept in `Gpu`.
        unsafe {
            let egl = egl::DynamicInstance::<egl::EGL1_5>::load_required().map_err(|e| anyhow!("no EGL 1.5: {e}"))?;
            let display = egl.get_platform_display(EGL_PLATFORM_WAYLAND, conn.backend().display_ptr().cast(), &[egl::ATTRIB_NONE])?;
            Gpu::on(egl, display, egl::WINDOW_BIT, Some(conn.clone()))
        }
    }

    unsafe fn on(egl: egl::DynamicInstance<egl::EGL1_5>, display: egl::Display, surfaces: egl::Int, conn: Option<Connection>) -> Result<Gpu> {
        unsafe {
            egl.initialize(display)?;
            egl.bind_api(egl::OPENGL_ES_API)?;
            let wanted = [
                egl::SURFACE_TYPE, surfaces, egl::RENDERABLE_TYPE, egl::OPENGL_ES3_BIT,
                egl::RED_SIZE, 8, egl::GREEN_SIZE, 8, egl::BLUE_SIZE, 8, egl::NONE,
            ];
            // 10-bit formats sort first; the screenshot has 8.
            let mut configs = Vec::with_capacity(64);
            egl.choose_config(display, &wanted, &mut configs)?;
            let eight = |c: &egl::Config| egl.get_config_attrib(display, *c, egl::RED_SIZE) == Ok(8);
            let config = configs.into_iter().find(eight).context("no 8-bit EGL config")?;
            let context = egl.create_context(display, config, None, &[egl::CONTEXT_MAJOR_VERSION, 3, egl::NONE])?;
            egl.make_current(display, None, None, Some(context))?;
            let gl = glow::Context::from_loader_function(|name| egl.get_proc_address(name).map_or(std::ptr::null(), |f| f as *const _));

            let program = gl.create_program().map_err(|e| anyhow!(e))?;
            for (kind, source) in [(glow::VERTEX_SHADER, VERTEX), (glow::FRAGMENT_SHADER, FRAGMENT)] {
                let shader = gl.create_shader(kind).map_err(|e| anyhow!(e))?;
                gl.shader_source(shader, source);
                gl.compile_shader(shader);
                if !gl.get_shader_compile_status(shader) {
                    bail!("shader: {}", gl.get_shader_info_log(shader));
                }
                gl.attach_shader(program, shader);
                gl.delete_shader(shader);
            }
            gl.link_program(program);
            if !gl.get_program_link_status(program) {
                bail!("shader program: {}", gl.get_program_info_log(program));
            }
            let vao = gl.create_vertex_array().map_err(|e| anyhow!(e))?;
            egl.make_current(display, None, None, None)?;
            Ok(Gpu { egl, display, config, context, gl, program, vao, _conn: conn })
        }
    }

    /// Takes over `surface` (`w`×`h`); from then on only [`Gpu::show`] may commit to it.
    pub fn canvas(&self, surface: &WlSurface, w: u32, h: u32) -> Result<Canvas> {
        let window = WlEglSurface::new(surface.id(), w as i32, h as i32)?;
        // SAFETY: `window` lives in the canvas as long as the EGL surface made from it.
        let target = unsafe { self.egl.create_window_surface(self.display, self.config, window.ptr() as egl::NativeWindowType, None)? };
        self.egl.make_current(self.display, Some(target), Some(target), Some(self.context))?;
        // Frame callbacks pace the overlay; the swap itself must not wait.
        self.egl.swap_interval(self.display, 0)?;
        self.textures(Some((window, target)), w, h)
    }

    fn textures(&self, window: Option<(WlEglSurface, egl::Surface)>, w: u32, h: u32) -> Result<Canvas> {
        let layer = Pixmap::new(w, h).context("empty surface")?;
        // SAFETY: plain GL calls with the context current.
        unsafe {
            let texture = || -> Result<glow::Texture> {
                let t = self.gl.create_texture().map_err(|e| anyhow!(e))?;
                self.gl.bind_texture(glow::TEXTURE_2D, Some(t));
                for p in [glow::TEXTURE_MIN_FILTER, glow::TEXTURE_MAG_FILTER] {
                    self.gl.tex_parameter_i32(glow::TEXTURE_2D, p, glow::NEAREST as i32);
                }
                Ok(t)
            };
            let shot = texture()?;
            let ui = texture()?;
            self.gl.tex_storage_2d(glow::TEXTURE_2D, 1, glow::RGBA8, w as i32, h as i32);
            Ok(Canvas { window, shot, shot_of: 0, shot_width: 0, ui, layer })
        }
    }

    /// Draws and commits a frame. `changed`: the parts of the canvas's layer repainted
    /// since the last one.
    pub fn show(&self, c: &mut Canvas, shot: &Image, bg: &Background, changed: &[IRect]) -> Result<()> {
        let target = c.window.as_ref().context("canvas without a window")?.1;
        self.egl.make_current(self.display, Some(target), Some(target), Some(self.context))?;
        self.render(c, shot, bg, changed);
        self.egl.swap_buffers(self.display, target)?;
        Ok(())
    }

    fn render(&self, c: &mut Canvas, shot: &Image, bg: &Background, changed: &[IRect]) {
        let gl = &self.gl;
        let (w, h) = (c.layer.width(), c.layer.height());
        // SAFETY: the context is current, and uploads read exactly the slices given
        // (row length and rectangles stay inside their images).
        unsafe {
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(glow::TEXTURE_2D, Some(c.shot));
            let of = shot.data.as_ptr() as usize;
            if c.shot_of != of {
                let px = glow::PixelUnpackData::Slice(Some(&shot.data));
                gl.tex_image_2d(glow::TEXTURE_2D, 0, glow::RGBA8 as i32, shot.width as i32, shot.height as i32, 0, glow::RGBA, glow::UNSIGNED_BYTE, px);
                c.shot_of = of;
                c.shot_width = shot.width;
            }
            gl.active_texture(glow::TEXTURE1);
            gl.bind_texture(glow::TEXTURE_2D, Some(c.ui));
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, w as i32);
            for r in changed.iter().map(|r| r.clip(w, h)).filter(|r| !r.is_empty()) {
                let from = (r.y as usize * w as usize + r.x as usize) * 4;
                let px = glow::PixelUnpackData::Slice(Some(&c.layer.data()[from..]));
                gl.tex_sub_image_2d(glow::TEXTURE_2D, 0, r.x, r.y, r.w, r.h, glow::RGBA, glow::UNSIGNED_BYTE, px);
            }
            gl.pixel_store_i32(glow::UNPACK_ROW_LENGTH, 0);

            gl.viewport(0, 0, w as i32, h as i32);
            gl.use_program(Some(self.program));
            gl.bind_vertex_array(Some(self.vao));
            let at = |name: &str| gl.get_uniform_location(self.program, name);
            gl.uniform_1_i32(at("shot").as_ref(), 0);
            gl.uniform_1_i32(at("ui").as_ref(), 1);
            gl.uniform_2_f32(at("size").as_ref(), w as f32, h as f32);
            let v = bg.view;
            gl.uniform_2_f32(at("offset").as_ref(), v.tx as f32, v.ty as f32);
            gl.uniform_1_f32(at("scale").as_ref(), (v.z * w as f64 / c.shot_width.max(1) as f64) as f32);
            let same = v.is_identity() && c.shot_width == w;
            gl.uniform_1_i32(at("crisp").as_ref(), (v.z >= 2.0 || same) as i32);
            let r = bg.reveal.unwrap_or(IRect::new(0, 0, 0, 0));
            gl.uniform_4_f32(at("reveal").as_ref(), r.x as f32, r.y as f32, (r.x + r.w) as f32, (r.y + r.h) as f32);
            let d = [bg.dim.r, bg.dim.g, bg.dim.b, bg.dim.a].map(|v| v as f32 / 255.0);
            gl.uniform_4_f32(at("dim").as_ref(), d[0], d[1], d[2], d[3]);
            gl.draw_arrays(glow::TRIANGLES, 0, 3);
        }
    }

    /// The frame `show` would put on screen, in the overlay's BGRA.
    pub fn picture(&self, layer: Pixmap, shot: &Image, bg: &Background) -> Result<Vec<u8>> {
        let (w, h) = (layer.width(), layer.height());
        self.egl.make_current(self.display, None, None, Some(self.context))?;
        let mut c = self.textures(None, w, h)?;
        c.layer = layer;
        let mut out = vec![0; (w * h * 4) as usize];
        // SAFETY: the context is current; `out` holds exactly the pixels read.
        unsafe {
            let gl = &self.gl;
            let rb = gl.create_renderbuffer().map_err(|e| anyhow!(e))?;
            let fb = gl.create_framebuffer().map_err(|e| anyhow!(e))?;
            gl.bind_renderbuffer(glow::RENDERBUFFER, Some(rb));
            gl.renderbuffer_storage(glow::RENDERBUFFER, glow::RGBA8, w as i32, h as i32);
            gl.bind_framebuffer(glow::FRAMEBUFFER, Some(fb));
            gl.framebuffer_renderbuffer(glow::FRAMEBUFFER, glow::COLOR_ATTACHMENT0, glow::RENDERBUFFER, Some(rb));
            self.render(&mut c, shot, bg, &[IRect::new(0, 0, w as i32, h as i32)]);
            gl.read_pixels(0, 0, w as i32, h as i32, glow::RGBA, glow::UNSIGNED_BYTE, glow::PixelPackData::Slice(Some(&mut out)));
            gl.bind_framebuffer(glow::FRAMEBUFFER, None);
            gl.delete_framebuffer(fb);
            gl.delete_renderbuffer(rb);
            gl.delete_texture(c.shot);
            gl.delete_texture(c.ui);
            let e = gl.get_error();
            if e != glow::NO_ERROR {
                bail!("GL error {e:#x}");
            }
        }
        // Bottom row first, RGBA → top row first, BGRA.
        let stride = w as usize * 4;
        let mut flipped: Vec<u8> = out.chunks_exact(stride).rev().flatten().copied().collect();
        flipped.chunks_exact_mut(4).for_each(|p| p.swap(0, 2));
        Ok(flipped)
    }

    /// Draws a tiny frame and looks at it.
    pub fn works(&self) -> bool {
        let shot = Image { width: 2, height: 2, data: [10, 90, 200, 255].repeat(4) };
        let bg = Background { view: View::IDENTITY, reveal: Some(IRect::new(0, 0, 2, 2)), dim: Color { r: 0, g: 0, b: 0, a: 255 } };
        Pixmap::new(2, 2).and_then(|layer| self.picture(layer, &shot, &bg).ok()).is_some_and(|p| p == shot.data)
    }

    /// Lets go of the window (before its `wl_surface` goes away).
    pub fn release(&self, c: Canvas) {
        let _ = self.egl.make_current(self.display, None, None, None);
        if let Some((window, target)) = c.window {
            let _ = self.egl.destroy_surface(self.display, target);
            drop(window);
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    impl Gpu {
        /// Off-screen, for comparing frames with the CPU path. None: no driver here.
        pub fn headless() -> Option<Gpu> {
            const SURFACELESS: egl::Enum = 0x31DD;
            const DEVICE: egl::Enum = 0x313F;
            unsafe {
                let egl = egl::DynamicInstance::<egl::EGL1_5>::load_required().ok()?;
                let query: extern "system" fn(i32, *mut *mut std::ffi::c_void, *mut i32) -> u32 =
                    std::mem::transmute(egl.get_proc_address("eglQueryDevicesEXT")?);
                let (mut dev, mut n) = (std::ptr::null_mut(), 0);
                query(1, &mut dev, &mut n);
                let display = egl
                    .get_platform_display(DEVICE, dev, &[egl::ATTRIB_NONE])
                    .or_else(|_| egl.get_platform_display(SURFACELESS, std::ptr::null_mut(), &[egl::ATTRIB_NONE]))
                    .ok()?;
                Gpu::on(egl, display, egl::PBUFFER_BIT, None).map_err(|e| eprintln!("{e:#}")).ok()
            }
        }
    }
}
