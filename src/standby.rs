//! A capture process kept ready: `niriscreen standby`, run by the tray.
//!
//! It has the graphics card started and the font loaded, then sleeps on a socket. A region
//! capture (`niriscreen run region`) hands its command line over and waits for the result.
//! Each standby process does one capture and exits, and the tray starts the next: nothing
//! can pile up or go stale in it. Whenever none answers, the caller captures by itself.
//!
//! Exchange, one line each: caller `Job` → standby `ok` → caller `go` → standby `Done`.
//! (`go` makes sure that a caller that gave up waiting does not get a second overlay.)

use std::io::{BufRead, BufReader, Write};
use std::os::linux::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use smithay_client_toolkit::reexports::{
    calloop::{EventLoop, Interest, Mode, PostAction, generic::Generic},
    calloop_wayland_source::WaylandSource,
};
use wayland_client::Connection;

use crate::overlay::Warm;

#[derive(Serialize, Deserialize)]
struct Job {
    /// The caller's binary: after an update the old standby must not answer.
    binary: String,
    args: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Done {
    /// What the caller prints (the saved path, the picked colour).
    out: Option<String>,
    err: Option<String>,
}

/// One per compositor; None without a runtime directory (then there is no standby).
fn socket() -> Option<PathBuf> {
    let display = PathBuf::from(std::env::var_os("WAYLAND_DISPLAY")?);
    let dir = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?);
    Some(dir.join(format!("niriscreen-standby-{}.sock", display.file_name()?.to_string_lossy())))
}

fn binary() -> String {
    // The running file itself, also once an update has replaced it on disk.
    std::fs::metadata("/proc/self/exe").map(|m| format!("{}:{}:{}", m.st_dev(), m.st_ino(), m.st_mtime_nsec())).unwrap_or_default()
}

fn send(mut to: &UnixStream, msg: &str) -> Result<()> {
    Ok(to.write_all(format!("{msg}\n").as_bytes())?)
}

/// Has the standby process run this process's command line. None: nobody there, capture
/// here. Otherwise what to print, or how it failed.
pub fn delegate() -> Option<Result<Option<String>>> {
    // Debug variables are meant for this process.
    if std::env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with("NIRISCREEN_")) {
        return None;
    }
    let stream = UnixStream::connect(socket()?).ok()?;
    let mut lines = BufReader::new(&stream).lines();
    let job = Job { binary: binary(), args: std::env::args().collect() };
    stream.set_read_timeout(Some(Duration::from_millis(100))).ok()?;
    send(&stream, &serde_json::to_string(&job).ok()?).ok()?;
    if lines.next()?.ok()? != "ok" {
        return None;
    }
    stream.set_read_timeout(None).ok()?;
    send(&stream, "go").ok()?;
    let done = lines.next().and_then(|l| serde_json::from_str::<Done>(&l.ok()?).ok());
    Some(match done {
        Some(Done { err: Some(e), .. }) => Err(anyhow!(e)),
        Some(Done { out, .. }) => Ok(out),
        None => Err(anyhow!("the capture process ended unexpectedly")),
    })
}

/// A command line to run, for a caller waiting for the outcome.
pub struct Request {
    pub args: Vec<String>,
    stream: UnixStream,
}

impl Request {
    pub fn reply(self, result: Result<Option<String>>) {
        let (out, err) = match result {
            Ok(out) => (out, None),
            Err(e) => (None, Some(format!("{e:#}"))),
        };
        if let Ok(done) = serde_json::to_string(&Done { out, err }) {
            let _ = send(&self.stream, &done);
        }
    }
}

/// Gets everything ready and sleeps until a capture is wanted. None: no longer needed
/// (the tray is gone or wants it off, or this binary was replaced).
pub fn wait() -> Result<Option<(Request, Warm)>> {
    let me = binary();
    let path = socket().context("no XDG_RUNTIME_DIR or WAYLAND_DISPLAY")?;
    let warm = Warm::new()?;
    // Only the tray starts this, one at a time: a socket still there is a leftover.
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).with_context(|| format!("{}", path.display()))?;
    let request = accept(&listener, &warm.conn, &me);
    let _ = std::fs::remove_file(&path);
    Ok(request?.map(|r| (r, warm)))
}

