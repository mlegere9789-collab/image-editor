//! Other point formats -> uncompressed LAS (streaming, bounded memory): XYZ / TXT / CSV (any delimiter,
//! optional header row, optional classification column) and PLY (ascii, binary little/big endian).
//! Latitude/longitude data is projected to the UTM zone of its centre, so slopes and contours come out in metres.

use crate::geo::{Utm, utm_epsg, utm_zone};
use crate::Result;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

pub fn is_convertible(ext: &str) -> bool {
    matches!(ext, "xyz" | "txt" | "csv" | "pts" | "ply" | "e57")
}

pub struct Converted {
    pub points: u64,
    pub skipped: u64,
    pub epsg: Option<u32>,
    pub reprojected: bool,
}

/// True only if the FILE says its coordinates are degrees: a text header naming lon/lat columns, or PLY properties
/// named lon/lat. Never guessed from the numbers (a local frame near the origin looks exactly like lon/lat).
fn declares_geographic(path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let lon = ["lon", "lng", "long", "longitude"];
    let lat = ["lat", "latitude"];
    let has = |names: &[String]| names.iter().any(|n| lon.contains(&n.as_str())) && names.iter().any(|n| lat.contains(&n.as_str()));
    match ext.as_str() {
        "ply" => {
            let Ok(f) = File::open(path) else { return false };
            let mut r = BufReader::new(f);
            match read_ply_header(&mut r) {
                Ok(h) => has(&h.props.iter().map(|(n, _)| n.to_ascii_lowercase()).collect::<Vec<_>>()),
                Err(_) => false,
            }
        }
        "e57" => false,
        _ => {
            let Ok(f) = File::open(path) else { return false };
            for line in BufReader::new(f).lines().map_while(|l| l.ok()) {
                let t = line.trim();
                if t.is_empty() || t.starts_with('#') || t.starts_with("//") {
                    continue;
                }
                let names: Vec<String> = split_fields(t).iter().map(|s| s.trim_matches('"').to_ascii_lowercase()).collect();
                return names.first().map(|s| s.parse::<f64>().is_err()).unwrap_or(false) && has(&names);
            }
            false
        }
    }
}

/// One point: x, y, z, classification
type Pt = (f64, f64, f64, u8);

fn split_fields(line: &str) -> Vec<&str> {
    line.split(|c: char| c == ',' || c == ';' || c == '\t' || c == ' ').filter(|s| !s.is_empty()).collect()
}

struct TextCols {
    x: usize,
    y: usize,
    z: usize,
    class: Option<usize>,
}

/// Iterate points of a text file. Header row (if any) selects columns by name; otherwise the first three columns are x y z.
fn for_each_text(path: &Path, f: &mut dyn FnMut(Pt), skipped: &mut u64) -> Result<()> {
    let r = BufReader::with_capacity(4 << 20, File::open(path)?);
    let mut cols = TextCols { x: 0, y: 1, z: 2, class: None };
    let mut first_data_seen = false;
    for line in r.lines() {
        let line = line?;
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("//") {
            continue;
        }
        let fields = split_fields(t);
        if !first_data_seen {
            first_data_seen = true;
            // a header row has a non-numeric first token
            if fields.first().map(|s| s.trim_matches('"').parse::<f64>().is_err()).unwrap_or(false) {
                let names: Vec<String> = fields.iter().map(|s| s.trim_matches('"').to_ascii_lowercase()).collect();
                let find = |keys: &[&str]| names.iter().position(|n| keys.contains(&n.as_str()));
                cols = TextCols {
                    x: find(&["x", "easting", "lon", "lng", "longitude"]).ok_or("header has no x column")?,
                    y: find(&["y", "northing", "lat", "latitude"]).ok_or("header has no y column")?,
                    z: find(&["z", "elevation", "height", "alt", "altitude"]).ok_or("header has no z column")?,
                    class: find(&["classification", "class", "scalar_classification", "category"]),
                };
                continue;
            }
        }
        let need = cols.x.max(cols.y).max(cols.z).max(cols.class.unwrap_or(0));
        if fields.len() <= need {
            *skipped += 1;
            continue;
        }
        let p = |i: usize| fields[i].trim_matches('"').parse::<f64>().ok();
        match (p(cols.x), p(cols.y), p(cols.z)) {
            (Some(x), Some(y), Some(z)) if x.is_finite() && y.is_finite() && z.is_finite() => {
                let c = cols.class.and_then(p).map(|v| v.clamp(0.0, 31.0) as u8).unwrap_or(0);
                f((x, y, z, c));
            }
            _ => *skipped += 1,
        }
    }
    Ok(())
}

