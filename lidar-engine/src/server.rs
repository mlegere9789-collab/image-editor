//! Upload + job server (phase 3 of the plan).
//!
//! * Auth: bearer-token sessions; accounts are re-checked on EVERY request, so `disable`
//!   takes effect immediately. Login lockout after repeated failures (per IP+user, and per IP).
//! * Uploads: resumable, strictly-sequential chunked PUTs; declared size is checked against the
//!   caller's role limits and the product hard cap; file type is verified from header bytes.
//! * Jobs: queue with per-user concurrency and monthly quotas (testers/admins bypass quotas but
//!   keep hard caps). Each job runs the engine in a SEPARATE process with CPU/memory/file-size
//!   rlimits, a wall-clock timeout, its own process group and (best effort) no network, so a
//!   malformed file can crash only its own job.
//! * Downloads: HMAC-signed, short-lived links; outputs and inputs auto-delete by role retention.
//! * Admin API: list/create/disable/enable users, stats. Testers get 403 there.
//!
//! Put it behind a TLS reverse proxy (Caddy/nginx) in production; see README.

use crate::accounts::{HARD_MAX_INPUT_BYTES, Limits, Role, Store};
use crate::las;
use crate::Result;
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

type Resp = Response<Box<dyn Read + Send + 'static>>;

#[derive(Clone)]
pub struct Config {
    pub addr: String,
    pub data_dir: PathBuf,
    pub accounts_path: PathBuf,
    pub static_dir: PathBuf,
    /// Engine binary spawned for each job (normally this same executable).
    pub engine_bin: PathBuf,
    pub trust_proxy: bool,
    pub http_threads: usize,
    pub workers: usize,
    pub job_timeout: Duration,
    pub job_mem_bytes: u64,
    pub session_ttl: Duration,
    pub max_chunk: usize,
    pub total_storage_budget: u64,
    pub lockout_after: u32,
    pub lockout_for: Duration,
    pub keep_inputs: bool,
    pub upload_ttl: Duration,
    pub cleanup_every: Duration,
    /// Allow anyone to create a (free, email-verified) account.
    pub public_signup: bool,
    /// Public origin used in emailed links, e.g. https://lidar.example.com
    pub base_url: String,
    /// Stripe webhook signing secret (enables /api/stripe/webhook). Keep it out of the repo.
    pub stripe_webhook_secret: Option<String>,
    /// Stripe Payment Link URL; the signed-in username is appended as client_reference_id.
    pub payment_link: Option<String>,
    /// Program that reads a complete RFC822 message on stdin (e.g. "sendmail -t"). None = outbox files only.
    pub mail_command: Option<String>,
    /// Also write every outgoing email to data/outbox (development / audit).
    pub write_outbox: bool,
    /// One stderr line per request: `ip METHOD /path status ms` (no query string, no tokens)
    pub log_requests: bool,
}

impl Config {
    pub fn new(data_dir: PathBuf, accounts_path: PathBuf, static_dir: PathBuf, engine_bin: PathBuf) -> Self {
        Config {
            addr: "127.0.0.1:8080".into(), data_dir, accounts_path, static_dir, engine_bin,
            trust_proxy: false, http_threads: 64, workers: 1,
            job_timeout: Duration::from_secs(2 * 3600), job_mem_bytes: 24 << 30,
            session_ttl: Duration::from_secs(12 * 3600), max_chunk: 16 << 20,
            total_storage_budget: 200 << 30, lockout_after: 5, lockout_for: Duration::from_secs(900),
            keep_inputs: false, upload_ttl: Duration::from_secs(24 * 3600), cleanup_every: Duration::from_secs(30),
            public_signup: false, base_url: "http://127.0.0.1:8080".into(), stripe_webhook_secret: None, payment_link: None, mail_command: None, write_outbox: true, log_requests: true,
        }
    }
}

struct Session {
    user: String,
    expires: Instant,
}
struct Upload {
    owner: String,
    size: u64,
    received: u64,
    ext: &'static str,
    dir: PathBuf,
    created: Instant,
    complete: bool,
    used: bool,
    busy: bool,
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum JobState {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}
impl JobState {
    fn name(self) -> &'static str {
        match self {
            JobState::Queued => "queued",
            JobState::Running => "running",
            JobState::Done => "done",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
        }
    }
}
#[derive(Clone)]
struct JobParams {
    zfactor: Option<f32>,
    layers: Vec<String>,
    detail: String,
    contours: bool,
    interval: Option<f32>,
    preview: usize,
    res: Option<f64>,
}
struct Job {
    owner: String,
    upload: String,
    dir: PathBuf,
    params: JobParams,
    state: JobState,
    created: Instant,
    created_unix: u64,
    finished: Option<Instant>,
    expires: Option<Instant>,
    outputs: Vec<String>,
    error: Option<String>,
    stage: String,
    pid: Option<u32>,
    priority: u8,
    month_key: String,
    max_pixels: usize,
    max_cells: usize,
}
struct Fail {
    count: u32,
    first: Instant,
    locked_until: Option<Instant>,
}

pub struct Shared {
    cfg: Config,
    accounts: RwLock<Store>,
    sessions: Mutex<HashMap<String, Session>>,
    uploads: Mutex<HashMap<String, Upload>>,
    jobs: Mutex<HashMap<String, Job>>,
    queue: Mutex<Vec<String>>,
    cv: Condvar,
    usage: Mutex<HashMap<String, u32>>,
    fails: Mutex<HashMap<String, Fail>>,
    buckets: Mutex<HashMap<String, (f64, Instant)>>,
    mail_seq: std::sync::atomic::AtomicU64,
    secret: [u8; 32],
    stop: AtomicBool,
}

struct ApiErr(u16, String, Option<u64>);
fn err(code: u16, m: impl Into<String>) -> ApiErr {
    ApiErr(code, m.into(), None)
}
type ApiResult = std::result::Result<Resp, ApiErr>;

struct AuthUser {
    name: String,
    role: Role,
    limits: Limits,
}

// ---------------------------------------------------------------------------- helpers

fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}
/// "YYYY-MM" for a unix time (UTC), without a date crate.
pub fn month_key(unix: u64) -> String {
    let z = (unix / 86400) as i64 + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}")
}
fn rand_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    getrandom::fill(&mut b).expect("OS randomness");
    b.iter().map(|x| format!("{x:02x}")).collect()
}
fn valid_id(s: &str) -> bool {
    s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
fn hdr(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}
fn base_headers(h: &mut Vec<Header>) {
    h.push(hdr("X-Content-Type-Options", "nosniff"));
    h.push(hdr("Referrer-Policy", "no-referrer"));
    h.push(hdr("X-Frame-Options", "DENY"));
    h.push(hdr("Cache-Control", "no-store"));
    h.push(hdr(
        "Content-Security-Policy",
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; img-src 'self' blob: data:; worker-src 'self' blob:; connect-src 'self'; frame-ancestors 'none'",
    ));
}
fn bytes_resp(code: u16, ctype: &str, body: Vec<u8>, extra: &[(&str, String)]) -> Resp {
    let mut h = Vec::new();
    base_headers(&mut h);
    h.push(hdr("Content-Type", ctype));
    for (k, v) in extra {
        h.push(hdr(k, v));
    }
    let n = body.len();
    Response::new(StatusCode(code), h, Box::new(Cursor::new(body)) as Box<dyn Read + Send>, Some(n), None)
}
fn json_resp(code: u16, v: Value) -> Resp {
    bytes_resp(code, "application/json", serde_json::to_vec(&v).unwrap(), &[])
}
fn ok(v: Value) -> ApiResult {
    Ok(json_resp(200, v))
}
fn err_resp(e: ApiErr) -> Resp {
    let mut extra = Vec::new();
    if let Some(s) = e.2 {
        extra.push(("Retry-After", s.to_string()));
    }
    bytes_resp(e.0, "application/json", serde_json::to_vec(&json!({"error": e.1})).unwrap(), &extra)
}
fn read_json(req: &mut Request) -> std::result::Result<Value, ApiErr> {
    let mut buf = Vec::new();
    req.as_reader().take(64 * 1024 + 1).read_to_end(&mut buf).map_err(|_| err(400, "unreadable body"))?;
    if buf.len() > 64 * 1024 {
        return Err(err(413, "JSON body too large"));
    }
    serde_json::from_slice(&buf).map_err(|_| err(400, "invalid JSON"))
}
fn query(q: &str, key: &str) -> Option<String> {
    q.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| v.to_string())
}
fn sanitize_err(sh: &Shared, s: &str) -> String {
    let d = sh.cfg.data_dir.to_string_lossy().to_string();
    let s = s.replace(&d, "...");
    s.chars().filter(|c| !c.is_control()).take(300).collect()
}

fn sign(sh: &Shared, job: &str, file: &str, exp: u64) -> String {
    let mut m = Hmac::<Sha256>::new_from_slice(&sh.secret).unwrap();
    m.update(format!("{job}|{file}|{exp}").as_bytes());
    m.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn role_name(r: Role) -> &'static str {
    match r {
        Role::Admin => "admin",
        Role::Tester => "tester",
        Role::Pro => "pro",
        Role::User => "user",
    }
}
fn priority(r: Role) -> u8 {
    match r {
        Role::Admin => 3,
        Role::Tester => 2,
        Role::Pro => 1,
        Role::User => 0,
    }
}
fn limits_json(l: &Limits) -> Value {
    json!({"jobs_per_month": l.jobs_per_month, "max_input_bytes": l.max_input_bytes, "max_output_pixels": l.max_output_pixels,
           "retention_hours": l.retention_hours, "max_concurrent_jobs": l.max_concurrent_jobs, "can_administer": l.can_administer})
}

