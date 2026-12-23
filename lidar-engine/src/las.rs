//! Minimal LAS/LAZ reader: header + VLR parsing and streaming (parallel) decode of
//! raw point records. Handles LAS 1.0-1.4, point formats 0-10, LAZ via the `laz` crate.

use crate::Result;
#[cfg(feature = "native")]
use std::fs::File;
#[cfg(feature = "native")]
use std::io::BufReader;
use std::io::{Read, Seek, SeekFrom};
#[cfg(feature = "native")]
use std::path::Path;

#[derive(Debug, Clone)]
pub struct LasInfo {
    pub version: (u8, u8),
    pub point_format: u8,
    pub record_len: usize,
    pub compressed: bool,
    pub num_points: u64,
    pub scale: [f64; 3],
    pub offset: [f64; 3],
    pub min: [f64; 3],
    pub max: [f64; 3],
    pub data_offset: u64,
    pub epsg: Option<u32>,
    pub wkt: Option<String>,
    /// LAS 1.4: absolute offset and count of extended VLRs (USGS stores the CRS WKT there)
    pub evlr_start: u64,
    pub num_evlrs: u32,
    /// Metres per horizontal / vertical CRS unit (1.0 = metres; 0.3048 = foot, 0.3048006 = US survey foot)
    pub h_unit_m: f64,
    pub v_unit_m: f64,
}

