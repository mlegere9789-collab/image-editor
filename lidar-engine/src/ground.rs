//! Ground filtering for UNCLASSIFIED data: progressive morphological filter (Zhang et al. 2003) run on the
//! lowest-point-per-cell grid. Cheap (a few sliding-window passes over the grid) and thread-free, so it runs
//! in the browser too. Cells whose height drops by more than a slope-scaled threshold when the surface is
//! opened with growing windows are objects (buildings, canopy), everything else is ground.

use crate::par::*;

pub struct PmfParams {
    /// Cell size in metres.
    pub cell: f64,
    /// Terrain slope the filter must tolerate (rise/run); 0.5 ~ 27 degrees.
    pub slope: f64,
    /// Base height threshold (m) for the smallest window.
    pub dh0: f64,
    /// Threshold cap (m): the tallest object height removable in one step.
    pub dh_max: f64,
    /// Largest object footprint (m) to remove.
    pub max_object_m: f64,
}
impl PmfParams {
    pub fn for_cell(cell: f64) -> Self {
        PmfParams { cell, slope: 0.5, dh0: 0.3, dh_max: 5.0, max_object_m: 100.0 }
    }
}

/// Sliding-window min (or max) over `[i-r, i+r]` clamped to the row, O(n) with a monotonic deque.
fn slide(src: &[f32], dst: &mut [f32], r: usize, min: bool) {
    let n = src.len();
    let mut dq: std::collections::VecDeque<usize> = std::collections::VecDeque::new();
    let mut next = 0usize;
    for i in 0..n {
        let hi = (i + r).min(n - 1);
        while next <= hi {
            while let Some(&b) = dq.back() {
                if (min && src[b] >= src[next]) || (!min && src[b] <= src[next]) {
                    dq.pop_back();
                } else {
                    break;
                }
            }
            dq.push_back(next);
            next += 1;
        }
        let lo = i.saturating_sub(r);
        while dq.front().map(|&f| f < lo).unwrap_or(false) {
            dq.pop_front();
        }
        dst[i] = src[*dq.front().unwrap()];
    }
}

fn filter2d(data: &[f32], w: usize, h: usize, r: usize, min: bool) -> Vec<f32> {
    let mut a = vec![0f32; data.len()];
    a.par_chunks_mut(w).zip(data.par_chunks(w)).for_each(|(d, s)| slide(s, d, r, min));
    let t = crate::layers::transpose(&a, w, h);
    let mut b = vec![0f32; t.len()];
    b.par_chunks_mut(h).zip(t.par_chunks(h)).for_each(|(d, s)| slide(s, d, r, min));
    crate::layers::transpose(&b, h, w)
}

/// `z` must be NaN-free. Returns `true` for ground cells.
pub fn pmf(z: &[f32], w: usize, h: usize, p: &PmfParams) -> Vec<bool> {
    let mut ground = vec![true; z.len()];
    let mut cur = z.to_vec();
    let (mut r, mut prev_r) = (1usize, 0usize);
    while (2 * r + 1) as f64 * p.cell <= p.max_object_m && r < w.min(h) / 2 {
        let opened = filter2d(&filter2d(&cur, w, h, r, true), w, h, r, false);
        let dwidth = (2 * r + 1 - (2 * prev_r + 1).min(2 * r)) as f64 * p.cell;
        let dh = (p.dh0 + p.slope * dwidth).min(p.dh_max) as f32;
        ground.par_iter_mut().zip(cur.par_iter().zip(opened.par_iter())).for_each(|(g, (c, o))| {
            if c - o > dh {
                *g = false;
            }
        });
        cur = opened;
        prev_r = r;
        r *= 2;
    }
    ground
}
