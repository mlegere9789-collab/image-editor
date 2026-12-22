//! Raster layers rendered from a `Dem`: hillshade (single / multi-directional), slope,
//! local relief model, hypsometric tint. All parallel over rows.

use crate::{Dem, Image};
use crate::par::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    Hillshade,
    Slope,
    LocalRelief,
    Tint,
    /// tinted elevation multiplied by hillshade (the classic hypsometric map)
    TintShaded,
}

#[derive(Clone, Debug)]
pub struct RenderOpts {
    /// Number of light azimuths (1 = classic single light, 4/8/16 = multi-directional).
    pub azimuths: usize,
    pub altitude_deg: f32,
    pub zfactor: f32,
    /// Local relief smoothing radius in metres.
    pub lrm_radius_m: f32,
    /// Symmetric colour range in metres for local relief. None = automatic.
    pub lrm_range: Option<f32>,
    pub slope_classed: bool,
    /// Put a subtle hillshade underneath slope / relief layers.
    pub shade_under: bool,
    pub tint_range: Option<(f32, f32)>,
}
impl Default for RenderOpts {
    fn default() -> Self {
        RenderOpts { azimuths: 8, altitude_deg: 40.0, zfactor: 2.0, lrm_radius_m: 8.0, lrm_range: None, slope_classed: true, shade_under: true, tint_range: None }
    }
}

/// Bilinear upsample by an integer factor (used for hi-res output: shading a smooth
/// upsampled surface looks far better than enlarging the shaded pixels).
pub fn upsample(d: &Dem, k: usize) -> Dem {
    if k <= 1 {
        return d.clone();
    }
    let (nw, nh) = (d.w * k, d.h * k);
    let mut data = vec![0f32; nw * nh];
    data.par_chunks_mut(nw).enumerate().for_each(|(y, row)| {
        let sy = ((y as f32 + 0.5) / k as f32 - 0.5).clamp(0.0, (d.h - 1) as f32);
        let (y0, ty) = (sy as usize, sy - sy.floor());
        let y1 = (y0 + 1).min(d.h - 1);
        for x in 0..nw {
            let sx = ((x as f32 + 0.5) / k as f32 - 0.5).clamp(0.0, (d.w - 1) as f32);
            let (x0, tx) = (sx as usize, sx - sx.floor());
            let x1 = (x0 + 1).min(d.w - 1);
            let g = |xx: usize, yy: usize| d.data[yy * d.w + xx];
            row[x] = g(x0, y0) * (1.0 - tx) * (1.0 - ty) + g(x1, y0) * tx * (1.0 - ty) + g(x0, y1) * (1.0 - tx) * ty + g(x1, y1) * tx * ty;
        }
    });
    let kf = k as f64;
    Dem { w: nw, h: nh, res_x: d.res_x / kf, res_y: d.res_y / kf, metric_x: d.metric_x / kf, metric_y: d.metric_y / kf, data, ..d.clone() }
}

/// Horn gradients as rise/run (unitless): (d/dEast, d/dNorth).
pub fn gradients(d: &Dem) -> (Vec<f32>, Vec<f32>) {
    let (w, h) = (d.w, d.h);
    let mut gx = vec![0f32; w * h];
    let mut gn = vec![0f32; w * h];
    let (cx, cy) = (d.metric_x as f32, d.metric_y as f32);
    gx.par_chunks_mut(w).zip(gn.par_chunks_mut(w)).enumerate().for_each(|(y, (rx, rn))| {
        let (ym, yp) = (y.saturating_sub(1), (y + 1).min(h - 1));
        for x in 0..w {
            let c = d.data[y * w + x];
            if !c.is_finite() {
                rx[x] = f32::NAN;
                rn[x] = f32::NAN;
                continue;
            }
            let (xm, xp) = (x.saturating_sub(1), (x + 1).min(w - 1));
            let s = |xx: usize, yy: usize| {
                let v = d.data[yy * w + xx];
                if v.is_finite() { v } else { c }
            };
            let (a, b, cc) = (s(xm, ym), s(x, ym), s(xp, ym));
            let (dd, f) = (s(xm, y), s(xp, y));
            let (g, hh, i) = (s(xm, yp), s(x, yp), s(xp, yp));
            rx[x] = ((cc + 2.0 * f + i) - (a + 2.0 * dd + g)) / (8.0 * cx);
            // rows run north->south, so "north minus south"
            rn[x] = ((a + 2.0 * b + cc) - (g + 2.0 * hh + i)) / (8.0 * cy);
        }
    });
    (gx, gn)
}