// ---------------------------------------------------------------------------- auth

fn client_ip(sh: &Shared, req: &Request) -> String {
    if sh.cfg.trust_proxy {
        if let Some(h) = req.headers().iter().find(|h| h.field.equiv("X-Forwarded-For")) {
            if let Some(first) = h.value.as_str().split(',').next() {
                return first.trim().to_string();
            }
        }
    }
    req.remote_addr().map(|a| a.ip().to_string()).unwrap_or_else(|| "unknown".into())
}

fn authenticate(sh: &Shared, req: &Request) -> std::result::Result<AuthUser, ApiErr> {
    let tok = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .and_then(|h| h.value.as_str().strip_prefix("Bearer ").map(|s| s.trim().to_string()))
        .ok_or_else(|| err(401, "login required"))?;
    let user = {
        let mut s = sh.sessions.lock().unwrap_or_else(|e| e.into_inner());
        match s.get(&tok) {
            Some(x) if x.expires > Instant::now() => x.user.clone(),
            Some(_) => {
                s.remove(&tok);
                return Err(err(401, "session expired"));
            }
            None => return Err(err(401, "login required")),
        }
    };
    let acc = sh.accounts.read().unwrap_or_else(|e| e.into_inner());
    match acc.find(&user) {
        Some(a) if !a.disabled => Ok(AuthUser { name: a.username.clone(), role: a.role, limits: a.role.limits() }),
        _ => {
            drop(acc);
            sh.sessions.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, s| s.user != user);
            Err(err(401, "account disabled"))
        }
    }
}
fn require_admin(u: &AuthUser) -> std::result::Result<(), ApiErr> {
    if u.limits.can_administer { Ok(()) } else { Err(err(403, "administrator only")) }
}

fn login(sh: &Shared, req: &mut Request, ip: &str) -> ApiResult {
    let body = read_json(req)?;
    let (u, p) = (body["username"].as_str().unwrap_or("").to_ascii_lowercase(), body["password"].as_str().unwrap_or("").to_string());
    if u.len() > 64 || p.len() > 256 {
        return Err(err(400, "bad credentials format"));
    }
    let (k_user, k_ip) = (format!("{ip}|{u}"), format!("{ip}|*"));
    let now = Instant::now();
    {
        let f = sh.fails.lock().unwrap_or_else(|e| e.into_inner());
        for k in [&k_user, &k_ip] {
            if let Some(x) = f.get(k) {
                if let Some(t) = x.locked_until {
                    if t > now {
                        return Err(ApiErr(429, "too many failed logins; try again later".into(), Some((t - now).as_secs() + 1)));
                    }
                }
            }
        }
    }
    let good = { sh.accounts.read().unwrap_or_else(|e| e.into_inner()).authenticate(&u, &p).map(|a| (a.username.clone(), a.role)) };
    match good {
        Some((name, role)) => {
            sh.fails.lock().unwrap_or_else(|e| e.into_inner()).remove(&k_user);
            let token = rand_hex(32);
            let mut s = sh.sessions.lock().unwrap_or_else(|e| e.into_inner());
            s.retain(|_, x| x.expires > now);
            // keep at most 5 live sessions per user (oldest evicted)
            let mut mine: Vec<(String, Instant)> = s.iter().filter(|(_, x)| x.user == name).map(|(t, x)| (t.clone(), x.expires)).collect();
            mine.sort_by_key(|m| m.1);
            while mine.len() >= 5 {
                s.remove(&mine.remove(0).0);
            }
            s.insert(token.clone(), Session { user: name.clone(), expires: now + sh.cfg.session_ttl });
            let l = role.limits();
            ok(json!({"token": token, "username": name, "role": role_name(role), "limits": limits_json(&l)}))
        }
        None => {
            let mut f = sh.fails.lock().unwrap_or_else(|e| e.into_inner());
            for (k, threshold) in [(&k_user, sh.cfg.lockout_after), (&k_ip, sh.cfg.lockout_after * 4)] {
                let e = f.entry(k.clone()).or_insert(Fail { count: 0, first: now, locked_until: None });
                if now.duration_since(e.first) > Duration::from_secs(900) {
                    *e = Fail { count: 0, first: now, locked_until: None };
                }
                e.count += 1;
                if e.count >= threshold {
                    e.locked_until = Some(now + sh.cfg.lockout_for);
                    e.count = 0;
                    e.first = now;
                }
            }
            Err(err(401, "invalid username or password"))
        }
    }
}

// ---------------------------------------------------------------------------- uploads

fn month_jobs(sh: &Shared, user: &str) -> u32 {
    *sh.usage.lock().unwrap_or_else(|e| e.into_inner()).get(&format!("{user}|{}", month_key(now_unix()))).unwrap_or(&0)
}

fn upload_create(sh: &Shared, u: &AuthUser, req: &mut Request) -> ApiResult {
    let b = read_json(req)?;
    let name = b["filename"].as_str().unwrap_or("").to_ascii_lowercase();
    let ext: &'static str = match name.rsplit_once('.').map(|(_, e)| e).unwrap_or("") {
        "laz" => "laz",
        "las" => "las",
        "xyz" => "xyz",
        "txt" => "txt",
        "csv" => "csv",
        "pts" => "pts",
        "ply" => "ply",
        "e57" => "e57",
        _ => return Err(err(415, "unsupported format: accepted are .las .laz .e57 .xyz .txt .csv .pts and .ply point clouds (for other formats, export to LAZ first)")),
    };
    let size = b["size"].as_u64().ok_or_else(|| err(400, "size (bytes) required"))?;
    let cap = u.limits.max_input_bytes.min(HARD_MAX_INPUT_BYTES);
    if size == 0 {
        return Err(err(400, "empty file"));
    }
    if size > cap {
        return Err(err(413, format!("file too large for your plan: limit is {:.1} GB, file is {:.1} GB", cap as f64 / 1e9, size as f64 / 1e9)));
    }
    let mut up = sh.uploads.lock().unwrap_or_else(|e| e.into_inner());
    let mine: Vec<&Upload> = up.values().filter(|x| x.owner == u.name && !x.used).collect();
    if mine.len() >= 3 {
        return Err(err(429, "too many unfinished uploads; finish or wait for expiry"));
    }
    if mine.iter().map(|x| x.size).sum::<u64>() + size > cap * 2 {
        return Err(err(429, "storage allowance for unfinished uploads exceeded"));
    }
    let total: u64 = up.values().map(|x| x.size).sum();
    if total + size > sh.cfg.total_storage_budget {
        return Err(err(507, "server storage is full; try again later"));
    }
    let id = rand_hex(16);
    let dir = sh.cfg.data_dir.join("uploads").join(&id);
    std::fs::create_dir_all(&dir).map_err(|_| err(500, "storage error"))?;
    std::fs::File::create(dir.join(format!("input.{ext}"))).map_err(|_| err(500, "storage error"))?;
    up.insert(id.clone(), Upload { owner: u.name.clone(), size, received: 0, ext, dir, created: Instant::now(), complete: false, used: false, busy: false });
    Ok(json_resp(201, json!({"id": id, "chunk_size": 8 << 20, "max_chunk": sh.cfg.max_chunk})))
}

fn upload_status(sh: &Shared, u: &AuthUser, id: &str) -> ApiResult {
    let up = sh.uploads.lock().unwrap_or_else(|e| e.into_inner());
    match up.get(id) {
        Some(x) if x.owner == u.name => ok(json!({"id": id, "size": x.size, "received": x.received, "complete": x.complete})),
        _ => Err(err(404, "no such upload")),
    }
}

fn upload_chunk(sh: &Shared, u: &AuthUser, id: &str, q: &str, req: &mut Request) -> ApiResult {
    let offset: u64 = query(q, "offset").and_then(|v| v.parse().ok()).ok_or_else(|| err(400, "offset required"))?;
    let len = req.body_length().ok_or_else(|| err(411, "Content-Length required"))? as u64;
    if len == 0 || len > sh.cfg.max_chunk as u64 {
        return Err(err(413, format!("chunk must be 1..{} bytes", sh.cfg.max_chunk)));
    }
    let (path, before) = {
        let mut up = sh.uploads.lock().unwrap_or_else(|e| e.into_inner());
        let x = match up.get_mut(id) {
            Some(x) if x.owner == u.name => x,
            _ => return Err(err(404, "no such upload")),
        };
        if x.complete {
            return Err(err(409, "upload already complete"));
        }
        if x.busy {
            return Err(err(409, "another chunk is being written"));
        }
        if offset != x.received {
            return Err(err(409, format!("offset mismatch: server has {} bytes; resume from there", x.received)));
        }
        if x.received + len > x.size {
            return Err(err(413, "chunk exceeds declared file size"));
        }
        x.busy = true;
        (x.dir.join(format!("input.{}", x.ext)), x.received)
    };
    let res = (|| -> std::io::Result<u64> {
        let mut f = std::fs::OpenOptions::new().write(true).open(&path)?;
        f.seek(SeekFrom::Start(before))?;
        let n = std::io::copy(&mut req.as_reader().take(len), &mut f)?;
        if n != len {
            f.set_len(before)?;
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "short chunk"));
        }
        Ok(n)
    })();
    let mut up = sh.uploads.lock().unwrap_or_else(|e| e.into_inner());
    let x = up.get_mut(id).ok_or_else(|| err(404, "no such upload"))?;
    x.busy = false;
    match res {
        Ok(n) => {
            x.received += n;
            ok(json!({"received": x.received, "size": x.size}))
        }
        Err(_) => {
            let _ = std::fs::OpenOptions::new().write(true).open(&path).and_then(|f| f.set_len(x.received));
            Err(err(400, "chunk incomplete; retry from the reported offset"))
        }
    }
}

