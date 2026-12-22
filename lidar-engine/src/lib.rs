//! LiDAR engine spike: point cloud / DEM in, hillshade / slope / local relief /
//! tinted elevation / contour PNGs out.
//!
//! Design notes
//! * Ingest once -> `Dem` (cacheable). Every layer is a cheap render from the `Dem`.
//! * Point clouds are streamed: parallel LAZ decode -> lock-free atomic binning,
//!   so memory is bounded by the grid, never by the file size.
//! * Nothing here depends on threads-only features beyond rayon, and no GDAL/PROJ,
//!   so the same code can later be built for WebAssembly.

pub mod accum;
pub mod contour;
#[cfg(feature = "native")]
pub mod convert;
pub mod geo;
pub mod fill;
pub mod ground;
pub mod las;
pub mod layers;
pub mod par;
#[cfg(target_arch = "wasm32")]
pub mod wasm;

#[cfg(feature = "native")]
pub mod accounts;
#[cfg(feature = "native")]
pub mod dem;
#[cfg(feature = "native")]
pub mod grids;
#[cfg(feature = "native")]
pub mod pngout;
#[cfg(feature = "native")]
pub mod server;
#[cfg(feature = "native")]
pub mod synth;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// A gridded elevation model. Row 0 is the NORTH edge. `data` is NaN where unknown.
#[derive(Clone)]
pub struct Dem {
    pub w: usize,
    pub h: usize,
    /// Cell size in CRS units (x, y).
    pub res_x: f64,
    pub res_y: f64,
    /// Coordinates of the outer west edge / north edge of the grid.
    pub min_x: f64,
    pub max_y: f64,
    /// Cell size in METRES (differs from res_* for geographic CRS), used for slope.
    pub metric_x: f64,
    pub metric_y: f64,
    pub epsg: Option<u32>,
    pub data: Vec<f32>,
}

impl Dem {
    pub fn idx(&self, x: usize, y: usize) -> usize {
        y * self.w + x
    }
    pub fn valid_count(&self) -> usize {
        self.data.iter().filter(|v| v.is_finite()).count()
    }
    pub fn z_range(&self) -> (f32, f32) {
        let mut lo = f32::INFINITY;
        let mut hi = f32::NEG_INFINITY;
        for &v in &self.data {
            if v.is_finite() {
                lo = lo.min(v);
                hi = hi.max(v);
            }
        }
        (lo, hi)
    }
}

/// Simple RGB8 image.
pub struct Image {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
}