/// Hillshade 0..1. Multi-directional light with NW-weighted azimuths to keep depth cues.
pub fn hillshade(gx: &[f32], gn: &[f32], w: usize, azimuths: usize, alt_deg: f32, zf: f32) -> Vec<f32> {
    let n = azimuths.max(1);
    let alt = alt_deg.to_radians();
    let mut lights: Vec<([f32; 3], f32)> = Vec::new();
    for k in 0..n {
        let az_deg = 315.0 + 360.0 * k as f32 / n as f32;
        let az = az_deg.to_radians();
        let wt = if n == 1 { 1.0 } else { 0.25 + 0.75 * ((az_deg - 315.0).to_radians() / 2.0).cos().powi(2) };
        lights.push(([az.sin() * alt.cos(), az.cos() * alt.cos(), alt.sin()], wt));
    }
    let wsum: f32 = lights.iter().map(|l| l.1).sum();
    let mut out = vec![0f32; gx.len()];
    out.par_chunks_mut(w).enumerate().for_each(|(y, row)| {
        for x in 0..w {
            let i = y * w + x;
            let (dx, dn) = (gx[i] * zf, gn[i] * zf);
            if !dx.is_finite() {
                row[x] = f32::NAN;
                continue;
            }
            let (nx, ny) = (-dx, -dn);
            let inv = 1.0 / (nx * nx + ny * ny + 1.0).sqrt();
            let mut s = 0f32;
            for (l, wt) in &lights {
                s += wt * ((nx * l[0] + ny * l[1] + l[2]) * inv).max(0.0);
            }
            row[x] = s / wsum;
        }
    });
    out
}

pub fn slope_deg(gx: &[f32], gn: &[f32], zf: f32) -> Vec<f32> {
    gx.par_iter().zip(gn.par_iter()).map(|(a, b)| ((a * a + b * b).sqrt() * zf).atan().to_degrees()).collect()
}

fn box_row(src: &[f32], dst: &mut [f32], r: usize) {
    let n = src.len();
    let k = (2 * r + 1) as f32;
    let mut sum = src[0] * r as f32;
    for j in 0..=r {
        sum += src[j.min(n - 1)];
    }
    for i in 0..n {
        dst[i] = sum / k;
        sum += src[(i + r + 1).min(n - 1)] - src[i.saturating_sub(r)];
    }
}

fn blur_rows(data: &mut Vec<f32>, w: usize, r: usize, passes: usize) {
    let mut tmp = vec![0f32; data.len()];
    for _ in 0..passes {
        data.par_chunks(w).zip(tmp.par_chunks_mut(w)).for_each(|(s, d)| box_row(s, d, r));
        std::mem::swap(data, &mut tmp);
    }
}

pub(crate) fn transpose(src: &[f32], w: usize, h: usize) -> Vec<f32> {
    let mut dst = vec![0f32; src.len()];
    const B: usize = 64;
    dst.par_chunks_mut(h).enumerate().for_each(|(x, col)| {
        // each output row x collects column x of src
        for y in 0..h {
            col[y] = src[y * w + x];
        }
    });
    let _ = B;
    dst
}

/// ~Gaussian blur via 3 box passes per axis. Input must be NaN-free.
pub fn blur(data: &[f32], w: usize, h: usize, radius_cells: usize, passes: usize) -> Vec<f32> {
    if radius_cells == 0 {
        return data.to_vec();
    }
    let mut a = data.to_vec();
    blur_rows(&mut a, w, radius_cells, passes);
    let mut t = transpose(&a, w, h);
    blur_rows(&mut t, h, radius_cells, passes);
    transpose(&t, h, w)
}

/// Local relief model: elevation minus a smoothed copy. Positive = mound, negative = hollow.
pub fn local_relief(d: &Dem, radius_m: f32) -> Vec<f32> {
    let r = ((radius_m as f64 / d.metric_x).round() as usize).max(1);
    let sm = blur(&d.data, d.w, d.h, r, 3);
    d.data.par_iter().zip(sm.par_iter()).map(|(a, b)| a - b).collect()
}

pub fn percentile(data: &[f32], p: f32) -> f32 {
    let stride = (data.len() / 1_000_000).max(1);
    let mut v: Vec<f32> = data.iter().step_by(stride).copied().filter(|x| x.is_finite()).collect();
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[((v.len() - 1) as f32 * p.clamp(0.0, 1.0)) as usize]
}

type Rgb = [f32; 3];
fn ramp(stops: &[(f32, Rgb)], t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    for w in stops.windows(2) {
        let (t0, c0) = w[0];
        let (t1, c1) = w[1];
        if t <= t1 {
            let u = if t1 > t0 { (t - t0) / (t1 - t0) } else { 0.0 };
            return [c0[0] + (c1[0] - c0[0]) * u, c0[1] + (c1[1] - c0[1]) * u, c0[2] + (c1[2] - c0[2]) * u];
        }
    }
    stops.last().unwrap().1
}

