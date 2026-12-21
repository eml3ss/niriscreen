//! `NIRISCREEN_BENCH=<seconds>`: the overlay zooms and pans on its own (leaving mouse and
//! keyboard to the desktop), prints how evenly the frames came, and closes. The frame
//! rate includes what tests cannot see: getting the picture to the compositor.
//! `NIRISCREEN_BENCH=<seconds>,draw` puts a big blur, a cut and some shapes in the way;
//! `,wheel` turns the wheel five notches and then resets the zoom, like a person would;
//! `,select`, `,blur` and `,cut` drag out a selection, a blur or a cut piece at 1:1.

use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use smithay_client_toolkit::reexports::calloop::{
    LoopHandle,
    timer::{TimeoutAction, Timer},
};

use crate::annotate::Annotation;

use super::{App, Selection, render::View};

pub(super) struct Bench {
    draw: bool,
    /// What to drag at 1:1 (`,select`, `,blur`, `,cut`).
    drag: Option<String>,
    /// Notches turned so far (`,wheel`; the reset is the last).
    wheel: Option<u32>,
    length: Duration,
    /// Set once the overlay is on screen and settled.
    start: Option<Instant>,
    opened: Instant,
    last: Option<Instant>,
    gaps: Vec<f64>,
}

impl Bench {
    pub(super) fn from_env() -> Option<Bench> {
        let var = std::env::var("NIRISCREEN_BENCH").ok()?;
        let (secs, extra) = var.split_once(',').unwrap_or((&var, ""));
        let secs: f64 = secs.parse().ok()?;
        Some(Bench { draw: extra == "draw", drag: ["select", "blur", "cut"].contains(&extra).then(|| extra.to_string()), wheel: (extra == "wheel").then_some(0), length: Duration::from_secs_f64(secs), start: None, opened: Instant::now(), last: None, gaps: Vec::new() })
    }

    fn report(&mut self) {
        self.gaps.sort_by(f64::total_cmp);
        let n = self.gaps.len();
        if n == 0 {
            return eprintln!("niriscreen bench: no frames");
        }
        let sum: f64 = self.gaps.iter().sum();
        let at = |q: f64| self.gaps[((n - 1) as f64 * q) as usize];
        eprintln!(
            "niriscreen bench: {:.0} frames/s; between frames: median {:.2} ms, 99% {:.2} ms, worst {:.2} ms",
            n as f64 * 1000.0 / sum,
            at(0.5),
            at(0.99),
            at(1.0)
        );
    }
}

/// Moves the view every millisecond, like a fast mouse.
pub(super) fn start(handle: &LoopHandle<App>) -> Result<()> {
    handle
        .insert_source(Timer::immediate(), |_, _, app: &mut App| {
            app.bench_step();
            TimeoutAction::ToDuration(Duration::from_millis(1))
        })
        .map_err(|e| anyhow!("{e}"))?;
    Ok(())
}

impl App {
    fn bench_step(&mut self) {
        let Some(b) = &mut self.bench else { return };
        if b.start.is_none() && b.opened.elapsed() > Duration::from_millis(700) {
            b.start = Some(Instant::now());
            if let (true, Some(e)) = (b.draw, &mut self.editor) {
                use crate::annotate::Tool;
                let c = self.theme.accent;
                for (tool, a, b) in [
                    (Tool::Blur, (500.0, 300.0), (1100.0, 700.0)),
                    (Tool::Cut, (900.0, 500.0), (1200.0, 700.0)),
                    (Tool::Arrow, (400.0, 250.0), (1300.0, 800.0)),
                    (Tool::Ruler, (450.0, 750.0), (1250.0, 350.0)),
                ] {
                    let mut x = Annotation::start(tool, a, c, tool.default_size());
                    x.drag_to(b);
                    e.annotations.push(x);
                }
            }
        }
        let Some(start) = b.start else { return };
        let t = start.elapsed();
        if t >= b.length {
            b.report();
            if b.wheel.is_some() {
                eprintln!("niriscreen bench: zoom at the end: {:?}, still moving: {}", self.zoom, self.zoom_anim.is_some());
            }
            self.result = Some(Selection::Cancelled);
            return;
        }
        if let Some(done) = &mut b.wheel {
            let due = (t.as_secs_f64() / b.length.as_secs_f64() * 12.0) as u32;
            if *done < due.min(6) {
                *done += 1;
                let factor = (*done < 6).then_some(1.25);
                if factor.is_none() {
                    eprintln!("niriscreen bench: zoom after the notches: {:?}", self.zoom);
                }
                let o = self.output_rect(0);
                self.zoom_at((o.x + 600.0, o.y + 400.0), factor);
            }
            return;
        }
        if let Some(what) = b.drag.clone() {
            let o = self.output_rect(0);
            let s = t.as_secs_f64() * 4.0;
            let p = (o.x + o.w * (0.62 + 0.3 * s.cos()), o.y + o.h * (0.62 + 0.3 * s.sin()));
            let from = (o.x + o.w * 0.1, o.y + o.h * 0.15);
            self.screen_cursor = Some(p);
            self.cursor = Some(p);
            match (what.as_str(), &mut self.editor) {
                ("select", _) => self.drag = Some(from),
                (_, Some(e)) => {
                    use crate::annotate::{Shape, Tool};
                    let tool = if what == "blur" { Tool::Blur } else { Tool::Cut };
                    let mut a = Annotation::start(tool, from, self.theme.accent, tool.default_size());
                    if let Shape::Cut { b, d, .. } = &mut a.shape {
                        (*b, *d) = ((from.0 + 800.0, from.1 + 500.0), (p.0 - from.0 - 400.0, p.1 - from.1 - 250.0));
                    } else {
                        a.drag_to(p);
                    }
                    e.mode = super::Mode::Draw(tool);
                    e.annotations = vec![a];
                }
                _ => {}
            }
            self.redraw_all();
            return;
        }
        // Zooms 1.2×–5× while circling, so both filters and all offsets come up.
        let s = t.as_secs_f64() * 3.0;
        let o = self.output_rect(0);
        let z = 3.1 - 1.9 * (s * 0.7).cos();
        let at = |size: f64, k: f64| (size - size * z) * (0.5 + 0.45 * k);
        self.set_zoom(Some((0, View { z, tx: at(o.w, s.cos()), ty: at(o.h, s.sin()) })));
    }

    /// A frame of output `idx` reached the screen.
    pub(super) fn bench_frame(&mut self, idx: usize) {
        if let (Some(b), 0) = (&mut self.bench, idx) {
            let now = Instant::now();
            if b.last.is_none() {
                // Wall clock, to compare with when the command was started.
                let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
                eprintln!("niriscreen bench: on screen at {:.4}", at.as_secs_f64());
            }
            if let (Some(_), Some(last)) = (b.start, b.last.replace(now)) {
                if last > b.start.unwrap_or(now) {
                    b.gaps.push((now - last).as_secs_f64() * 1000.0);
                }
            }
        }
    }
}
