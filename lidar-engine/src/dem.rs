//! Point cloud -> DEM. Streaming: batches are decoded on one thread (itself parallel
//! across LAZ chunks) while the previous batch is binned in parallel into lock-free
//! atomic grids. Memory = grid only.

use crate::las::{Layout, PointReader, xyz};
use crate::{Dem, Result};
use rayon::prelude::*;
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::sync_channel;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroundMode {
    /// Use points classified as ground (class 2). Falls back to `Lowest` if none exist.
    Class,
    /// Lowest point per cell (crude bare earth for unclassified data).
    Lowest,
    /// Lowest point per cell, then a morphological ground filter removes buildings and canopy.
    Filtered,
    /// Highest point per cell (surface model, DSM): buildings and canopy included.
    Surface,
}

pub struct BuildOpts {
    /// Cell size in CRS units. None = automatic from point density.
    pub res: Option<f64>,
    pub mode: GroundMode,
    pub max_cells: usize,
    pub batch_points: usize,
    pub verbose: bool,
    pub fast_decode: bool,
    /// Run the ground filter when data turns out to be unclassified (Class mode falling back to Lowest).
    pub filter_unclassified: bool,
    /// Decode every k-th LAZ chunk only (instant preview). 1 = full.
    pub preview_stride: usize,
}
impl Default for BuildOpts {
    fn default() -> Self {
        BuildOpts { res: None, mode: GroundMode::Class, max_cells: 100_000_000, batch_points: 4_000_000, verbose: true, fast_decode: true, preview_stride: 1, filter_unclassified: true }
    }
}

#[inline(always)]
fn zkey(z: f32) -> u32 {
    let b = z.to_bits();
    if b >> 31 == 1 { !b } else { b | 0x8000_0000 }
}
#[inline(always)]
fn zunkey(k: u32) -> f32 {
    if k >> 31 == 1 { f32::from_bits(k & 0x7fff_ffff) } else { f32::from_bits(!k) }
}

fn atomic_u32(v: Vec<u32>) -> Vec<AtomicU32> {
    // SAFETY: AtomicU32 has the same size and alignment as u32.
    let mut v = std::mem::ManuallyDrop::new(v);
    unsafe { Vec::from_raw_parts(v.as_mut_ptr() as *mut AtomicU32, v.len(), v.capacity()) }
}
fn atomic_u64(v: Vec<u64>) -> Vec<AtomicU64> {
    // SAFETY: AtomicU64 has the same size and (on supported targets) alignment as u64.
    let mut v = std::mem::ManuallyDrop::new(v);
    unsafe { Vec::from_raw_parts(v.as_mut_ptr() as *mut AtomicU64, v.len(), v.capacity()) }
}

pub use crate::accum::auto_res;

