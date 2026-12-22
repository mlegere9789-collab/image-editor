//! Contours: parallel marching squares -> line segments -> anti-aliased drawing.

use crate::Image;
use rayon::prelude::*;

#[derive(Clone, Copy)]
pub struct Seg {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub index: bool,
}

/// Segments in DEM cell coordinates (sample (x,y) sits at (x+0.5, y+0.5)).
pub fn segments(data: &[f32], w: usize, h: usize, interval: f32, index_every: i64, base: f32) -> Vec<Seg> {
    let eps = interval * 1e-4;
    let rows: Vec<Vec<Seg>> = (0..h - 1)
        .into_par_iter()
        .map(|y| {
            let mut out = Vec::new();
            for x in 0..w - 1 {
                let a = data[y * w + x];
                let b = data[y * w + x + 1];
                let c = data[(y + 1) * w + x + 1];
                let d = data[(y + 1) * w + x];
                if !(a.is_finite() && b.is_finite() && c.is_finite() && d.is_finite()) {
                    continue;
                }
                let lo = a.min(b).min(c).min(d);
                let hi = a.max(b).max(c).max(d);
                let k0 = ((lo - base) / interval).ceil() as i64;
                let k1 = ((hi - base) / interval).floor() as i64;
                for k in k0..=k1 {
                    let l = base + k as f32 * interval + eps;
                    let code = (a > l) as u8 | ((b > l) as u8) << 1 | ((c > l) as u8) << 2 | ((d > l) as u8) << 3;
                    if code == 0 || code == 15 {
                        continue;
                    }
                    let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
                    let t = |v0: f32, v1: f32| (l - v0) / (v1 - v0);
                    let top = (fx + t(a, b), fy);
                    let right = (fx + 1.0, fy + t(b, c));
                    let bottom = (fx + t(d, c), fy + 1.0);
                    let left = (fx, fy + t(a, d));
                    let index = index_every > 0 && k.rem_euclid(index_every) == 0;
                    let mut push = |p: (f32, f32), q: (f32, f32)| out.push(Seg { x0: p.0, y0: p.1, x1: q.0, y1: q.1, index });
                    let center = (a + b + c + d) * 0.25 > l;
                    match code {
                        1 | 14 => push(left, top),
                        2 | 13 => push(top, right),
                        3 | 12 => push(left, right),
                        4 | 11 => push(right, bottom),
                        6 | 9 => push(top, bottom),
                        7 | 8 => push(left, bottom),
                        5 => if center { push(top, right); push(bottom, left) } else { push(left, top); push(right, bottom) },
                        10 => if center { push(left, top); push(right, bottom) } else { push(top, right); push(bottom, left) },
                        _ => {}
                    }
                }
            }
            out
        })
        .collect();
    rows.into_iter().flatten().collect()
}

pub struct Style {
    pub minor: [f32; 3],
    pub index: [f32; 3],
    pub minor_w: f32,
    pub index_w: f32,
    pub alpha_minor: f32,
    pub alpha_index: f32,
}
impl Style {
    /// Line widths scale with output resolution so contours stay visible when zoomed out.
    pub fn for_scale(px_per_cell: f32) -> Self {
        let s = px_per_cell.max(1.0).sqrt();
        Style { minor: [92.0, 60.0, 35.0], index: [70.0, 42.0, 22.0], minor_w: 0.9 * s, index_w: 1.7 * s, alpha_minor: 0.70, alpha_index: 0.95 }
    }
}

/// Draw anti-aliased segments onto the image. Parallel by horizontal bands.
pub fn draw(img: &mut Image, segs: &[Seg], st: &Style) {
    const BAND: usize = 32;
    let (w, h) = (img.w, img.h);
    let nb = (h + BAND - 1) / BAND;
    let mut buckets: Vec<Vec<u32>> = vec![Vec::new(); nb];
    let pad = st.index_w + 1.0;
    for (i, s) in segs.iter().enumerate() {
        let y0 = ((s.y0.min(s.y1) - pad).max(0.0) as usize) / BAND;
        let y1 = (((s.y0.max(s.y1) + pad).max(0.0) as usize) / BAND).min(nb - 1);
        for b in y0..=y1 {
            buckets[b].push(i as u32);
        }
    }
    img.rgb.par_chunks_mut(BAND * w * 3).zip(buckets.par_iter()).enumerate().for_each(|(b, (chunk, ids))| {
        let row0 = b * BAND;
        let rows = chunk.len() / (w * 3);
        for &id in ids {
            let s = segs[id as usize];
            let (hw, col, al) = if s.index { (st.index_w * 0.5, st.index, st.alpha_index) } else { (st.minor_w * 0.5, st.minor, st.alpha_minor) };
            let (dx, dy) = (s.x1 - s.x0, s.y1 - s.y0);
            let len2 = (dx * dx + dy * dy).max(1e-12);
            let xa = ((s.x0.min(s.x1) - hw - 1.0).max(0.0)) as usize;
            let xb = (((s.x0.max(s.x1) + hw + 1.0) as usize) + 1).min(w);
            let ya = ((s.y0.min(s.y1) - hw - 1.0).max(row0 as f32)) as usize;
            let yb = (((s.y0.max(s.y1) + hw + 1.0) as usize) + 1).min(row0 + rows);
            for py in ya..yb {
                for px in xa..xb {
                    let (cx, cy) = (px as f32 + 0.5, py as f32 + 0.5);
                    let t = (((cx - s.x0) * dx + (cy - s.y0) * dy) / len2).clamp(0.0, 1.0);
                    let (qx, qy) = (s.x0 + t * dx - cx, s.y0 + t * dy - cy);
                    let d = (qx * qx + qy * qy).sqrt();
                    let cov = (hw + 0.5 - d).clamp(0.0, 1.0) * al;
                    if cov <= 0.0 {
                        continue;
                    }
                    let o = ((py - row0) * w + px) * 3;
                    for c in 0..3 {
                        let cur = chunk[o + c] as f32;
                        chunk[o + c] = (cur + (col[c] - cur) * cov) as u8;
                    }
                }
            }
        }
    });
}
