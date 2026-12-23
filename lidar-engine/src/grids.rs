//! Raster DEM input (GeoTIFF, ESRI ASCII grid) and georeferencing sidecars.

use crate::{Dem, Result};
use std::fs::File;
use std::io::{BufReader, Write};
use std::path::Path;
use tiff::decoder::{Decoder, DecodingResult};
use tiff::tags::Tag;

const M_PER_DEG_LAT: f64 = 111_132.0;

fn metric_cell(res_x: f64, res_y: f64, geographic: bool, lat_c: f64) -> (f64, f64) {
    if geographic {
        (res_x * M_PER_DEG_LAT * lat_c.to_radians().cos().max(0.01), res_y * M_PER_DEG_LAT)
    } else {
        (res_x, res_y)
    }
}

pub fn read_geotiff(path: &Path) -> Result<Dem> {
    let mut d = Decoder::new(BufReader::new(File::open(path)?))?;
    let (w, h) = d.dimensions()?;
    let (w, h) = (w as usize, h as usize);
    let scale = d.get_tag_f64_vec(Tag::Unknown(33550)).ok();
    let tie = d.get_tag_f64_vec(Tag::Unknown(33922)).ok();
    let nodata = d.get_tag_ascii_string(Tag::Unknown(42113)).ok().and_then(|s| s.trim().parse::<f64>().ok());
    let keys = d.get_tag_u32_vec(Tag::Unknown(34735)).ok();
    let (mut epsg, mut model, mut pixel_is_point) = (None, 0u32, false);
    let (mut fh, mut fv) = (1.0f64, 1.0f64);
    if let Some(k) = keys {
        let n = *k.get(3).unwrap_or(&0) as usize;
        for i in 0..n {
            let o = 4 + i * 4;
            if o + 3 >= k.len() {
                break;
            }
            let (id, loc, val) = (k[o], k[o + 1], k[o + 3]);
            if loc != 0 {
                continue;
            }
            match id {
                1024 => model = val,                       // 1 projected, 2 geographic
                1025 => pixel_is_point = val == 2,
                3076 => fh = crate::las::linear_unit_code(val as u16).unwrap_or(1.0),
                4099 => fv = crate::las::linear_unit_code(val as u16).unwrap_or(1.0),
                3072 if val != 32767 => epsg = Some(val),   // projected CS
                2048 if val != 32767 && epsg.is_none() => epsg = Some(val),
                _ => {}
            }
        }
    }
    let (sx, sy) = match &scale {
        Some(s) if s.len() >= 2 => (s[0], s[1]),
        _ => return Err("GeoTIFF has no ModelPixelScale tag (rotated/GCP-referenced rasters are not supported yet)".into()),
    };
    let (tx, ty) = match &tie {
        Some(t) if t.len() >= 6 => (t[3] - t[0] * sx, t[4] + t[1] * sy),
        _ => return Err("GeoTIFF has no ModelTiepoint tag".into()),
    };
    let (mut min_x, mut max_y) = (tx, ty);
    if pixel_is_point {
        min_x -= sx / 2.0;
        max_y += sy / 2.0;
    }
    let geographic = model == 2 || (model == 0 && sx < 0.1 && max_y.abs() <= 90.0);
    let raw = d.read_image()?;
    let nd = nodata;
    let conv = |v: f64| -> f32 {
        if !v.is_finite() || v.abs() > 1e30 || v < -9000.0 || nd.map_or(false, |n| (v - n).abs() < 1e-6 * n.abs().max(1.0)) {
            f32::NAN
        } else {
            v as f32
        }
    };
    let data: Vec<f32> = match raw {
        DecodingResult::F32(v) => v.into_iter().map(|x| conv(x as f64)).collect(),
        DecodingResult::F64(v) => v.into_iter().map(conv).collect(),
        DecodingResult::I16(v) => v.into_iter().map(|x| conv(x as f64)).collect(),
        DecodingResult::U16(v) => v.into_iter().map(|x| conv(x as f64)).collect(),
        DecodingResult::I32(v) => v.into_iter().map(|x| conv(x as f64)).collect(),
        DecodingResult::U32(v) => v.into_iter().map(|x| conv(x as f64)).collect(),
        DecodingResult::U8(v) => v.into_iter().map(|x| conv(x as f64)).collect(),
        _ => return Err("unsupported GeoTIFF sample type".into()),
    };
    if data.len() < w * h {
        return Err("multi-band GeoTIFF not supported; supply a single-band elevation raster".into());
    }
    let mut data = data[..w * h].to_vec();
    if fv != 1.0 {
        data.iter_mut().for_each(|v| *v *= fv as f32);
    }
    let lat_c = max_y - sy * h as f64 / 2.0;
    let (mut mx, mut my) = metric_cell(sx, sy, geographic, lat_c);
    if !geographic {
        mx *= fh;
        my *= fh;
    }
    Ok(Dem { w, h, res_x: sx, res_y: sy, min_x, max_y, metric_x: mx, metric_y: my, epsg, data })
}

