//! The kiln icon, drawn in code: an ember-coloured kiln dome with a flame in its door, on a
//! dark rounded square. Used for the window icon; `cargo test write_icon_files -- --ignored`
//! writes `assets/icon.png` and `assets/icon.ico` from it.

type Rgb = [f32; 3];

const BG: Rgb = [0.118, 0.102, 0.090];
const EMBER_TOP: Rgb = [1.0, 0.541, 0.239];
const EMBER_BOTTOM: Rgb = [0.886, 0.325, 0.122];
const FLAME: Rgb = [1.0, 0.820, 0.400];

fn rounded_rect(x: f32, y: f32, x0: f32, y0: f32, x1: f32, y1: f32, r: f32) -> bool {
    let cx = x.clamp(x0 + r, x1 - r);
    let cy = y.clamp(y0 + r, y1 - r);
    (x - cx).powi(2) + (y - cy).powi(2) <= r * r
}

fn circle(x: f32, y: f32, cx: f32, cy: f32, r: f32) -> bool {
    (x - cx).powi(2) + (y - cy).powi(2) <= r * r
}

/// An arch: a rectangle with a half circle on top.
fn arch(x: f32, y: f32, x0: f32, x1: f32, top: f32, bottom: f32) -> bool {
    let r = (x1 - x0) / 2.0;
    let cx = (x0 + x1) / 2.0;
    let cy = top + r;
    (x >= x0 && x <= x1 && y >= cy && y <= bottom) || (y < cy && circle(x, y, cx, cy, r))
}

fn flame(x: f32, y: f32) -> bool {
    // Teardrop: circle at the bottom, tapering to a point above.
    let (cx, cy, r) = (0.5, 0.735, 0.075);
    if circle(x, y, cx, cy, r) {
        return true;
    }
    let tip = 0.575;
    if y < tip || y > cy {
        return false;
    }
    let t = (y - tip) / (cy - tip);
    (x - cx).abs() <= r * t.sqrt() * 0.98
}

fn mix(a: Rgb, b: Rgb, t: f32) -> Rgb {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

/// Colour and coverage at a point in unit coordinates.
fn sample(x: f32, y: f32) -> Option<Rgb> {
    if !rounded_rect(x, y, 0.0, 0.0, 1.0, 1.0, 0.22) {
        return None;
    }
    let ember = mix(EMBER_TOP, EMBER_BOTTOM, ((y - 0.18) / 0.7).clamp(0.0, 1.0));
    if flame(x, y) {
        return Some(FLAME);
    }
    if arch(x, y, 0.385, 0.615, 0.5, 0.80) {
        return Some(BG);
    }
    if arch(x, y, 0.2, 0.8, 0.18, 0.80) {
        return Some(ember);
    }
    if rounded_rect(x, y, 0.13, 0.80, 0.87, 0.865, 0.02) {
        return Some(ember);
    }
    Some(BG)
}

/// RGBA pixels of the icon at `size` x `size`, 4x4 supersampled.
pub fn rgba(size: u32) -> Vec<u8> {
    let n = size as usize;
    let mut out = vec![0u8; n * n * 4];
    const SS: usize = 4;
    for py in 0..n {
        for px in 0..n {
            let mut acc = [0f32; 3];
            let mut cover = 0usize;
            for sy in 0..SS {
                for sx in 0..SS {
                    let x = (px as f32 + (sx as f32 + 0.5) / SS as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / SS as f32) / size as f32;
                    if let Some(c) = sample(x, y) {
                        acc[0] += c[0];
                        acc[1] += c[1];
                        acc[2] += c[2];
                        cover += 1;
                    }
                }
            }
            let i = (py * n + px) * 4;
            if cover > 0 {
                for k in 0..3 {
                    out[i + k] = ((acc[k] / cover as f32).clamp(0.0, 1.0) * 255.0).round() as u8;
                }
                out[i + 3] = (cover * 255 / (SS * SS)) as u8;
            }
        }
    }
    out
}

pub fn icon_data() -> egui::IconData {
    let size = 128;
    egui::IconData {
        rgba: rgba(size),
        width: size,
        height: size,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `KILN_WRITE_ICON=1 cargo test --lib write_icon_files` regenerates the icon files.
    #[test]
    fn write_icon_files() {
        if std::env::var_os("KILN_WRITE_ICON").is_none() {
            return;
        }
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        std::fs::create_dir_all(&dir).unwrap();
        let png = |size: u32| {
            let img = image::RgbaImage::from_raw(size, size, rgba(size)).unwrap();
            let mut bytes = Vec::new();
            img.write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .unwrap();
            bytes
        };
        std::fs::write(dir.join("icon.png"), png(256)).unwrap();
        // ICO with PNG-compressed entries (Vista+).
        let sizes = [256u32, 48, 32, 16];
        let images: Vec<Vec<u8>> = sizes.iter().map(|&s| png(s)).collect();
        let mut ico = vec![0, 0, 1, 0, sizes.len() as u8, 0];
        let mut offset = 6 + 16 * sizes.len() as u32;
        for (s, data) in sizes.iter().zip(&images) {
            let dim = if *s >= 256 { 0 } else { *s as u8 };
            ico.extend_from_slice(&[dim, dim, 0, 0, 1, 0, 32, 0]);
            ico.extend_from_slice(&(data.len() as u32).to_le_bytes());
            ico.extend_from_slice(&offset.to_le_bytes());
            offset += data.len() as u32;
        }
        for data in &images {
            ico.extend_from_slice(data);
        }
        std::fs::write(dir.join("icon.ico"), ico).unwrap();
    }

    #[test]
    fn icon_has_transparent_corners_and_ember_body() {
        let px = rgba(64);
        assert_eq!(px.len(), 64 * 64 * 4);
        assert_eq!(px[3], 0, "top-left corner is transparent");
        // Middle of the dome, above the door: ember orange.
        let i = (20 * 64 + 32) * 4;
        assert!(px[i] > 200 && px[i + 2] < 120, "{:?}", &px[i..i + 4]);
        assert_eq!(px[i + 3], 255);
    }
}
