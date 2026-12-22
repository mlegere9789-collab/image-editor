//! Synthetic LAS/LAZ generator for benchmarks and tests: fBm terrain, river valley,
//! buildings (class 6), canopy (class 5), a low earthwork and a mound. Parallel + LAZ-compressed.

use crate::Result;
use rayon::prelude::*;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Instant;

fn hash(ix: i64, iy: i64, seed: u64) -> f32 {
    let mut h = (ix as u64).wrapping_mul(0x9E3779B97F4A7C15) ^ (iy as u64).wrapping_mul(0xC2B2AE3D27D4EB4F) ^ seed.wrapping_mul(0x165667B19E3779F9);
    h ^= h >> 33;
    h = h.wrapping_mul(0xFF51AFD7ED558CCD);
    h ^= h >> 33;
    (h >> 40) as f32 / (1u64 << 24) as f32
}
fn vnoise(x: f32, y: f32, seed: u64) -> f32 {
    let (ix, iy) = (x.floor() as i64, y.floor() as i64);
    let (fx, fy) = (x - ix as f32, y - iy as f32);
    let (sx, sy) = (fx * fx * (3.0 - 2.0 * fx), fy * fy * (3.0 - 2.0 * fy));
    let a = hash(ix, iy, seed);
    let b = hash(ix + 1, iy, seed);
    let c = hash(ix, iy + 1, seed);
    let d = hash(ix + 1, iy + 1, seed);
    (a + (b - a) * sx) + ((c + (d - c) * sx) - (a + (b - a) * sx)) * sy
}
fn fbm(x: f32, y: f32, oct: u32, seed: u64) -> f32 {
    let (mut s, mut amp, mut f, mut norm) = (0.0, 1.0, 1.0, 0.0);
    for o in 0..oct {
        s += amp * (vnoise(x * f, y * f, seed + o as u64) - 0.5);
        norm += amp;
        amp *= 0.5;
        f *= 2.0;
    }
    s / norm
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }
    fn f(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 24) as f32
    }
}

pub struct Scene {
    pub size: f32,
    buildings: Vec<(f32, f32, f32, f32)>, // x0,y0,x1,y1 (local metres)
}
impl Scene {
    pub fn new(size: f32) -> Self {
        let mut r = Rng(0xC0FFEE);
        let mut buildings = Vec::new();
        for _ in 0..14 {
            let (cx, cy) = (size * (0.25 + 0.5 * r.f()), size * (0.25 + 0.5 * r.f()));
            let (w, h) = (14.0 + 14.0 * r.f(), 8.0 + 8.0 * r.f());
            buildings.push((cx - w / 2.0, cy - h / 2.0, cx + w / 2.0, cy + h / 2.0));
        }
        Scene { size, buildings }
    }
    /// Bare-earth height at local coordinates.
    pub fn ground(&self, x: f32, y: f32) -> f32 {
        let s = self.size;
        let mut z = 250.0 + 30.0 * fbm(x / 500.0, y / 500.0, 6, 1) + 0.3 * fbm(x / 25.0, y / 25.0, 3, 9);
        // sinuous river valley
        let rx = s * 0.55 + 0.12 * s * (y / (0.3 * s)).sin();
        z -= 14.0 * (-((x - rx) / 90.0).powi(2)).exp();
        // earthwork: a 0.8 m high bank along a line, and a 1.2 m mound
        let d = ((x - 0.3 * s) * 0.6 - (y - 0.4 * s) * 0.8).abs();
        if (x - 0.3 * s).abs() < 120.0 && d < 2.0 {
            z += 0.8 * (1.0 - d / 2.0);
        }
        z += 1.2 * (-(((x - 0.7 * s).powi(2) + (y - 0.65 * s).powi(2)) / 36.0)).exp();
        z
    }
    fn in_building(&self, x: f32, y: f32) -> bool {
        self.buildings.iter().any(|b| x >= b.0 && x <= b.2 && y >= b.1 && y <= b.3)
    }
}

const REC1: usize = 28; // point format 1
const REC6: usize = 30; // point format 6 (LAS 1.4)
const CHUNK: usize = 50_000;

