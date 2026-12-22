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
    let mut num_points = u32le(&h, 107) as u64;
    if version.1 >= 4 && n >= 375 {
        let n64 = u64le(&h, 247);
        if n64 > 0 {
            num_points = n64;
        }
    }
    let scale = [f64le(&h, 131), f64le(&h, 139), f64le(&h, 147)];
    let offset = [f64le(&h, 155), f64le(&h, 163), f64le(&h, 171)];
    let max = [f64le(&h, 179), f64le(&h, 195), f64le(&h, 211)];
    let min = [f64le(&h, 187), f64le(&h, 203), f64le(&h, 219)];
    if scale.iter().any(|s| !(*s > 0.0)) {
        return Err("invalid LAS scale factors".into());
    }

    let mut laz = None;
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
    Ok((
        LasInfo { version, point_format, record_len, compressed, num_points, scale, offset, min, max, data_offset, epsg, wkt },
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
                let n = (self.remaining as usize).min(max_points);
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