fn upload_complete(sh: &Shared, u: &AuthUser, id: &str) -> ApiResult {
    let path = {
        let mut up = sh.uploads.lock().unwrap_or_else(|e| e.into_inner());
        let x = match up.get_mut(id) {
            Some(x) if x.owner == u.name => x,
            _ => return Err(err(404, "no such upload")),
        };
        if x.received != x.size {
            return Err(err(409, format!("incomplete: {} of {} bytes received", x.received, x.size)));
        }
        if x.busy {
            return Err(err(409, "chunk in progress"));
        }
        x.dir.join(format!("input.{}", x.ext))
    };
    // other formats: cheap content check here; the real conversion happens inside the sandboxed job
    if !matches!(path.extension().and_then(|e| e.to_str()), Some("las" | "laz")) {
        return match crate::convert::sniff(&path) {
            Ok(()) => {
                if let Some(x) = sh.uploads.lock().unwrap_or_else(|e| e.into_inner()).get_mut(id) {
                    x.complete = true;
                }
                ok(json!({"id": id, "info": {"format": path.extension().and_then(|e| e.to_str()).unwrap_or("")}}))
            }
            Err(e) => {
                if let Some(x) = sh.uploads.lock().unwrap_or_else(|e| e.into_inner()).remove(id) {
                    let _ = std::fs::remove_dir_all(x.dir);
                }
                Err(err(422, e))
            }
        };
    }
    // verify from header bytes, never from the filename
    let verdict = (|| -> std::result::Result<Value, String> {
        let f = std::fs::File::open(&path).map_err(|_| "storage error".to_string())?;
        let mut r = BufReader::new(f);
        let (info, vlr) = las::read_info(&mut r).map_err(|e| format!("not a valid LAS/LAZ file: {e}"))?;
        if info.point_format > 10 {
            return Err(format!("unsupported LAS point format {}", info.point_format));
        }
        if info.compressed && vlr.is_none() {
            return Err("corrupt LAZ header".into());
        }
        let (w, h) = (info.max[0] - info.min[0], info.max[1] - info.min[1]);
        if !(w > 0.0 && h > 0.0) || w > 1.0e7 || h > 1.0e7 || info.num_points == 0 {
            return Err("file header has empty or absurd bounds / zero points".into());
        }
        if !info.compressed {
            let need = info.data_offset + info.num_points * info.record_len as u64;
            let have = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if need > have {
                return Err("file is truncated (header promises more points than present)".into());
            }
        }
        Ok(json!({"points": info.num_points, "point_format": info.point_format, "compressed": info.compressed,
                  "extent_m": [w, h], "epsg": info.epsg, "las_version": format!("{}.{}", info.version.0, info.version.1)}))
    })();
    match verdict {
        Ok(v) => {
            sh.uploads.lock().unwrap_or_else(|e| e.into_inner()).get_mut(id).map(|x| x.complete = true);
            ok(json!({"id": id, "info": v}))
        }
        Err(e) => {
            if let Some(x) = sh.uploads.lock().unwrap_or_else(|e| e.into_inner()).remove(id) {
                let _ = std::fs::remove_dir_all(x.dir);
            }
            Err(err(422, e))
        }
    }
}

// ---------------------------------------------------------------------------- jobs

const LAYERS: [&str; 6] = ["hillshade", "slope", "lrm", "tint", "tintshaded", "contours"];

fn job_create(sh: &Shared, u: &AuthUser, req: &mut Request) -> ApiResult {
    let b = read_json(req)?;
    let uid = b["upload"].as_str().unwrap_or("");
    if !valid_id(uid) {
        return Err(err(400, "upload id required"));
    }
    let layers: Vec<String> = match b["layers"].as_array() {
        Some(a) if !a.is_empty() && a.len() <= 6 => a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect(),
        None => vec!["tintshaded".into()],
        _ => return Err(err(400, "layers must be a non-empty list")),
    };
    if layers.iter().any(|l| !LAYERS.contains(&l.as_str())) {
        return Err(err(400, format!("unknown layer; choose from {:?}", LAYERS)));
    }
    let detail = b["detail"].as_str().unwrap_or("medium").to_string();
    if !["low", "medium", "high", "ultra"].contains(&detail.as_str()) {
        return Err(err(400, "detail must be low, medium, high or ultra"));
    }
    let interval = match b["interval"].as_f64() {
        Some(v) if (0.01..=1000.0).contains(&v) => Some(v as f32),
        Some(_) => return Err(err(400, "interval must be 0.01..1000 m")),
        None => None,
    };
    let res = match b["res"].as_f64() {
        Some(v) if (0.05..=1000.0).contains(&v) => Some(v),
        Some(_) => return Err(err(400, "res must be 0.05..1000 m")),
        None => None,
    };
    let zfactor = match b["zfactor"].as_f64() {
        Some(v) if (0.5..=10.0).contains(&v) => Some(v as f32),
        Some(_) => return Err(err(400, "zfactor (vertical exaggeration) must be 0.5..10")),
        None => None,
    };
    let preview = b["preview"].as_u64().unwrap_or(1).clamp(1, 50) as usize;
    let contours = b["contours"].as_bool().unwrap_or(false);

    // concurrency + quota are checked and charged under one lock so they can't be raced
    let mut jobs = sh.jobs.lock().unwrap_or_else(|e| e.into_inner());
    let active = jobs.values().filter(|j| j.owner == u.name && matches!(j.state, JobState::Queued | JobState::Running)).count() as u32;
    if active >= u.limits.max_concurrent_jobs + 2 {
        return Err(err(429, "you have too many jobs queued or running; wait for one to finish"));
    }
    let mk = month_key(now_unix());
    {
        let mut usage = sh.usage.lock().unwrap_or_else(|e| e.into_inner());
        let key = format!("{}|{mk}", u.name);
        let used = *usage.get(&key).unwrap_or(&0);
        if let Some(cap) = u.limits.jobs_per_month {
            if used >= cap {
                return Err(err(402, format!("monthly job limit reached ({cap} on your plan); it resets next month or upgrade")));
            }
        }
        // validate the upload only after the cheap checks, then charge
        let mut up = sh.uploads.lock().unwrap_or_else(|e| e.into_inner());
        let x = match up.get_mut(uid) {
            Some(x) if x.owner == u.name => x,
            _ => return Err(err(404, "no such upload")),
        };
        if !x.complete || x.used {
            return Err(err(409, "upload is not complete or was already used"));
        }
        x.used = true;
        usage.insert(key, used + 1);
        save_usage(sh, &usage);
    }
    let id = rand_hex(16);
    let dir = sh.cfg.data_dir.join("jobs").join(&id);
    if std::fs::create_dir_all(&dir).is_err() {
        return Err(err(500, "storage error"));
    }
    let big = matches!(u.role, Role::Tester | Role::Admin | Role::Pro);
    let job = Job {
        owner: u.name.clone(), upload: uid.to_string(), dir,
        params: JobParams { zfactor, layers, detail, contours, interval, preview, res },
        state: JobState::Queued, created: Instant::now(), created_unix: now_unix(), finished: None, expires: None,
        outputs: vec![], error: None, stage: "queued".into(), pid: None, priority: priority(u.role), month_key: mk,
        max_pixels: u.limits.max_output_pixels, max_cells: if big { 64_000_000 } else { 16_000_000 },
    };
    write_meta(&job, &id);
    jobs.insert(id.clone(), job);
    drop(jobs);
    sh.queue.lock().unwrap_or_else(|e| e.into_inner()).push(id.clone());
    sh.cv.notify_one();
    Ok(json_resp(202, json!({"id": id, "state": "queued"})))
}

fn save_usage(sh: &Shared, usage: &HashMap<String, u32>) {
    let _ = std::fs::write(sh.cfg.data_dir.join("usage.json"), serde_json::to_vec(usage).unwrap_or_default());
}

fn job_json(j: &Job, id: &str) -> Value {
    json!({"id": id, "state": j.state.name(), "stage": j.stage, "created": j.created_unix, "layers": j.params.layers,
           "detail": j.params.detail, "outputs": j.outputs, "error": j.error,
           "expires_in_s": j.expires.map(|e| e.saturating_duration_since(Instant::now()).as_secs())})
}

fn job_get<'a>(jobs: &'a HashMap<String, Job>, u: &AuthUser, id: &str) -> std::result::Result<&'a Job, ApiErr> {
    match jobs.get(id) {
        Some(j) if j.owner == u.name => Ok(j),
        _ => Err(err(404, "no such job")),
    }
}

fn job_cancel(sh: &Shared, u: &AuthUser, id: &str) -> ApiResult {
    let mut jobs = sh.jobs.lock().unwrap_or_else(|e| e.into_inner());
    let j = match jobs.get_mut(id) {
        Some(j) if j.owner == u.name => j,
        _ => return Err(err(404, "no such job")),
    };
    match j.state {
        JobState::Queued => {
            j.state = JobState::Cancelled;
            j.stage = "cancelled".into();
            let key = format!("{}|{}", j.owner, j.month_key);
            let mut us = sh.usage.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(c) = us.get_mut(&key) {
                *c = c.saturating_sub(1);
            }
            save_usage(sh, &us);
            drop(us);
            sh.queue.lock().unwrap_or_else(|e| e.into_inner()).retain(|q| q != id);
        }
        JobState::Running => {
            if let Some(pid) = j.pid {
                unsafe { libc::kill(-(pid as i32), libc::SIGKILL) };
            }
            j.state = JobState::Cancelled;
        }
        _ => {}
    }
    ok(json!({"id": id, "state": j.state.name()}))
}