// ---- PLY -------------------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Ty {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    F32,
    F64,
}
impl Ty {
    fn parse(s: &str) -> Option<Ty> {
        Some(match s {
            "char" | "int8" => Ty::I8,
            "uchar" | "uint8" => Ty::U8,
            "short" | "int16" => Ty::I16,
            "ushort" | "uint16" => Ty::U16,
            "int" | "int32" => Ty::I32,
            "uint" | "uint32" => Ty::U32,
            "float" | "float32" => Ty::F32,
            "double" | "float64" => Ty::F64,
            _ => return None,
        })
    }
    fn size(self) -> usize {
        match self {
            Ty::I8 | Ty::U8 => 1,
            Ty::I16 | Ty::U16 => 2,
            Ty::I32 | Ty::U32 | Ty::F32 => 4,
            Ty::F64 => 8,
        }
    }
    fn read(self, b: &[u8], big: bool) -> f64 {
        macro_rules! rd {
            ($t:ty, $n:expr) => {{
                let a: [u8; $n] = b[..$n].try_into().unwrap();
                (if big { <$t>::from_be_bytes(a) } else { <$t>::from_le_bytes(a) }) as f64
            }};
        }
        match self {
            Ty::I8 => b[0] as i8 as f64,
            Ty::U8 => b[0] as f64,
            Ty::I16 => rd!(i16, 2),
            Ty::U16 => rd!(u16, 2),
            Ty::I32 => rd!(i32, 4),
            Ty::U32 => rd!(u32, 4),
            Ty::F32 => rd!(f32, 4),
            Ty::F64 => rd!(f64, 8),
        }
    }
}

struct PlyHeader {
    format: String,
    vertex_count: u64,
    props: Vec<(String, Ty)>,
    skip_bytes_before_vertex: u64,
}

fn read_ply_header<R: BufRead>(r: &mut R) -> Result<PlyHeader> {
    let mut line = String::new();
    r.read_line(&mut line)?;
    if line.trim() != "ply" {
        return Err("not a PLY file".into());
    }
    let (mut format, mut vcount, mut props, mut in_vertex, mut skip) = (String::new(), 0u64, Vec::new(), false, 0u64);
    let mut seen_vertex = false;
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            return Err("PLY header ended unexpectedly".into());
        }
        let t: Vec<&str> = line.split_whitespace().collect();
        match t.as_slice() {
            ["format", f, _] => format = f.to_string(),
            ["element", name, n] => {
                let n: u64 = n.parse().map_err(|_| "bad PLY element count")?;
                in_vertex = *name == "vertex";
                if in_vertex {
                    vcount = n;
                    seen_vertex = true;
                } else if !seen_vertex {
                    // an element before the vertices: only skippable if fixed-size (computed below as props arrive)
                    skip = skip.saturating_add(0);
                }
            }
            ["property", "list", ..] => {
                if in_vertex || !seen_vertex {
                    return Err("PLY list properties before/inside the vertex element are not supported".into());
                }
            }
            ["property", ty, name] if in_vertex => props.push((name.to_string(), Ty::parse(ty).ok_or("unsupported PLY property type")?)),
            ["end_header"] => break,
            _ => {}
        }
    }
    if !seen_vertex {
        return Err("PLY has no vertex element".into());
    }
    Ok(PlyHeader { format, vertex_count: vcount, props, skip_bytes_before_vertex: skip })
}

