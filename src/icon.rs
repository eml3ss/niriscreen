//! niriscreen icons.
//!
//! - App icon: a rounded tile with selection-corner brackets (the overlay's own look), a
//!   lens and a small sparkle, in fixed colours (it does not follow the theme).
//!   `assets/niriscreen.svg` is the same picture; `init` installs it into hicolor.
//! - Tray icon: the same brackets and lens as a plain white glyph on transparency, like
//!   other panel icons; it does not follow the palette.

use anyhow::{Context, Result};

use crate::theme::Color;

const TEMPLATE: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
  <defs>
    <linearGradient id="tile" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="{surface_hi}"/>
      <stop offset="1" stop-color="{surface}"/>
    </linearGradient>
    <linearGradient id="accent" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0" stop-color="{accent_hi}"/>
      <stop offset="1" stop-color="{accent}"/>
    </linearGradient>
  </defs>
  <rect x="3" y="3" width="58" height="58" rx="17" fill="url(#tile)"/>
  <g fill="none" stroke="url(#accent)" stroke-width="5" stroke-linecap="round" stroke-linejoin="round">
    <path d="M13 25v-6a6 6 0 0 1 6-6h6"/>
    <path d="M39 13h6a6 6 0 0 1 6 6v6"/>
    <path d="M51 39v6a6 6 0 0 1-6 6h-6"/>
    <path d="M25 51h-6a6 6 0 0 1-6-6v-6"/>
  </g>
  <circle cx="32" cy="32" r="10.5" fill="url(#accent)"/>
  <circle cx="32" cy="32" r="5.2" fill="{surface}"/>
  <circle cx="34.4" cy="29.6" r="1.8" fill="{on_surface}" opacity="0.9"/>
  <path d="M50.5 3.5l1.6 3.8 3.8 1.6-3.8 1.6-1.6 3.8-1.6-3.8-3.8-1.6 3.8-1.6z" fill="{on_surface}"/>
</svg>
"##;

/// White monochrome tray glyph.
pub const TRAY_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64">
  <g fill="none" stroke="#ffffff" stroke-width="6" stroke-linecap="round" stroke-linejoin="round">
    <path d="M7 22v-9a6 6 0 0 1 6-6h9"/>
    <path d="M42 7h9a6 6 0 0 1 6 6v9"/>
    <path d="M57 42v9a6 6 0 0 1-6 6h-9"/>
    <path d="M22 57h-9a6 6 0 0 1-6-6v-9"/>
  </g>
  <circle cx="32" cy="32" r="11" fill="none" stroke="#ffffff" stroke-width="5.5"/>
  <circle cx="32" cy="32" r="4" fill="#ffffff"/>
</svg>
"##;

/// The app icon's accent.
const ACCENT: Color = Color::rgb(0xd8, 0x6e, 0x51);
const SURFACE: Color = Color::rgb(0x1e, 0x1e, 0x2e);
const ON_SURFACE: Color = Color::rgb(0xcd, 0xd6, 0xf4);

/// The app icon SVG.
pub fn svg() -> String {
    let (surface, accent) = (SURFACE, ACCENT);
    TEMPLATE
        .replace("{surface_hi}", &surface.lighten(0.10).hex())
        .replace("{surface}", &surface.hex())
        .replace("{accent_hi}", &accent.lighten(0.30).hex())
        .replace("{accent}", &accent.hex())
        .replace("{on_surface}", &ON_SURFACE.hex())
}

/// Renders the icon at `size`×`size` as ARGB32 in network byte order with straight alpha
/// (the StatusNotifierItem pixmap format).
pub fn render_argb(svg: &str, size: u32) -> Result<Vec<u8>> {
    use resvg::{tiny_skia, usvg};

    let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).context("icon SVG")?;
    let mut pm = tiny_skia::Pixmap::new(size, size).context("icon size")?;
    let s = size as f32 / tree.size().width();
    resvg::render(&tree, tiny_skia::Transform::from_scale(s, s), &mut pm.as_mut());

    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for px in pm.pixels() {
        let c = px.demultiply();
        out.extend_from_slice(&[c.alpha(), c.red(), c.green(), c.blue()]);
    }
    Ok(out)
}

/// Renders the icon as straight-alpha RGBA rows (for GTK textures).
pub fn render_rgba(svg: &str, size: u32) -> Result<Vec<u8>> {
    let argb = render_argb(svg, size)?;
    Ok(argb.chunks_exact(4).flat_map(|p| [p[1], p[2], p[3], p[0]]).collect())
}

/// Writes the icon into the user's hicolor theme, for the launcher and settings window.
pub fn install_user_icon() -> Result<std::path::PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/share"));
    let dir = base.join("icons/hicolor/scalable/apps");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("niriscreen.svg");
    std::fs::write(&path, svg())?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_non_empty() {
        for svg in [svg(), TRAY_SVG.to_string()] {
            let px = render_argb(&svg, 22).unwrap();
            assert_eq!(px.len(), 22 * 22 * 4);
            assert!(px.chunks(4).any(|p| p[0] == 255), "has opaque pixels");
        }
    }

    #[test]
    fn asset_is_the_installed_icon() {
        assert_eq!(include_str!("../assets/niriscreen.svg"), svg());
    }
}