fn job_links(sh: &Shared, u: &AuthUser, id: &str) -> ApiResult {
    let jobs = sh.jobs.lock().unwrap_or_else(|e| e.into_inner());
    let j = job_get(&jobs, u, id)?;
    let exp = now_unix() + 900;
    let links: Vec<Value> = j.outputs.iter().map(|f| json!({"file": f, "url": format!("/dl/{id}/{f}?exp={exp}&sig={}", sign(sh, id, f, exp))})).collect();
    ok(json!({"links": links, "valid_for_s": 900}))
}

fn download(sh: &Shared, id: &str, file: &str, q: &str) -> ApiResult {
    let exp: u64 = query(q, "exp").and_then(|v| v.parse().ok()).ok_or_else(|| err(403, "bad link"))?;
    let sig = query(q, "sig").unwrap_or_default();
    if exp < now_unix() || !ct_eq(sig.as_bytes(), sign(sh, id, file, exp).as_bytes()) {
        return Err(err(403, "link expired or invalid"));
    }
    let path = {
        let jobs = sh.jobs.lock().unwrap_or_else(|e| e.into_inner());
        match jobs.get(id) {
            Some(j) if j.state == JobState::Done && j.outputs.iter().any(|o| o == file) => j.dir.join(file),
            _ => return Err(err(404, "not found")),
        }
    };
    let f = std::fs::File::open(&path).map_err(|_| err(404, "not found"))?;
    let n = f.metadata().map(|m| m.len() as usize).unwrap_or(0);
    let ctype = if file.ends_with(".png") { "image/png" } else { "text/plain" };
    let mut h = Vec::new();
    base_headers(&mut h);
    h.push(hdr("Content-Type", ctype));
    h.push(hdr("Content-Disposition", &format!("attachment; filename=\"{file}\"")));
    Ok(Response::new(StatusCode(200), h, Box::new(f) as Box<dyn Read + Send>, Some(n), None))
}

// ---------------------------------------------------------------------------- persistence across restarts

fn write_meta(j: &Job, id: &str) {
    let rem = j.expires.map(|e| e.saturating_duration_since(Instant::now()).as_secs());
    let v = json!({"id": id, "owner": j.owner, "state": j.state.name(), "outputs": j.outputs, "error": j.error,
        "created_unix": j.created_unix, "expires_unix": rem.map(|r| now_unix() + r), "month_key": j.month_key,
        "params": {"layers": j.params.layers, "detail": j.params.detail, "contours": j.params.contours, "interval": j.params.interval,
                   "preview": j.params.preview, "res": j.params.res, "zfactor": j.params.zfactor},
        "priority": j.priority, "max_pixels": j.max_pixels, "max_cells": j.max_cells});
    let tmp = j.dir.join("meta.json.tmp");
    if std::fs::write(&tmp, serde_json::to_vec(&v).unwrap_or_default()).is_ok() {
        let _ = std::fs::rename(&tmp, j.dir.join("meta.json"));
    }
}