fn for_each_ply(path: &Path, f: &mut dyn FnMut(Pt), skipped: &mut u64) -> Result<()> {
    let mut r = BufReader::with_capacity(4 << 20, File::open(path)?);
    let h = read_ply_header(&mut r)?;
    let idx = |names: &[&str]| h.props.iter().position(|(n, _)| names.contains(&n.to_ascii_lowercase().as_str()));
    let (ix, iy, iz) = (idx(&["x"]).ok_or("PLY vertex has no x")?, idx(&["y"]).ok_or("PLY vertex has no y")?, idx(&["z"]).ok_or("PLY vertex has no z")?);
    let ic = idx(&["classification", "class", "scalar_classification", "scalar_class"]);
    if h.skip_bytes_before_vertex > 0 {
        return Err("PLY elements before the vertices are not supported".into());
    }
    match h.format.as_str() {
        "ascii" => {
            let mut line = String::new();
            for _ in 0..h.vertex_count {
                line.clear();
                if r.read_line(&mut line)? == 0 {
                    break;
                }
                let t = split_fields(line.trim());
                let g = |i: usize| t.get(i).and_then(|s| s.parse::<f64>().ok());
                match (g(ix), g(iy), g(iz)) {
                    (Some(x), Some(y), Some(z)) if x.is_finite() && y.is_finite() && z.is_finite() => f((x, y, z, ic.and_then(g).map(|v| v.clamp(0.0, 31.0) as u8).unwrap_or(0))),
                    _ => *skipped += 1,
                }
            }
        }
        fmt @ ("binary_little_endian" | "binary_big_endian") => {
            let big = fmt == "binary_big_endian";
            let mut offs = Vec::new();
            let mut o = 0usize;
            for (_, t) in &h.props {
                offs.push(o);
                o += t.size();
            }
            let rec = o;
            let mut buf = vec![0u8; rec * 65536];
            let mut left = h.vertex_count as usize;
            while left > 0 {
                let n = left.min(65536);
                r.read_exact(&mut buf[..n * rec]).map_err(|_| "PLY is truncated")?;
                for v in buf[..n * rec].chunks_exact(rec) {
                    let g = |i: usize| h.props[i].1.read(&v[offs[i]..], big);
                    let (x, y, z) = (g(ix), g(iy), g(iz));
                    if x.is_finite() && y.is_finite() && z.is_finite() {
                        f((x, y, z, ic.map(|i| g(i).clamp(0.0, 31.0) as u8).unwrap_or(0)));
                    } else {
                        *skipped += 1;
                    }
                }
                left -= n;
            }
        }
        other => return Err(format!("unsupported PLY format '{other}'").into()),
    }
    Ok(())
}

/// ASTM E57 (terrestrial / mobile scanners): all point clouds in the file, scanner poses applied, spherical
/// scans converted to Cartesian, invalid returns skipped. Parsing is done by the `e57` crate.
fn for_each_e57(path: &Path, f: &mut dyn FnMut(Pt), skipped: &mut u64) -> Result<()> {
    use e57::{CartesianCoordinate, E57Reader};
    let mut r = E57Reader::from_file(path).map_err(|e| format!("not a readable E57 file: {e}"))?;
    let clouds = r.pointclouds();
    if clouds.is_empty() {
        return Err("E57 file contains no point clouds".into());
    }
    for pc in clouds {
        let it = r.pointcloud_simple(&pc).map_err(|e| format!("E57 point cloud unreadable: {e}"))?;
        for p in it {
            match p {
                Ok(p) => match p.cartesian {
                    CartesianCoordinate::Valid { x, y, z } if x.is_finite() && y.is_finite() && z.is_finite() => f((x, y, z, 0)),
                    _ => *skipped += 1,
                },
                // a read error means the data is corrupt (or truncated): the iterator may keep failing forever,
                // so stop at once rather than counting errors
                Err(e) => return Err(format!("E57 point data is corrupt or truncated: {e}").into()),
            }
        }
    }
    Ok(())
}

fn for_each(path: &Path, f: &mut dyn FnMut(Pt), skipped: &mut u64) -> Result<()> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    // coordinates beyond any real survey (corrupt bytes decoding to 1e100, say) are dropped as invalid
    let bad = std::cell::Cell::new(0u64);
    let mut g = |p: Pt| {
        if p.0.abs() <= 1.0e9 && p.1.abs() <= 1.0e9 && p.2.abs() <= 1.0e7 {
            f(p)
        } else {
            bad.set(bad.get() + 1)
        }
    };
    let r = match ext.as_str() {
        "ply" => for_each_ply(path, &mut g, skipped),
        "e57" => for_each_e57(path, &mut g, skipped),
        _ => for_each_text(path, &mut g, skipped),
    };
    *skipped += bad.get();
    r
}