pub fn build_from_las(path: &Path, o: &BuildOpts) -> Result<Dem> {
    let t0 = Instant::now();
    let mut rdr = PointReader::open(path, o.fast_decode)?;
    rdr.set_preview_stride(o.preview_stride);
    let planned = rdr.planned_points();
    let info = rdr.info.clone();
    let w_m = info.max[0] - info.min[0];
    let h_m = info.max[1] - info.min[1];
    if !(w_m > 0.0 && h_m > 0.0) {
        return Err("LAS header bounds are empty".into());
    }
    let res = o.res.unwrap_or_else(|| auto_res(planned, w_m, h_m, o.max_cells));
    let (fw, fh) = (w_m / res + 1.0, h_m / res + 1.0);
    if !(fw.is_finite() && fh.is_finite()) || fw * fh > o.max_cells as f64 {
        return Err(format!("grid would be {fw:.0} x {fh:.0} cells (limit {}): the data extent is too large or the header bounds are corrupt; use a coarser --res", o.max_cells).into());
    }
    let w = (w_m / res).ceil() as usize + 1;
    let h = (h_m / res).ceil() as usize + 1;
    if w * h > o.max_cells {
        return Err(format!("grid {}x{} = {} cells exceeds limit {}; use a coarser --res", w, h, w * h, o.max_cells).into());
    }
    if o.verbose {
        eprintln!(
            "  input: {} points, LAS {}.{} fmt {} {}  extent {:.0} x {:.0} m  EPSG {:?}",
            info.num_points, info.version.0, info.version.1, info.point_format,
            if info.compressed { "LAZ" } else { "LAS" }, w_m, h_m, info.epsg
        );
        eprintln!("  grid : {} x {} cells @ {} m  ({:.1} M cells)", w, h, res, (w * h) as f64 / 1e6);
    }
    let n = w * h;
    let z0 = info.min[2].floor();
    let gsum = atomic_u64(vec![0u64; n]);
    let gcnt = atomic_u32(vec![0u32; n]);
    let lmin = atomic_u32(vec![u32::MAX; n]);
    let smax = atomic_u32(vec![0u32; n]);
    let layout = Layout::for_format(info.point_format);
    let (min_x, max_y) = (info.min[0], info.max[1]);
    let rec = info.record_len;
    let mode = o.mode;

    let process = |data: &[u8], mode: GroundMode| -> (u64, u64) {
        data.par_chunks(rec * 32768)
            .map(|chunk| {
                let (mut g, mut p) = (0u64, 0u64);
                for r in chunk.chunks_exact(rec) {
                    let cls = layout.class(r);
                    if cls == 7 || cls == 18 {
                        continue; // noise
                    }
                    let (x, y, z) = xyz(r, &info);
                    let fx = (x - min_x) / res;
                    let fy = (max_y - y) / res;
                    if fx < 0.0 || fy < 0.0 {
                        continue;
                    }
                    let (ix, iy) = (fx as usize, fy as usize);
                    if ix >= w || iy >= h {
                        continue;
                    }
                    let i = iy * w + ix;
                    p += 1;
                    match mode {
                        GroundMode::Class => {
                            if cls == 2 {
                                g += 1;
                                gsum[i].fetch_add(((z - z0) * 1000.0).max(0.0) as u64, Relaxed);
                                gcnt[i].fetch_add(1, Relaxed);
                            }
                        }
                        GroundMode::Lowest | GroundMode::Filtered => {
                            lmin[i].fetch_min(zkey(z as f32), Relaxed);
                        }
                        GroundMode::Surface => {
                            smax[i].fetch_max(zkey(z as f32), Relaxed);
                        }
                    }
                }
                (g, p)
            })
            .reduce(|| (0, 0), |a, b| (a.0 + b.0, a.1 + b.1))
    };
    let want_filter = o.mode == GroundMode::Filtered;
    let mut cur_mode = if mode == GroundMode::Filtered { GroundMode::Lowest } else { mode };
    let mut first = true;
    let mut fell_back = false;
    let ground_total = AtomicU64::new(0);
    let points_total = AtomicU64::new(0);

    // producer: decode batches; consumer: bin. Two buffers ping-pong through channels.
    let (tx_full, rx_full) = sync_channel::<(Vec<u8>, usize)>(1);
    let (tx_free, rx_free) = sync_channel::<Vec<u8>>(2);
    tx_free.send(Vec::new()).unwrap();
    tx_free.send(Vec::new()).unwrap();
    let bp = o.batch_points;
    let (mut t_decode, mut t_bin) = (0f64, 0f64);

    std::thread::scope(|s| -> Result<()> {
        let producer = s.spawn(move || -> Result<f64> {
            let mut t = 0f64;
            while let Ok(mut buf) = rx_free.recv() {
                let t1 = Instant::now();
                let nread = rdr.read_batch(&mut buf, bp)?;
                t += t1.elapsed().as_secs_f64();
                if nread == 0 {
                    break;
                }
                if tx_full.send((buf, nread)).is_err() {
                    break;
                }
            }
            Ok(t)
        });
        while let Ok((buf, nread)) = rx_full.recv() {
            let t1 = Instant::now();
            let data = &buf[..nread * rec];
            let (mut g, mut p) = process(data, cur_mode);
            if first && cur_mode == GroundMode::Class && (g as f64) < 0.002 * p as f64 {
                // data looks unclassified: switch to lowest-point-per-cell (+ ground filter) and re-bin this batch
                cur_mode = GroundMode::Lowest;
                fell_back = true;
                let r = process(data, cur_mode);
                g = 0;
                p = r.1;
                if o.verbose {
                    eprintln!("  warn : first batch has {:.3}% class-2 points; treating data as unclassified (lowest point per cell)", 100.0 * r.0 as f64 / r.1.max(1) as f64);
                }
            }
            first = false;
            ground_total.fetch_add(g, Relaxed);
            points_total.fetch_add(p, Relaxed);
            t_bin += t1.elapsed().as_secs_f64();
            let _ = tx_free.send(buf);
        }
        drop(tx_free);
        t_decode = producer.join().map_err(|_| "decode thread panicked")??;
        Ok(())
    })?;

    let g = ground_total.load(Relaxed);
    let p = points_total.load(Relaxed).max(1);
    let mode = cur_mode;
    let mut data = vec![f32::NAN; n];
    data.par_iter_mut().enumerate().for_each(|(i, d)| {
        *d = match mode {
            GroundMode::Class => {
                let c = gcnt[i].load(Relaxed);
                if c > 0 { (gsum[i].load(Relaxed) as f64 / c as f64 / 1000.0 + z0) as f32 } else { f32::NAN }
            }
            GroundMode::Lowest | GroundMode::Filtered => {
                let k = lmin[i].load(Relaxed);
                if k == u32::MAX { f32::NAN } else { zunkey(k) }
            }
            GroundMode::Surface => {
                let k = smax[i].load(Relaxed);
                if k == 0 { f32::NAN } else { zunkey(k) }
            }
        };
    });
    // heights to metres, and cell size in metres (for slope, ground filter, contours)
    let (fh, fv) = (info.h_unit_m, info.v_unit_m);
    if fv != 1.0 {
        let k = fv as f32;
        data.par_iter_mut().for_each(|d| *d *= k);
    }
    if mode == GroundMode::Lowest && (want_filter || (fell_back && o.filter_unclassified)) {
        let t = Instant::now();
        let mut filled = data.clone();
        crate::fill::push_pull(&mut filled, w, h);
        let gnd = crate::ground::pmf(&filled, w, h, &crate::ground::PmfParams::for_cell(res * fh));
        let removed = data.par_iter_mut().zip(gnd.par_iter()).map(|(d, g)| if !*g && d.is_finite() { *d = f32::NAN; 1u64 } else { 0 }).sum::<u64>();
        if o.verbose {
            eprintln!("  ground filter: removed {:.1}% of cells as buildings/vegetation in {:.2}s", 100.0 * removed as f64 / n as f64, t.elapsed().as_secs_f64());
        }
    }
    if o.verbose {
        eprintln!(
            "  bin  : {:.2}s wall (decode thread {:.2}s, bin {:.2}s)  {:.1} M pts/s  ground {:.1}%  mode {:?}",
            t0.elapsed().as_secs_f64(), t_decode, t_bin,
            p as f64 / 1e6 / t0.elapsed().as_secs_f64(), 100.0 * g as f64 / p as f64, mode
        );
    }
    Ok(Dem {
        w, h, res_x: res, res_y: res, min_x, max_y, metric_x: res * fh, metric_y: res * fh, epsg: info.epsg, data,
    })
}
