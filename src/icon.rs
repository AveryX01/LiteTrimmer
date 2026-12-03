//! The LiteTrimmer icon: an orange blade "\" on a dark rounded square, drawn in code.
//!
//! Shared by the app (window icon) and `build.rs`, which bakes it into the exe
//! as a multi-size .ico so Explorer and the taskbar show it too.

const BG: [f32; 3] = [30.0, 30.0, 36.0];
const BLADE: [f32; 3] = [255.0, 170.0, 60.0];

/// Signed distance to the rounded-square background (32-unit design space).
fn bg_dist(x: f32, y: f32) -> f32 {
    let (half, radius) = (15.0, 7.0);
    let qx = (x - 16.0).abs() - (half - radius);
    let qy = (y - 16.0).abs() - (half - radius);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - radius
}

/// Inside the blade: a "\" stroke that tapers to a sharp tip at the top left.
fn in_blade(x: f32, y: f32) -> bool {
    let (ax, ay, bx, by) = (10.0, 6.5, 22.0, 25.5);
    let (dx, dy) = (bx - ax, by - ay);
    let t = (((x - ax) * dx + (y - ay) * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    let (px, py) = (ax + dx * t - x, ay + dy * t - y);
    let width = 0.6 + 3.2 * t;
    (px * px + py * py).sqrt() < width
}

/// Straight-alpha RGBA pixels, `size` x `size`, anti-aliased by 4x4 supersampling.
pub fn rgba(size: u32) -> Vec<u8> {
    const SS: u32 = 4;
    let unit = 32.0 / size as f32;
    let mut out = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let (mut rgb, mut cover) = ([0.0f32; 3], 0.0f32);
            for sy in 0..SS {
                for sx in 0..SS {
                    let px = (x as f32 + (sx as f32 + 0.5) / SS as f32) * unit;
                    let py = (y as f32 + (sy as f32 + 0.5) / SS as f32) * unit;
                    if bg_dist(px, py) < 0.0 {
                        let c = if in_blade(px, py) { BLADE } else { BG };
                        for i in 0..3 {
                            rgb[i] += c[i];
                        }
                        cover += 1.0;
                    }
                }
            }
            if cover == 0.0 {
                out.extend_from_slice(&[0, 0, 0, 0]);
            } else {
                let a = cover / (SS * SS) as f32;
                out.extend_from_slice(&[
                    (rgb[0] / cover) as u8,
                    (rgb[1] / cover) as u8,
                    (rgb[2] / cover) as u8,
                    (a * 255.0).round() as u8,
                ]);
            }
        }
    }
    out
}

/// A Windows .ico file containing the icon at each of `sizes` (max 256).
#[allow(dead_code)] // only used by build.rs
pub fn ico(sizes: &[u32]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes.iter().map(|&s| bmp_entry(s)).collect();
    let mut file = Vec::new();
    // ICONDIR: reserved, type 1 = icon, image count.
    file.extend_from_slice(&0u16.to_le_bytes());
    file.extend_from_slice(&1u16.to_le_bytes());
    file.extend_from_slice(&(sizes.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * sizes.len() as u32;
    for (&size, image) in sizes.iter().zip(&images) {
        // ICONDIRENTRY: width/height (0 means 256), palette, reserved, planes, bpp, bytes, offset.
        let dim = if size >= 256 { 0 } else { size as u8 };
        file.extend_from_slice(&[dim, dim, 0, 0]);
        file.extend_from_slice(&1u16.to_le_bytes());
        file.extend_from_slice(&32u16.to_le_bytes());
        file.extend_from_slice(&(image.len() as u32).to_le_bytes());
        file.extend_from_slice(&offset.to_le_bytes());
        offset += image.len() as u32;
    }
    for image in images {
        file.extend(image);
    }
    file
}

/// One 32-bit BMP icon image: header, bottom-up BGRA pixels, then an empty AND mask.
#[allow(dead_code)]
fn bmp_entry(size: u32) -> Vec<u8> {
    let pixels = rgba(size);
    let mask_row = size.div_ceil(32) * 4;
    let mut out = Vec::new();
    // BITMAPINFOHEADER; height is doubled because it covers pixels + mask.
    for v in [40u32, size, size * 2] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0u8; 24]);
    for y in (0..size).rev() {
        for x in 0..size {
            let i = ((y * size + x) * 4) as usize;
            out.extend_from_slice(&[pixels[i + 2], pixels[i + 1], pixels[i], pixels[i + 3]]);
        }
    }
    out.extend(std::iter::repeat_n(0u8, (mask_row * size) as usize));
    out
}