fn gen_chunk(sc: &Scene, chunk: usize, nchunks: usize, x0: f64, y0: f64, fmt: u8, out: &mut Vec<u8>) -> ([f32; 2], u64) {
    let mut r = Rng(0x1234_5678_9ABC_DEF1 ^ (chunk as u64).wrapping_mul(0x9E3779B97F4A7C15) | 1);
    let (mut zmin, mut zmax) = (f32::MAX, f32::MIN);
    let strip = sc.size / nchunks as f32;
    let ys = strip * chunk as f32;
    let mut ground_pts = 0u64;
    for i in 0..CHUNK {
        let x = (i as f32 + r.f()) / CHUNK as f32 * sc.size; // scan-line order, like a real flight line
        let y = ys + r.f() * strip;
        let g = sc.ground(x, y);
        let canopy = fbm(x / 120.0, y / 120.0, 3, 77) > 0.04; // forest patches
        let (mut z, mut class, mut ret, mut nret) = (g, 2u8, 1u8, 1u8);
        if sc.in_building(x, y) && r.f() < 0.92 {
            z = g + 8.5 + 0.3 * r.f();
            class = 6;
        } else if canopy && r.f() < 0.8 {
            if r.f() < 0.18 {
                class = 2; // gap return reaches the ground
                ret = 2;
                nret = 2;
            } else {
                z = g + 2.0 + 20.0 * r.f().powf(0.7);
                class = 5;
                ret = 1;
                nret = 2;
            }
        }
        if r.f() < 0.0005 {
            z = g + 60.0 + 50.0 * r.f(); // birds / noise
            class = 7;
        }
        if class == 2 {
            ground_pts += 1;
        }
        zmin = zmin.min(z);
        zmax = zmax.max(z);
        let px = ((x as f64 - 0.0) * 100.0).round() as i32; // scale 0.01, offset x0
        let py = ((y as f64) * 100.0).round() as i32;
        let pz = ((z as f64 - 0.0) * 100.0).round() as i32;
        out.extend_from_slice(&px.to_le_bytes());
        out.extend_from_slice(&py.to_le_bytes());
        out.extend_from_slice(&pz.to_le_bytes());
        out.extend_from_slice(&((r.f() * 255.0) as u16).to_le_bytes()); // intensity
        if fmt == 6 {
            out.push(ret | (nret << 4));
            out.push(0); // flags
            out.push(class);
            out.push(0); // user data
            out.extend_from_slice(&0i16.to_le_bytes()); // scan angle
            out.extend_from_slice(&1u16.to_le_bytes()); // point source
            out.extend_from_slice(&((chunk * CHUNK + i) as f64 * 1e-4).to_le_bytes());
        } else {
            out.push(ret | (nret << 3));
            out.push(class);
            out.push(0);
            out.push(0);
            out.extend_from_slice(&1u16.to_le_bytes());
            out.extend_from_slice(&((chunk * CHUNK + i) as f64 * 1e-4).to_le_bytes());
        }
    }
    let _ = (x0, y0);
    ([zmin, zmax], ground_pts)
}

pub fn write_header(f: &mut impl Write, npoints: u64, compressed: bool, fmt: u8, offset_to_data: u32, nvlr: u32, off: [f64; 3], min: [f64; 3], max: [f64; 3]) -> Result<()> {
    let las14 = fmt >= 6;
    let hsize = if las14 { 375 } else { 227 };
    let rec = if fmt == 6 { REC6 } else { REC1 };
    let mut h = vec![0u8; hsize];
    h[0..4].copy_from_slice(b"LASF");
    h[24] = 1;
    h[25] = if las14 { 4 } else { 2 };
    h[26..39].copy_from_slice(b"lidar-engine\0");
    h[58..70].copy_from_slice(b"synthetic\0\0\0");
    h[90..92].copy_from_slice(&1u16.to_le_bytes());
    h[92..94].copy_from_slice(&2026u16.to_le_bytes());
    h[94..96].copy_from_slice(&(hsize as u16).to_le_bytes());
    h[96..100].copy_from_slice(&offset_to_data.to_le_bytes());
    h[100..104].copy_from_slice(&nvlr.to_le_bytes());
    h[104] = if compressed { fmt | 0x80 } else { fmt };
    h[105..107].copy_from_slice(&(rec as u16).to_le_bytes());
    if las14 {
        h[247..255].copy_from_slice(&npoints.to_le_bytes()); // legacy count stays 0 for fmt >= 6
    } else {
        h[107..111].copy_from_slice(&(npoints as u32).to_le_bytes());
    }
    for (i, s) in [0.01f64; 3].iter().enumerate() {
        h[131 + 8 * i..139 + 8 * i].copy_from_slice(&s.to_le_bytes());
    }
    for i in 0..3 {
        h[155 + 8 * i..163 + 8 * i].copy_from_slice(&off[i].to_le_bytes());
    }
    let vals = [max[0], min[0], max[1], min[1], max[2], min[2]];
    for (i, v) in vals.iter().enumerate() {
        h[179 + 8 * i..187 + 8 * i].copy_from_slice(&v.to_le_bytes());
    }
    f.write_all(&h)?;
    Ok(())
}

