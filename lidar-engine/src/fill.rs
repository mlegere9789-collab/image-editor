//! Void filling by push-pull (pyramid) interpolation. O(n), parallel, no triangulation.

use rayon::prelude::*;

/// Fill NaN cells in place. Returns the number of cells that were filled.
pub fn push_pull(data: &mut [f32], w: usize, h: usize) -> usize {
    let holes = data.iter().filter(|v| !v.is_finite()).count();
    if holes == 0 {
        return 0;
    }
    if holes == data.len() {
        return 0; // nothing to interpolate from
    }
    // pyramid of (sum, weight) averaged over valid cells
    struct Lvl { w: usize, h: usize, val: Vec<f32>, wt: Vec<f32> }
    let mut lv = vec![Lvl {
        w, h,
        val: data.iter().map(|v| if v.is_finite() { *v } else { 0.0 }).collect(),
        wt: data.iter().map(|v| if v.is_finite() { 1.0 } else { 0.0 }).collect(),
    }];
    while lv.last().unwrap().w > 2 || lv.last().unwrap().h > 2 {
        let p = lv.last().unwrap();
        let (nw, nh) = ((p.w + 1) / 2, (p.h + 1) / 2);
        let mut val = vec![0f32; nw * nh];
        let mut wt = vec![0f32; nw * nh];
        val.par_chunks_mut(nw).zip(wt.par_chunks_mut(nw)).enumerate().for_each(|(y, (vr, wr))| {
            for x in 0..nw {
                let (mut s, mut ws) = (0f32, 0f32);
                for dy in 0..2 {
                    for dx in 0..2 {
                        let (sx, sy) = (x * 2 + dx, y * 2 + dy);
                        if sx < p.w && sy < p.h {
                            let i = sy * p.w + sx;
                            s += p.val[i] * p.wt[i];
                            ws += p.wt[i];
                        }
                    }
                }
                if ws > 0.0 {
                    vr[x] = s / ws;
                    wr[x] = 1.0; // coarse cell is valid if any child is
                }
            }
        });
        lv.push(Lvl { w: nw, h: nh, val, wt });
    }
    // pull: from coarsest to finest, fill invalid cells from the parent (bilinear)
    for l in (0..lv.len() - 1).rev() {
        let (fine, coarse) = lv.split_at_mut(l + 1);
        let f = &mut fine[l];
        let c = &coarse[0];
        let fw = f.w;
        let wt = &f.wt;
        f.val.par_chunks_mut(fw).enumerate().for_each(|(y, row)| {
            for x in 0..fw {
                if wt[y * fw + x] > 0.0 {
                    continue;
                }
                // bilinear sample of coarse level at fine-cell centre
                let cx = ((x as f32 + 0.5) / 2.0 - 0.5).clamp(0.0, (c.w - 1) as f32);
                let cy = ((y as f32 + 0.5) / 2.0 - 0.5).clamp(0.0, (c.h - 1) as f32);
                let (x0, y0) = (cx as usize, cy as usize);
                let (x1, y1) = ((x0 + 1).min(c.w - 1), (y0 + 1).min(c.h - 1));
                let (tx, ty) = (cx - x0 as f32, cy - y0 as f32);
                let g = |xx: usize, yy: usize| (c.val[yy * c.w + xx], c.wt[yy * c.w + xx]);
                let corners = [(g(x0, y0), (1.0 - tx) * (1.0 - ty)), (g(x1, y0), tx * (1.0 - ty)), (g(x0, y1), (1.0 - tx) * ty), (g(x1, y1), tx * ty)];
                let (mut s, mut ws) = (0f32, 0f32);
                for ((v, wv), k) in corners {
                    s += v * wv * k;
                    ws += wv * k;
                }
                row[x] = if ws > 0.0 { s / ws } else { c.val[(y0) * c.w + x0] };
            }
        });
        // mark filled so next (finer) level treats them as valid sources
        f.wt.iter_mut().for_each(|w| *w = 1.0);
    }
    let base = &lv[0];
    data.par_iter_mut().zip(base.val.par_iter()).for_each(|(d, v)| {
        if !d.is_finite() {
            *d = *v;
        }
    });
    holes
}