/// Cheap validation for uploads: parses the header / first lines only.
pub fn sniff(path: &Path) -> std::result::Result<(), String> {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    if ext == "e57" {
        let r = e57::E57Reader::from_file(path).map_err(|e| format!("not a readable E57 file: {e}"))?;
        return if r.pointclouds().is_empty() { Err("E57 file contains no point clouds".into()) } else { Ok(()) };
    }
    if ext == "ply" {
        let mut r = BufReader::new(File::open(path).map_err(|e| e.to_string())?);
        let h = read_ply_header(&mut r).map_err(|e| e.to_string())?;
        for k in ["x", "y", "z"] {
            if !h.props.iter().any(|(n, _)| n.eq_ignore_ascii_case(k)) {
                return Err(format!("PLY vertex has no {k} property"));
            }
        }
        if h.vertex_count == 0 {
            return Err("PLY has zero vertices".into());
        }
        return Ok(());
    }
    let mut buf = Vec::new();
    File::open(path).map_err(|e| e.to_string())?.take(64 * 1024).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    if buf.contains(&0) {
        return Err("this looks like a binary file, not text".into());
    }
    let text = String::from_utf8_lossy(&buf);
    let (mut good, mut total) = (0, 0);
    for (n, line) in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).take(40).enumerate() {
        let f = split_fields(line);
        if n == 0 && f.first().map(|s| s.trim_matches('"').parse::<f64>().is_err()).unwrap_or(false) {
            continue; // header row
        }
        total += 1;
        if f.len() >= 3 && f.iter().take(3).all(|s| s.trim_matches('"').parse::<f64>().is_ok()) {
            good += 1;
        }
    }
    if total == 0 || good * 10 < total * 9 {
        return Err("expected numeric x y z columns (comma, space, tab or semicolon separated)".into());
    }
    Ok(())
}

fn las_header(n: u64, off: [f64; 3], scale: [f64; 3], min: [f64; 3], max: [f64; 3], nvlr: u32, data_off: u32) -> Vec<u8> {
    let mut h = vec![0u8; 227];
    h[0..4].copy_from_slice(b"LASF");
    h[24] = 1;
    h[25] = 2;
    h[26..38].copy_from_slice(b"lidar-engine");
    h[90..92].copy_from_slice(&1u16.to_le_bytes());
    h[92..94].copy_from_slice(&2026u16.to_le_bytes());
    h[94..96].copy_from_slice(&227u16.to_le_bytes());
    h[96..100].copy_from_slice(&data_off.to_le_bytes());
    h[100..104].copy_from_slice(&nvlr.to_le_bytes());
    h[104] = 0; // point format 0
    h[105..107].copy_from_slice(&20u16.to_le_bytes());
    h[107..111].copy_from_slice(&(n.min(u32::MAX as u64) as u32).to_le_bytes());
    for i in 0..3 {
        h[131 + 8 * i..139 + 8 * i].copy_from_slice(&scale[i].to_le_bytes());
        h[155 + 8 * i..163 + 8 * i].copy_from_slice(&off[i].to_le_bytes());
    }
    for (i, v) in [max[0], min[0], max[1], min[1], max[2], min[2]].iter().enumerate() {
        h[179 + 8 * i..187 + 8 * i].copy_from_slice(&v.to_le_bytes());
    }
    h
}

/// Smallest power-of-ten scale >= `want` such that (extent / scale) fits an i32.
fn pick_scale(extent: f64, want: f64) -> f64 {
    let mut s = want;
    while extent / s > 2.0e9 {
        s *= 10.0;
    }
    s
}

