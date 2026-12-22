use clap::{Parser, Subcommand, ValueEnum};
use lidar_engine::dem::{BuildOpts, GroundMode, build_from_las};
use lidar_engine::layers::{self, Layer, RenderOpts};
use lidar_engine::pngout::{PngQuality, write_png};
use lidar_engine::{Dem, Result, contour, fill, grids, synth};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Parser)]
#[command(name = "lidar", about = "LiDAR -> DEM -> PNG engine (spike)")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Clone, Copy, ValueEnum)]
enum Ground {
    Class,
    Lowest,
    Surface,
}
#[derive(Clone, Copy, ValueEnum)]
enum Detail {
    Low,
    Medium,
    High,
    Ultra,
}

#[derive(Subcommand)]
enum Cmd {
    /// Generate a synthetic LAZ for benchmarking
    Gen {
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 20_000_000)]
        points: u64,
        #[arg(long, default_value_t = 1000.0)]
        size_m: f32,
        #[arg(long)]
        no_compress: bool,
        /// LAS point format: 1 (LAZ v2) or 6 (LAS 1.4, layered LAZ v3)
        #[arg(long, default_value_t = 1)]
        format: u8,
    },
    /// Decode-only throughput test (no binning)
    BenchDecode { input: PathBuf },
    /// Print LAS/LAZ header info
    Info { input: PathBuf },
    /// Ingest a point cloud / raster into a cached DEM (.ldem)
    Dem {
        input: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long)]
        res: Option<f64>,
        #[arg(long, value_enum, default_value = "class")]
        ground: Ground,
    },
    /// Render PNG layers from a point cloud (.las/.laz), raster (.tif/.asc) or cache (.ldem)
    Render {
        input: PathBuf,
        #[arg(long)]
        out_dir: PathBuf,
        /// comma list: hillshade,slope,lrm,tint,tintshaded,contours,all
        #[arg(long, default_value = "all")]
        layers: String,
        #[arg(long, value_enum, default_value = "medium")]
        detail: Detail,
        #[arg(long)]
        res: Option<f64>,
        #[arg(long, value_enum, default_value = "class")]
        ground: Ground,
        /// Instant preview: decode only every Nth LAZ chunk (e.g. 10)
        #[arg(long, default_value_t = 1)]
        preview: usize,
        /// Overlay contour lines on every layer
        #[arg(long)]
        contours: bool,
        /// Contour interval in metres (default: automatic)
        #[arg(long)]
        interval: Option<f32>,
        /// Output pixels per DEM cell (overrides --detail)
        #[arg(long)]
        scale: Option<usize>,
        #[arg(long, default_value_t = 120_000_000)]
        max_pixels: usize,
        /// Save the ingested DEM for instant re-rendering
        #[arg(long)]
        cache: Option<PathBuf>,
        #[arg(long)]
        zfactor: Option<f32>,
    },
}

fn rss_peak_mb() -> f64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("VmHWM")).map(|l| l.to_string()))
        .and_then(|l| l.split_whitespace().nth(1).and_then(|v| v.parse::<f64>().ok()))
        .map(|kb| kb / 1024.0)
        .unwrap_or(0.0)
}

fn mode(g: Ground) -> GroundMode {
    match g {
        Ground::Class => GroundMode::Class,
        Ground::Lowest => GroundMode::Lowest,
        Ground::Surface => GroundMode::Surface,
    }
}

