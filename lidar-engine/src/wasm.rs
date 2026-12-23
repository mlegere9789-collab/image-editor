//! WebAssembly interface (plain C ABI, no wasm-bindgen needed).
//!
//! One module instance per Web Worker. Workers `open` the file header, set the chunk table,
//! bin the chunks they are given, and hand their accumulator arrays back; the main-thread
//! instance merges them, fills voids and renders. The file itself is never uploaded: JS reads
//! byte ranges with `File.slice()` and passes each LAZ chunk in.

use crate::accum::{Accum, Mode, auto_res};
use crate::contour;
use crate::fill;
use crate::las::{self, LasInfo};
use crate::layers::{self, Layer, RenderOpts};
use crate::{Dem, Image};
use std::cell::RefCell;

#[derive(Default)]
struct State {
    info: Option<LasInfo>,
    vlr: Option<laz::LazVlr>,
    /// (compressed bytes, points) per chunk
    chunks: Vec<(u64, u64)>,
    acc: Option<Accum>,
    dem: Option<Dem>,
    img: Option<Image>,
    rgba: Vec<u8>,
    err: String,
}
thread_local! { static ST: RefCell<State> = RefCell::new(State::default()); }

fn with<R>(f: impl FnOnce(&mut State) -> R) -> R {
    ST.with(|s| f(&mut s.borrow_mut()))
}
fn fail<T: Default>(st: &mut State, e: impl std::fmt::Display) -> T {
    st.err = e.to_string();
    T::default()
}
unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    unsafe { std::slice::from_raw_parts(ptr, len) }
}

#[unsafe(no_mangle)]
pub extern "C" fn lidar_alloc(n: usize) -> *mut u8 {
    let mut v = Vec::<u8>::with_capacity(n.max(1));
    let p = v.as_mut_ptr();
    std::mem::forget(v);
    p
}
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lidar_free(p: *mut u8, n: usize) {
    unsafe { drop(Vec::from_raw_parts(p, 0, n.max(1))) }
}

/// Pointer/length of the last error message (UTF-8).
#[unsafe(no_mangle)]
pub extern "C" fn lidar_err_ptr() -> *const u8 {
    with(|s| s.err.as_ptr())
}
#[unsafe(no_mangle)]
pub extern "C" fn lidar_err_len() -> usize {
    with(|s| s.err.len())
}

/// Parse the LAS/LAZ header + VLRs from the first bytes of the file. Returns 1 on success.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lidar_open(ptr: *const u8, len: usize) -> i32 {
    let data = unsafe { bytes(ptr, len) };
    with(|st| match las::read_info(&mut std::io::Cursor::new(data)) {
        Ok((info, vlr)) => {
            st.info = Some(info);
            st.vlr = vlr;
            1
        }
        Err(e) => fail(st, e),
    })
}

/// Header facts: 0 num_points, 1 data_offset, 2 record_len, 3 point_format, 4 compressed,
/// 5 epsg (0 = none), 6 chunk_size (0 if uncompressed)
#[unsafe(no_mangle)]
pub extern "C" fn lidar_info_u64(i: i32) -> u64 {
    with(|st| {
        let Some(h) = &st.info else { return 0 };
        match i {
            0 => h.num_points,
            1 => h.data_offset,
            2 => h.record_len as u64,
            3 => h.point_format as u64,
            4 => h.compressed as u64,
            5 => h.epsg.unwrap_or(0) as u64,
            6 => st.vlr.as_ref().map(|v| v.chunk_size() as u64).unwrap_or(0),
            _ => 0,
        }
    })
}
/// 0..3 min xyz, 3..6 max xyz
#[unsafe(no_mangle)]
pub extern "C" fn lidar_info_f64(i: i32) -> f64 {
    with(|st| st.info.as_ref().map(|h| if i < 3 { h.min[i as usize] } else { h.max[(i - 3) as usize] }).unwrap_or(0.0))
}

/// `data` = [u64 = 8][chunk-table bytes as stored at the end of the LAZ file]. Returns chunk count or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lidar_set_chunk_table(ptr: *const u8, len: usize) -> i32 {
    let data = unsafe { bytes(ptr, len) };
    with(|st| {
        let (Some(info), Some(vlr)) = (&st.info, &st.vlr) else { return fail(st, "open() first") };
        match laz::laszip::ChunkTable::read_from(std::io::Cursor::new(data), vlr) {
            Ok(t) => {
                st.chunks = las::chunk_entries(&t, vlr, info.num_points);
                st.chunks.len() as i32
            }
            Err(e) => {
                let r: i32 = fail(st, e);
                r - 1
            }
        }
    })
}
#[unsafe(no_mangle)]
pub extern "C" fn lidar_chunk_bytes(i: usize) -> u64 {
    with(|st| st.chunks.get(i).map(|c| c.0).unwrap_or(0))
}
#[unsafe(no_mangle)]
pub extern "C" fn lidar_chunk_points(i: usize) -> u64 {
    with(|st| st.chunks.get(i).map(|c| c.1).unwrap_or(0))
}