pub fn to_las(input: &Path, output: &Path) -> Result<Converted> {
    // pass 1: raw bounds and count
    let (mut n, mut skipped) = (0u64, 0u64);
    let (mut lo, mut hi) = ([f64::INFINITY; 3], [f64::NEG_INFINITY; 3]);
    for_each(input, &mut |p| {
        n += 1;
        for (i, v) in [p.0, p.1, p.2].iter().enumerate() {
            lo[i] = lo[i].min(*v);
            hi[i] = hi[i].max(*v);
        }
    }, &mut skipped)?;
    if n == 0 {
        return Err("no readable points in the file".into());
    }
    // geographic degrees? then project to the UTM zone of the centre
    let geographic = declares_geographic(input) && lo[0] >= -180.0 && hi[0] <= 180.0 && lo[1] >= -90.0 && hi[1] <= 90.0 && (hi[0] - lo[0]) < 30.0 && (hi[1] - lo[1]) < 30.0 && (hi[0] - lo[0]) > 0.0;
    let mut proj: Option<Utm> = None;
    let mut epsg = None;
    let (mut min, mut max) = (lo, hi);
    if geographic {
        let (clat, clon) = ((lo[1] + hi[1]) / 2.0, (lo[0] + hi[0]) / 2.0);
        if clat.abs() > 84.0 {
            return Err("polar data needs a projected coordinate system; export in a polar stereographic or local metric CRS".into());
        }
        let (zone, north) = (utm_zone(clon), clat >= 0.0);
        let u = Utm::new(zone, north);
        epsg = Some(utm_epsg(zone, north));
        let (mut plo, mut phi) = ([f64::INFINITY; 2], [f64::NEG_INFINITY; 2]);
        let mut dummy = 0;
        for_each(input, &mut |p| {
            let (e, nn) = u.forward(p.1, p.0);
            plo[0] = plo[0].min(e);
            phi[0] = phi[0].max(e);
            plo[1] = plo[1].min(nn);
            phi[1] = phi[1].max(nn);
        }, &mut dummy)?;
        min = [plo[0], plo[1], lo[2]];
        max = [phi[0], phi[1], hi[2]];
        proj = Some(u);
    }
    let off = [min[0].floor(), min[1].floor(), min[2].floor()];
    let scale = [pick_scale(max[0] - off[0], 0.001), pick_scale(max[1] - off[1], 0.001), pick_scale(max[2] - off[2], 0.001)];
    let mut vlrs = Vec::new();
    if let Some(e) = epsg {
        let mut gk = Vec::new();
        for v in [1u16, 1, 0, 2, 1024, 0, 1, 1, 3072, 0, 1, e as u16] {
            gk.extend_from_slice(&v.to_le_bytes());
        }
        let mut v = vec![0u8; 54];
        v[2..17].copy_from_slice(b"LASF_Projection");
        v[18..20].copy_from_slice(&34735u16.to_le_bytes());
        v[20..22].copy_from_slice(&(gk.len() as u16).to_le_bytes());
        v.extend_from_slice(&gk);
        vlrs = v;
    }
    let mut w = BufWriter::with_capacity(8 << 20, File::create(output)?);
    let nvlr = if vlrs.is_empty() { 0 } else { 1 };
    w.write_all(&las_header(n, off, scale, min, max, nvlr, (227 + vlrs.len()) as u32))?;
    w.write_all(&vlrs)?;
    let mut err: Option<std::io::Error> = None;
    let mut dummy = 0;
    for_each(input, &mut |p| {
        let (x, y) = match &proj {
            Some(u) => u.forward(p.1, p.0),
            None => (p.0, p.1),
        };
        let q = |v: f64, i: usize| (((v - off[i]) / scale[i]).round() as i64).clamp(i32::MIN as i64, i32::MAX as i64) as i32;
        let mut rec = [0u8; 20];
        rec[0..4].copy_from_slice(&q(x, 0).to_le_bytes());
        rec[4..8].copy_from_slice(&q(y, 1).to_le_bytes());
        rec[8..12].copy_from_slice(&q(p.2, 2).to_le_bytes());
        rec[14] = 0x09; // return 1 of 1
        rec[15] = p.3;
        if err.is_none() {
            if let Err(e) = w.write_all(&rec) {
                err = Some(e);
            }
        }
    }, &mut dummy)?;
    if let Some(e) = err {
        return Err(e.into());
    }
    w.flush()?;
    Ok(Converted { points: n, skipped, epsg, reprojected: proj.is_some() })
}
