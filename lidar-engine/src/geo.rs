//! Minimal geodesy: WGS84/GRS80 UTM forward projection (Kruger series, mm-level accuracy inside a zone).

pub const A: f64 = 6378137.0;
pub const F: f64 = 1.0 / 298.257222101; // GRS80 (NAD83); differs from WGS84 by < 0.1 mm here
const K0: f64 = 0.9996;

pub fn utm_zone(lon: f64) -> u8 {
    (((lon + 180.0) / 6.0).floor() as i32 + 1).clamp(1, 60) as u8
}
/// EPSG of the WGS84 UTM zone (326xx north, 327xx south).
pub fn utm_epsg(zone: u8, north: bool) -> u32 {
    (if north { 32600 } else { 32700 }) + zone as u32
}

pub struct Utm {
    lon0: f64,
    n: f64,
    a_hat: f64,
    alpha: [f64; 3],
    south: bool,
}
impl Utm {
    pub fn new(zone: u8, north: bool) -> Self {
        let n = F / (2.0 - F);
        Utm {
            lon0: ((zone as f64 - 1.0) * 6.0 - 180.0 + 3.0).to_radians(),
            n,
            a_hat: A / (1.0 + n) * (1.0 + n * n / 4.0 + n.powi(4) / 64.0),
            alpha: [n / 2.0 - 2.0 * n * n / 3.0 + 5.0 * n.powi(3) / 16.0, 13.0 * n * n / 48.0 - 3.0 * n.powi(3) / 5.0, 61.0 * n.powi(3) / 240.0],
            south: !north,
        }
    }
    /// (easting, northing) in metres.
    pub fn forward(&self, lat: f64, lon: f64) -> (f64, f64) {
        let p = lat.to_radians();
        let l = lon.to_radians() - self.lon0;
        let c = 2.0 * self.n.sqrt() / (1.0 + self.n);
        let t = ((p.sin()).atanh() - c * (c * p.sin()).atanh()).sinh();
        let xi = t.atan2(l.cos());
        let eta = (l.sin() / (1.0 + t * t).sqrt()).atanh();
        let (mut e, mut nn) = (eta, xi);
        for (j, a) in self.alpha.iter().enumerate() {
            let k = 2.0 * (j as f64 + 1.0);
            nn += a * (k * xi).sin() * (k * eta).cosh();
            e += a * (k * xi).cos() * (k * eta).sinh();
        }
        let north = K0 * self.a_hat * nn;
        (500000.0 + K0 * self.a_hat * e, if self.south { north + 10_000_000.0 } else { north })
    }
}
