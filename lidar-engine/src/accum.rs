//! Single-threaded DEM accumulator. Used by the browser build: each Web Worker owns one
//! `Accum`, bins the chunks it was given, and the main thread merges them.
//! No threads, files or atomics, so it compiles for wasm32 and is unit-testable natively.

use crate::las::{LasInfo, Layout, xyz};
use crate::{Dem, Result};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// mean of class-2 (ground) points
    Class = 0,
    /// lowest point per cell (unclassified data)
    Lowest = 1,
    /// highest point per cell (surface model)
    Surface = 2,
}
impl Mode {
    pub fn from_i32(v: i32) -> Mode {
        match v {
            1 => Mode::Lowest,
            2 => Mode::Surface,
            _ => Mode::Class,
        }
    }
}

pub struct Accum {
    pub w: usize,
    pub h: usize,
    pub res: f64,
    pub min_x: f64,
    pub max_y: f64,
    pub z0: f64,
    pub mode: Mode,
    /// Class: sum of (z - z0).  unused otherwise
    pub sum: Vec<f64>,
    /// Class: ground count.  unused otherwise
    pub cnt: Vec<u32>,
    /// Lowest: min z.  Surface: max z.  unused for Class
    pub ext: Vec<f32>,
    pub points_binned: u64,
    pub fh: f64,
    pub fv: f64,
}

impl Accum {
    pub fn new(info: &LasInfo, res: f64, mode: Mode, max_cells: usize) -> Result<Self> {
        let (w_m, h_m) = (info.max[0] - info.min[0], info.max[1] - info.min[1]);
        if !(w_m > 0.0 && h_m > 0.0) {
            return Err("empty bounds".into());
        }
        let (fw, fh) = (w_m / res + 1.0, h_m / res + 1.0);
        if !(fw.is_finite() && fh.is_finite()) || fw * fh > max_cells as f64 {
            return Err(format!("grid would be {fw:.0} x {fh:.0} cells (limit {max_cells}); coarser resolution needed or header bounds are corrupt").into());
        }
        let w = (w_m / res).ceil() as usize + 1;
        let h = (h_m / res).ceil() as usize + 1;
        if w * h > max_cells {
            return Err(format!("grid {w}x{h} exceeds {max_cells} cells; use a coarser resolution").into());
        }
        let n = w * h;
        Ok(Accum {
            w, h, res, min_x: info.min[0], max_y: info.max[1], z0: info.min[2].floor(), mode,
            sum: if mode == Mode::Class { vec![0.0; n] } else { Vec::new() },
            cnt: if mode == Mode::Class { vec![0; n] } else { Vec::new() },
            ext: match mode {
                Mode::Class => Vec::new(),
                Mode::Lowest => vec![f32::INFINITY; n],
                Mode::Surface => vec![f32::NEG_INFINITY; n],
            },
            points_binned: 0,
            fh: info.h_unit_m,
            fv: info.v_unit_m,
        })
    }

    /// Bin raw point records. Returns (points used, ground points seen).
    pub fn bin(&mut self, recs: &[u8], info: &LasInfo) -> (u64, u64) {
        let layout = Layout::for_format(info.point_format);
        let rec = info.record_len;
        let (mut used, mut ground) = (0u64, 0u64);
        for r in recs.chunks_exact(rec) {
            let cls = layout.class(r);
            if cls == 7 || cls == 18 {
                continue;
            }
            let (x, y, z) = xyz(r, info);
            let (fx, fy) = ((x - self.min_x) / self.res, (self.max_y - y) / self.res);
            if fx < 0.0 || fy < 0.0 {
                continue;
            }
            let (ix, iy) = (fx as usize, fy as usize);
            if ix >= self.w || iy >= self.h {
                continue;
            }
            let i = iy * self.w + ix;
            used += 1;
            match self.mode {
                Mode::Class => {
                    if cls == 2 {
                        ground += 1;
                        self.sum[i] += z - self.z0;
                        self.cnt[i] += 1;
                    }
                }
                Mode::Lowest => {
                    let v = z as f32;
                    if v < self.ext[i] {
                        self.ext[i] = v;
                    }
                }
                Mode::Surface => {
                    let v = z as f32;
                    if v > self.ext[i] {
                        self.ext[i] = v;
                    }
                }
            }
        }
        self.points_binned += used;
        (used, ground)
    }

    /// Merge another accumulator (same grid and mode) into this one.
    pub fn merge_arrays(&mut self, sum: &[f64], cnt: &[u32], ext: &[f32]) -> Result<()> {
        match self.mode {
            Mode::Class => {
                if sum.len() != self.sum.len() || cnt.len() != self.cnt.len() {
                    return Err("merge: size mismatch".into());
                }
                for (a, b) in self.sum.iter_mut().zip(sum) {
                    *a += b;
                }
                for (a, b) in self.cnt.iter_mut().zip(cnt) {
                    *a += b;
                }
            }
            Mode::Lowest => {
                if ext.len() != self.ext.len() {
                    return Err("merge: size mismatch".into());
                }
                for (a, b) in self.ext.iter_mut().zip(ext) {
                    *a = a.min(*b);
                }
            }
            Mode::Surface => {
                if ext.len() != self.ext.len() {
                    return Err("merge: size mismatch".into());
                }
                for (a, b) in self.ext.iter_mut().zip(ext) {
                    *a = a.max(*b);
                }
            }
        }
        Ok(())
    }

    /// Convert to a DEM (NaN where empty). Caller fills voids.
    pub fn into_dem(self, epsg: Option<u32>) -> Dem {
        let n = self.w * self.h;
        let mut data = vec![f32::NAN; n];
        for i in 0..n {
            data[i] = match self.mode {
                Mode::Class => {
                    if self.cnt[i] > 0 { (self.sum[i] / self.cnt[i] as f64 + self.z0) as f32 } else { f32::NAN }
                }
                Mode::Lowest => if self.ext[i].is_finite() { self.ext[i] } else { f32::NAN },
                Mode::Surface => if self.ext[i].is_finite() { self.ext[i] } else { f32::NAN },
            };
        }
        if self.fv != 1.0 {
            data.iter_mut().for_each(|v| *v *= self.fv as f32);
        }
        Dem { w: self.w, h: self.h, res_x: self.res, res_y: self.res, min_x: self.min_x, max_y: self.max_y, metric_x: self.res * self.fh, metric_y: self.res * self.fh, epsg, data }
    }
}

/// Pick a cell size from point density (same rule as the native builder).
pub fn auto_res(num_points: u64, w_m: f64, h_m: f64, max_cells: usize) -> f64 {
    let density = num_points as f64 / (w_m * h_m).max(1.0);
    let ideal = (3.0 / (0.4 * density.max(1e-6))).sqrt();
    let nice = [0.1, 0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 90.0, 250.0, 1000.0];
    let mut res = *nice.iter().find(|&&n| n >= ideal).unwrap_or(&1000.0);
    let start = res;
    for &n in nice.iter().filter(|&&n| n >= start) {
        res = n;
        // the grid has one extra row/column of cells (ceil + 1), so count them
        if (w_m / n + 1.0) * (h_m / n + 1.0) <= max_cells as f64 {
            break;
        }
    }
    res
}