fn u16le(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32le(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64le(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn f64le(b: &[u8], o: usize) -> f64 {
    f64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Parse the header and VLRs. Returns the info plus the LAZ VLR (if compressed).
pub fn read_info<R: Read + Seek>(r: &mut R) -> Result<(LasInfo, Option<laz::LazVlr>)> {
    r.seek(SeekFrom::Start(0))?;
    let mut h = vec![0u8; 375];
    let n = r.read(&mut h)?;
    if n < 227 || &h[0..4] != b"LASF" {
        return Err("not a LAS/LAZ file (missing LASF signature)".into());
    }
    let version = (h[24], h[25]);
    let header_size = u16le(&h, 94) as usize;
    let data_offset = u32le(&h, 96) as u64;
    let num_vlrs = u32le(&h, 100);
    let fmt_byte = h[104];
    let compressed = fmt_byte & 0x80 != 0;
    let point_format = fmt_byte & 0x3f;
    let record_len = u16le(&h, 105) as usize;
    // the record length must fit the point format (+ a bounded number of extra bytes): a corrupted value would
    // otherwise turn into multi-hundred-GB buffer allocations
    const MIN_LEN: [usize; 11] = [20, 28, 26, 34, 57, 63, 30, 36, 38, 59, 67];
    if point_format as usize >= MIN_LEN.len() {
        return Err(format!("unsupported or corrupt LAS point format {point_format}").into());
    }
    let min_len = MIN_LEN[point_format as usize];
    if record_len < min_len || record_len > min_len + 4096 {
        return Err(format!("corrupt LAS header: record length {record_len} does not fit point format {point_format}").into());
    }
    let mut num_points = u32le(&h, 107) as u64;
    if version.1 >= 4 && n >= 375 {
        let n64 = u64le(&h, 247);
        if n64 > 0 {
            num_points = n64;
        }
    }
    let (mut evlr_start, mut num_evlrs) = (0u64, 0u32);
    if version.1 >= 4 && n >= 375 {
        evlr_start = u64le(&h, 235);
        num_evlrs = u32le(&h, 243);
    }
    let scale = [f64le(&h, 131), f64le(&h, 139), f64le(&h, 147)];
    let offset = [f64le(&h, 155), f64le(&h, 163), f64le(&h, 171)];
    let max = [f64le(&h, 179), f64le(&h, 195), f64le(&h, 211)];
    let min = [f64le(&h, 187), f64le(&h, 203), f64le(&h, 219)];
    if scale.iter().any(|s| !(*s > 0.0)) {
        return Err("invalid LAS scale factors".into());
    }
    if !min.iter().chain(max.iter()).chain(offset.iter()).all(|v| v.is_finite() && v.abs() < 1.0e12) {
        return Err("LAS header bounds are not valid numbers (corrupt file?)".into());
    }

    let mut laz = None;
    let (mut h_unit_m, mut v_unit_m) = (1.0f64, 1.0f64);
    let mut epsg = None;
    let mut wkt = None;
    r.seek(SeekFrom::Start(header_size as u64))?;
    for _ in 0..num_vlrs {
        let mut vh = [0u8; 54];
        r.read_exact(&mut vh)?;
        let user = String::from_utf8_lossy(&vh[2..18]).trim_end_matches('\0').to_string();
        let rec_id = u16le(&vh, 18);
        let len = u16le(&vh, 20) as usize;
        let mut data = vec![0u8; len];
        r.read_exact(&mut data)?;
        match (user.as_str(), rec_id) {
            ("laszip encoded", 22204) => laz = Some(laz::LazVlr::from_buffer(&data)?),
            ("LASF_Projection", 34735) if data.len() >= 8 => {
                let nkeys = u16le(&data, 6) as usize;
                for k in 0..nkeys {
                    let o = 8 + k * 8;
                    if o + 8 > data.len() {
                        break;
                    }
                    let key = u16le(&data, o);
                    let loc = u16le(&data, o + 2);
                    let val = u16le(&data, o + 6);
                    // ProjectedCSTypeGeoKey=3072, GeographicTypeGeoKey=2048
                    if loc == 0 && key == 3076 {
                        h_unit_m = linear_unit_code(val).unwrap_or(h_unit_m); // ProjLinearUnitsGeoKey
                    }
                    if loc == 0 && key == 4099 {
                        v_unit_m = linear_unit_code(val).unwrap_or(v_unit_m); // VerticalUnitsGeoKey
                    }
                    if loc == 0 && (key == 3072 || (key == 2048 && epsg.is_none())) && val != 32767 {
                        epsg = Some(val as u32);
                    }
                }
            }
            ("LASF_Projection", 2112) => {
                wkt = Some(String::from_utf8_lossy(&data).trim_end_matches('\0').to_string())
            }
            _ => {}
        }
    }
    if compressed && laz.is_none() {
        return Err("LAZ file without a laszip VLR".into());
    }
    if wkt.is_some() && epsg.is_none() {
        epsg = wkt.as_deref().and_then(epsg_from_wkt);
    }
    let geokey_units = h_unit_m != 1.0 || v_unit_m != 1.0;
    if !geokey_units {
        if let Some(w) = &wkt {
            let (h, v) = units_from_wkt(w);
            h_unit_m = h.unwrap_or(1.0);
            v_unit_m = v.unwrap_or(h_unit_m);
        }
    }
    // LAS 1.4: the CRS is usually a WKT record in the EVLR block at the end of the file. A truncated file simply has none.
    if epsg.is_none() && num_evlrs > 0 && evlr_start > 0 {
        let mut buf = Vec::new();
        if r.seek(SeekFrom::Start(evlr_start)).is_ok() && r.take(2 << 20).read_to_end(&mut buf).is_ok() {
            let (e, w) = parse_projection_evlrs(&buf, num_evlrs);
            epsg = e;
            if wkt.is_none() {
                wkt = w;
            }
            if !geokey_units {
                if let Some(w) = &wkt {
                    let (h, v) = units_from_wkt(w);
                    h_unit_m = h.unwrap_or(1.0);
                    v_unit_m = v.unwrap_or(h_unit_m);
                }
            }
        }
    }
    Ok((
        LasInfo { version, point_format, record_len, compressed, num_points, scale, offset, min, max, data_offset, epsg, wkt, evlr_start, num_evlrs, h_unit_m, v_unit_m },
        laz,
    ))
}

/// Byte layout of the fields we use, by point format.
#[derive(Clone, Copy)]
pub struct Layout {
    pub class_off: usize,
    pub ret_off: usize,
    pub legacy: bool,
}
impl Layout {
    pub fn for_format(fmt: u8) -> Self {
        if fmt <= 5 {
            Layout { class_off: 15, ret_off: 14, legacy: true }
        } else {
            Layout { class_off: 16, ret_off: 14, legacy: false }
        }
    }
    #[inline(always)]
    pub fn class(&self, rec: &[u8]) -> u8 {
        if self.legacy { rec[self.class_off] & 0x1f } else { rec[self.class_off] }
    }
    /// (return number, number of returns)
    #[inline(always)]
    pub fn returns(&self, rec: &[u8]) -> (u8, u8) {
        let b = rec[self.ret_off];
        if self.legacy { (b & 7, (b >> 3) & 7) } else { (b & 15, b >> 4) }
    }
}

#[inline(always)]
pub fn xyz(rec: &[u8], info: &LasInfo) -> (f64, f64, f64) {
    let x = i32::from_le_bytes([rec[0], rec[1], rec[2], rec[3]]) as f64 * info.scale[0] + info.offset[0];
    let y = i32::from_le_bytes([rec[4], rec[5], rec[6], rec[7]]) as f64 * info.scale[1] + info.offset[1];
    let z = i32::from_le_bytes([rec[8], rec[9], rec[10], rec[11]]) as f64 * info.scale[2] + info.offset[2];
    (x, y, z)
}

/// GeoTIFF linear-unit codes (ProjLinearUnitsGeoKey / VerticalUnitsGeoKey) -> metres per unit.
pub fn linear_unit_code(code: u16) -> Option<f64> {
    match code {
        9001 => Some(1.0),
        9002 => Some(0.3048),            // international foot
        9003 => Some(1200.0 / 3937.0),   // US survey foot
        9005 => Some(0.3047972654),      // Clarke's foot
        9030 => Some(1852.0),            // nautical mile
        9036 => Some(1000.0),            // kilometre
        _ => None,
    }
}

/// (horizontal, vertical) metres-per-unit from a WKT string; only the depth-1 UNIT of the projected / vertical CRS counts
/// (not the angular unit of the geographic base CRS nested inside).
pub fn units_from_wkt(wkt: &str) -> (Option<f64>, Option<f64>) {
    fn section_unit(wkt: &str, keys: &[&str]) -> Option<f64> {
        let bytes = wkt.as_bytes();
        for key in keys {
            let Some(start) = wkt.find(key) else { continue };
            let mut depth = 0i32;
            let mut i = start;
            while i < bytes.len() {
                match bytes[i] {
                    b'[' | b'(' => depth += 1,
                    b']' | b')' => {
                        depth -= 1;
                        if depth == 0 {
                            return None;
                        }
                    }
                    _ => {}
                }
                if depth == 1 {
                    for u in ["UNIT[", "LENGTHUNIT["] {
                        if wkt[i..].starts_with(u) {
                            // UNIT["name",factor,...]
                            let rest = &wkt[i + u.len()..];
                            if let Some(c) = rest.find(',') {
                                let num: String = rest[c + 1..].chars().take_while(|ch| ch.is_ascii_digit() || *ch == '.' || *ch == 'e' || *ch == 'E' || *ch == '-').collect();
                                if let Ok(f) = num.parse::<f64>() {
                                    return Some(f);
                                }
                            }
                        }
                    }
                }
                i += 1;
            }
        }
        None
    }
    (section_unit(wkt, &["PROJCS[", "PROJCRS[", "PROJECTEDCRS["]), section_unit(wkt, &["VERT_CS[", "VERTCRS[", "VERTICALCRS["]))
}

/// EPSG code of the HORIZONTAL CRS in a WKT string (WKT1 `AUTHORITY["EPSG","n"]` or WKT2 `ID["EPSG",n]`).
/// For compound CRSs (horizontal + vertical) the horizontal part is used, not the trailing vertical one.
pub fn epsg_from_wkt(wkt: &str) -> Option<u32> {
    let bytes = wkt.as_bytes();
    // prefer a projected CRS, else geographic
    for key in ["PROJCS[", "PROJCRS[", "PROJECTEDCRS[", "GEOGCS[", "GEOGCRS[", "GEODETICCRS["] {
        let Some(start) = wkt.find(key) else { continue };
        let mut depth = 0i32;
        let mut end = None;
        for (i, &c) in bytes.iter().enumerate().skip(start) {
            match c {
                b'[' | b'(' => depth += 1,
                b']' | b')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let section = &wkt[start..end.unwrap_or(wkt.len())];
        // the CRS's own identifier is the LAST one inside its brackets (children's come first)
        let mut best = None;
        for pat in ["AUTHORITY[\"EPSG\",\"", "ID[\"EPSG\","] {
            let mut from = 0;
            while let Some(i) = section[from..].find(pat) {
                let j = from + i + pat.len();
                let digits: String = section[j..].chars().take_while(|c| c.is_ascii_digit()).collect();
                if let Ok(n) = digits.parse::<u32>() {
                    if best.map(|(pos, _)| from + i > pos).unwrap_or(true) {
                        best = Some((from + i, n));
                    }
                }
                from = j;
            }
        }
        if let Some((_, n)) = best {
            return Some(n);
        }
    }
    None
}

/// Parse the projection records inside an EVLR block (bytes starting at the first EVLR header).
pub fn parse_projection_evlrs(data: &[u8], count: u32) -> (Option<u32>, Option<String>) {
    let (mut pos, mut epsg, mut wkt) = (0usize, None, None);
    for _ in 0..count {
        if pos + 60 > data.len() {
            break;
        }
        let user = String::from_utf8_lossy(&data[pos + 2..pos + 18]).trim_end_matches('\0').to_string();
        let rec = u16le(data, pos + 18);
        let len = u64le(data, pos + 20) as usize;
        let body = pos + 60;
        if body + len > data.len() {
            break;
        }
        if user == "LASF_Projection" && rec == 2112 {
            let w = String::from_utf8_lossy(&data[body..body + len]).trim_end_matches('\0').to_string();
            epsg = epsg_from_wkt(&w).or(epsg);
            wkt = Some(w);
        }
        pos = body + len;
    }
    (epsg, wkt)
}

/// Decode only what DEM building needs (X/Y/Z/class/returns); skips intensity, GPS time, RGB...
/// on layered (LAS 1.4) LAZ. No effect on LAZ v2.
pub fn fast_selection() -> laz::DecompressionSelection {
    laz::DecompressionSelection::xy_returns_channel().decompress_z().decompress_classification()
}

/// (compressed byte count, point count) for every chunk, from a parsed chunk table.
pub fn chunk_entries(table: &laz::laszip::ChunkTable, vlr: &laz::LazVlr, num_points: u64) -> Vec<(u64, u64)> {
    let cs = vlr.chunk_size() as u64;
    let mut left = num_points;
    let mut out = Vec::with_capacity(table.len());
    for e in table.as_ref() {
        // fixed-size tables don't carry a trustworthy count for the last chunk
        let pts = if vlr.uses_variable_size_chunks() { e.point_count } else { cs.min(left) };
        out.push((e.byte_count, pts));
        left = left.saturating_sub(pts);
    }
    out
}

/// Decode ONE LAZ chunk from its compressed bytes into `dst` (pts * record_len bytes).
/// Pure function over byte slices: used by the native reader (after `pread`) and by the
/// browser build (after `File.slice(...).arrayBuffer()`).
pub fn decode_chunk(vlr: &laz::LazVlr, sel: laz::DecompressionSelection, chunk: &[u8], pts: u64, dst: &mut [u8]) -> Result<()> {
    // Build a tiny self-contained LAZ stream: [u64 offset to table][chunk bytes][1-entry chunk table]
    let bytes = chunk.len() as u64;
    let mut cbuf = Vec::with_capacity(8 + chunk.len() + 64);
    cbuf.extend_from_slice(&(8 + bytes).to_le_bytes());
    cbuf.extend_from_slice(chunk);
    let mut t = laz::laszip::ChunkTable::with_capacity(1);
    t.push(laz::laszip::ChunkTableEntry { point_count: pts, byte_count: bytes });
    t.write_to(&mut cbuf, vlr)?;
    let mut d = laz::LasZipDecompressor::selective(std::io::Cursor::new(&cbuf[..]), vlr.clone(), sel)?;
    d.decompress_many(dst)?;
    Ok(())
}

/// Random-access, parallel LAZ chunk decoder. Each LAZ chunk is an independent
/// arithmetic-coded stream, so any subset of chunks can be decoded on any thread.
/// This is what makes strided "instant preview" sampling and (later) HTTP-range /
/// browser `File.slice` streaming possible.
#[cfg(feature = "native")]
pub struct ChunkIndex {
    vlr: laz::LazVlr,
    sel: laz::DecompressionSelection,
    file: File,
    /// (absolute file offset, compressed bytes, points) per chunk
    pub chunks: Vec<(u64, u64, u64)>,
    rec_len: usize,
}

#[cfg(feature = "native")]
impl ChunkIndex {
    pub fn open(path: &Path, info: &LasInfo, vlr: laz::LazVlr, fast: bool) -> Result<Self> {
        let mut f = File::open(path)?;
        f.seek(SeekFrom::Start(info.data_offset))?;
        let table = laz::laszip::ChunkTable::read_from(&mut f, &vlr)?;
        let start = f.stream_position()?;
        let mut chunks = Vec::with_capacity(table.len());
        let mut off = start;
        for (bytes, pts) in chunk_entries(&table, &vlr, info.num_points) {
            chunks.push((off, bytes, pts));
            off += bytes;
        }
        let sel = if fast { fast_selection() } else { laz::DecompressionSelection::all() };
        Ok(ChunkIndex { vlr, sel, file: f, chunks, rec_len: info.record_len })
    }

    fn read_at(&self, buf: &mut [u8], off: u64) -> std::io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileExt;
            self.file.read_exact_at(buf, off)
        }
        #[cfg(not(unix))]
        {
            compile_error!("spike: unix pread only");
        }
    }

    /// Decode the listed chunks (in parallel) into `out`, concatenated in order.
    pub fn decode(&self, ids: &[usize], out: &mut Vec<u8>) -> Result<usize> {
        use rayon::prelude::*;
        let total: u64 = ids.iter().map(|&i| self.chunks[i].2).sum();
        out.resize(total as usize * self.rec_len, 0);
        let mut slices: Vec<&mut [u8]> = Vec::with_capacity(ids.len());
        let mut rest: &mut [u8] = &mut out[..];
        for &i in ids {
            let (a, b) = rest.split_at_mut(self.chunks[i].2 as usize * self.rec_len);
            slices.push(a);
            rest = b;
        }
        ids.par_iter().zip(slices.into_par_iter()).try_for_each(|(&i, dst)| -> Result<()> {
            let (off, bytes, pts) = self.chunks[i];
            let mut cbuf = vec![0u8; bytes as usize];
            self.read_at(&mut cbuf, off)?;
            decode_chunk(&self.vlr, self.sel, &cbuf, pts, dst)?;
            Ok(())
        })?;
        Ok(total as usize)
    }
}

#[cfg(feature = "native")]
enum Source {
    Raw(BufReader<File>),
    Laz(ChunkIndex),
}

/// Streaming reader: hands out batches of raw point records.
#[cfg(feature = "native")]
pub struct PointReader {
    pub info: LasInfo,
    src: Source,
    remaining: u64,
    next_chunk: usize,
    stride: usize,
}

#[cfg(feature = "native")]
impl PointReader {
    /// `fast`: for layered LAZ (point formats 6+) skip decoding attributes we never use
    /// (intensity, GPS time, RGB, scan angle...). No effect on LAZ v2 / plain LAS.
    pub fn open(path: &Path, fast: bool) -> Result<Self> {
        let f = File::open(path)?;
        let mut br = BufReader::with_capacity(8 << 20, f);
        let (info, vlr) = read_info(&mut br)?;
        br.seek(SeekFrom::Start(info.data_offset))?;
        if !info.compressed {
            let len = std::fs::metadata(path)?.len();
            if info.data_offset + info.num_points.saturating_mul(info.record_len as u64) > len {
                return Err("file is truncated: the header promises more points than the file contains".into());
            }
        }
        let remaining = info.num_points;
        let src = if info.compressed {
            Source::Laz(ChunkIndex::open(path, &info, vlr.unwrap(), fast)?)
        } else {
            Source::Raw(br)
        };
        Ok(PointReader { info, src, remaining, next_chunk: 0, stride: 1 })
    }

    /// Decode only every `k`-th chunk (LAZ only): ~k-times faster, coarse coverage. 1 = everything.
    pub fn set_preview_stride(&mut self, k: usize) {
        if matches!(self.src, Source::Laz(_)) {
            self.stride = k.max(1);
        }
    }
    /// Approximate number of points that will actually be read.
    pub fn planned_points(&self) -> u64 {
        match &self.src {
            Source::Laz(ci) => ci.chunks.iter().step_by(self.stride).map(|c| c.2).sum(),
            Source::Raw(_) => self.info.num_points,
        }
    }

    /// Fill `buf` with up to ~`max_points` records. Returns the number read (0 = done).
    pub fn read_batch(&mut self, buf: &mut Vec<u8>, max_points: usize) -> Result<usize> {
        match &mut self.src {
            Source::Raw(r) => {
                let n = (self.remaining as usize).min(max_points).min((256 << 20) / self.info.record_len.max(1)).max(1).min(self.remaining as usize);
                if n == 0 {
                    return Ok(0);
                }
                buf.resize(n * self.info.record_len, 0);
                r.read_exact(&mut buf[..])?;
                self.remaining -= n as u64;
                Ok(n)
            }
            Source::Laz(ci) => {
                let mut ids = Vec::new();
                let mut pts = 0usize;
                while self.next_chunk < ci.chunks.len() && pts < max_points {
                    pts += ci.chunks[self.next_chunk].2 as usize;
                    ids.push(self.next_chunk);
                    self.next_chunk += self.stride;
                }
                if ids.is_empty() {
                    return Ok(0);
                }
                ci.decode(&ids, buf)
            }
        }
    }
}

/// Read adapter that pretends not to be seekable, so the LAZ decoder skips the chunk table
/// (which is missing in a truncated file) and decodes chunks sequentially.
#[cfg(feature = "native")]
struct NoSeek<R>(R);
#[cfg(feature = "native")]
impl<R: Read> Read for NoSeek<R> {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(b)
    }
}
#[cfg(feature = "native")]
impl<R> Seek for NoSeek<R> {
    fn seek(&mut self, _: SeekFrom) -> std::io::Result<u64> {
        Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "not seekable"))
    }
}

/// Recover every decodable point from a (possibly truncated) LAZ and write an uncompressed LAS.
/// Returns (points recovered, points the header declared). Single-threaded: a repair tool, not the fast path.
#[cfg(feature = "native")]
pub fn salvage(input: &Path, output: &Path) -> Result<(u64, u64)> {
    use std::io::Write;
    let mut f = File::open(input)?;
    let (info, vlr) = read_info(&mut f)?;
    let Some(vlr) = vlr else { return Err("not a LAZ file (nothing to salvage)".into()) };
    // header + VLRs, minus the laszip VLR
    f.seek(SeekFrom::Start(0))?;
    let mut head = vec![0u8; info.data_offset as usize];
    f.read_exact(&mut head)?;
    let hsize = u16::from_le_bytes([head[94], head[95]]) as usize;
    let nvlr = u32::from_le_bytes(head[100..104].try_into().unwrap());
    let mut kept: Vec<u8> = Vec::new();
    let (mut pos, mut kept_n) = (hsize, 0u32);
    for _ in 0..nvlr {
        let len = u16::from_le_bytes([head[pos + 20], head[pos + 21]]) as usize;
        let rec = u16::from_le_bytes([head[pos + 18], head[pos + 19]]);
        let user = &head[pos + 2..pos + 18];
        let is_laz = rec == 22204 && user.starts_with(b"laszip encoded");
        if !is_laz {
            kept.extend_from_slice(&head[pos..pos + 54 + len]);
            kept_n += 1;
        }
        pos += 54 + len;
    }
    f.seek(SeekFrom::Start(info.data_offset))?;
    let mut dec = laz::LasZipDecompressor::new(NoSeek(BufReader::with_capacity(8 << 20, f)), vlr)?;
    let rec = info.record_len;
    let mut out = std::io::BufWriter::with_capacity(8 << 20, File::create(output)?);
    out.write_all(&vec![0u8; hsize + kept.len()])?; // placeholder, rewritten below
    let batch = 50_000usize;
    let mut buf = vec![0u8; batch * rec];
    let mut got = 0u64;
    'outer: while got < info.num_points {
        let n = (batch as u64).min(info.num_points - got) as usize;
        // fast path: whole batch; on error fall back to point-by-point to keep every good point
        if dec.decompress_many(&mut buf[..n * rec]).is_ok() {
            out.write_all(&buf[..n * rec])?;
            got += n as u64;
        } else {
            // the stream state after a failed batch is unreliable, so stop here (loses < one batch)
            break 'outer;
        }
    }
    out.flush()?;
    // rewrite header: uncompressed, no laszip VLR, true point count
    let mut h = head[..hsize].to_vec();
    h[104] = info.point_format;
    h[100..104].copy_from_slice(&kept_n.to_le_bytes());
    h[96..100].copy_from_slice(&((hsize + kept.len()) as u32).to_le_bytes());
    if info.version.1 >= 4 && hsize >= 375 {
        h[247..255].copy_from_slice(&got.to_le_bytes());
        h[235..243].copy_from_slice(&0u64.to_le_bytes()); // no EVLRs
        h[243..247].copy_from_slice(&0u32.to_le_bytes());
        let legacy = if info.point_format <= 5 && got <= u32::MAX as u64 { got as u32 } else { 0 };
        h[107..111].copy_from_slice(&legacy.to_le_bytes());
    } else {
        h[107..111].copy_from_slice(&(got.min(u32::MAX as u64) as u32).to_le_bytes());
    }
    let mut file = out.into_inner().map_err(|e| e.to_string())?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&h)?;
    file.write_all(&kept)?;
    Ok((got, info.num_points))
}