const HYPSO: [(f32, Rgb); 8] = [
    (0.00, [68.0, 80.0, 150.0]),
    (0.15, [74.0, 146.0, 196.0]),
    (0.30, [103.0, 190.0, 140.0]),
    (0.50, [200.0, 215.0, 130.0]),
    (0.65, [240.0, 224.0, 150.0]),
    (0.80, [190.0, 150.0, 110.0]),
    (0.92, [140.0, 100.0, 80.0]),
    (1.00, [245.0, 240.0, 235.0]),
];
const DIVERGING: [(f32, Rgb); 5] = [
    (0.00, [8.0, 48.0, 107.0]),
    (0.25, [66.0, 146.0, 198.0]),
    (0.50, [247.0, 247.0, 247.0]),
    (0.75, [239.0, 138.0, 98.0]),
    (1.00, [103.0, 0.0, 31.0]),
];
const SLOPE_CONT: [(f32, Rgb); 5] = [
    (0.00, [255.0, 255.0, 217.0]),
    (0.25, [254.0, 217.0, 118.0]),
    (0.50, [253.0, 141.0, 60.0]),
    (0.75, [215.0, 48.0, 31.0]),
    (1.00, [90.0, 10.0, 80.0]),
];
/// Slope classes (degrees): <3, 3-8, 8-15, 15-25, >25 (same breaks as the Rutland report).
const SLOPE_CLASS_COLORS: [Rgb; 5] = [[255.0, 255.0, 204.0], [199.0, 233.0, 180.0], [127.0, 205.0, 187.0], [65.0, 182.0, 196.0], [37.0, 52.0, 148.0]];
const SLOPE_BREAKS: [f32; 4] = [3.0, 8.0, 15.0, 25.0];

fn to_image(w: usize, h: usize, px: impl Fn(usize) -> Rgb + Sync) -> Image {
    let mut rgb = vec![255u8; w * h * 3];
    rgb.par_chunks_mut(w * 3).enumerate().for_each(|(y, row)| {
        for x in 0..w {
            let c = px(y * w + x);
            row[x * 3] = c[0].clamp(0.0, 255.0) as u8;
            row[x * 3 + 1] = c[1].clamp(0.0, 255.0) as u8;
            row[x * 3 + 2] = c[2].clamp(0.0, 255.0) as u8;
        }
    });
    Image { w, h, rgb }
}

/// Render one layer. `d` must already be void-filled.
pub fn render(d: &Dem, layer: Layer, o: &RenderOpts) -> Image {
    let (w, h) = (d.w, d.h);
    let (gx, gn) = gradients(d);
    let need_shade = matches!(layer, Layer::Hillshade | Layer::TintShaded) || o.shade_under;
    let shade = if need_shade { hillshade(&gx, &gn, w, o.azimuths, o.altitude_deg, o.zfactor) } else { Vec::new() };
    let flat = o.altitude_deg.to_radians().sin();
    // brightness multiplier from hillshade, 1.0 on flat ground
    let k = |i: usize, strength: f32| -> f32 {
        let s = shade[i];
        if !s.is_finite() { 1.0 } else { ((1.0 - strength) + strength * s / flat).max(0.0) }
    };
    match layer {
        Layer::Hillshade => to_image(w, h, |i| {
            let s = shade[i];
            if !s.is_finite() { return [255.0; 3]; }
            let v = (s.clamp(0.0, 1.0).powf(0.9)) * 255.0;
            [v, v, v]
        }),
        Layer::Slope => {
            let sl = slope_deg(&gx, &gn, 1.0);
            let hi = if o.slope_classed { 0.0 } else { percentile(&sl, 0.99).max(5.0) };
            to_image(w, h, |i| {
                let s = sl[i];
                if !s.is_finite() { return [255.0; 3]; }
                let c = if o.slope_classed {
                    SLOPE_CLASS_COLORS[SLOPE_BREAKS.iter().take_while(|b| s >= **b).count()]
                } else {
                    ramp(&SLOPE_CONT, s / hi)
                };
                let m = if o.shade_under { k(i, 0.35) } else { 1.0 };
                [c[0] * m, c[1] * m, c[2] * m]
            })
        }
        Layer::LocalRelief => {
            let lr = local_relief(d, o.lrm_radius_m);
            let range = o.lrm_range.unwrap_or_else(|| {
                let a: Vec<f32> = lr.iter().map(|v| v.abs()).collect();
                percentile(&a, 0.98).max(0.05)
            });
            to_image(w, h, |i| {
                let v = lr[i];
                if !v.is_finite() { return [255.0; 3]; }
                let c = ramp(&DIVERGING, 0.5 + 0.5 * (v / range).clamp(-1.0, 1.0));
                let m = if o.shade_under { k(i, 0.25) } else { 1.0 };
                [c[0] * m, c[1] * m, c[2] * m]
            })
        }
        Layer::Tint | Layer::TintShaded => {
            let (lo, hi) = o.tint_range.unwrap_or_else(|| (percentile(&d.data, 0.01), percentile(&d.data, 0.99)));
            let span = (hi - lo).max(0.1);
            let shaded = layer == Layer::TintShaded;
            to_image(w, h, |i| {
                let z = d.data[i];
                if !z.is_finite() { return [255.0; 3]; }
                let c = ramp(&HYPSO, (z - lo) / span);
                let m = if shaded { k(i, 0.75) } else { 1.0 };
                [c[0] * m, c[1] * m, c[2] * m]
            })
        }
    }
}

/// "Nice" contour interval giving roughly `target` lines across the relief.
pub fn auto_interval(range_m: f32, target: f32) -> f32 {
    let raw = (range_m / target).max(1e-3);
    let nice = [0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 20.0, 25.0, 50.0, 100.0, 200.0, 500.0, 1000.0];
    *nice.iter().find(|&&n| n >= raw).unwrap_or(&1000.0)
}
