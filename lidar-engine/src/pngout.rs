use crate::{Image, Result};
use std::fs::File;
use std::io::BufWriter;
use std::path::Path;

#[derive(Clone, Copy, Debug)]
pub enum PngQuality {
    /// Fast encode, bigger file (previews).
    Fast,
    /// Balanced.
    Balanced,
    /// Smallest file, slowest.
    Best,
}

pub fn write_png(path: &Path, img: &Image, q: PngQuality) -> Result<()> {
    let f = BufWriter::with_capacity(1 << 20, File::create(path)?);
    let mut enc = png::Encoder::new(f, img.w as u32, img.h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.set_compression(match q {
        PngQuality::Fast => png::Compression::Fast,
        PngQuality::Balanced => png::Compression::Balanced,
        PngQuality::Best => png::Compression::High,
    });
    enc.set_filter(png::Filter::Adaptive);
    let mut w = enc.write_header()?;
    w.write_image_data(&img.rgb)?;
    Ok(())
}