#[derive(Default)]
struct Wait {
    caller: Option<UnixStream>,
    over: bool,
}

fn accept(listener: &UnixListener, conn: &Connection, me: &str) -> Result<Option<Request>> {
    let mut events: EventLoop<Wait> = EventLoop::try_new()?;
    let h = events.handle();
    h.insert_source(Generic::new(listener.try_clone()?, Interest::READ, Mode::Level), |_, l, w: &mut Wait| {
        w.caller = Some(l.accept()?.0);
        Ok(PostAction::Continue)
    })
    .map_err(|e| anyhow!("{e}"))?;
    // The tray holds the other end of stdin and never writes: readable means closed.
    h.insert_source(Generic::new(std::io::stdin(), Interest::READ, Mode::Level), |_, _, w: &mut Wait| {
        w.over = true;
        Ok(PostAction::Remove)
    })
    .map_err(|e| anyhow!("{e}"))?;
    // Keeps the connection read (it would fill up), and notices the compositor leaving.
    WaylandSource::new(conn.clone(), conn.new_event_queue::<Wait>()).insert(h).map_err(|e| anyhow!("{e}"))?;

    let mut w = Wait::default();
    while !w.over {
        events.dispatch(None, &mut w)?;
        let Some(stream) = w.caller.take() else { continue };
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_millis(500)))?;
        let mut lines = BufReader::new(&stream).lines();
        let Some(job) = lines.next().and_then(|l| serde_json::from_str::<Job>(&l.ok()?).ok()) else { continue };
        if job.binary != me {
            return Ok(None); // hanging up tells the caller to go on alone
        }
        if send(&stream, "ok").is_err() || !matches!(lines.next(), Some(Ok(l)) if l == "go") {
            continue;
        }
        drop(lines);
        return Ok(Some(Request { args: job.args, stream }));
    }
    Ok(None)
}

/// Keeps one standby process running for as long as it is wanted (the tray's part).
pub struct Keeper {
    state: std::sync::Mutex<State>,
    changed: std::sync::Condvar,
}

struct State {
    wanted: bool,
    /// Closing it ends a waiting standby (one that is capturing finishes first).
    stdin: Option<std::process::ChildStdin>,
}

impl Keeper {
    pub fn start(exe: fn() -> PathBuf, wanted: bool) -> std::sync::Arc<Keeper> {
        let keeper = std::sync::Arc::new(Keeper { state: std::sync::Mutex::new(State { wanted, stdin: None }), changed: std::sync::Condvar::new() });
        let k = keeper.clone();
        std::thread::spawn(move || {
            let mut failures = 0;
            loop {
                let mut state = k.changed.wait_while(k.state.lock().unwrap(), |s| !s.wanted).unwrap();
                let started = std::time::Instant::now();
                let child = std::process::Command::new(exe())
                    .arg("standby")
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::null())
                    .spawn();
                let ok = match child {
                    Ok(mut child) => {
                        state.stdin = child.stdin.take();
                        drop(state);
                        // `wait` would close a stdin still in `child`; it is in `state`.
                        child.wait().is_ok_and(|s| s.success())
                    }
                    Err(e) => {
                        drop(state);
                        eprintln!("niriscreen tray: standby: {e}");
                        false
                    }
                };
                // Something is wrong here (no display, no driver…): try ever less often.
                failures = if ok || started.elapsed() > Duration::from_secs(60) { 0 } else { failures + 1 };
                if failures > 0 {
                    std::thread::sleep(Duration::from_secs(1 << failures.min(8)));
                }
            }
        });
        keeper
    }

    pub fn set_wanted(&self, on: bool) {
        let mut state = self.state.lock().unwrap();
        state.wanted = on;
        if !on {
            state.stdin = None;
        }
        self.changed.notify_all();
    }
}

/// Checks a `standby` was started by the tray, not typed by hand (it would wait forever
/// on a terminal and take the tray's place).
pub fn check_caller() -> Result<()> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        bail!("`niriscreen standby` is run by the tray");
    }
    Ok(())
}