fn vlr_bytes(user: &str, id: u16, data: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; 54];
    v[2..2 + user.len()].copy_from_slice(user.as_bytes());
    v[18..20].copy_from_slice(&id.to_le_bytes());
    v[20..22].copy_from_slice(&(data.len() as u16).to_le_bytes());
    v.extend_from_slice(data);
    v
}

enum Sink {
    Laz(laz::ParLasZipCompressor<BufWriter<File>>),
    Raw(BufWriter<File>),
}

/// Generate `points` synthetic points over a `size_m` square. Returns bytes written.
pub fn generate(path: &Path, points: u64, size_m: f32, compress: bool, fmt: u8) -> Result<u64> {
    let (rec, hsize) = if fmt == 6 { (REC6, 375u32) } else { (REC1, 227u32) };
    let t0 = Instant::now();
    let nchunks = ((points as usize) + CHUNK - 1) / CHUNK;
    let total = (nchunks * CHUNK) as u64;
    let sc = Scene::new(size_m);
    // GeoKey directory: projected, EPSG 26919 (NAD83 / UTM 19N)
    let mut gk: Vec<u8> = Vec::new();
    for v in [1u16, 1, 0, 2, 1024, 0, 1, 1, 3072, 0, 1, 26919] {
        gk.extend_from_slice(&v.to_le_bytes());
    }
    let mut vlrs = vlr_bytes("LASF_Projection", 34735, &gk);
    let mut laz_vlr = None;
    if compress {
        let items = laz::LazItemRecordBuilder::default_for_point_format_id(fmt, 0)?;
        let v = laz::LazVlr::from_laz_items(items);
        let mut d = Vec::new();
        v.write_to(&mut d)?;
        vlrs.extend(vlr_bytes("laszip encoded", 22204, &d));
        laz_vlr = Some(v);
    }
    let nvlr = if compress { 2 } else { 1 };
    let data_off = hsize + vlrs.len() as u32;
    let mut bw = BufWriter::with_capacity(8 << 20, File::create(path)?);
    let off = [0.0f64; 3];
    let size = size_m as f64;
    write_header(&mut bw, total, compress, fmt, data_off, nvlr, off, [0.0, 0.0, 0.0], [size, size, 400.0])?;
    bw.write_all(&vlrs)?;
    let mut sink = match laz_vlr {
        Some(v) => Sink::Laz(laz::ParLasZipCompressor::new(bw, v)?),
        None => Sink::Raw(bw),
    };
    let (mut zmin, mut zmax) = (f32::MAX, f32::MIN);
    let mut ground = 0u64;
    let batch = 40usize; // chunks per batch = 2M points
    let mut c = 0;
    while c < nchunks {
        let end = (c + batch).min(nchunks);
        let parts: Vec<(Vec<u8>, [f32; 2], u64)> = (c..end)
            .into_par_iter()
            .map(|k| {
                let mut v = Vec::with_capacity(CHUNK * rec);
                let (z, g) = gen_chunk(&sc, k, nchunks, 0.0, 0.0, fmt, &mut v);
                (v, z, g)
            })
            .collect();
        let mut buf = Vec::with_capacity((end - c) * CHUNK * rec);
        for (v, z, g) in &parts {
            buf.extend_from_slice(v);
            zmin = zmin.min(z[0]);
            zmax = zmax.max(z[1]);
            ground += g;
        }
        match &mut sink {
            Sink::Laz(cmp) => cmp.compress_many(&buf)?,
            Sink::Raw(w) => w.write_all(&buf)?,
        }
        c = end;
    }
    let mut f = match sink {
        Sink::Laz(mut cmp) => {
            cmp.done()?;
            let mut bw = cmp.into_inner();
            bw.flush()?;
            bw.into_inner().map_err(|e| e.to_string())?
        }
        Sink::Raw(mut w) => {
            w.flush()?;
            w.into_inner().map_err(|e| e.to_string())?
        }
    };
    let bytes = f.seek(SeekFrom::End(0))?;
    f.seek(SeekFrom::Start(0))?;
    write_header(&mut f, total, compress, fmt, data_off, nvlr, off, [0.0, 0.0, zmin as f64], [size, size, zmax as f64])?;
    eprintln!(
        "  gen  : {} points, {:.1}% ground, z {:.1}..{:.1} -> {:.2} GB in {:.1}s",
        total, 100.0 * ground as f64 / total as f64, zmin, zmax, bytes as f64 / 1e9, t0.elapsed().as_secs_f64()
    );
    Ok(bytes)
}
