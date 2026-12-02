//! Writes assets/niriscreen.svg (default theme) and a PNG preview sheet of the icon.
use niriscreen::{icon, theme::Theme};

fn main() -> anyhow::Result<()> {
    std::fs::write("assets/niriscreen.svg", icon::svg(&Theme::default()))?;
    let out = std::env::args().nth(1).unwrap_or_else(|| "icon-preview.png".into());
    let svgs = [icon::svg(&Theme::default()), icon::TRAY_SVG.to_string()];
    let sizes = [16u32, 22, 32, 64, 128];
    let (w, h) = (sizes.iter().sum::<u32>() + 12 * sizes.len() as u32 + 12, 2 * (128 + 12) + 12);
    let mut sheet = vec![0x30u8; (w * h * 4) as usize];
    for (row, svg) in svgs.iter().enumerate() {
        let mut x = 12;
        for &s in &sizes {
            let argb = icon::render_argb(svg, s)?;
            let y0 = 12 + row as u32 * 140 + (128 - s) / 2;
            for py in 0..s {
                for px in 0..s {
                    let i = ((py * s + px) * 4) as usize;
                    let a = argb[i] as f32 / 255.0;
                    let o = (((y0 + py) * w + x + px) * 4) as usize;
                    for c in 0..3 {
                        sheet[o + c] = (argb[i + 1 + c] as f32 * a + sheet[o + c] as f32 * (1.0 - a)) as u8;
                    }
                    sheet[o + 3] = 255;
                }
            }
            x += s + 12;
        }
    }
    let f = std::fs::File::create(out)?;
    let mut enc = png::Encoder::new(f, w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.write_header()?.write_image_data(&sheet)?;
    Ok(())
}
