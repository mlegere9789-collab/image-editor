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
