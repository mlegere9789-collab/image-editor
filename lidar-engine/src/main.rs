use clap::{Parser, Subcommand, ValueEnum};
use lidar_engine::dem::{BuildOpts, GroundMode, build_from_las};
use lidar_engine::layers::{self, Layer, RenderOpts};
use lidar_engine::pngout::{PngQuality, write_png};
use lidar_engine::accounts::{Role, Store};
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
    /// ground-classified points; unclassified data automatically falls back to lowest + ground filter
    Class,
    /// lowest point per cell, no filtering
    Lowest,
    /// lowest point per cell, then remove buildings/vegetation with a morphological ground filter
    Filtered,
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
enum AccountCmd {
    /// Create `admin` (Role::Admin) and `testlogin` (Role::Tester) with freshly generated passwords
    Init,
    /// List accounts (never shows passwords)
    List,
    /// Generate a new password for an existing or new account (old one stops working)
    Rotate { username: String, #[arg(long, default_value = "user")] role: String },
    /// Immediately block an account (e.g. if the shared tester login leaks)
    Disable { username: String },
    Enable { username: String },
    /// Check a username/password (reads the password from $LIDAR_PASSWORD)
    Check { username: String },
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the upload + job server (put it behind a TLS reverse proxy)
    Serve {
        #[arg(long, default_value = "127.0.0.1:8080")]
        addr: String,
        #[arg(long, default_value = "data/server")]
        data: PathBuf,
        #[arg(long, env = "LIDAR_ACCOUNTS", default_value = "data/accounts.json")]
        accounts: PathBuf,
        #[arg(long, default_value = "web")]
        static_dir: PathBuf,
        /// Trust X-Forwarded-For (only behind your own reverse proxy)
        #[arg(long)]
        trust_proxy: bool,
        #[arg(long, default_value_t = 1)]
        workers: usize,
        #[arg(long, default_value_t = 7200)]
        job_timeout_secs: u64,
        /// Let anyone create a free, email-verified account
        #[arg(long)]
        open_signup: bool,
        /// Public origin used in emailed links (https://your.domain)
        #[arg(long, default_value = "http://127.0.0.1:8080")]
        base_url: String,
        /// Stripe webhook signing secret (prefer the env var; never commit it)
        #[arg(long, env = "LIDAR_STRIPE_WEBHOOK_SECRET", hide_env_values = true)]
        stripe_webhook_secret: Option<String>,
        /// Stripe Payment Link URL for the Pro plan
        #[arg(long, env = "LIDAR_PAYMENT_LINK")]
        payment_link: Option<String>,
        /// Mail program that reads a full message on stdin, e.g. "sendmail -t"
        #[arg(long, env = "LIDAR_MAIL_COMMAND")]
        mail_command: Option<String>,
    },
    /// Manage accounts (hashes only are stored; plaintext is shown once)
    Accounts {
        #[arg(long, env = "LIDAR_ACCOUNTS", default_value = "data/accounts.json")]
        store: PathBuf,
        #[command(subcommand)]
        cmd: AccountCmd,
    },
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
    /// Recover all decodable points from a truncated/damaged LAZ into an uncompressed LAS
    Salvage {
        input: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Compress a LAS into a valid LAZ (builds realistic benchmark files from real data)
    Recompress {
        input: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Inspect a LAZ chunk table and decode the chunks fully present in the first `available` bytes,
    /// optionally verifying every point against an independently decoded LAS (e.g. from `salvage`)
    Chunks {
        input: PathBuf,
        #[arg(long)]
        available: Option<u64>,
        #[arg(long)]
        verify: Option<PathBuf>,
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
        /// Leave voids as NaN (for analysis; renders always fill)
        #[arg(long)]
        no_fill: bool,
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
        /// Refuse grids bigger than this many cells (memory guard)
        #[arg(long, default_value_t = 100_000_000)]
        max_cells: usize,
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
        Ground::Filtered => GroundMode::Filtered,
        Ground::Surface => GroundMode::Surface,
    }
}

fn load_dem(input: &Path, res: Option<f64>, g: Ground, preview: usize, max_cells: usize, fill_voids: bool, workdir: &Path) -> Result<Dem> {
    let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
    let t = Instant::now();
    if lidar_engine::convert::is_convertible(&ext) {
        let tmp = workdir.join("converted.las");
        let t0 = Instant::now();
        let c = lidar_engine::convert::to_las(input, &tmp)?;
        eprintln!("  convert: {} points{}{} in {:.1}s", c.points, if c.skipped > 0 { format!(" ({} unreadable lines skipped)", c.skipped) } else { String::new() }, if c.reprojected { format!(", lat/lon projected to EPSG:{}", c.epsg.unwrap()) } else { String::new() }, t0.elapsed().as_secs_f64());
        let r = load_dem(&tmp, res, g, preview, max_cells, fill_voids, workdir);
        let _ = std::fs::remove_file(&tmp);
        return r;
    }
    let mut d = match ext.as_str() {
        "las" | "laz" => build_from_las(input, &BuildOpts { res, mode: mode(g), preview_stride: preview, max_cells, ..Default::default() })?,
        "tif" | "tiff" => grids::read_geotiff(input)?,
        "asc" => grids::read_asc(input)?,
        "ldem" => return grids::read_cache(input),
        other => return Err(format!("unsupported input format '.{other}' (spike supports las, laz, tif, asc, ldem)").into()),
    };
    let tf = Instant::now();
    let holes = if fill_voids { fill::push_pull(&mut d.data, d.w, d.h) } else { 0 };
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
        Cmd::Serve { addr, data, accounts, static_dir, trust_proxy, workers, job_timeout_secs, open_signup, base_url, stripe_webhook_secret, payment_link, mail_command } => {
            let mut cfg = lidar_engine::server::Config::new(data, accounts, static_dir, std::env::current_exe()?);
            cfg.addr = addr;
            cfg.trust_proxy = trust_proxy;
            cfg.workers = workers;
            cfg.job_timeout = std::time::Duration::from_secs(job_timeout_secs);
            cfg.public_signup = open_signup;
            cfg.base_url = base_url;
            cfg.stripe_webhook_secret = stripe_webhook_secret;
            cfg.payment_link = payment_link;
            cfg.mail_command = mail_command;
            let srv = lidar_engine::server::start(cfg)?;
            eprintln!("lidar server listening on http://{}  (Ctrl-C to stop)", srv.addr);
            loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            }
        }
        Cmd::Accounts { store, cmd } => {
            let mut st = if store.exists() { Store::load(&store)? } else { Store::default() };
            let banner = |u: &str, r: &str, pw: &str| {
                println!("  username: {u}\n  password: {pw}\n  role:     {r}\n  (shown once; only an Argon2id hash is stored)\n");
            };
            match cmd {
                AccountCmd::Init => {
                    if store.exists() && !st.accounts.is_empty() {
                        return Err("store already exists; use `rotate` to change a password".into());
                    }
                    let a = st.set_generated("admin", Role::Admin)?;
                    let t = st.set_generated("testlogin", Role::Tester)?;
                    st.save(&store)?;
                    println!("Created {}\n", store.display());
                    banner("admin", "admin (full access)", &a);
                    banner("testlogin", "tester (no quotas, no payment, NO admin rights)", &t);
                }
                AccountCmd::List => {
                    for a in &st.accounts {
                        println!("{:<12} {:?} {}", a.username, a.role, if a.disabled { "DISABLED" } else { "active" });
                    }
                }
                AccountCmd::Rotate { username, role } => {
                    let existing = st.find(&username).map(|a| a.role);
                    let role = match (existing, role.as_str()) {
                        (Some(r), _) => r,
                        (None, "admin") => Role::Admin,
                        (None, "tester") => Role::Tester,
                        (None, "pro") => Role::Pro,
                        _ => Role::User,
                    };
                    let pw = st.set_generated(&username, role)?;
                    st.save(&store)?;
                    banner(&username.to_lowercase(), &format!("{role:?}").to_lowercase(), &pw);
                }
                AccountCmd::Disable { username } => {
                    st.find_mut(&username).ok_or("no such account")?.disabled = true;
                    st.save(&store)?;
                    println!("{} disabled: it can no longer log in", username.to_lowercase());
                }
                AccountCmd::Enable { username } => {
                    st.find_mut(&username).ok_or("no such account")?.disabled = false;
                    st.save(&store)?;
                    println!("{} enabled", username.to_lowercase());
                }
                AccountCmd::Check { username } => {
                    let pw = std::env::var("LIDAR_PASSWORD").unwrap_or_default();
                    match st.authenticate(&username, &pw) {
                        Some(a) => println!("OK: {} ({:?}), limits: {:?}", a.username, a.role, a.role.limits()),
                        None => {
                            println!("DENIED");
                            std::process::exit(1);
                        }
                    }
                }
            }
        }
        Cmd::Salvage { input, out } => {
            let t = Instant::now();
            let (got, declared) = lidar_engine::las::salvage(&input, &out)?;
            eprintln!("  salvaged {} of {} points ({:.1}%) -> {} in {:.1}s", got, declared, 100.0 * got as f64 / declared as f64, out.display(), t.elapsed().as_secs_f64());
        }
        Cmd::Recompress { input, out } => {
            let t = Instant::now();
            let n = lidar_engine::las::recompress(&input, &out)?;
            eprintln!("  wrote {} ({:.1} MB) in {:.1}s", out.display(), n as f64 / 1e6, t.elapsed().as_secs_f64());
        }
        Cmd::Chunks { input, available, verify } => {
            let mut f = std::fs::File::open(&input)?;
            let (info, vlr) = lidar_engine::las::read_info(&mut f)?;
            let vlr = vlr.ok_or("not a LAZ file")?;
            let var = vlr.uses_variable_size_chunks();
            let csz = vlr.chunk_size();
            let ci = lidar_engine::las::ChunkIndex::open(&input, &info, vlr, true)?;
            let n = ci.chunks.len();
            let (bmin, bmax) = ci.chunks.iter().fold((u64::MAX, 0), |a, c| (a.0.min(c.1), a.1.max(c.1)));
            let (pmin, pmax) = ci.chunks.iter().fold((u64::MAX, 0), |a, c| (a.0.min(c.2), a.1.max(c.2)));
            let total: u64 = ci.chunks.iter().map(|c| c.2).sum();
            eprintln!("  {} chunks ({}), chunk_size {}, points/chunk {}..{} (sum {} vs header {}), bytes/chunk {}..{}", n, if var { "variable-size" } else { "fixed-size" }, csz, pmin, pmax, total, info.num_points, bmin, bmax);
            let avail = available.unwrap_or(u64::MAX);
            let ids: Vec<usize> = (0..n).filter(|&i| ci.chunks[i].0 + ci.chunks[i].1 <= avail).collect();
            eprintln!("  {} chunks lie fully inside the first {} bytes", ids.len(), if avail == u64::MAX { "of the file".to_string() } else { avail.to_string() });
            let mut ref_las = match &verify {
                Some(p) => {
                    let mut r = std::fs::File::open(p)?;
                    let (ri, _) = lidar_engine::las::read_info(&mut r)?;
                    use std::io::{Seek, SeekFrom};
                    r.seek(SeekFrom::Start(ri.data_offset))?;
                    Some((std::io::BufReader::with_capacity(8 << 20, r), ri))
                }
                None => None,
            };
            let lay = lidar_engine::las::Layout::for_format(info.point_format);
            let (t, mut pts, mut bad, mut mismatched, mut checked, mut buf) = (Instant::now(), 0u64, 0u64, 0u64, 0u64, Vec::new());
            for batch in ids.chunks(64) {
                ci.decode(batch, &mut buf)?;
                let rec = info.record_len;
                for r in buf.chunks_exact(rec) {
                    let (x, y, z) = lidar_engine::las::xyz(r, &info);
                    let eps = 1.0;
                    if x < info.min[0] - eps || x > info.max[0] + eps || y < info.min[1] - eps || y > info.max[1] + eps || z < info.min[2] - eps || z > info.max[2] + eps {
                        bad += 1;
                    }
                }
                pts += (buf.len() / rec) as u64;
                if let Some((rd, ri)) = ref_las.as_mut() {
                    use std::io::Read;
                    let mut refb = vec![0u8; buf.len()];
                    if rd.read_exact(&mut refb).is_ok() {
                        for (a, b) in buf.chunks_exact(rec).zip(refb.chunks_exact(ri.record_len)) {
                            checked += 1;
                            // selective decode only fills x, y, z, return info and class (not intensity, flags, gps time...)
                            if a[..12] != b[..12] || lay.returns(a) != lay.returns(b) || lay.class(a) != lay.class(b) {
                                mismatched += 1;
                            }
                        }
                    }
                }
            }
            let s = t.elapsed().as_secs_f64();
            eprintln!("  decoded {} points in {:.2}s ({:.1} M pts/s); points outside header bounds: {}", pts, s, pts as f64 / 1e6 / s, bad);
            if verify.is_some() {
                eprintln!("  verified {} points against the independent sequential decode: {} mismatches", checked, mismatched);
            }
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
        Cmd::Dem { input, out, res, ground, no_fill } => {
            let t = Instant::now();
            let d = load_dem(&input, res, ground, 1, 100_000_000, !no_fill, out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")))?;
            grids::write_cache(&out, &d)?;
            let (lo, hi) = d.z_range();
            eprintln!("  wrote {} ({}x{}, z {:.1}..{:.1}) total {:.2}s, peak RSS {:.0} MB", out.display(), d.w, d.h, lo, hi, t.elapsed().as_secs_f64(), rss_peak_mb());
        }
        Cmd::Render { input, out_dir, layers: lstr, detail, res, ground, preview, contours, interval, scale, max_pixels, max_cells, cache, zfactor } => {
            let t_all = Instant::now();
            std::fs::create_dir_all(&out_dir)?;
            let dem = load_dem(&input, res, ground, preview, max_cells, true, &out_dir)?;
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
            } else {
                // small grids (sparse data, coarse auto resolution) would give thumbnail-sized PNGs: upsample the DEM
                // (smooth bilinear before shading) so the long side is at least ~1,600 px
                let need = (1600.0 / dem.w.max(dem.h) as f64).ceil() as usize;
                sc = sc.max(need.clamp(1, 128));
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