fn load_dem(input: &Path, res: Option<f64>, g: Ground, preview: usize) -> Result<Dem> {
    let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let t = Instant::now();
    let mut d = match ext.as_str() {
        "las" | "laz" => build_from_las(input, &BuildOpts { res, mode: mode(g), preview_stride: preview, ..Default::default() })?,
        "tif" | "tiff" => grids::read_geotiff(input)?,
        "asc" => grids::read_asc(input)?,
        "ldem" => return grids::read_cache(input),
        other => return Err(format!("unsupported input format '.{other}' (spike supports las, laz, tif, asc, ldem)").into()),
    };
    let tf = Instant::now();
    let holes = fill::push_pull(&mut d.data, d.w, d.h);
    eprintln!("  fill : {} void cells ({:.1}%) in {:.2}s", holes, 100.0 * holes as f64 / d.data.len() as f64, tf.elapsed().as_secs_f64());
    eprintln!("  ingest total {:.2}s", t.elapsed().as_secs_f64());
    Ok(d)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Gen { out, points, size_m, no_compress, format } => {
            synth::generate(&out, points, size_m, !no_compress, format)?;
        }
        Cmd::BenchDecode { input } => {
            let mut r = lidar_engine::las::PointReader::open(&input, !std::env::var("FULL_DECODE").is_ok())?;
            let t = Instant::now();
            let (mut n, mut buf) = (0u64, Vec::new());
            loop {
                let k = r.read_batch(&mut buf, 4_000_000)?;
                if k == 0 { break; }
                n += k as u64;
            }
            let s = t.elapsed().as_secs_f64();
            eprintln!("  decode-only: {} pts in {:.2}s = {:.1} M pts/s, {:.0} MB/s compressed, {} rayon threads", n, s, n as f64 / 1e6 / s, std::fs::metadata(&input)?.len() as f64 / 1e6 / s, rayon::current_num_threads());
        }
        Cmd::Info { input } => {
            let mut f = std::fs::File::open(&input)?;
            let (i, _) = lidar_engine::las::read_info(&mut f)?;
            println!("{:#?}", i);
        }
        Cmd::Dem { input, out, res, ground } => {
            let t = Instant::now();
            let d = load_dem(&input, res, ground, 1)?;
            grids::write_cache(&out, &d)?;
            let (lo, hi) = d.z_range();
            eprintln!("  wrote {} ({}x{}, z {:.1}..{:.1}) total {:.2}s, peak RSS {:.0} MB", out.display(), d.w, d.h, lo, hi, t.elapsed().as_secs_f64(), rss_peak_mb());
        }
        Cmd::Render { input, out_dir, layers: lstr, detail, res, ground, preview, contours, interval, scale, max_pixels, cache, zfactor } => {
            let t_all = Instant::now();
            std::fs::create_dir_all(&out_dir)?;
            let dem = load_dem(&input, res, ground, preview)?;
            if let Some(c) = &cache {
                grids::write_cache(c, &dem)?;
            }
            let (mut sc, az, q, csm) = match detail {
                Detail::Low => (1, 1, PngQuality::Fast, 1.0f32),
                Detail::Medium => (1, 4, PngQuality::Balanced, 1.5),
                Detail::High => (2, 8, PngQuality::Balanced, 2.0),
                Detail::Ultra => (3, 16, PngQuality::Best, 2.0),
            };
            if let Some(s) = scale {
                sc = s.max(1);
            }
            while sc > 1 && dem.w * dem.h * sc * sc > max_pixels {
                sc -= 1;
            }
            let (lo, hi) = dem.z_range();
            eprintln!("  dem  : {}x{} cells, z {:.1}..{:.1} m, output scale x{} ({:.1} Mpx)", dem.w, dem.h, lo, hi, sc, (dem.w * dem.h * sc * sc) as f64 / 1e6);
            let t = Instant::now();
            let big = layers::upsample(&dem, sc);
            eprintln!("  upsample x{}: {:.2}s", sc, t.elapsed().as_secs_f64());
            let mut ro = RenderOpts { azimuths: az, ..Default::default() };
            if let Some(z) = zfactor {
                ro.zfactor = z;
            }
            let want: Vec<&str> = lstr.split(',').map(|s| s.trim()).collect();
            let all = want.contains(&"all");
            let has = |n: &str| all || want.contains(&n);
            let list: [(&str, Option<Layer>); 6] = [
                ("hillshade", Some(Layer::Hillshade)),
                ("slope", Some(Layer::Slope)),
                ("lrm", Some(Layer::LocalRelief)),
                ("tint", Some(Layer::Tint)),
                ("tintshaded", Some(Layer::TintShaded)),
                ("contours", None),
            ];
            // contours are computed once and reused across layers
            let need_contours = contours || has("contours");
            let mut segs = Vec::new();
            let mut style = contour::Style::for_scale(sc as f32);
            if need_contours {
                let t = Instant::now();
                let r = ((csm as f64 / big.metric_x).round() as usize).clamp(0, 12);
                let sm = layers::blur(&big.data, big.w, big.h, r, 3);
                let iv = interval.unwrap_or_else(|| layers::auto_interval(hi - lo, 30.0));
                let base = (lo / iv).floor() * iv;
                segs = contour::segments(&sm, big.w, big.h, iv, 5, base);
                style = contour::Style::for_scale(sc as f32);
                eprintln!("  contours: {} segments, interval {} m, {:.2}s", segs.len(), iv, t.elapsed().as_secs_f64());
            }
            // Layers are independent: render + contour + PNG-encode them concurrently
            // (PNG/deflate is single-threaded per image, so this is where the cores go).
            use rayon::prelude::*;
            let jobs: Vec<(&str, Option<Layer>)> = list.iter().filter(|(n, _)| has(n)).cloned().collect();
            let t_layers = Instant::now();
            jobs.par_iter().try_for_each(|(name, layer)| -> Result<()> {
                let t = Instant::now();
                let mut img = match layer {
                    Some(l) => layers::render(&big, *l, &ro),
                    None => {
                        let mut i = layers::render(&big, Layer::Hillshade, &ro);
                        i.rgb.iter_mut().for_each(|v| *v = 255 - (255 - *v) / 3); // pale base
                        i
                    }
                };
                let tr = t.elapsed().as_secs_f64();
                if need_contours && (contours || layer.is_none()) {
                    contour::draw(&mut img, &segs, &style);
                }
                let tc = t.elapsed().as_secs_f64();
                let path = out_dir.join(format!("{name}.png"));
                write_png(&path, &img, q)?;
                grids::write_world_file(&out_dir.join(format!("{name}.pgw")), &dem, sc)?;
                eprintln!("  {:<10} render {:.2}s  +contours {:.2}s  +png {:.2}s  -> {} ({:.1} MB)", name, tr, tc - tr, t.elapsed().as_secs_f64() - tc, path.display(), std::fs::metadata(&path)?.len() as f64 / 1e6);
                Ok(())
            })?;
            eprintln!("  layers wall {:.2}s", t_layers.elapsed().as_secs_f64());
            eprintln!("  TOTAL {:.2}s, peak RSS {:.0} MB", t_all.elapsed().as_secs_f64(), rss_peak_mb());
        }
    }
    Ok(())
}
