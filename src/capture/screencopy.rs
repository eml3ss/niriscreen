//! wlr-screencopy-unstable-v1 client: copies every output into shm buffers.

use anyhow::{Context, Result, bail};
use smithay_client_toolkit::{
    delegate_output, delegate_registry, delegate_shm,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shm::{Shm, ShmHandler, raw::RawPool},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    globals::registry_queue_init,
    protocol::{wl_buffer, wl_output, wl_shm},
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use super::{Image, OutputShot, Screenshot};
use crate::geometry::Rect;

#[derive(Default)]
struct BufferInfo {
    format: Option<wl_shm::Format>,
    width: u32,
    height: u32,
    stride: u32,
}

#[derive(PartialEq)]
enum JobState {
    Waiting,
    Copying,
    Done,
    Failed,
}

struct Job {
    /// Which of the requested variants (cursor or not) this frame belongs to.
    variant: usize,
    name: String,
    logical: Rect,
    frame: ZwlrScreencopyFrameV1,
    info: BufferInfo,
    pool: Option<RawPool>,
    buffer: Option<wl_buffer::WlBuffer>,
    y_invert: bool,
    state: JobState,
}

struct State {
    registry: RegistryState,
    outputs: OutputState,
    shm: Shm,
    jobs: Vec<Job>,
}

pub fn capture_all(show_cursor: bool) -> Result<Screenshot> {
    Ok(capture_variants(&[show_cursor])?.remove(0))
}

/// Every output once per entry of `cursor` (with the pointer drawn in, or not), all
/// requested together so they show the same moment.
pub fn capture_variants(cursor: &[bool]) -> Result<Vec<Screenshot>> {
    let conn = Connection::connect_to_env().context("connecting to Wayland")?;
    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();

    let manager: ZwlrScreencopyManagerV1 =
        globals.bind(&qh, 1..=3, ()).context("compositor has no zwlr_screencopy_manager_v1")?;
    let mut state = State {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        shm: Shm::bind(&globals, &qh).context("no wl_shm")?,
        jobs: Vec::new(),
    };
    // First roundtrip announces outputs, second delivers their xdg-output info.
    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;

    for (variant, &with_cursor) in cursor.iter().enumerate() {
        for output in state.outputs.outputs().collect::<Vec<_>>() {
            let Some(info) = state.outputs.info(&output) else { continue };
            let (Some(pos), Some(size)) = (info.logical_position, info.logical_size) else { continue };
            let idx = state.jobs.len();
            let frame = manager.capture_output(with_cursor as i32, &output, &qh, idx);
            state.jobs.push(Job {
                variant,
                name: info.name.clone().unwrap_or_else(|| format!("output-{idx}")),
                logical: Rect::new(pos.0 as f64, pos.1 as f64, size.0 as f64, size.1 as f64),
                frame,
                info: BufferInfo::default(),
                pool: None,
                buffer: None,
                y_invert: false,
                state: JobState::Waiting,
            });
        }
    }
    if state.jobs.is_empty() {
        bail!("no outputs to capture");
    }

    while state.jobs.iter().any(|j| matches!(j.state, JobState::Waiting | JobState::Copying)) {
        queue.blocking_dispatch(&mut state)?;
    }

    let mut shots: Vec<Screenshot> = cursor.iter().map(|_| Screenshot { outputs: Vec::new() }).collect();
    for mut job in state.jobs {
        if job.state != JobState::Done {
            bail!("screencopy failed for {}", job.name);
        }
        let image = convert(&mut job)?;
        job.frame.destroy();
        if let Some(b) = job.buffer.take() {
            b.destroy();
        }
        shots[job.variant].outputs.push(OutputShot { name: job.name, logical: job.logical, image });
    }
    Ok(shots)
}

/// shm contents → BGRA, honouring y-invert.
fn convert(job: &mut Job) -> Result<Image> {
    let BufferInfo { format, width, height, stride } = job.info;
    let swap = match format {
        Some(wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888) => false,
        Some(wl_shm::Format::Abgr8888 | wl_shm::Format::Xbgr8888) => true,
        other => bail!("unsupported screencopy format {other:?}"),
    };
    let mem = job.pool.as_mut().context("no pool")?.mmap();
    let mut img = Image::new(width, height);
    let row_len = (width * 4) as usize;
    for y in 0..height {
        let sy = if job.y_invert { height - 1 - y } else { y };
        let src = &mem[(sy * stride) as usize..][..row_len];
        let dst = &mut img.data[(y as usize) * row_len..][..row_len];
        dst.copy_from_slice(src);
        for px in dst.chunks_exact_mut(4) {
            if swap {
                px.swap(0, 2);
            }
            px[3] = 255;
        }
    }
    Ok(img)
}

impl State {
    fn start_copy(&mut self, idx: usize, qh: &QueueHandle<Self>) {
        let job = &mut self.jobs[idx];
        if job.state != JobState::Waiting {
            return;
        }
        let Some(format) = job.info.format else {
            job.state = JobState::Failed;
            return;
        };
        let size = (job.info.stride * job.info.height) as usize;
        let mut pool = match RawPool::new(size, &self.shm) {
            Ok(p) => p,
            Err(_) => {
                job.state = JobState::Failed;
                return;
            }
        };
        let buffer = pool.create_buffer(
            0,
            job.info.width as i32,
            job.info.height as i32,
            job.info.stride as i32,
            format,
            (),
            qh,
        );
        job.frame.copy(&buffer);
        job.pool = Some(pool);
        job.buffer = Some(buffer);
        job.state = JobState::Copying;
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, usize> for State {
    fn event(
        state: &mut Self,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        idx: &usize,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        let idx = *idx;
        match event {
            Event::Buffer { format: WEnum::Value(format), width, height, stride } => {
                // Several shm formats may be offered; keep the first 8-bit one we can read.
                let job = &mut state.jobs[idx];
                let usable = matches!(
                    format,
                    wl_shm::Format::Argb8888
                        | wl_shm::Format::Xrgb8888
                        | wl_shm::Format::Abgr8888
                        | wl_shm::Format::Xbgr8888
                );
                if usable && job.info.format.is_none() {
                    job.info = BufferInfo { format: Some(format), width, height, stride };
                }
                // v1/v2 have no buffer_done: the single buffer event is the cue.
                if frame.version() < 3 {
                    state.start_copy(idx, qh);
                }
            }
            Event::BufferDone => state.start_copy(idx, qh),
            Event::Flags { flags: WEnum::Value(flags) } => {
                state.jobs[idx].y_invert = flags.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
            }
            Event::Ready { .. } => state.jobs[idx].state = JobState::Done,
            Event::Failed => state.jobs[idx].state = JobState::Failed,
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwlrScreencopyManagerV1,
        _: <ZwlrScreencopyManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

delegate_output!(State);
delegate_shm!(State);
delegate_registry!(State);