/// Suggested cell size for the current header (planned_points lets previews account for sampling).
#[unsafe(no_mangle)]
pub extern "C" fn lidar_auto_res(planned_points: u64, max_cells: usize) -> f64 {
    with(|st| {
        st.info.as_ref().map(|h| auto_res(planned_points, h.max[0] - h.min[0], h.max[1] - h.min[1], max_cells)).unwrap_or(1.0)
    })
}

/// Allocate the accumulator grid. mode: 0 class, 1 lowest, 2 surface. Returns 1 on success.
#[unsafe(no_mangle)]
pub extern "C" fn lidar_init_accum(res: f64, mode: i32, max_cells: usize) -> i32 {
    with(|st| {
        let Some(info) = &st.info else { return fail(st, "open() first") };
        match Accum::new(info, res, Mode::from_i32(mode), max_cells) {
            Ok(a) => {
                st.acc = Some(a);
                1
            }
            Err(e) => fail(st, e),
        }
    })
}
#[unsafe(no_mangle)]
pub extern "C" fn lidar_grid_w() -> usize {
    with(|st| st.acc.as_ref().map(|a| a.w).or(st.dem.as_ref().map(|d| d.w)).unwrap_or(0))
}
#[unsafe(no_mangle)]
pub extern "C" fn lidar_grid_h() -> usize {
    with(|st| st.acc.as_ref().map(|a| a.h).or(st.dem.as_ref().map(|d| d.h)).unwrap_or(0))
}

fn decode(st: &mut State, ptr: *const u8, len: usize, idx: usize) -> Option<Vec<u8>> {
    let chunk = unsafe { bytes(ptr, len) };
    let (Some(info), Some(vlr)) = (&st.info, &st.vlr) else {
        st.err = "open() first".into();
        return None;
    };
    let Some(&(_, pts)) = st.chunks.get(idx) else {
        st.err = "bad chunk index".into();
        return None;
    };
    let mut out = vec![0u8; pts as usize * info.record_len];
    match las::decode_chunk(vlr, las::fast_selection(), chunk, pts, &mut out) {
        Ok(()) => Some(out),
        Err(e) => {
            st.err = e.to_string();
            None
        }
    }
}

/// Fraction (0..1) of class-2 points in this chunk; -1 on error. Used to pick Class vs Lowest.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lidar_probe_ground(ptr: *const u8, len: usize, idx: usize) -> f64 {
    with(|st| {
        let Some(recs) = decode(st, ptr, len, idx) else { return -1.0 };
        let info = st.info.as_ref().unwrap();
        let lay = las::Layout::for_format(info.point_format);
        let n = recs.len() / info.record_len;
        let g = recs.chunks_exact(info.record_len).filter(|r| lay.class(r) == 2).count();
        g as f64 / n.max(1) as f64
    })
}

/// Decode one LAZ chunk (compressed bytes at ptr/len) and bin it. Returns points binned, or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lidar_bin_chunk(ptr: *const u8, len: usize, idx: usize) -> i64 {
    with(|st| {
        let Some(recs) = decode(st, ptr, len, idx) else { return -1 };
        let info = st.info.clone().unwrap();
        let Some(acc) = st.acc.as_mut() else {
            st.err = "init_accum() first".into();
            return -1;
        };
        acc.bin(&recs, &info).0 as i64
    })
}

/// Bin raw (uncompressed LAS) point records directly. Returns points binned, or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lidar_bin_raw(ptr: *const u8, len: usize) -> i64 {
    let recs = unsafe { bytes(ptr, len) };
    with(|st| {
        let info = st.info.clone();
        let (Some(info), Some(acc)) = (info, st.acc.as_mut()) else {
            st.err = "open()/init_accum() first".into();
            return -1;
        };
        acc.bin(recs, &info).0 as i64
    })
}

/// Pointers into the accumulator arrays so JS can copy them out (and lengths in cells).
#[unsafe(no_mangle)]
pub extern "C" fn lidar_acc_sum_ptr() -> *const f64 {
    with(|st| st.acc.as_ref().map(|a| a.sum.as_ptr()).unwrap_or(std::ptr::null()))
}
#[unsafe(no_mangle)]
pub extern "C" fn lidar_acc_cnt_ptr() -> *const u32 {
    with(|st| st.acc.as_ref().map(|a| a.cnt.as_ptr()).unwrap_or(std::ptr::null()))
}
#[unsafe(no_mangle)]
pub extern "C" fn lidar_acc_ext_ptr() -> *const f32 {
    with(|st| st.acc.as_ref().map(|a| a.ext.as_ptr()).unwrap_or(std::ptr::null()))
}
#[unsafe(no_mangle)]
pub extern "C" fn lidar_acc_cells() -> usize {
    with(|st| st.acc.as_ref().map(|a| a.w * a.h).unwrap_or(0))
}

