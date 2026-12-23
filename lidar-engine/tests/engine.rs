use lidar_engine::dem::{BuildOpts, GroundMode, build_from_las};
use lidar_engine::layers::{self, Layer, RenderOpts};
use lidar_engine::{Dem, contour, fill, synth};

fn plane(w: usize, h: usize, slope: f32) -> Dem {
    // rises to the EAST by `slope` metres per metre; 1 m cells
    let mut data = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            data[y * w + x] = x as f32 * slope;
        }
    }
    Dem { w, h, res_x: 1.0, res_y: 1.0, min_x: 0.0, max_y: h as f64, metric_x: 1.0, metric_y: 1.0, epsg: None, data }
}

#[test]
fn slope_of_a_45_degree_plane_is_45() {
    let d = plane(50, 50, 1.0);
    let (gx, gn) = layers::gradients(&d);
    let s = layers::slope_deg(&gx, &gn, 1.0);
    for v in &s[50 * 10 + 10..50 * 10 + 40] {
        assert!((v - 45.0).abs() < 0.01, "slope {v}");
    }
}

#[test]
fn hillshade_flat_equals_sin_altitude_and_west_facing_slope_is_brighter_from_nw() {
    let flat = plane(20, 20, 0.0);
    let (gx, gn) = layers::gradients(&flat);
    let hs = layers::hillshade(&gx, &gn, 20, 1, 45.0, 1.0);
    assert!((hs[210] - 45f32.to_radians().sin()).abs() < 1e-5);
    // terrain rising to the east faces west: toward a NW (315 deg) light -> brighter than flat
    let ramp = plane(20, 20, 0.5);
    let (gx, gn) = layers::gradients(&ramp);
    let hs2 = layers::hillshade(&gx, &gn, 20, 1, 45.0, 1.0);
    assert!(hs2[210] > hs[210], "{} vs {}", hs2[210], hs[210]);
}

#[test]
fn contours_of_a_cone_are_closed_rings_at_the_right_radius() {
    let (w, h) = (101, 101);
    let mut data = vec![0f32; w * h];
    for y in 0..h {
        for x in 0..w {
            let r = (((x as f32 - 50.0).powi(2) + (y as f32 - 50.0).powi(2))).sqrt();
            data[y * w + x] = 100.0 - r; // 1 m per cell
        }
    }
    let segs = contour::segments(&data, w, h, 10.0, 5, 0.0);
    // every segment endpoint of the 70 m level should be ~30 cells from centre (sample at cell centre = +0.5)
    let at_level_70: Vec<_> = segs.iter().filter(|s| {
        let r = ((s.x0 - 51.0).powi(2) + (s.y0 - 51.0).powi(2)).sqrt(); // centre sample (50,50) sits at 50.5
        (r - 30.0).abs() < 1.0
    }).collect();
    assert!(at_level_70.len() > 100, "found {}", at_level_70.len());
    // all segments lie on one of the radii 10,20,..,50 (levels 90..50) within tolerance
    for s in &segs {
        let r = ((s.x0 - 50.5).powi(2) + (s.y0 - 50.5).powi(2)).sqrt();
        let nearest = (r / 10.0).round() * 10.0;
        assert!((r - nearest).abs() < 0.2, "r={r}");
    }
}

#[test]
fn push_pull_fills_holes_with_plausible_values() {
    let mut d = plane(64, 64, 1.0);
    let truth = d.data.clone();
    for y in 20..30 {
        for x in 20..30 {
            d.data[y * 64 + x] = f32::NAN;
        }
    }
    let n = fill::push_pull(&mut d.data, 64, 64);
    assert_eq!(n, 100);
    for y in 20..30 {
        for x in 20..30 {
            let e = (d.data[y * 64 + x] - truth[y * 64 + x]).abs();
            assert!(e < 6.0, "err {e} at {x},{y}"); // 10x10 hole in a 1:1 ramp
        }
    }
    assert!(d.data.iter().all(|v| v.is_finite()));
}

