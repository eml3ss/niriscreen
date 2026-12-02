//! Minimal niri IPC client over `$NIRI_SOCKET`.
//!
//! Responses are read as loose JSON instead of through the `niri-ipc` crate, so a newer
//! niri adding fields or enum variants never breaks us.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;

use crate::geometry::Rect;

fn request(req: &str) -> Result<Value> {
    let path = std::env::var_os("NIRI_SOCKET").context("NIRI_SOCKET is not set (not running under niri?)")?;
    let mut stream = UnixStream::connect(&path).context("connecting to niri")?;
    writeln!(stream, "\"{req}\"")?;
    stream.shutdown(std::net::Shutdown::Write)?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    let v: Value = serde_json::from_str(&line)?;
    if let Some(err) = v.get("Err") {
        bail!("niri: {err}");
    }
    v.get("Ok")
        .and_then(|ok| ok.get(req))
        .cloned()
        .ok_or_else(|| anyhow!("unexpected niri reply to {req}: {line}"))
}

#[derive(Debug, Clone)]
pub struct Output {
    pub name: String,
    /// Logical geometry in the global layout.
    pub logical: Rect,
}

#[derive(Debug, Clone)]
pub struct Window {
    pub title: String,
    pub app_id: String,
    pub output: String,
    /// Output-local logical rectangle, clipped to the output.
    pub rect: Rect,
    pub is_focused: bool,
    pub is_floating: bool,
}

pub fn outputs() -> Result<Vec<Output>> {
    let v = request("Outputs")?;
    let map = v.as_object().context("Outputs is not a map")?;
    Ok(map
        .values()
        .filter_map(|o| {
            let l = o.get("logical")?; // null for disabled outputs
            let f = |k: &str| l.get(k).and_then(Value::as_f64);
            Some(Output {
                name: o.get("name")?.as_str()?.to_string(),
                logical: Rect::new(f("x")?, f("y")?, f("width")?, f("height")?),
            })
        })
        .collect())
}

pub fn focused_output() -> Result<String> {
    let v = request("FocusedOutput")?;
    v.get("name").and_then(Value::as_str).map(str::to_string).context("no focused output")
}

/// Windows visible on each output's active workspace, topmost first
/// (focused, then floating, then tiled), for hover hit-testing.
pub fn visible_windows() -> Result<Vec<Window>> {
    let outputs = outputs()?;
    let workspaces = request("Workspaces")?;
    let active: Vec<(u64, String)> = workspaces
        .as_array()
        .context("Workspaces is not a list")?
        .iter()
        .filter(|w| w.get("is_active").and_then(Value::as_bool) == Some(true))
        .filter_map(|w| Some((w.get("id")?.as_u64()?, w.get("output")?.as_str()?.to_string())))
        .collect();

    let mut out = Vec::new();
    for w in request("Windows")?.as_array().context("Windows is not a list")? {
        let Some(ws) = w.get("workspace_id").and_then(Value::as_u64) else { continue };
        let Some((_, output)) = active.iter().find(|(id, _)| *id == ws) else { continue };
        let Some(out_geo) = outputs.iter().find(|o| &o.name == output) else { continue };
        let layout = &w["layout"];
        let pair = |k: &str| -> Option<(f64, f64)> {
            let a = layout.get(k)?.as_array()?;
            Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?))
        };
        let (Some(tile), Some(off), Some(size)) =
            (pair("tile_pos_in_workspace_view"), pair("window_offset_in_tile"), pair("window_size"))
        else {
            continue;
        };
        let full = Rect::new(tile.0 + off.0, tile.1 + off.1, size.0, size.1);
        let screen = Rect::new(0.0, 0.0, out_geo.logical.w, out_geo.logical.h);
        let Some(rect) = full.intersect(&screen) else { continue };
        let s = |k: &str| w.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        out.push(Window {
            title: s("title"),
            app_id: s("app_id"),
            output: output.clone(),
            rect,
            is_focused: w.get("is_focused").and_then(Value::as_bool).unwrap_or(false),
            is_floating: w.get("is_floating").and_then(Value::as_bool).unwrap_or(false),
        });
    }
    out.sort_by_key(|w| (!w.is_focused, !w.is_floating));
    Ok(out)
}