/// Reload finished jobs after a restart; anything that was queued/running is failed and its quota refunded.
fn restore_jobs(cfg: &Config, usage: &mut HashMap<String, u32>) -> HashMap<String, Job> {
    let mut out = HashMap::new();
    let Ok(rd) = std::fs::read_dir(cfg.data_dir.join("jobs")) else { return out };
    for e in rd.flatten() {
        let dir = e.path();
        let meta: Option<Value> = std::fs::read(dir.join("meta.json")).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let Some(m) = meta else {
            let _ = std::fs::remove_dir_all(&dir);
            continue;
        };
        let id = m["id"].as_str().unwrap_or("").to_string();
        let owner = m["owner"].as_str().unwrap_or("").to_string();
        let month = m["month_key"].as_str().unwrap_or("").to_string();
        let state = m["state"].as_str().unwrap_or("");
        let expires = m["expires_unix"].as_u64();
        if state == "done" && expires.map(|x| x > now_unix()).unwrap_or(false) && valid_id(&id) {
            let p = &m["params"];
            out.insert(id.clone(), Job {
                owner, upload: String::new(), dir, state: JobState::Done, created: Instant::now(), created_unix: m["created_unix"].as_u64().unwrap_or(0),
                finished: Some(Instant::now()), expires: Some(Instant::now() + Duration::from_secs(expires.unwrap() - now_unix())),
                outputs: m["outputs"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
                error: None, stage: "done".into(), pid: None, priority: m["priority"].as_u64().unwrap_or(0) as u8, month_key: month,
                max_pixels: m["max_pixels"].as_u64().unwrap_or(0) as usize, max_cells: m["max_cells"].as_u64().unwrap_or(0) as usize,
                params: JobParams {
                    zfactor: p["zfactor"].as_f64().map(|v| v as f32), layers: p["layers"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default(),
                    detail: p["detail"].as_str().unwrap_or("medium").into(), contours: p["contours"].as_bool().unwrap_or(false),
                    interval: p["interval"].as_f64().map(|v| v as f32), preview: p["preview"].as_u64().unwrap_or(1) as usize, res: p["res"].as_f64(),
                },
            });
        } else {
            if matches!(state, "queued" | "running") {
                // interrupted by the restart: never delivered, so don't charge for it
                if let Some(c) = usage.get_mut(&format!("{owner}|{month}")) {
                    *c = c.saturating_sub(1);
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    out
}

// ---------------------------------------------------------------------------- worker

fn pick_job(sh: &Shared) -> Option<String> {
    let mut q = sh.queue.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        if sh.stop.load(Ordering::SeqCst) {
            return None;
        }
        if !q.is_empty() {
            let jobs = sh.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let best = (0..q.len()).max_by_key(|&i| {
                let j = &jobs[&q[i]];
                (j.priority, std::cmp::Reverse(j.created))
            });
            drop(jobs);
            if let Some(i) = best {
                return Some(q.remove(i));
            }
        }
        q = sh.cv.wait_timeout(q, Duration::from_millis(500)).unwrap_or_else(|e| e.into_inner()).0;
    }
}

fn worker_loop(sh: Arc<Shared>) {
    while let Some(id) = pick_job(&sh) {
        run_job(&sh, &id);
    }
}

fn run_job(sh: &Arc<Shared>, id: &str) {
    let (params, dir, upload_id, max_pixels, max_cells, owner, month) = {
        let mut jobs = sh.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(j) = jobs.get_mut(id) else { return };
        if j.state != JobState::Queued {
            return;
        }
        j.state = JobState::Running;
        j.stage = "starting".into();
        (j.params.clone(), j.dir.clone(), j.upload.clone(), j.max_pixels, j.max_cells, j.owner.clone(), j.month_key.clone())
    };
    let (input, up_dir) = {
        let up = sh.uploads.lock().unwrap_or_else(|e| e.into_inner());
        match up.get(&upload_id) {
            Some(x) => (x.dir.join(format!("input.{}", x.ext)), x.dir.clone()),
            None => {
                finish_job(sh, id, JobState::Failed, Some("input file expired".into()), vec![], &owner, &month, true);
                return;
            }
        }
    };
    let mut cmd = std::process::Command::new(&sh.cfg.engine_bin);
    cmd.arg("render").arg(&input).arg("--out-dir").arg(&dir).arg("--layers").arg(params.layers.join(","))
        .arg("--detail").arg(&params.detail).arg("--max-pixels").arg(max_pixels.to_string()).arg("--max-cells").arg(max_cells.to_string());
    if params.contours {
        cmd.arg("--contours");
    }
    if let Some(i) = params.interval {
        cmd.arg("--interval").arg(i.to_string());
    }
    if let Some(z) = params.zfactor {
        cmd.arg("--zfactor").arg(z.to_string());
    }
    if let Some(r) = params.res {
        cmd.arg("--res").arg(r.to_string());
    }
    if params.preview > 1 {
        cmd.arg("--preview").arg(params.preview.to_string());
    }
    cmd.env_clear().current_dir(&dir).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
    let (mem, cpu) = (sh.cfg.job_mem_bytes, sh.cfg.job_timeout.as_secs().max(1) * 16);
    unsafe {
        cmd.pre_exec(move || {
            libc::setsid(); // own process group so a kill takes down every thread/child
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
            let lim = |res: libc::__rlimit_resource_t, v: u64| {
                let r = libc::rlimit { rlim_cur: v, rlim_max: v };
                libc::setrlimit(res, &r);
            };
            lim(libc::RLIMIT_AS, mem);
            lim(libc::RLIMIT_CPU, cpu);
            lim(libc::RLIMIT_FSIZE, 2 << 30);
            lim(libc::RLIMIT_CORE, 0);
            libc::unshare(libc::CLONE_NEWNET); // best effort (needs CAP_SYS_ADMIN, absent in a hardened container)
            deny_network(); // works without any capability: socket()/socketpair() fail for the engine and its children
            Ok(())
        });
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            finish_job(sh, id, JobState::Failed, Some(format!("could not start engine: {e}")), vec![], &owner, &month, true);
            return;
        }
    };
    if let Some(j) = sh.jobs.lock().unwrap_or_else(|e| e.into_inner()).get_mut(id) {
        j.pid = Some(child.id());
    }
    let tail = Arc::new(Mutex::new(Vec::<String>::new()));
    let reader = child.stderr.take().map(|e| {
        let (sh2, id2, tail2) = (sh.clone(), id.to_string(), tail.clone());
        std::thread::spawn(move || {
            for line in BufReader::new(e).lines().map_while(|l| l.ok()) {
                let line = line.trim().to_string();
                if line.is_empty() {
                    continue;
                }
                if let Some(j) = sh2.jobs.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&id2) {
                    j.stage = line.chars().take(120).collect();
                }
                let mut t = tail2.lock().unwrap_or_else(|e| e.into_inner());
                t.push(line);
                if t.len() > 40 {
                    t.remove(0);
                }
            }
        })
    });
    // generous but proportional: 5 min + 3 min per GB of input, never above the configured cap. A corrupt file that
    // somehow stalls the engine can then hold the worker for minutes, not hours.
    let in_bytes = std::fs::metadata(&input).map(|m| m.len()).unwrap_or(0);
    let time_limit = Duration::from_secs(300 + 180 * in_bytes / 1_000_000_000).min(sh.cfg.job_timeout);
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(_) => break None,
        }
        let cancelled = sh.jobs.lock().unwrap_or_else(|e| e.into_inner()).get(id).map(|j| j.state == JobState::Cancelled).unwrap_or(true);
        if cancelled || started.elapsed() > time_limit || sh.stop.load(Ordering::SeqCst) {
            unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
            let _ = child.wait();
            if let Some(r) = reader {
                let _ = r.join();
            }
            if cancelled {
                finish_job(sh, id, JobState::Cancelled, None, vec![], &owner, &month, true);
            } else {
                finish_job(sh, id, JobState::Failed, Some("job exceeded the time limit".into()), vec![], &owner, &month, true);
            }
            let _ = std::fs::remove_dir_all(&up_dir);
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    if let Some(r) = reader {
        let _ = r.join();
    }
    let lines = tail.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let _ = std::fs::write(dir.join("log.txt"), lines.join("\n"));
    let mut outputs: Vec<String> = std::fs::read_dir(&dir)
        .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).filter(|n| n.ends_with(".png") || n.ends_with(".pgw")).collect())
        .unwrap_or_default();
    outputs.sort();
    let success = status.map(|s| s.success()).unwrap_or(false) && outputs.iter().any(|o| o.ends_with(".png"));
    if success {
        finish_job(sh, id, JobState::Done, None, outputs, &owner, &month, false);
    } else {
        let why = lines.iter().rev().find(|l| l.starts_with("Error") || l.contains("error")).or(lines.last()).cloned().unwrap_or_else(|| "engine failed".into());
        finish_job(sh, id, JobState::Failed, Some(sanitize_err(sh, &why)), vec![], &owner, &month, true);
    }
    if !sh.cfg.keep_inputs {
        let _ = std::fs::remove_dir_all(&up_dir);
        sh.uploads.lock().unwrap_or_else(|e| e.into_inner()).remove(&upload_id);
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_job(sh: &Shared, id: &str, state: JobState, error: Option<String>, outputs: Vec<String>, owner: &str, month: &str, refund: bool) {
    let retention = {
        let acc = sh.accounts.read().unwrap_or_else(|e| e.into_inner());
        acc.find(owner).map(|a| a.role.limits().retention_hours).unwrap_or(24)
    };
    {
        let mut jobs = sh.jobs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(j) = jobs.get_mut(id) {
            j.state = state;
            j.error = error;
            j.outputs = outputs;
            j.pid = None;
            j.finished = Some(Instant::now());
            j.expires = Some(Instant::now() + Duration::from_secs(retention as u64 * 3600));
            j.stage = state.name().into();
            write_meta(j, id);
        }
    }
    // failed / cancelled jobs don't cost the user a quota unit
    if refund {
        let mut us = sh.usage.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = us.get_mut(&format!("{owner}|{month}")) {
            *c = c.saturating_sub(1);
        }
        save_usage(sh, &us);
    }
}

/// Install a seccomp filter on the calling thread (inherited across fork/exec) that makes `socket` and `socketpair`
/// fail with EPERM and kills the process on any foreign syscall ABI. No capability is needed (unlike a network
/// namespace), so it also works in a container started with `cap_drop: ALL`. Only async-signal-safe calls, so it is
/// usable between fork and exec. Returns whether the filter was installed.
pub fn deny_network() -> bool {
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xC000_003E;
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xC000_00B7;
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    return false;
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    unsafe {
        const LD_ABS: u16 = 0x20; // BPF_LD | BPF_W | BPF_ABS
        const JEQ: u16 = 0x15; // BPF_JMP | BPF_JEQ | BPF_K
        const JGE: u16 = 0x35; // BPF_JMP | BPF_JGE | BPF_K
        const RET: u16 = 0x06;
        let i = |code: u16, jt: u8, jf: u8, k: u32| libc::sock_filter { code, jt, jf, k };
        let prog = [
            i(LD_ABS, 0, 0, 4),                       // 0: arch
            i(JEQ, 0, 6, ARCH),                       // 1: not our ABI -> kill
            i(LD_ABS, 0, 0, 0),                       // 2: syscall number
            i(JGE, 4, 0, 0x4000_0000),                // 3: x32 ABI range -> kill
            i(JEQ, 2, 0, libc::SYS_socket as u32),    // 4
            i(JEQ, 1, 0, libc::SYS_socketpair as u32),// 5
            i(RET, 0, 0, 0x7fff_0000),                // 6: allow
            i(RET, 0, 0, 0x0005_0000 | libc::EPERM as u32), // 7: errno EPERM
            i(RET, 0, 0, 0x8000_0000),                // 8: kill process
        ];
        let fp = libc::sock_fprog { len: prog.len() as u16, filter: prog.as_ptr() as *mut libc::sock_filter };
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0 && libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &fp as *const _) == 0
    }
}

fn cleanup_loop(sh: Arc<Shared>) {
    let mut last = Instant::now();
    while !sh.stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(200));
        if last.elapsed() < sh.cfg.cleanup_every {
            continue;
        }
        last = Instant::now();
        let now = Instant::now();
        sh.sessions.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, s| s.expires > now);
        sh.fails.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, f| f.locked_until.map(|t| t > now).unwrap_or(now.duration_since(f.first) < Duration::from_secs(900)));
        {
            let mut acc = sh.accounts.write().unwrap_or_else(|e| e.into_inner());
            if acc.purge_unverified(48 * 3600) > 0 {
                let _ = acc.save(&sh.cfg.accounts_path);
            }
        }
        sh.buckets.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, (_, at)| now.duration_since(*at) < Duration::from_secs(7200));
        let mut dead = Vec::new();
        {
            let mut jobs = sh.jobs.lock().unwrap_or_else(|e| e.into_inner());
            jobs.retain(|_, j| {
                let gone = j.expires.map(|e| e <= now).unwrap_or(false);
                if gone {
                    dead.push(j.dir.clone());
                }
                !gone
            });
        }
        {
            let mut up = sh.uploads.lock().unwrap_or_else(|e| e.into_inner());
            up.retain(|_, x| {
                let gone = !x.busy && now.duration_since(x.created) > sh.cfg.upload_ttl;
                if gone {
                    dead.push(x.dir.clone());
                }
                !gone
            });
        }
        for d in dead {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}

// ---------------------------------------------------------------------------- admin

fn admin_users(sh: &Shared, u: &AuthUser) -> ApiResult {
    require_admin(u)?;
    let acc = sh.accounts.read().unwrap_or_else(|e| e.into_inner());
    let list: Vec<Value> = acc.accounts.iter().map(|a| json!({"username": a.username, "role": role_name(a.role), "disabled": a.disabled, "jobs_this_month": month_jobs(sh, &a.username)})).collect();
    ok(json!({"users": list}))
}
fn admin_create(sh: &Shared, u: &AuthUser, req: &mut Request) -> ApiResult {
    require_admin(u)?;
    let b = read_json(req)?;
    let name = b["username"].as_str().unwrap_or("");
    let role = match b["role"].as_str().unwrap_or("user") {
        "user" => Role::User,
        "tester" => Role::Tester,
        "pro" => Role::Pro,
        _ => return Err(err(400, "role must be user, pro or tester (admins are created from the command line)")),
    };
    let mut acc = sh.accounts.write().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = acc.find(name) {
        if e.role == Role::Admin {
            return Err(err(403, "cannot modify an admin through the API"));
        }
    }
    let pw = acc.set_generated(name, role).map_err(|e| err(400, e.to_string()))?;
    acc.save(&sh.cfg.accounts_path).map_err(|_| err(500, "could not save accounts"))?;
    drop(acc);
    sh.sessions.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, s| s.user != name.to_ascii_lowercase());
    Ok(json_resp(201, json!({"username": name.to_ascii_lowercase(), "role": role_name(role), "password": pw, "note": "shown once"})))
}
fn admin_toggle(sh: &Shared, u: &AuthUser, who: &str, disable: bool) -> ApiResult {
    require_admin(u)?;
    if disable && who.eq_ignore_ascii_case(&u.name) {
        return Err(err(400, "you cannot disable your own account"));
    }
    let mut acc = sh.accounts.write().unwrap_or_else(|e| e.into_inner());
    acc.find_mut(who).ok_or_else(|| err(404, "no such user"))?.disabled = disable;
    acc.save(&sh.cfg.accounts_path).map_err(|_| err(500, "could not save accounts"))?;
    drop(acc);
    if disable {
        sh.sessions.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, s| !s.user.eq_ignore_ascii_case(who));
    }
    ok(json!({"username": who.to_ascii_lowercase(), "disabled": disable}))
}
fn admin_stats(sh: &Shared, u: &AuthUser) -> ApiResult {
    require_admin(u)?;
    let jobs = sh.jobs.lock().unwrap_or_else(|e| e.into_inner());
    let count = |s: JobState| jobs.values().filter(|j| j.state == s).count();
    let up = sh.uploads.lock().unwrap_or_else(|e| e.into_inner());
    ok(json!({"queued": count(JobState::Queued), "running": count(JobState::Running), "done": count(JobState::Done), "failed": count(JobState::Failed),
              "uploads": up.len(), "upload_bytes": up.values().map(|x| x.size).sum::<u64>(), "sessions": sh.sessions.lock().unwrap_or_else(|e| e.into_inner()).len()}))
}