/// Merge another worker's arrays (copied into this instance's memory) into the accumulator.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn lidar_acc_merge(sum: *const f64, cnt: *const u32, ext: *const f32) -> i32 {
    with(|st| {
        let Some(a) = st.acc.as_mut() else { return fail(st, "init_accum() first") };
        let n = a.w * a.h;
        let (s, c, e): (&[f64], &[u32], &[f32]) = unsafe {
            match a.mode {
                Mode::Class => (std::slice::from_raw_parts(sum, n), std::slice::from_raw_parts(cnt, n), &[]),
                _ => (&[], &[], std::slice::from_raw_parts(ext, n)),
            }
        };
        match a.merge_arrays(s, c, e) {
            Ok(()) => 1,
            Err(er) => fail(st, er),
        }
    })
}

/// Turn the accumulator into a void-filled DEM. Returns the number of voids filled, or -1.
#[unsafe(no_mangle)]
pub extern "C" fn lidar_finish() -> i64 {
    with(|st| {
        let Some(a) = st.acc.take() else {
            st.err = "init_accum() first".into();
            return -1;
        };
        let epsg = st.info.as_ref().and_then(|i| i.epsg);
        let mode = a.mode;
        let mut d = a.into_dem(epsg);
        if mode == Mode::Lowest {
            // unclassified data: strip buildings/vegetation from the lowest-point grid
            let mut filled = d.data.clone();
            fill::push_pull(&mut filled, d.w, d.h);
            let g = crate::ground::pmf(&filled, d.w, d.h, &crate::ground::PmfParams::for_cell(d.metric_x));
            for (v, keep) in d.data.iter_mut().zip(g) {
                if !keep {
                    *v = f32::NAN;
                }
            }
        }
        let holes = fill::push_pull(&mut d.data, d.w, d.h);
        st.dem = Some(d);
        holes as i64
    })
}
#[unsafe(no_mangle)]
pub extern "C" fn lidar_dem_ptr() -> *const f32 {
    with(|st| st.dem.as_ref().map(|d| d.data.as_ptr()).unwrap_or(std::ptr::null()))
}
/// z range after finish(): 0 = min, 1 = max
#[unsafe(no_mangle)]
pub extern "C" fn lidar_dem_z(i: i32) -> f64 {
    with(|st| st.dem.as_ref().map(|d| if i == 0 { d.z_range().0 } else { d.z_range().1 } as f64).unwrap_or(0.0))
}

/// Render a layer from the DEM. layer: 0 hillshade 1 slope 2 local relief 3 tint 4 tint+shade 5 contours-only.
/// scale >=1 upsamples the DEM first. interval <= 0 means automatic. Returns 1 on success.
/// Result is available as RGBA via lidar_rgba_ptr().
#[unsafe(no_mangle)]
pub extern "C" fn lidar_render(layer: i32, azimuths: i32, scale: i32, contours: i32, interval: f32) -> i32 {
    with(|st| {
        let Some(dem) = &st.dem else { return fail(st, "finish() first") };
        let big = layers::upsample(dem, scale.max(1) as usize);
        let ro = RenderOpts { azimuths: azimuths.max(1) as usize, ..Default::default() };
        let lay = match layer {
            0 => Layer::Hillshade,
            1 => Layer::Slope,
            2 => Layer::LocalRelief,
            3 => Layer::Tint,
            _ => Layer::TintShaded,
        };
        let mut img = if layer == 5 {
            let mut i = layers::render(&big, Layer::Hillshade, &ro);
            i.rgb.iter_mut().for_each(|v| *v = 255 - (255 - *v) / 3);
            i
        } else {
            layers::render(&big, lay, &ro)
        };
        if contours != 0 || layer == 5 {
            let (lo, hi) = dem.z_range();
            let r = ((1.5 / big.metric_x).round() as usize).clamp(0, 12);
            let sm = layers::blur(&big.data, big.w, big.h, r, 3);
            let iv = if interval > 0.0 { interval } else { layers::auto_interval(hi - lo, 30.0) };
            let base = (lo / iv).floor() * iv;
            let segs = contour::segments(&sm, big.w, big.h, iv, 5, base);
            contour::draw(&mut img, &segs, &contour::Style::for_scale(scale.max(1) as f32));
        }
        let mut rgba = Vec::with_capacity(img.w * img.h * 4);
        for p in img.rgb.chunks_exact(3) {
            rgba.extend_from_slice(&[p[0], p[1], p[2], 255]);
        }
        st.rgba = rgba;
        st.img = Some(img);
        1
    })
}
#[unsafe(no_mangle)]
pub extern "C" fn lidar_img_w() -> usize {
    with(|st| st.img.as_ref().map(|i| i.w).unwrap_or(0))
}
#[unsafe(no_mangle)]
pub extern "C" fn lidar_img_h() -> usize {
    with(|st| st.img.as_ref().map(|i| i.h).unwrap_or(0))
}
#[unsafe(no_mangle)]
pub extern "C" fn lidar_rgba_ptr() -> *const u8 {
    with(|st| st.rgba.as_ptr())
}
