# Notes for coding agents

## Performance is part of the feature, not a follow-up

The overlay runs on monitors up to 280 Hz: a frame has about 3.5 ms, and every
interaction (dragging a selection, drawing, zooming, panning) must stay inside it.
A feature that works but lags is not done. Design for speed in the first version
instead of shipping something slow and optimising it after a complaint.

Before writing a feature that runs per frame or per pointer event:

- **Work out the per-frame cost first.** Ask what runs on every motion event and on
  every repaint, how many pixels it touches (a 1920×1080 BGRA layer is 8 MB), and
  whether that scales with the selection, the zoom, or the effect's size. If the
  answer is "a full-screen pass every frame", find a design that avoids it before
  coding.
- **Measure, don't guess.** Write a throwaway benchmark (a `#[test]` timing the hot
  path at 1920×1080, `cargo test --release -- --nocapture`), check the numbers, and
  report them. `NIRISCREEN_DEBUG=1` prints frames/s, damaged area and paint time of
  the live overlay. Target: well under 3.5 ms per frame for the whole frame.
- **Measure what reaches the screen, too.** Paint time says nothing about the compositor
  uploading the buffer: a full-screen shm frame painted in 1.5 ms still showed at only
  157 of 280 frames/s. `NIRISCREEN_BENCH=2 niriscreen capture region` zooms the live
  overlay by itself (no input taken) and prints the real frame rate and the gaps between
  frames; `2,draw` adds drawings, `2,wheel` turns the wheel, `2,select`, `2,blur`
  and `2,cut` drag at 1:1; `NIRISCREEN_GPU=0` compares
  with the CPU path.
- **Startup counts.** From the key to the overlay on screen is about 67 ms with the standby
  process (`src/standby.rs`, kept by the tray) and 77 without; about 36 of them are the
  capture itself. Anything slow to start (EGL, fonts) goes into `overlay::Warm` or onto a
  thread, never in front of the first frame. Everything must still work with no standby.
- **Full-screen motion belongs on the graphics card** (`overlay/gpu.rs`): the shader draws
  the picture, zoom and dimming; the CPU paints only the layer above it
  (`Scene::layer_only`). Both paths must look the same (`gpu_frames_match_the_cpus`).
- **Repaint only what changed.** Rendering is damage-tracked (`render::damage`,
  `normalize`, `repaint`). New items need tight `bounds()` and must keep partial
  repaints pixel-identical to a full repaint; add them to the partial-repaint tests.
- **Cache what doesn't change.** Blur / pixelate patches live in `FxCache`, keyed by
  the source buffer, and are computed from the unzoomed picture
  (`Backdrop::content`) so zooming and panning never recompute them. Never reset a
  cache just because the view moved.
- **Reuse buffers.** Don't allocate full-screen pixmaps per frame (allocation plus
  page faults cost milliseconds). Redraw in place, like `Backdrop::set_view`.
- **Use all cores for full-screen pixel work** (`annotate::par_rows`,
  `render::par_rows2`), keep inner loops free of per-pixel divisions and
  allocations (lookup tables, fixed point, two channels per `u32`), and avoid
  tiny-skia for bulk resampling when a hand-written loop is several times faster.
- **Mind the rate of input.** Pointer events arrive faster than frames; drawing is
  throttled by frame callbacks, so expensive work belongs in `draw()`, done once
  per frame, not in every event handler.

When finishing such a feature, say in the reply what a frame costs, measured.

## Other rules

- Never run `cargo fmt` on the whole repository; format only lines you touch.
- Keep personal data (names, emails, home paths) out of the repository.