// ---------------------------------------------------------------------------- sign-up, email, billing

/// Token bucket: `cap` burst, refilling `per_sec`. Err carries seconds until a token is free.
fn rate(sh: &Shared, key: String, cap: f64, per_sec: f64) -> std::result::Result<(), ApiErr> {
    let now = Instant::now();
    let mut b = sh.buckets.lock().unwrap_or_else(|e| e.into_inner());
    if b.len() > 50_000 {
        b.retain(|_, (t, at)| *t < cap || now.duration_since(*at) < Duration::from_secs(3600)); // bound memory
    }
    let e = b.entry(key).or_insert((cap, now));
    e.0 = (e.0 + now.duration_since(e.1).as_secs_f64() * per_sec).min(cap);
    e.1 = now;
    if e.0 >= 1.0 {
        e.0 -= 1.0;
        Ok(())
    } else {
        Err(ApiErr(429, "too many requests; slow down and try again shortly".into(), Some(((1.0 - e.0) / per_sec).ceil() as u64)))
    }
}

fn send_mail(sh: &Shared, to: &str, subject: &str, body: &str) {
    // `to` was validated by normalize_email (no control characters or separators), so it cannot inject headers
    let msg = format!("To: {to}\nSubject: {subject}\nContent-Type: text/plain; charset=utf-8\n\n{body}\n");
    if sh.cfg.write_outbox {
        let n = sh.mail_seq.fetch_add(1, Ordering::SeqCst);
        let dir = sh.cfg.data_dir.join("outbox");
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join(format!("{:06}-{}.txt", n, now_unix())), &msg);
    }
    if let Some(cmd) = &sh.cfg.mail_command {
        if let Ok(mut c) = std::process::Command::new("sh").arg("-c").arg(cmd).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn() {
            if let Some(mut i) = c.stdin.take() {
                let _ = i.write_all(msg.as_bytes());
            }
            std::thread::spawn(move || {
                let _ = c.wait();
            });
        }
    }
}

fn verify_token(sh: &Shared, user: &str, exp: u64) -> String {
    let mut m = Hmac::<Sha256>::new_from_slice(&sh.secret).unwrap();
    m.update(format!("verify|{user}|{exp}").as_bytes());
    m.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}

fn public_config(sh: &Shared) -> ApiResult {
    ok(json!({"signup_open": sh.cfg.public_signup, "billing": sh.cfg.payment_link.is_some()}))
}

fn signup(sh: &Shared, req: &mut Request, ip: &str) -> ApiResult {
    if !sh.cfg.public_signup {
        return Err(err(403, "sign-ups are closed; ask the administrator for an account"));
    }
    // loose limit on attempts (typos are normal); the strict budget below only applies to requests that send mail
    rate(sh, format!("signup_try|{ip}"), 30.0, 30.0 / 3600.0)?;
    let b = read_json(req)?;
    if b["website"].as_str().map(|s| !s.is_empty()).unwrap_or(false) {
        // honeypot field that real users never see: pretend success, create nothing
        return Ok(json_resp(202, json!({"message": "check your email to finish signing up"})));
    }
    if b["accept_terms"].as_bool() != Some(true) {
        return Err(err(400, "you must accept the terms to create an account"));
    }
    let email = crate::accounts::normalize_email(b["email"].as_str().unwrap_or("")).map_err(|e| err(400, e))?;
    let username = b["username"].as_str().unwrap_or("").to_string();
    let password = b["password"].as_str().unwrap_or("").to_string();
    let generic = || Ok(json_resp(202, json!({"message": "check your email to finish signing up"})));
    // anything past this point can send an email: 3 per hour per IP and 200 per hour overall (no mail-bombing a victim)
    let spend = || -> std::result::Result<(), ApiErr> {
        rate(sh, format!("signup_mail|{ip}"), 3.0, 3.0 / 3600.0)?;
        rate(sh, "signup_mail|*".into(), 200.0, 200.0 / 3600.0)
    };
    let mut acc = sh.accounts.write().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = acc.find_by_email(&email) {
        // do not reveal that the address is registered: same response, different email
        spend()?;
        let note = if existing.verified { "Someone (hopefully you) tried to sign up with this address, but it already has an account. Sign in instead." } else { "This address already has a pending sign-up. Use the verification link we sent earlier." };
        drop(acc);
        send_mail(sh, &email, "LiDAR to PNG: sign-up", note);
        return generic();
    }
    // validate first (cheap, no mail), then spend budget, then create
    let probe = acc.find(&username).is_some();
    if probe {
        return Err(err(400, "that username is taken"));
    }
    crate::accounts::password_policy(&password, username.trim()).map_err(|e| err(400, e))?;
    spend()?;
    acc.create_unverified(&username, &email, &password).map_err(|e| err(400, e))?;
    acc.save(&sh.cfg.accounts_path).map_err(|_| err(500, "could not save account"))?;
    drop(acc);
    let user = username.trim().to_ascii_lowercase();
    let exp = now_unix() + 86400;
    let link = format!("{}/app.html?verify={user}.{exp}.{}", sh.cfg.base_url.trim_end_matches('/'), verify_token(sh, &user, exp));
    send_mail(sh, &email, "Confirm your LiDAR to PNG account", &format!("Welcome, {user}!\n\nConfirm your email to activate the account (link valid 24 hours):\n{link}\n\nIf you did not sign up, ignore this message."));
    generic()
}

fn verify_email(sh: &Shared, q: &str, ip: &str) -> ApiResult {
    rate(sh, format!("verify|{ip}"), 20.0, 20.0 / 600.0)?;
    let tok = query(q, "token").unwrap_or_default();
    let parts: Vec<&str> = tok.split('.').collect();
    let bad = || err(400, "this link is invalid or has expired");
    let [user, exp, sig] = parts.as_slice() else { return Err(bad()) };
    let exp: u64 = exp.parse().map_err(|_| bad())?;
    if exp < now_unix() || !ct_eq(sig.as_bytes(), verify_token(sh, user, exp).as_bytes()) {
        return Err(bad());
    }
    let mut acc = sh.accounts.write().unwrap_or_else(|e| e.into_inner());
    let a = acc.find_mut(user).ok_or_else(bad)?;
    a.verified = true;
    acc.save(&sh.cfg.accounts_path).map_err(|_| err(500, "could not save account"))?;
    ok(json!({"verified": true, "username": user}))
}

// ---------------------------------------------------------------------------- password reset / change, account deletion

fn bearer(req: &Request) -> Option<String> {
    req.headers().iter().find(|h| h.field.equiv("Authorization")).map(|h| h.value.as_str().trim_start_matches("Bearer ").trim().to_string())
}
/// Reset links are bound to the CURRENT password hash, so they work exactly once (any password change invalidates them).
fn reset_token(sh: &Shared, user: &str, exp: u64, pw_hash: &str) -> String {
    let mut m = Hmac::<Sha256>::new_from_slice(&sh.secret).unwrap();
    m.update(format!("reset|{user}|{exp}|{pw_hash}").as_bytes());
    m.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect()
}
fn resettable(a: &crate::accounts::Account) -> bool {
    a.verified && !a.disabled && matches!(a.role, Role::User | Role::Pro)
}

fn password_forgot(sh: &Shared, req: &mut Request, ip: &str) -> ApiResult {
    rate(sh, format!("forgot_try|{ip}"), 20.0, 20.0 / 3600.0)?;
    let b = read_json(req)?;
    let generic = || Ok(json_resp(202, json!({"message": "if that address has an account, a reset link is on its way"})));
    let Ok(email) = crate::accounts::normalize_email(b["email"].as_str().unwrap_or("")) else { return generic() };
    // budgets are spent whether or not the address exists, so the response never reveals which addresses are registered,
    // and nobody can mail-bomb a victim (3 per hour per recipient, 3 per hour per IP, 200 per hour overall)
    rate(sh, format!("forgot_ip|{ip}"), 3.0, 3.0 / 3600.0)?;
    rate(sh, format!("forgot_to|{email}"), 3.0, 3.0 / 3600.0)?;
    rate(sh, "forgot_all".into(), 200.0, 200.0 / 3600.0)?;
    let found = sh.accounts.read().unwrap_or_else(|e| e.into_inner()).find_by_email(&email).filter(|a| resettable(a)).map(|a| (a.username.clone(), a.password_hash.clone()));
    if let Some((user, ph)) = found {
        let exp = now_unix() + 3600;
        let link = format!("{}/app.html?reset={user}.{exp}.{}", sh.cfg.base_url.trim_end_matches('/'), reset_token(sh, &user, exp, &ph));
        send_mail(sh, &email, "Reset your LiDAR to PNG password", &format!("Hello {user},\n\nSomeone asked to reset the password for this account. Use this link within 1 hour (it works once):\n{link}\n\nIf this was not you, ignore this message; your password has not changed."));
    }
    generic()
}