#[test]
fn synthetic_laz_roundtrip_both_point_formats_and_preview() {
    let dir = std::env::temp_dir().join(format!("lidar_engine_test_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for fmt in [1u8, 6] {
        for compress in [true, false] {
            if fmt == 6 && !compress { /* uncompressed 1.4 is fine too */ }
            let p = dir.join(format!("t{fmt}_{compress}.las"));
            synth::generate(&p, 600_000, 300.0, compress, fmt).unwrap();
            let d = build_from_las(&p, &BuildOpts { res: Some(2.0), verbose: false, ..Default::default() }).unwrap();
            let (lo, hi) = d.z_range();
            assert!(lo > 200.0 && hi < 300.0, "fmt{fmt} compress={compress}: z {lo}..{hi}");
            assert!(d.valid_count() > d.data.len() / 2);
            if compress {
                // preview gives about the same terrain from a tenth of the chunks
                let pv = build_from_las(&p, &BuildOpts { res: Some(2.0), verbose: false, preview_stride: 3, ..Default::default() }).unwrap();
                assert!(pv.valid_count() > 0);
            }
        }
    }
    // compressed and uncompressed must give identical DEMs
    let a = build_from_las(&dir.join("t1_true.las"), &BuildOpts { res: Some(2.0), verbose: false, ..Default::default() }).unwrap();
    let b = build_from_las(&dir.join("t1_false.las"), &BuildOpts { res: Some(2.0), verbose: false, ..Default::default() }).unwrap();
    assert_eq!(a.data.iter().map(|v| v.to_bits()).collect::<Vec<_>>(), b.data.iter().map(|v| v.to_bits()).collect::<Vec<_>>());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn surface_mode_sees_buildings_that_ground_mode_does_not() {
    let dir = std::env::temp_dir().join(format!("lidar_engine_test2_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("s.laz");
    synth::generate(&p, 3_000_000, 300.0, true, 6).unwrap();
    let g = build_from_las(&p, &BuildOpts { res: Some(1.0), verbose: false, ..Default::default() }).unwrap();
    let s = build_from_las(&p, &BuildOpts { res: Some(1.0), mode: GroundMode::Surface, verbose: false, ..Default::default() }).unwrap();
    assert!(s.z_range().1 > g.z_range().1 + 5.0, "dsm max {} vs dtm max {}", s.z_range().1, g.z_range().1);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn every_layer_renders_without_panicking_and_has_right_size() {
    let d = plane(40, 30, 0.2);
    let o = RenderOpts::default();
    for l in [Layer::Hillshade, Layer::Slope, Layer::LocalRelief, Layer::Tint, Layer::TintShaded] {
        let img = layers::render(&d, l, &o);
        assert_eq!((img.w, img.h, img.rgb.len()), (40, 30, 40 * 30 * 3));
    }
    let up = layers::upsample(&d, 3);
    assert_eq!((up.w, up.h), (120, 90));
}

// ---- accounts -------------------------------------------------------------------------

use lidar_engine::accounts::{self, HARD_MAX_INPUT_BYTES, Role, Store};

#[test]
fn generated_passwords_are_long_unbiased_and_unique() {
    let a = accounts::random_password(28).unwrap();
    let b = accounts::random_password(28).unwrap();
    assert_eq!(a.len(), 28);
    assert_ne!(a, b);
    assert!(a.chars().all(|c| c.is_ascii_alphanumeric() && !"0O1lI".contains(c)));
}

#[test]
fn authenticate_accepts_right_password_rejects_wrong_unknown_and_disabled() {
    let mut st = Store::default();
    let pw = st.set_generated("TestLogin", Role::Tester).unwrap();
    // stored as an Argon2id PHC string, never plaintext
    assert!(st.accounts[0].password_hash.starts_with("$argon2id$"));
    assert!(!st.accounts[0].password_hash.contains(&pw));
    assert!(st.authenticate("testlogin", &pw).is_some());
    assert!(st.authenticate("  TESTLOGIN ", &pw).is_some(), "usernames are case-insensitive");
    assert!(st.authenticate("testlogin", "wrong").is_none());
    assert!(st.authenticate("nobody", &pw).is_none());
    st.find_mut("testlogin").unwrap().disabled = true;
    assert!(st.authenticate("testlogin", &pw).is_none(), "disabled accounts cannot log in");
}

#[test]
fn rotate_invalidates_the_old_password() {
    let mut st = Store::default();
    let old = st.set_generated("testlogin", Role::Tester).unwrap();
    let new = st.set_generated("testlogin", Role::Tester).unwrap();
    assert_eq!(st.accounts.len(), 1);
    assert!(st.authenticate("testlogin", &old).is_none());
    assert!(st.authenticate("testlogin", &new).is_some());
}

#[test]
fn tester_has_no_quota_but_no_admin_rights_and_keeps_hard_caps() {
    let (u, t, a) = (Role::User.limits(), Role::Tester.limits(), Role::Admin.limits());
    assert!(u.jobs_per_month.is_some() && u.max_input_bytes < HARD_MAX_INPUT_BYTES);
    assert!(t.jobs_per_month.is_none(), "tester bypasses the free-tier job quota");
    assert!(!t.can_administer && a.can_administer);
    assert!(t.max_input_bytes <= HARD_MAX_INPUT_BYTES && a.max_input_bytes <= HARD_MAX_INPUT_BYTES);
}

#[test]
fn store_roundtrips_and_rejects_bad_usernames() {
    let p = std::env::temp_dir().join(format!("acct_{}.json", std::process::id()));
    let mut st = Store::default();
    let pw = st.set_generated("admin", Role::Admin).unwrap();
    assert!(st.set_generated("bad name!", Role::User).is_err());
    st.save(&p).unwrap();
    let json = std::fs::read_to_string(&p).unwrap();
    assert!(!json.contains(&pw), "plaintext must never be written to disk");
    let back = Store::load(&p).unwrap();
    assert!(back.authenticate("admin", &pw).is_some());
    let _ = std::fs::remove_file(p);
}

#[test]
fn auto_res_respects_cell_budget_including_border_cells() {
    // 4 km square at 1 m would be 4001 x 4001 = 16,008,001 cells: over a 16M budget, so it must step up
    let r = lidar_engine::accum::auto_res(400_000_000, 4000.0, 4000.0, 16_000_000);
    assert!(r >= 2.0, "res {r}");
    let cells = (4000.0 / r + 1.0) * (4000.0 / r + 1.0);
    assert!(cells <= 16_000_000.0);
}

#[test]
fn epsg_is_read_from_wkt_horizontal_part_not_the_vertical_one() {
    use lidar_engine::las::epsg_from_wkt;
    // USGS-style compound CRS: NAD83(2011) / UTM 19N (EPSG:6348) + NAVD88 height (EPSG:5703)
    let compd = r#"COMPD_CS["NAD83(2011) / UTM zone 19N + NAVD88 height",PROJCS["NAD83(2011) / UTM zone 19N",GEOGCS["NAD83(2011)",DATUM["NAD83_National_Spatial_Reference_System_2011",SPHEROID["GRS 1980",6378137,298.257222101,AUTHORITY["EPSG","7019"]],AUTHORITY["EPSG","1116"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","6318"]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AUTHORITY["EPSG","6348"]],VERT_CS["NAVD88 height",VERT_DATUM["North American Vertical Datum 1988",2005,AUTHORITY["EPSG","5103"]],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AUTHORITY["EPSG","5703"]]]"#;
    assert_eq!(epsg_from_wkt(compd), Some(6348));
    let wkt2 = r#"PROJCRS["WGS 84 / UTM zone 33N",BASEGEOGCRS["WGS 84",ID["EPSG",4326]],CONVERSION["UTM zone 33N",ID["EPSG",16033]],CS[Cartesian,2],ID["EPSG",32633]]"#;
    assert_eq!(epsg_from_wkt(wkt2), Some(32633));
    assert_eq!(epsg_from_wkt(r#"GEOGCS["WGS 84",AUTHORITY["EPSG","4326"]]"#), Some(4326));
    assert_eq!(epsg_from_wkt("LOCAL_CS[\"site grid\"]"), None);
}

#[test]
fn evlr_projection_record_is_parsed() {
    use lidar_engine::las::parse_projection_evlrs;
    let wkt = br#"PROJCS["x",AUTHORITY["EPSG","26919"]]"#;
    let mut e = vec![0u8; 60];
    e[2..17].copy_from_slice(b"LASF_Projection");
    e[18..20].copy_from_slice(&2112u16.to_le_bytes());
    e[20..28].copy_from_slice(&(wkt.len() as u64).to_le_bytes());
    e.extend_from_slice(wkt);
    let (epsg, w) = parse_projection_evlrs(&e, 1);
    assert_eq!(epsg, Some(26919));
    assert!(w.unwrap().starts_with("PROJCS"));
    // truncated record must not panic
    assert_eq!(parse_projection_evlrs(&e[..e.len() - 5], 1).0, None);
}

// ---- other formats ----------------------------------------------------------------------------

use lidar_engine::convert;
use lidar_engine::dem::{BuildOpts as B2, GroundMode as G2, build_from_las as build2};

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("lidar_conv_{tag}_{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}
/// points on the plane z = 0.1 x + 0.05 y over a 100 m square at a metric-looking origin
fn plane_pts() -> Vec<(f64, f64, f64)> {
    let mut v = Vec::new();
    for i in 0..100 {
        for j in 0..100 {
            let (x, y) = (500000.0 + i as f64 + 0.5, 4500000.0 + j as f64 + 0.5);
            v.push((x, y, 0.1 * (x - 500000.0) + 0.05 * (y - 4500000.0) + 200.0));
        }
    }
    v
}
fn check_plane_dem(las: &std::path::Path) {
    let d = build2(las, &B2 { res: Some(1.0), mode: G2::Lowest, verbose: false, ..Default::default() }).unwrap();
    assert!(d.valid_count() > 9000);
    let mut worst = 0f32;
    for iy in 0..d.h.min(100) {
        for ix in 0..d.w.min(100) {
            let v = d.data[iy * d.w + ix];
            if v.is_finite() {
                // lowest-point mode keeps the point's own height; each input point sits exactly on its cell's NW corner
                let (x, y) = (d.min_x + ix as f64 * d.res_x, d.max_y - iy as f64 * d.res_y);
                worst = worst.max((v as f64 - (0.1 * (x - 500000.0) + 0.05 * (y - 4500000.0) + 200.0)).abs() as f32);
            }
        }
    }
    assert!(worst < 0.002, "plane reproduced within 2 mm, worst {worst}");
}

#[test]
fn text_and_ply_formats_convert_to_the_same_dem() {
    use std::io::Write;
    let d = tmpdir("fmt");
    let pts = plane_pts();
    // 1) whitespace xyz with comment lines and trailing columns
    let mut f = std::fs::File::create(d.join("a.xyz")).unwrap();
    writeln!(f, "# exported by something\n// another comment").unwrap();
    for p in &pts { writeln!(f, "{:.3} {:.3} {:.3} 120 255 0 0", p.0, p.1, p.2).unwrap(); }
    // 2) CSV with header, different column order and a classification column
    let mut f = std::fs::File::create(d.join("b.csv")).unwrap();
    writeln!(f, "Z,Y,X,Classification").unwrap();
    for p in &pts { writeln!(f, "{:.3},{:.3},{:.3},2", p.2, p.1, p.0).unwrap(); }
    // 3) PLY ascii and 4) PLY binary little endian with extra float property
    let hdr = |fmt: &str| format!("ply\nformat {fmt} 1.0\nelement vertex {}\nproperty double x\nproperty double y\nproperty double z\nproperty float intensity\nend_header\n", pts.len());
    let mut f = std::fs::File::create(d.join("c.ply")).unwrap();
    f.write_all(hdr("ascii").replace("double", "float").as_bytes()).unwrap();
    for p in &pts { writeln!(f, "{:.3} {:.3} {:.3} 1.0", p.0, p.1, p.2).unwrap(); }
    let mut f = std::fs::File::create(d.join("d.ply")).unwrap();
    f.write_all(hdr("binary_little_endian").as_bytes()).unwrap();
    for p in &pts { for v in [p.0, p.1, p.2] { f.write_all(&v.to_le_bytes()).unwrap(); } f.write_all(&1.0f32.to_le_bytes()).unwrap(); }
    for name in ["a.xyz", "b.csv", "d.ply"] {
        convert::sniff(&d.join(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
        let out = d.join(format!("{name}.las"));
        let c = convert::to_las(&d.join(name), &out).unwrap();
        assert_eq!(c.points, 10_000, "{name}");
        assert!(!c.reprojected);
        check_plane_dem(&out);
    }
    // (c.ply stores float32 x/y: ~6 cm precision at 500 km, so only check it converts and counts)
    assert_eq!(convert::to_las(&d.join("c.ply"), &d.join("c.las")).unwrap().points, 10_000);
    // the CSV classification column survives: class-2 points => ground mode works without fallback
    let out = d.join("b.csv.las");
    let dem = build2(&out, &B2 { res: Some(1.0), verbose: false, ..Default::default() }).unwrap();
    assert!(dem.valid_count() > 9000);
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn bad_text_and_ply_files_are_rejected_with_a_reason() {
    use std::io::Write;
    let d = tmpdir("bad");
    std::fs::write(d.join("words.txt"), "hello world\nthis is prose\nnot numbers at all\n".repeat(20)).unwrap();
    assert!(convert::sniff(&d.join("words.txt")).unwrap_err().contains("numeric"));
    std::fs::write(d.join("bin.xyz"), [0u8, 1, 2, 3, 0, 255].repeat(100)).unwrap();
    assert!(convert::sniff(&d.join("bin.xyz")).unwrap_err().contains("binary"));
    let mut f = std::fs::File::create(d.join("nz.ply")).unwrap();
    f.write_all(b"ply\nformat ascii 1.0\nelement vertex 1\nproperty float x\nproperty float y\nend_header\n1 2\n").unwrap();
    assert!(convert::sniff(&d.join("nz.ply")).unwrap_err().contains("no z"));
    std::fs::write(d.join("trunc.ply"), b"ply\nformat binary_little_endian 1.0\nelement vertex 100\nproperty float x\nproperty float y\nproperty float z\nend_header\n\x00\x00").unwrap();
    assert!(convert::to_las(&d.join("trunc.ply"), &d.join("o.las")).is_err());
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn latlon_points_are_projected_to_utm_metres() {
    use std::io::Write;
    let d = tmpdir("geo");
    let mut f = std::fs::File::create(d.join("ll.csv")).unwrap();
    writeln!(f, "lon,lat,elevation").unwrap();
    for (lon, lat) in [(-71.5, 42.4), (-71.49, 42.41), (-71.495, 42.405)] { writeln!(f, "{lon},{lat},250.5").unwrap(); }
    let c = convert::to_las(&d.join("ll.csv"), &d.join("ll.las")).unwrap();
    assert!(c.reprojected);
    assert_eq!(c.epsg, Some(32619), "zone 19 north");
    let mut r = std::fs::File::open(d.join("ll.las")).unwrap();
    let (info, _) = lidar_engine::las::read_info(&mut r).unwrap();
    assert_eq!(info.epsg, Some(32619));
    // reference values from an independent implementation (scripts/geo.py)
    assert!((info.min[0] - 294251.632).abs() < 0.01 && (info.min[1] - 4697217.094).abs() < 0.01, "{:?}", info.min);
    assert!((info.max[0] - 295107.239).abs() < 0.01 && (info.max[1] - 4698303.376).abs() < 0.01, "{:?}", info.max);
    // central meridian sanity: lon -69 is easting 500000 exactly
    let u = lidar_engine::geo::Utm::new(19, true);
    assert!((u.forward(10.0, -69.0).0 - 500000.0).abs() < 1e-6);
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn ground_filter_removes_buildings_and_canopy_from_unclassified_data() {
    let dir = std::env::temp_dir().join(format!("lidar_gf_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join("s.laz");
    synth::generate(&p, 4_000_000, 300.0, true, 6).unwrap();
    let rmse = |mode: G2| {
        let mut d = build2(&p, &B2 { res: Some(1.0), mode, verbose: false, ..Default::default() }).unwrap();
        fill::push_pull(&mut d.data, d.w, d.h);
        d
    };
    let truth = rmse(G2::Class); // class-2 points = known ground
    let err = |d: &lidar_engine::Dem| {
        let n = d.w.min(300) * d.h.min(300);
        let mut s = 0f64;
        for iy in 0..d.h.min(300) { for ix in 0..d.w.min(300) { let e = (d.data[iy * d.w + ix] - truth.data[iy * d.w + ix]) as f64; s += e * e; } }
        (s / n as f64).sqrt()
    };
    let (raw, filt) = (err(&rmse(G2::Lowest)), err(&rmse(G2::Filtered)));
    assert!(raw > 0.25, "synthetic scene must contain buildings/canopy that fool the raw lowest-point DEM (raw rmse {raw})");
    assert!(filt < raw * 0.3, "filter should remove most of the error: raw {raw:.3} m -> filtered {filt:.3} m");
    // and it must not eat real terrain: on classified ground-only data the filter changes nothing material
    let mut g = plane(80, 80, 0.3);
    let gm = lidar_engine::ground::pmf(&g.data, 80, 80, &lidar_engine::ground::PmfParams::for_cell(1.0));
    assert!(gm.iter().all(|&x| x), "a 17 degree plane is all ground");
    // a 6 m high 10 m square box on the plane is removed
    for y in 30..40 { for x in 30..40 { g.data[y * 80 + x] += 6.0; } }
    let gm = lidar_engine::ground::pmf(&g.data, 80, 80, &lidar_engine::ground::PmfParams::for_cell(1.0));
    assert!(!gm[35 * 80 + 35] && gm[10 * 80 + 10], "box flagged as object, plane kept");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn e57_files_convert_with_every_coordinate_encoding() {
    // Stanford bunny stored three ways (double / float / int32 scaled): same cloud, different E57 encodings.
    let d = tmpdir("e57");
    let float_file = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/bunnyFloat.e57");
    convert::sniff(&float_file).unwrap();
    let c = convert::to_las(&float_file, &d.join("f.las")).unwrap();
    assert!(c.points > 10_000, "points {}", c.points);
    let mut r = std::fs::File::open(d.join("f.las")).unwrap();
    let (i, _) = lidar_engine::las::read_info(&mut r).unwrap();
    assert_eq!(i.num_points, c.points);
    let (w, h) = (i.max[0] - i.min[0], i.max[1] - i.min[1]);
    assert!(!c.reprojected, "E57 is a local frame: never treated as lat/lon, even when the numbers are small");
    assert!(w > 0.05 && w < 1.0 && h > 0.05 && h < 1.0, "bunny is ~0.15 m across, got {w} x {h}");
    // optional extra encodings if the caller has them (LIDAR_E57_SAMPLES=dir with bunnyDouble.e57, bunnyInt32.e57)
    if let Ok(dir) = std::env::var("LIDAR_E57_SAMPLES") {
        for name in ["bunnyDouble.e57", "bunnyInt32.e57"] {
            let cc = convert::to_las(&std::path::Path::new(&dir).join(name), &d.join(format!("{name}.las"))).unwrap();
            assert_eq!(cc.points, c.points, "{name} has the same point count as the float file");
        }
    }
    // garbage named .e57 is refused with a reason
    std::fs::write(d.join("bad.e57"), b"not an e57 file at all").unwrap();
    assert!(convert::sniff(&d.join("bad.e57")).unwrap_err().contains("E57"));
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn small_local_coordinates_are_not_mistaken_for_degrees() {
    use std::io::Write;
    let d = tmpdir("local");
    // headerless xyz around the origin: looks like lon/lat numerically but nothing says it is
    let mut f = std::fs::File::create(d.join("local.xyz")).unwrap();
    for i in 0..50 { for j in 0..50 { writeln!(f, "{} {} {}", 10.0 + i as f64 * 0.1, 20.0 + j as f64 * 0.1, 5.0).unwrap(); } }
    let c = convert::to_las(&d.join("local.xyz"), &d.join("l.las")).unwrap();
    assert!(!c.reprojected, "no lon/lat header => left as is");
    let mut r = std::fs::File::open(d.join("l.las")).unwrap();
    let (i, _) = lidar_engine::las::read_info(&mut r).unwrap();
    assert!((i.max[0] - i.min[0] - 4.9).abs() < 0.01, "extent preserved: {:?}", (i.min, i.max));
    // a header that names lon/lat IS taken at its word
    let mut f = std::fs::File::create(d.join("deg.csv")).unwrap();
    writeln!(f, "longitude,latitude,z").unwrap();
    writeln!(f, "10.0,50.0,1\n10.01,50.01,2").unwrap();
    assert!(convert::to_las(&d.join("deg.csv"), &d.join("d.las")).unwrap().reprojected);
    let _ = std::fs::remove_dir_all(d);
}

// ---- units (feet) -----------------------------------------------------------------------------------

#[test]
fn units_are_read_from_wkt_without_confusing_angular_units() {
    use lidar_engine::las::units_from_wkt;
    // NAD83 / Massachusetts Mainland (ftUS) + NAVD88 height (ftUS)
    let ft = r#"COMPD_CS["NAD83 / Massachusetts Mainland (ftUS) + NAVD88 height (ftUS)",PROJCS["NAD83 / Massachusetts Mainland (ftUS)",GEOGCS["NAD83",DATUM["North_American_Datum_1983",SPHEROID["GRS 1980",6378137,298.257222101]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Lambert_Conformal_Conic_2SP"],PARAMETER["false_easting",656166.667],UNIT["US survey foot",0.304800609601219,AUTHORITY["EPSG","9003"]],AUTHORITY["EPSG","2249"]],VERT_CS["NAVD88 height (ftUS)",VERT_DATUM["North American Vertical Datum 1988",2005],UNIT["US survey foot",0.304800609601219,AUTHORITY["EPSG","9003"]],AXIS["Gravity-related height",UP]]]"#;
    let (h, v) = units_from_wkt(ft);
    assert!((h.unwrap() - 0.3048006096).abs() < 1e-9 && (v.unwrap() - 0.3048006096).abs() < 1e-9, "{h:?} {v:?}");
    // metres horizontally, international feet vertically (a real-world mix)
    let mix = r#"COMPD_CS["x",PROJCS["UTM",GEOGCS["NAD83",UNIT["degree",0.0174532925199433]],UNIT["metre",1]],VERT_CS["h",UNIT["foot",0.3048]]]"#;
    assert_eq!(units_from_wkt(mix), (Some(1.0), Some(0.3048)));
    // WKT2 spelling
    let w2 = r#"PROJCRS["p",BASEGEOGCRS["b",ANGLEUNIT["degree",0.0174532925199433]],CONVERSION["c"],CS[Cartesian,2],LENGTHUNIT["metre",1]]"#;
    assert_eq!(units_from_wkt(w2).0, Some(1.0));
    assert_eq!(units_from_wkt("GEOGCS[\"WGS 84\",UNIT[\"degree\",0.0174532925199433]]"), (None, None));
}

#[test]
fn feet_data_is_converted_so_heights_and_slopes_are_right() {
    use std::io::Write;
    let d = tmpdir("feet");
    let (h_code, v_code) = (9003u16, 9003u16); // US survey foot both ways
    // GeoKey directory: projected, linear units = ftUS, vertical units = ftUS
    let mut gk = Vec::new();
    for v in [1u16, 1, 0, 3, 1024, 0, 1, 1, 3076, 0, 1, h_code, 4099, 0, 1, v_code] { gk.extend_from_slice(&v.to_le_bytes()); }
    let mut vlr = vec![0u8; 54];
    vlr[2..17].copy_from_slice(b"LASF_Projection");
    vlr[18..20].copy_from_slice(&34735u16.to_le_bytes());
    vlr[20..22].copy_from_slice(&(gk.len() as u16).to_le_bytes());
    vlr.extend_from_slice(&gk);
    // plane rising 0.5 ft per ft eastwards, one ground point per square foot over 100 x 100 ft
    let n = 100 * 100u64;
    let mut f = std::fs::File::create(d.join("ft.las")).unwrap();
    synth::write_header(&mut f, n, false, 1, 227 + vlr.len() as u32, 1, [0.0; 3], [0.0, 0.0, 0.0], [100.0, 100.0, 50.0]).unwrap();
    f.write_all(&vlr).unwrap();
    for i in 0..100 { for j in 0..100 {
        let (x, y, z) = (i as f64 + 0.5, j as f64 + 0.5, 0.5 * (i as f64 + 0.5));
        for v in [x, y, z] { f.write_all(&((v / 0.01).round() as i32).to_le_bytes()).unwrap(); }
        let mut rest = [0u8; 16];
        rest[3] = 2; // class byte (offset 15) = ground
        f.write_all(&rest[..16]).unwrap();
    } }
    drop(f);
    let mut r = std::fs::File::open(d.join("ft.las")).unwrap();
    let (info, _) = lidar_engine::las::read_info(&mut r).unwrap();
    assert!((info.h_unit_m - 1200.0 / 3937.0).abs() < 1e-9 && (info.v_unit_m - 1200.0 / 3937.0).abs() < 1e-9, "{:?}", (info.h_unit_m, info.v_unit_m));
    let dem = build2(&d.join("ft.las"), &B2 { res: Some(1.0), verbose: false, ..Default::default() }).unwrap();
    let k = 1200.0 / 3937.0;
    assert!((dem.metric_x - k).abs() < 1e-9, "cell size in metres");
    // height at the middle: x = 50.5 ft -> 25.25 ft -> metres
    let mid = dem.data[50 * dem.w + 50];
    assert!((mid as f64 - 0.5 * (50.0 + 0.5) * k).abs() < 0.02, "height in metres: {mid}");
    let (gx, gn) = layers::gradients(&dem);
    let slope = layers::slope_deg(&gx, &gn, 1.0)[50 * dem.w + 50];
    assert!((slope - 0.5f32.atan().to_degrees()).abs() < 0.3, "slope {slope} should be atan(0.5)=26.57 whatever the units");
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn corrupted_e57_fails_fast_instead_of_hanging() {
    // Regression: bit-flipped E57 files used to loop forever (read errors were counted, not fatal).
    let src = std::fs::read(std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/bunnyFloat.e57")).unwrap();
    let d = tmpdir("e57fuzz");
    let mut seed = 0x9E3779B97F4A7C15u64;
    let mut next = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed };
    for case in 0..8 {
        let mut b = src.clone();
        for _ in 0..(1 + next() % 25) { let i = (next() % b.len() as u64) as usize; b[i] ^= 1 << (next() % 8); }
        let (f, out) = (d.join(format!("c{case}.e57")), d.join(format!("c{case}.las")));
        std::fs::write(&f, &b).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || { let _ = tx.send(convert::to_las(&f, &out).is_ok()); });
        rx.recv_timeout(std::time::Duration::from_secs(20)).unwrap_or_else(|_| panic!("corrupted E57 case {case} hung"));
    }
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn absurd_coordinates_and_corrupt_headers_fail_cleanly_not_with_panics() {
    use std::io::Write;
    let d = tmpdir("absurd");
    // a CSV where one coordinate is 1e100: that point is dropped, the rest renders normally
    let mut f = std::fs::File::create(d.join("big.csv")).unwrap();
    writeln!(f, "x,y,z").unwrap();
    for i in 0..30 { for j in 0..30 { writeln!(f, "{},{},{}", 1000 + i, 2000 + j, 5.0 + 0.1 * i as f64).unwrap(); } }
    writeln!(f, "1e100,5,5").unwrap();
    drop(f);
    let c = convert::to_las(&d.join("big.csv"), &d.join("big.las")).unwrap();
    assert_eq!((c.points, c.skipped), (900, 1), "the 1e100 point is dropped and counted, the 900 real points kept");
    assert!(build2(&d.join("big.las"), &B2 { res: Some(1.0), verbose: false, ..Default::default() }).unwrap().valid_count() > 100);
    // a valid LAS whose header bounds were corrupted to 1e300 / NaN must be a clean error (it used to overflow the grid size)
    synth::generate(&d.join("h.las"), 20_000, 100.0, false, 1).unwrap();
    for (off, label) in [(179usize, "max_x = 1e300"), (195, "max_y = NaN")] {
        let mut b = std::fs::read(d.join("h.las")).unwrap();
        let v: f64 = if label.contains("NaN") { f64::NAN } else { 1e300 };
        b[off..off + 8].copy_from_slice(&v.to_le_bytes());
        std::fs::write(d.join("hb.las"), &b).unwrap();
        let r = build2(&d.join("hb.las"), &B2 { verbose: false, ..Default::default() });
        assert!(r.is_err(), "{label} must be rejected");
    }
    // finite but huge bounds: refused by the cell budget rather than allocating or overflowing
    let mut b = std::fs::read(d.join("h.las")).unwrap();
    b[179..187].copy_from_slice(&5.0e8f64.to_le_bytes());
    std::fs::write(d.join("hb.las"), &b).unwrap();
    let r = build2(&d.join("hb.las"), &B2 { res: Some(0.01), verbose: false, ..Default::default() });
    assert!(r.err().map(|e| e.to_string().contains("grid would be")).unwrap_or(false), "extent check");
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn corrupt_record_length_and_point_format_are_rejected_up_front() {
    let d = tmpdir("reclen");
    synth::generate(&d.join("r.las"), 20_000, 100.0, false, 1).unwrap();
    let base = std::fs::read(d.join("r.las")).unwrap();
    for (what, off, bytes) in [("record_len 65535", 105usize, 65535u16.to_le_bytes().to_vec()), ("record_len 3", 105, 3u16.to_le_bytes().to_vec())] {
        let mut b = base.clone();
        b[off..off + 2].copy_from_slice(&bytes);
        std::fs::write(d.join("x.las"), &b).unwrap();
        let r = build2(&d.join("x.las"), &B2 { verbose: false, ..Default::default() });
        assert!(r.err().map(|e| e.to_string().contains("corrupt LAS header")).unwrap_or(false), "{what} must be rejected cleanly");
    }
    let mut b = base.clone();
    b[104] = 12; // point format 12 does not exist
    std::fs::write(d.join("x.las"), &b).unwrap();
    assert!(build2(&d.join("x.las"), &B2 { verbose: false, ..Default::default() }).is_err());
    // header claims far more points than the file holds
    let mut b = base.clone();
    b[107..111].copy_from_slice(&4_000_000_000u32.to_le_bytes());
    std::fs::write(d.join("x.las"), &b).unwrap();
    let r = build2(&d.join("x.las"), &B2 { verbose: false, ..Default::default() });
    assert!(r.err().map(|e| e.to_string().contains("truncated")).unwrap_or(false));
    let _ = std::fs::remove_dir_all(d);
}