pub fn read_asc(path: &Path) -> Result<Dem> {
    let txt = std::fs::read_to_string(path)?;
    let mut it = txt.split_ascii_whitespace();
    let (mut ncols, mut nrows, mut xll, mut yll, mut cs, mut nd) = (0usize, 0usize, 0f64, 0f64, 1f64, -9999f64);
    let (mut xcenter, mut ycenter) = (false, false);
    let mut peek: Vec<&str> = Vec::new();
    for _ in 0..6 {
        let k = it.next().ok_or("truncated ASC header")?.to_ascii_lowercase();
        if k == "nodata_value" || k == "ncols" || k == "nrows" || k.starts_with("xll") || k.starts_with("yll") || k == "cellsize" {
            let v = it.next().ok_or("truncated ASC header")?;
            match k.as_str() {
                "ncols" => ncols = v.parse()?,
                "nrows" => nrows = v.parse()?,
                "xllcorner" => xll = v.parse()?,
                "yllcorner" => yll = v.parse()?,
                "xllcenter" => { xll = v.parse()?; xcenter = true }
                "yllcenter" => { yll = v.parse()?; ycenter = true }
                "cellsize" => cs = v.parse()?,
                "nodata_value" => nd = v.parse()?,
                _ => {}
            }
        } else {
            peek.push("?");
        }
    }
    if ncols == 0 || nrows == 0 {
        return Err("bad ASC header".into());
    }
    let mut data = Vec::with_capacity(ncols * nrows);
    for tok in it {
        let v: f64 = tok.parse()?;
        data.push(if (v - nd).abs() < 1e-9 || v < -9000.0 { f32::NAN } else { v as f32 });
    }
    if data.len() != ncols * nrows {
        return Err(format!("ASC has {} values, expected {}", data.len(), ncols * nrows).into());
    }
    if xcenter { xll -= cs / 2.0 }
    if ycenter { yll -= cs / 2.0 }
    let max_y = yll + cs * nrows as f64;
    let geographic = cs < 0.1 && max_y.abs() <= 90.0;
    let (mx, my) = metric_cell(cs, cs, geographic, max_y - cs * nrows as f64 / 2.0);
    Ok(Dem { w: ncols, h: nrows, res_x: cs, res_y: cs, min_x: xll, max_y, metric_x: mx, metric_y: my, epsg: None, data })
}

/// World file for the output PNG so GIS software can place it. `scale` = output px per DEM cell.
pub fn write_world_file(path: &Path, dem: &Dem, scale: usize) -> Result<()> {
    let px = dem.res_x / scale as f64;
    let py = dem.res_y / scale as f64;
    let mut f = File::create(path)?;
    writeln!(f, "{:.10}\n0\n0\n{:.10}\n{:.10}\n{:.10}", px, -py, dem.min_x + px / 2.0, dem.max_y - py / 2.0)?;
    Ok(())
}

// ---- DEM cache (.ldem): "ingest once, render many times" ------------------------------

const MAGIC: &[u8; 8] = b"LDEM1\0\0\0";

pub fn write_cache(path: &Path, d: &Dem) -> Result<()> {
    let mut f = std::io::BufWriter::with_capacity(4 << 20, File::create(path)?);
    f.write_all(MAGIC)?;
    f.write_all(&(d.w as u32).to_le_bytes())?;
    f.write_all(&(d.h as u32).to_le_bytes())?;
    for v in [d.res_x, d.res_y, d.min_x, d.max_y, d.metric_x, d.metric_y] {
        f.write_all(&v.to_le_bytes())?;
    }
    f.write_all(&d.epsg.unwrap_or(0).to_le_bytes())?;
    // SAFETY: f32 -> bytes view; little-endian targets only (x86-64, aarch64, wasm32).
    let bytes = unsafe { std::slice::from_raw_parts(d.data.as_ptr() as *const u8, d.data.len() * 4) };
    f.write_all(bytes)?;
    Ok(())
}

pub fn read_cache(path: &Path) -> Result<Dem> {
    use std::io::Read;
    let mut f = BufReader::with_capacity(4 << 20, File::open(path)?);
    let mut m = [0u8; 8];
    f.read_exact(&mut m)?;
    if &m != MAGIC {
        return Err("not an .ldem cache file".into());
    }
    let mut b4 = [0u8; 4];
    let mut b8 = [0u8; 8];
    f.read_exact(&mut b4)?;
    let w = u32::from_le_bytes(b4) as usize;
    f.read_exact(&mut b4)?;
    let h = u32::from_le_bytes(b4) as usize;
    let mut v = [0f64; 6];
    for x in v.iter_mut() {
        f.read_exact(&mut b8)?;
        *x = f64::from_le_bytes(b8);
    }
    f.read_exact(&mut b4)?;
    let e = u32::from_le_bytes(b4);
    let mut data = vec![0f32; w * h];
    // SAFETY: see write_cache.
    let bytes = unsafe { std::slice::from_raw_parts_mut(data.as_mut_ptr() as *mut u8, data.len() * 4) };
    f.read_exact(bytes)?;
    Ok(Dem { w, h, res_x: v[0], res_y: v[1], min_x: v[2], max_y: v[3], metric_x: v[4], metric_y: v[5], epsg: if e == 0 { None } else { Some(e) }, data })
}