fn password_reset(sh: &Shared, req: &mut Request, ip: &str) -> ApiResult {
    rate(sh, format!("reset|{ip}"), 20.0, 20.0 / 600.0)?;
    let b = read_json(req)?;
    let tok = b["token"].as_str().unwrap_or("").to_string();
    let password = b["password"].as_str().unwrap_or("").to_string();
    let bad = || err(400, "this reset link is invalid, already used, or has expired");
    let parts: Vec<&str> = tok.split('.').collect();
    let [user, exp, sig] = parts.as_slice() else { return Err(bad()) };
    let exp: u64 = exp.parse().map_err(|_| bad())?;
    if exp < now_unix() {
        return Err(bad());
    }
    let check = |acc: &Store| -> std::result::Result<String, ApiErr> {
        let a = acc.find(user).filter(|a| resettable(a)).ok_or_else(bad)?;
        if ct_eq(sig.as_bytes(), reset_token(sh, &a.username, exp, &a.password_hash).as_bytes()) { Ok(a.username.clone()) } else { Err(bad()) }
    };
    // verify the link, then the password policy (a weak password does not burn the link), hash outside the lock
    let name = check(&sh.accounts.read().unwrap_or_else(|e| e.into_inner()))?;
    crate::accounts::password_policy(&password, &name).map_err(|e| err(400, e))?;
    let h = crate::accounts::hash_password(&password).map_err(|_| err(500, "could not hash password"))?;
    let mut acc = sh.accounts.write().unwrap_or_else(|e| e.into_inner());
    check(&acc)?; // re-check under the write lock: two simultaneous uses of one link cannot both win
    let a = acc.find_mut(&name).ok_or_else(bad)?;
    a.password_hash = h;
    a.password_changed_unix = now_unix();
    a.verified = true; // receiving the link proves control of the address
    acc.save(&sh.cfg.accounts_path).map_err(|_| err(500, "could not save account"))?;
    drop(acc);
    sh.sessions.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, s| s.user != name);
    sh.fails.lock().unwrap_or_else(|e| e.into_inner()).retain(|k, _| !k.contains(&name));
    ok(json!({"ok": true, "username": name}))
}

fn password_change(sh: &Shared, u: &AuthUser, req: &mut Request) -> ApiResult {
    if u.role == Role::Tester {
        return Err(err(403, "the shared test account's password can only be rotated by the administrator"));
    }
    rate(sh, format!("pwchange|{}", u.name), 8.0, 8.0 / 600.0)?;
    let b = read_json(req)?;
    let (current, password) = (b["current"].as_str().unwrap_or(""), b["password"].as_str().unwrap_or(""));
    if sh.accounts.read().unwrap_or_else(|e| e.into_inner()).authenticate(&u.name, current).is_none() {
        return Err(err(403, "current password is incorrect"));
    }
    crate::accounts::password_policy(password, &u.name).map_err(|e| err(400, e))?;
    let h = crate::accounts::hash_password(password).map_err(|_| err(500, "could not hash password"))?;
    {
        let mut acc = sh.accounts.write().unwrap_or_else(|e| e.into_inner());
        let a = acc.find_mut(&u.name).ok_or_else(|| err(401, "account gone"))?;
        a.password_hash = h;
        a.password_changed_unix = now_unix();
        acc.save(&sh.cfg.accounts_path).map_err(|_| err(500, "could not save account"))?;
    }
    // every OTHER session of this user is signed out; the one making the request stays
    let keep = bearer(req).unwrap_or_default();
    sh.sessions.lock().unwrap_or_else(|e| e.into_inner()).retain(|t, s| s.user != u.name || *t == keep);
    ok(json!({"ok": true}))
}

fn account_delete(sh: &Shared, u: &AuthUser, req: &mut Request) -> ApiResult {
    match u.role {
        Role::Admin | Role::Tester => return Err(err(403, "admin and test accounts are managed by the administrator")),
        Role::Pro => return Err(err(409, "cancel your Pro subscription first (it downgrades the account), then delete it")),
        Role::User => {}
    }
    rate(sh, format!("pwchange|{}", u.name), 8.0, 8.0 / 600.0)?;
    let b = read_json(req)?;
    if sh.accounts.read().unwrap_or_else(|e| e.into_inner()).authenticate(&u.name, b["password"].as_str().unwrap_or("")).is_none() {
        return Err(err(403, "password is incorrect"));
    }
    // refuse while work is in flight (cancel or wait), then erase everything the user owns
    let mut dirs = Vec::new();
    {
        let mut jobs = sh.jobs.lock().unwrap_or_else(|e| e.into_inner());
        let mut up = sh.uploads.lock().unwrap_or_else(|e| e.into_inner());
        if jobs.values().any(|j| j.owner == u.name && matches!(j.state, JobState::Queued | JobState::Running)) || up.values().any(|x| x.owner == u.name && x.busy) {
            return Err(err(409, "you have a job or upload in progress; cancel it or wait for it to finish, then delete the account"));
        }
        jobs.retain(|_, j| if j.owner == u.name { dirs.push(j.dir.clone()); false } else { true });
        up.retain(|_, x| if x.owner == u.name { dirs.push(x.dir.clone()); false } else { true });
    }
    {
        let mut acc = sh.accounts.write().unwrap_or_else(|e| e.into_inner());
        acc.remove(&u.name);
        acc.save(&sh.cfg.accounts_path).map_err(|_| err(500, "could not save accounts"))?;
    }
    sh.sessions.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, s| s.user != u.name);
    for d in dirs {
        let _ = std::fs::remove_dir_all(d);
    }
    ok(json!({"deleted": true}))
}

fn billing_link(sh: &Shared, u: &AuthUser) -> ApiResult {
    let Some(base) = &sh.cfg.payment_link else { return Err(err(404, "billing is not enabled")) };
    if u.role != Role::User {
        return Err(err(409, "your account is already on a paid or special plan"));
    }
    let email = sh.accounts.read().unwrap_or_else(|e| e.into_inner()).find(&u.name).and_then(|a| a.email.clone());
    let sep = if base.contains('?') { '&' } else { '?' };
    let mut url = format!("{base}{sep}client_reference_id={}", u.name);
    if let Some(e) = email {
        url.push_str(&format!("&prefilled_email={}", e.replace('+', "%2B").replace('@', "%40")));
    }
    ok(json!({"url": url}))
}

/// Stripe webhook. Verifies `Stripe-Signature` (t=<unix>,v1=<hex HMAC-SHA256 of "t.body">) with a 5 minute tolerance,
/// then upgrades/downgrades by client_reference_id / customer id. Admin and tester accounts are never touched.
fn stripe_webhook(sh: &Shared, req: &mut Request) -> ApiResult {
    let Some(secret) = &sh.cfg.stripe_webhook_secret else { return Err(err(404, "not found")) };
    let sig_h = req.headers().iter().find(|h| h.field.equiv("Stripe-Signature")).map(|h| h.value.as_str().to_string()).ok_or_else(|| err(400, "missing signature"))?;
    let mut body = Vec::new();
    req.as_reader().take(256 * 1024 + 1).read_to_end(&mut body).map_err(|_| err(400, "unreadable body"))?;
    if body.len() > 256 * 1024 {
        return Err(err(413, "payload too large"));
    }
    let mut t = 0u64;
    let mut v1: Vec<String> = Vec::new();
    for part in sig_h.split(',') {
        match part.split_once('=') {
            Some(("t", v)) => t = v.parse().unwrap_or(0),
            Some(("v1", v)) => v1.push(v.to_string()),
            _ => {}
        }
    }
    let mut m = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    m.update(t.to_string().as_bytes());
    m.update(b".");
    m.update(&body);
    let expect: String = m.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect();
    let fresh = now_unix().abs_diff(t) <= 300;
    if !fresh || !v1.iter().any(|s| ct_eq(s.as_bytes(), expect.as_bytes())) {
        return Err(err(400, "invalid signature"));
    }
    let ev: Value = serde_json::from_slice(&body).map_err(|_| err(400, "invalid JSON"))?;
    let obj = &ev["data"]["object"];
    let mut acc = sh.accounts.write().unwrap_or_else(|e| e.into_inner());
    let mut changed = None;
    match ev["type"].as_str().unwrap_or("") {
        "checkout.session.completed" => {
            if let Some(user) = obj["client_reference_id"].as_str() {
                if let Some(a) = acc.find_mut(user) {
                    if a.role == Role::User {
                        a.role = Role::Pro;
                    }
                    if let Some(c) = obj["customer"].as_str() {
                        a.stripe_customer = Some(c.to_string());
                    }
                    changed = Some(a.username.clone());
                }
            }
        }
        "customer.subscription.deleted" | "customer.subscription.updated" => {
            let status = obj["status"].as_str().unwrap_or("canceled");
            let dead = ev["type"] == "customer.subscription.deleted" || ["canceled", "unpaid", "incomplete_expired"].contains(&status);
            if dead {
                if let Some(a) = obj["customer"].as_str().and_then(|c| acc.find_by_customer(c)) {
                    if a.role == Role::Pro {
                        a.role = Role::User;
                    }
                    changed = Some(a.username.clone());
                }
            }
        }
        _ => {}
    }
    if let Some(u) = &changed {
        acc.save(&sh.cfg.accounts_path).map_err(|_| err(500, "could not save accounts"))?;
        drop(acc);
        // new limits apply at once: the next request re-reads the role, no re-login needed
        let _ = u;
    }
    ok(json!({"received": true, "applied": changed}))
}

// ---------------------------------------------------------------------------- routing

const STATIC_FILES: [(&str, &str); 10] = [
    ("terms.html", "text/html; charset=utf-8"),
    ("app.html", "text/html; charset=utf-8"), ("app.js", "text/javascript"), ("index.html", "text/html; charset=utf-8"),
    ("local.js", "text/javascript"), ("engine.js", "text/javascript"), ("worker.js", "text/javascript"),
    ("pipeline.js", "text/javascript"), ("lidar_engine.wasm", "application/wasm"), ("style.css", "text/css"),
];