/// Compress an uncompressed LAS into a valid LAZ (parallel). Used to build realistic benchmark files from real data.
#[cfg(feature = "native")]
pub fn recompress(input: &Path, output: &Path) -> Result<u64> {
    use std::io::Write;
    let mut f = File::open(input)?;
    let (info, _) = read_info(&mut f)?;
    if info.compressed {
        return Err("input is already compressed".into());
    }
    f.seek(SeekFrom::Start(0))?;
    let mut head = vec![0u8; info.data_offset as usize];
    f.read_exact(&mut head)?;
    let hsize = u16::from_le_bytes([head[94], head[95]]) as usize;
    let items = laz::LazItemRecordBuilder::default_for_point_format_id(info.point_format, 0)?;
    let vlr = laz::LazVlr::from_laz_items(items);
    let mut vd = Vec::new();
    vlr.write_to(&mut vd)?;
    let mut lv = vec![0u8; 54];
    lv[2..16].copy_from_slice(b"laszip encoded");
    lv[18..20].copy_from_slice(&22204u16.to_le_bytes());
    lv[20..22].copy_from_slice(&(vd.len() as u16).to_le_bytes());
    lv.extend_from_slice(&vd);
    let mut h = head[..hsize].to_vec();
    let existing = head[hsize..].to_vec();
    let nvlr = u32::from_le_bytes(h[100..104].try_into().unwrap()) + 1;
    h[100..104].copy_from_slice(&nvlr.to_le_bytes());
    h[104] = info.point_format | 0x80;
    h[96..100].copy_from_slice(&((hsize + existing.len() + lv.len()) as u32).to_le_bytes());
    let mut bw = std::io::BufWriter::with_capacity(8 << 20, File::create(output)?);
    bw.write_all(&h)?;
    bw.write_all(&existing)?;
    bw.write_all(&lv)?;
    let mut comp = laz::ParLasZipCompressor::new(bw, vlr)?;
    let rec = info.record_len;
    let mut buf = vec![0u8; 2_000_000 * rec];
    let mut left = info.num_points;
    while left > 0 {
        let n = (2_000_000u64).min(left) as usize;
        f.read_exact(&mut buf[..n * rec])?;
        comp.compress_many(&buf[..n * rec])?;
        left -= n as u64;
    }
    comp.done()?;
    let mut w = comp.into_inner();
    w.flush()?;
    Ok(w.into_inner().map_err(|e| e.to_string())?.metadata()?.len())
}