fn serve_static(sh: &Shared, name: &str) -> ApiResult {
    let name = if name.is_empty() { "app.html" } else { name };
    let Some((_, ct)) = STATIC_FILES.iter().find(|(n, _)| *n == name) else { return Err(err(404, "not found")) };
    let body = std::fs::read(sh.cfg.static_dir.join(name)).map_err(|_| err(404, "not found"))?;
    let mut r = bytes_resp(200, ct, body, &[]);
    // static assets may be cached briefly; API responses never are
    r = r.with_header(hdr("Cache-Control", "no-cache"));
    Ok(r)
}

fn route(sh: &Arc<Shared>, req: &mut Request, ip: &str) -> ApiResult {
    let method = req.method().clone();
    let url = req.url().to_string();
    let (path, q) = url.split_once('?').unwrap_or((url.as_str(), ""));
    let seg: Vec<&str> = path.trim_matches('/').split('/').filter(|s| !s.is_empty()).collect();
    if seg.first().map(|s| *s != "api" && *s != "dl").unwrap_or(true) {
        return if method == Method::Get { serve_static(sh, seg.first().copied().unwrap_or("")) } else { Err(err(405, "method not allowed")) };
    }
    if let ["dl", id, file] = seg.as_slice() {
        if !valid_id(id) || !file.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'_' || c == b'-') || file.contains("..") {
            return Err(err(404, "not found"));
        }
        return download(sh, id, file, q);
    }
    match (&method, seg.as_slice()) {
        (Method::Post, ["api", "login"]) => {
            rate(sh, format!("login|{ip}"), 30.0, 0.5)?;
            return login(sh, req, ip);
        }
        (Method::Get, ["api", "config"]) => return public_config(sh),
        (Method::Post, ["api", "signup"]) => return signup(sh, req, ip),
        (Method::Get, ["api", "verify"]) => return verify_email(sh, q, ip),
        (Method::Post, ["api", "password", "forgot"]) => return password_forgot(sh, req, ip),
        (Method::Post, ["api", "password", "reset"]) => return password_reset(sh, req, ip),
        (Method::Post, ["api", "stripe", "webhook"]) => return stripe_webhook(sh, req),
        _ => {}
    }
    let u = authenticate(sh, req)?;
    // per-user ceiling on API calls (chunk uploads are sequential and bounded by bandwidth, so they pass easily)
    rate(sh, format!("user|{}", u.name), 600.0, 60.0)?;
    let id_ok = |s: &str| if valid_id(s) { Ok(()) } else { Err(err(404, "not found")) };
    match (&method, seg.as_slice()) {
        (Method::Post, ["api", "logout"]) => {
            if let Some(h) = req.headers().iter().find(|h| h.field.equiv("Authorization")) {
                let t = h.value.as_str().trim_start_matches("Bearer ").trim().to_string();
                sh.sessions.lock().unwrap_or_else(|e| e.into_inner()).remove(&t);
            }
            ok(json!({"ok": true}))
        }
        (Method::Get, ["api", "billing", "link"]) => billing_link(sh, &u),
        (Method::Post, ["api", "password", "change"]) => password_change(sh, &u, req),
        (Method::Delete, ["api", "account"]) => account_delete(sh, &u, req),
        (Method::Get, ["api", "me"]) => ok(json!({"username": u.name, "role": role_name(u.role), "limits": limits_json(&u.limits), "jobs_this_month": month_jobs(sh, &u.name)})),
        (Method::Post, ["api", "uploads"]) => upload_create(sh, &u, req),
        (Method::Get, ["api", "uploads", id]) => {
            id_ok(id)?;
            upload_status(sh, &u, id)
        }
        (Method::Put, ["api", "uploads", id]) => {
            id_ok(id)?;
            upload_chunk(sh, &u, id, q, req)
        }
        (Method::Post, ["api", "uploads", id, "complete"]) => {
            id_ok(id)?;
            upload_complete(sh, &u, id)
        }
        (Method::Post, ["api", "jobs"]) => job_create(sh, &u, req),
        (Method::Get, ["api", "jobs"]) => {
            let jobs = sh.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let mut v: Vec<(&String, &Job)> = jobs.iter().filter(|(_, j)| j.owner == u.name).collect();
            v.sort_by_key(|(_, j)| std::cmp::Reverse(j.created));
            ok(json!({"jobs": v.iter().map(|(i, j)| job_json(j, i)).collect::<Vec<_>>()}))
        }
        (Method::Get, ["api", "jobs", id]) => {
            id_ok(id)?;
            let jobs = sh.jobs.lock().unwrap_or_else(|e| e.into_inner());
            ok(job_json(job_get(&jobs, &u, id)?, id))
        }
        (Method::Delete, ["api", "jobs", id]) => {
            id_ok(id)?;
            job_cancel(sh, &u, id)
        }
        (Method::Get, ["api", "jobs", id, "links"]) => {
            id_ok(id)?;
            job_links(sh, &u, id)
        }
        (Method::Get, ["api", "admin", "users"]) => admin_users(sh, &u),
        (Method::Post, ["api", "admin", "users"]) => admin_create(sh, &u, req),
        (Method::Post, ["api", "admin", "users", who, "disable"]) => admin_toggle(sh, &u, who, true),
        (Method::Post, ["api", "admin", "users", who, "enable"]) => admin_toggle(sh, &u, who, false),
        (Method::Get, ["api", "admin", "stats"]) => admin_stats(sh, &u),
        _ => Err(err(404, "not found")),
    }
}

fn handle(sh: &Arc<Shared>, mut req: Request) {
    let ip = client_ip(sh, &req);
    let t0 = Instant::now();
    let (method, path) = (req.method().to_string(), req.url().split('?').next().unwrap_or("").to_string());
    // a bug in one request must not take the worker thread (or, via a poisoned lock, the whole server) down with it
    let resp = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| route(sh, &mut req, &ip))) {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => err_resp(e),
        Err(_) => err_resp(err(500, "internal error")),
    };
    if sh.cfg.log_requests {
        eprintln!("{} {} {} {} {}ms", ip, method, path, resp.status_code().0, t0.elapsed().as_millis());
    }
    let _ = req.respond(resp);
}

// ---------------------------------------------------------------------------- start / stop

pub struct RunningServer {
    pub addr: std::net::SocketAddr,
    shared: Arc<Shared>,
    server: Arc<Server>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl RunningServer {
    pub fn shutdown(self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        self.shared.cv.notify_all();
        for _ in 0..self.threads.len() {
            self.server.unblock();
        }
        for t in self.threads {
            let _ = t.join();
        }
    }
}

pub fn start(cfg: Config) -> Result<RunningServer> {
    // unfinished uploads can't resume after a restart (the client restarts them); finished results survive
    let _ = std::fs::remove_dir_all(cfg.data_dir.join("uploads"));
    std::fs::create_dir_all(cfg.data_dir.join("uploads"))?;
    std::fs::create_dir_all(cfg.data_dir.join("jobs"))?;
    let accounts = Store::load(&cfg.accounts_path).map_err(|e| format!("cannot read accounts file {}: {e} (run `lidar accounts init` first)", cfg.accounts_path.display()))?;
    let secret_path = cfg.data_dir.join("secret.key");
    let secret: [u8; 32] = match std::fs::read(&secret_path) {
        Ok(b) if b.len() == 32 => b.try_into().unwrap(),
        _ => {
            let mut s = [0u8; 32];
            getrandom::fill(&mut s).map_err(|e| format!("OS randomness: {e}"))?;
            std::fs::write(&secret_path, s)?;
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o600))?;
            }
            s
        }
    };
    let mut usage: HashMap<String, u32> = std::fs::read(cfg.data_dir.join("usage.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let restored = restore_jobs(&cfg, &mut usage);
    let _ = std::fs::write(cfg.data_dir.join("usage.json"), serde_json::to_vec(&usage).unwrap_or_default());
    let server = Arc::new(Server::http(&cfg.addr).map_err(|e| format!("cannot bind {}: {e}", cfg.addr))?);
    let addr = server.server_addr().to_ip().ok_or("not an IP listener")?;
    let shared = Arc::new(Shared {
        cfg: cfg.clone(), accounts: RwLock::new(accounts), sessions: Mutex::new(HashMap::new()), uploads: Mutex::new(HashMap::new()),
        jobs: Mutex::new(restored), queue: Mutex::new(Vec::new()), cv: Condvar::new(), usage: Mutex::new(usage),
        fails: Mutex::new(HashMap::new()), buckets: Mutex::new(HashMap::new()), mail_seq: std::sync::atomic::AtomicU64::new(0), secret, stop: AtomicBool::new(false),
    });
    let mut threads = Vec::new();
    for _ in 0..cfg.http_threads.max(1) {
        let (sh, srv) = (shared.clone(), server.clone());
        threads.push(std::thread::spawn(move || {
            while !sh.stop.load(Ordering::SeqCst) {
                match srv.recv() {
                    Ok(req) => handle(&sh, req),
                    Err(_) => break,
                }
            }
        }));
    }
    for _ in 0..cfg.workers.max(1) {
        let sh = shared.clone();
        threads.push(std::thread::spawn(move || worker_loop(sh)));
    }
    {
        let sh = shared.clone();
        threads.push(std::thread::spawn(move || cleanup_loop(sh)));
    }
    Ok(RunningServer { addr, shared, server, threads })
}

#[allow(dead_code)]
fn _unused(_: &Path, _: &mut dyn Write) {}
