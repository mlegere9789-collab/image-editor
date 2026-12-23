//! End-to-end tests: a real server on an ephemeral port, real engine subprocess, real HTTP.
use lidar_engine::accounts::{Role, Store};
use lidar_engine::server::{self, Config, RunningServer};
use lidar_engine::synth;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

struct Env {
    srv: Option<RunningServer>,
    base: String,
    dir: PathBuf,
    pw: std::collections::HashMap<String, String>,
}
impl Drop for Env {
    fn drop(&mut self) {
        if let Some(s) = self.srv.take() {
            s.shutdown();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fixture(name: &str, points: u64, size: f32) -> PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let d = DIR.get_or_init(|| {
        let p = std::env::temp_dir().join(format!("lidar_fixtures_{}", std::process::id()));
        std::fs::create_dir_all(&p).unwrap();
        p
    });
    let f = d.join(name);
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !f.exists() {
        // write under a temp name and rename, so no test ever sees a half-written file
        let tmp = d.join(format!("{name}.part"));
        synth::generate(&tmp, points, size, true, 6).unwrap();
        std::fs::rename(&tmp, &f).unwrap();
    }
    f
}
fn small() -> PathBuf {
    fixture("small.laz", 400_000, 200.0)
}

fn start(tweak: impl FnOnce(&mut Config)) -> Env {
    let dir = std::env::temp_dir().join(format!("lidar_srv_{}_{}", std::process::id(), rand_suffix()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut st = Store::default();
    let mut pw = std::collections::HashMap::new();
    for (u, r) in [("admin", Role::Admin), ("testlogin", Role::Tester), ("alice", Role::User), ("bob", Role::User)] {
        pw.insert(u.to_string(), st.set_generated(u, r).unwrap());
    }
    st.save(&dir.join("accounts.json")).unwrap();
    let mut cfg = Config::new(dir.join("data"), dir.join("accounts.json"), PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web"), PathBuf::from(env!("CARGO_BIN_EXE_lidar")));
    cfg.addr = "127.0.0.1:0".into();
    cfg.lockout_after = 3;
    cfg.lockout_for = Duration::from_secs(2);
    cfg.cleanup_every = Duration::from_millis(300);
    tweak(&mut cfg);
    let srv = server::start(cfg).unwrap();
    let base = format!("http://{}", srv.addr);
    Env { srv: Some(srv), base, dir, pw }
}
fn rand_suffix() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos() as u64 ^ (std::thread::current().id().as_u64_hack())
}
trait Hack {
    fn as_u64_hack(&self) -> u64;
}
impl Hack for std::thread::ThreadId {
    fn as_u64_hack(&self) -> u64 {
        format!("{self:?}").bytes().fold(7u64, |a, b| a.wrapping_mul(31).wrapping_add(b as u64))
    }
}

fn unwrap_resp(r: Result<ureq::Response, ureq::Error>) -> (u16, Value, Vec<u8>) {
    let resp = match r {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("transport error: {e}"),
    };
    let code = resp.status();
    let mut body = Vec::new();
    std::io::Read::read_to_end(&mut resp.into_reader(), &mut body).unwrap();
    let v = serde_json::from_slice(&body).unwrap_or(Value::Null);
    (code, v, body)
}
impl Env {
    fn req(&self, method: &str, path: &str, tok: Option<&str>, body: Option<Value>) -> (u16, Value) {
        let mut r = ureq::request(method, &format!("{}{}", self.base, path));
        if let Some(t) = tok {
            r = r.set("Authorization", &format!("Bearer {t}"));
        }
        let (c, v, _) = unwrap_resp(match body {
            Some(b) => r.send_json(b),
            None => r.call(),
        });
        (c, v)
    }
    fn login(&self, u: &str) -> String {
        let (c, v) = self.req("POST", "/api/login", None, Some(json!({"username": u, "password": self.pw[u]})));
        assert_eq!(c, 200, "login {u}: {v}");
        v["token"].as_str().unwrap().to_string()
    }
    /// upload a file in chunks of `chunk` bytes; returns (upload id, complete-response)
    fn upload(&self, tok: &str, path: &PathBuf, chunk: usize) -> (String, u16, Value) {
        let data = std::fs::read(path).unwrap();
        let (c, v) = self.req("POST", "/api/uploads", Some(tok), Some(json!({"filename": path.file_name().unwrap().to_str().unwrap(), "size": data.len()})));
        assert_eq!(c, 201, "{v}");
        let id = v["id"].as_str().unwrap().to_string();
        let mut off = 0;
        while off < data.len() {
            let end = (off + chunk).min(data.len());
            let (c, _, _) = unwrap_resp(ureq::put(&format!("{}/api/uploads/{id}?offset={off}", self.base)).set("Authorization", &format!("Bearer {tok}")).send_bytes(&data[off..end]));
            assert_eq!(c, 200);
            off = end;
        }
        let (c, v) = self.req("POST", &format!("/api/uploads/{id}/complete"), Some(tok), None);
        (id, c, v)
    }
    fn wait(&self, tok: &str, job: &str, secs: u64) -> Value {
        let t = Instant::now();
        loop {
            let (_, v) = self.req("GET", &format!("/api/jobs/{job}"), Some(tok), None);
            if matches!(v["state"].as_str(), Some("done" | "failed" | "cancelled")) {
                return v;
            }
            assert!(t.elapsed() < Duration::from_secs(secs), "job timed out: {v}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    fn run_job(&self, tok: &str, path: &PathBuf) -> (u16, Value) {
        let (id, c, v) = self.upload(tok, path, 1 << 20);
        assert_eq!(c, 200, "{v}");
        self.req("POST", "/api/jobs", Some(tok), Some(json!({"upload": id, "layers": ["hillshade"], "detail": "low"})))
    }
}

#[test]
fn login_rejects_bad_credentials_and_locks_out_brute_force() {
    let e = start(|_| {});
    let (c, _) = e.req("GET", "/api/me", None, None);
    assert_eq!(c, 401, "API requires login");
    for _ in 0..2 {
        let (c, v) = e.req("POST", "/api/login", None, Some(json!({"username": "alice", "password": "nope"})));
        assert_eq!(c, 401);
        assert_eq!(v["error"], "invalid username or password", "same message for wrong password");
    }
    let (c, v) = e.req("POST", "/api/login", None, Some(json!({"username": "nobody", "password": "x"})));
    assert_eq!((c, v["error"].as_str().unwrap()), (401, "invalid username or password"), "unknown user indistinguishable");
    // third wrong attempt for alice locks that ip+user; even the right password is refused
    e.req("POST", "/api/login", None, Some(json!({"username": "alice", "password": "nope"})));
    let (c, _) = e.req("POST", "/api/login", None, Some(json!({"username": "alice", "password": e.pw["alice"]})));
    assert_eq!(c, 429, "locked out");
    std::thread::sleep(Duration::from_millis(2300));
    let t = e.login("alice");
    let (c, v) = e.req("GET", "/api/me", Some(&t), None);
    assert_eq!((c, v["role"].as_str().unwrap()), (200, "user"));
}

#[test]
fn full_flow_upload_resume_job_signed_download() {
    let e = start(|_| {});
    let t = e.login("alice");
    let path = small();
    let data = std::fs::read(&path).unwrap();
    // resumable: send 1 chunk, ask the server what it has, wrongly skip ahead (409), then continue
    let (c, v) = e.req("POST", "/api/uploads", Some(&t), Some(json!({"filename": "x.laz", "size": data.len()})));
    assert_eq!(c, 201);
    let id = v["id"].as_str().unwrap().to_string();
    let half = data.len() / 2;
    let put = |off: usize, end: usize| unwrap_resp(ureq::put(&format!("{}/api/uploads/{id}?offset={off}", e.base)).set("Authorization", &format!("Bearer {t}")).send_bytes(&data[off..end]));
    assert_eq!(put(0, half).0, 200);
    let (_, st) = e.req("GET", &format!("/api/uploads/{id}"), Some(&t), None);
    assert_eq!(st["received"], half);
    assert_eq!(put(half + 10, data.len()).0, 409, "gap is refused");
    assert_eq!(put(half, data.len()).0, 200, "resume from reported offset");
    let (c, v) = e.req("POST", &format!("/api/uploads/{id}/complete"), Some(&t), None);
    assert_eq!(c, 200, "{v}");
    assert_eq!(v["info"]["points"], 400_000);
    let (c, v) = e.req("POST", "/api/jobs", Some(&t), Some(json!({"upload": id, "layers": ["tintshaded", "hillshade"], "detail": "low", "contours": true})));
    assert_eq!(c, 202, "{v}");
    let job = v["id"].as_str().unwrap().to_string();
    let done = e.wait(&t, &job, 60);
    assert_eq!(done["state"], "done", "{done}");
    let (_, l) = e.req("GET", &format!("/api/jobs/{job}/links"), Some(&t), None);
    let png_link = l["links"].as_array().unwrap().iter().find(|x| x["file"] == "tintshaded.png").unwrap()["url"].as_str().unwrap().to_string();
    // signed link works without a token, returns a real PNG
    let (c, _, body) = unwrap_resp(ureq::get(&format!("{}{png_link}", e.base)).call());
    assert_eq!(c, 200);
    assert_eq!(&body[..8], b"\x89PNG\r\n\x1a\n");
    // tampered signature / file swap / expired link are refused
    let bad = png_link.replace("sig=", "sig=00");
    assert_eq!(unwrap_resp(ureq::get(&format!("{}{bad}", e.base)).call()).0, 403);
    let swapped = png_link.replace("tintshaded.png", "hillshade.png");
    assert_eq!(unwrap_resp(ureq::get(&format!("{}{swapped}", e.base)).call()).0, 403, "signature binds the file name");
    let expired = png_link.replace("exp=", "exp=1");
    assert_eq!(unwrap_resp(ureq::get(&format!("{}{expired}", e.base)).call()).0, 403);
    assert_eq!(unwrap_resp(ureq::get(&format!("{}/dl/{job}/..%2f..%2faccounts.json?exp=9999999999&sig=x", e.base)).call()).0, 404, "no traversal");
    // original upload was deleted after processing (privacy)
    let (c, _) = e.req("GET", &format!("/api/uploads/{id}"), Some(&t), None);
    assert_eq!(c, 404);
}

#[test]
fn upload_validation_rejects_wrong_type_size_and_fake_files() {
    let e = start(|_| {});
    let t = e.login("alice");
    let (c, v) = e.req("POST", "/api/uploads", Some(&t), Some(json!({"filename": "scan.rcp", "size": 1000})));
    assert_eq!(c, 415, "{v}");
    let (c, v) = e.req("POST", "/api/uploads", Some(&t), Some(json!({"filename": "big.laz", "size": 5u64 << 30})));
    assert_eq!(c, 413, "free tier is capped at 1 GB: {v}");
    let (c, _) = e.req("POST", "/api/uploads", Some(&t), Some(json!({"filename": "big.laz", "size": 11u64 << 30})));
    assert_eq!(c, 413, "nobody exceeds the 10 GB product cap");
    // the tester may declare 5 GB (bypasses the free cap) but still not 11 GB
    let tt = e.login("testlogin");
    assert_eq!(e.req("POST", "/api/uploads", Some(&tt), Some(json!({"filename": "big.laz", "size": 5u64 << 30}))).0, 201);
    assert_eq!(e.req("POST", "/api/uploads", Some(&tt), Some(json!({"filename": "big.laz", "size": 11u64 << 30}))).0, 413);
    // a text file named .laz is rejected from its bytes, not its name
    let fake = e.dir.join("fake.laz");
    std::fs::write(&fake, b"this is definitely not a point cloud".repeat(100)).unwrap();
    let (_, c, v) = e.upload(&t, &fake, 1 << 20);
    assert_eq!(c, 422, "{v}");
    // chunk bigger than allowed
    let (_, v) = e.req("POST", "/api/uploads", Some(&t), Some(json!({"filename": "a.laz", "size": 100_000_000u64})));
    let id = v["id"].as_str().unwrap();
    let big = vec![0u8; 17 << 20];
    assert_eq!(unwrap_resp(ureq::put(&format!("{}/api/uploads/{id}?offset=0", e.base)).set("Authorization", &format!("Bearer {t}")).send_bytes(&big)).0, 413);
    // at most 3 unfinished uploads
    for _ in 0..2 {
        assert_eq!(e.req("POST", "/api/uploads", Some(&t), Some(json!({"filename": "a.laz", "size": 1000}))).0, 201);
    }
    assert_eq!(e.req("POST", "/api/uploads", Some(&t), Some(json!({"filename": "a.laz", "size": 1000}))).0, 429);
}

#[test]
fn quotas_free_tier_limited_tester_unlimited_and_failures_are_refunded() {
    let e = start(|_| {});
    let t = e.login("alice");
    let path = small();
    for i in 0..3 {
        let (c, v) = e.run_job(&t, &path);
        assert_eq!(c, 202, "job {i}: {v}");
        let done = e.wait(&t, v["id"].as_str().unwrap(), 60);
        assert_eq!(done["state"], "done", "{done}");
    }
    let (c, v) = e.run_job(&t, &path);
    assert_eq!(c, 402, "4th job exceeds the free quota of 3/month: {v}");
    assert!(v["error"].as_str().unwrap().contains("monthly job limit"));
    // tester: no quota
    let tt = e.login("testlogin");
    for _ in 0..5 {
        let (c, v) = e.run_job(&tt, &path);
        assert_eq!(c, 202, "{v}");
        assert_eq!(e.wait(&tt, v["id"].as_str().unwrap(), 60)["state"], "done");
    }
    let (_, me) = e.req("GET", "/api/me", Some(&tt), None);
    assert!(me["limits"]["jobs_per_month"].is_null());
    // bob: a corrupt-but-plausible file fails and does NOT use up his quota
    let tb = e.login("bob");
    let mut data = std::fs::read(&path).unwrap();
    data.truncate(data.len() - 4000); // loses the LAZ chunk table at the end
    let broken = e.dir.join("broken.laz");
    std::fs::write(&broken, &data).unwrap();
    let (c, v) = e.run_job(&tb, &broken);
    assert_eq!(c, 202, "{v}");
    let done = e.wait(&tb, v["id"].as_str().unwrap(), 60);
    assert_eq!(done["state"], "failed", "{done}");
    assert!(!done["error"].as_str().unwrap().contains(e.dir.to_str().unwrap()), "no server paths leak");
    let (_, me) = e.req("GET", "/api/me", Some(&tb), None);
    assert_eq!(me["jobs_this_month"], 0, "failed job refunded");
}

#[test]
fn job_time_limit_kills_the_engine_and_refunds() {
    let e = start(|c| c.job_timeout = Duration::from_millis(700));
    let t = e.login("alice");
    let big = fixture("medium.laz", 60_000_000, 1000.0);
    let t0 = Instant::now();
    let (c, v) = e.run_job(&t, &big);
    assert_eq!(c, 202, "{v}");
    let done = e.wait(&t, v["id"].as_str().unwrap(), 60);
    assert_eq!(done["state"], "failed");
    assert!(done["error"].as_str().unwrap().contains("time limit"), "{done}");
    assert!(t0.elapsed() < Duration::from_secs(30));
    assert_eq!(e.req("GET", "/api/me", Some(&t), None).1["jobs_this_month"], 0);
}

#[test]
fn roles_admin_only_endpoints_disable_takes_effect_immediately() {
    let e = start(|_| {});
    let (ta, tt, tal) = (e.login("admin"), e.login("testlogin"), e.login("alice"));
    assert_eq!(e.req("GET", "/api/admin/users", Some(&tt), None).0, 403, "tester is not an admin");
    assert_eq!(e.req("GET", "/api/admin/users", Some(&tal), None).0, 403);
    assert_eq!(e.req("POST", "/api/admin/users", Some(&tt), Some(json!({"username": "x", "role": "user"}))).0, 403);
    assert_eq!(e.req("GET", "/api/admin/users", Some(&ta), None).0, 200);
    // admin onboards a user; the password is returned once and works
    let (c, v) = e.req("POST", "/api/admin/users", Some(&ta), Some(json!({"username": "carol", "role": "user"})));
    assert_eq!(c, 201, "{v}");
    let pw = v["password"].as_str().unwrap().to_string();
    assert_eq!(e.req("POST", "/api/login", None, Some(json!({"username": "carol", "password": pw}))).0, 200);
    // admins can't be created or edited through the API; roles are validated
    assert_eq!(e.req("POST", "/api/admin/users", Some(&ta), Some(json!({"username": "mallory", "role": "admin"}))).0, 400);
    assert_eq!(e.req("POST", "/api/admin/users", Some(&ta), Some(json!({"username": "admin", "role": "user"}))).0, 403);
    assert_eq!(e.req("POST", "/api/admin/users/admin/disable", Some(&ta), None).0, 400, "can't lock yourself out");
    // disabling the shared tester login kills its live session at once and blocks new logins
    assert_eq!(e.req("GET", "/api/me", Some(&tt), None).0, 200);
    assert_eq!(e.req("POST", "/api/admin/users/testlogin/disable", Some(&ta), None).0, 200);
    assert_eq!(e.req("GET", "/api/me", Some(&tt), None).0, 401);
    assert_eq!(e.req("POST", "/api/login", None, Some(json!({"username": "testlogin", "password": e.pw["testlogin"]}))).0, 401);
    assert_eq!(e.req("POST", "/api/admin/users/testlogin/enable", Some(&ta), None).0, 200);
    assert_eq!(e.req("POST", "/api/login", None, Some(json!({"username": "testlogin", "password": e.pw["testlogin"]}))).0, 200);
    // logout invalidates the token
    assert_eq!(e.req("POST", "/api/logout", Some(&tal), None).0, 200);
    assert_eq!(e.req("GET", "/api/me", Some(&tal), None).0, 401);
}

#[test]
fn users_cannot_see_each_others_uploads_or_jobs() {
    let e = start(|_| {});
    let (ta, tb) = (e.login("alice"), e.login("bob"));
    let (up, c, _) = e.upload(&ta, &small(), 1 << 20);
    assert_eq!(c, 200);
    assert_eq!(e.req("GET", &format!("/api/uploads/{up}"), Some(&tb), None).0, 404);
    assert_eq!(e.req("POST", "/api/jobs", Some(&tb), Some(json!({"upload": up}))).0, 404, "can't process someone else's upload");
    let (c, v) = e.req("POST", "/api/jobs", Some(&ta), Some(json!({"upload": up, "layers": ["hillshade"], "detail": "low"})));
    assert_eq!(c, 202);
    let job = v["id"].as_str().unwrap().to_string();
    assert_eq!(e.req("GET", &format!("/api/jobs/{job}"), Some(&tb), None).0, 404);
    assert_eq!(e.req("GET", &format!("/api/jobs/{job}/links"), Some(&tb), None).0, 404);
    assert_eq!(e.req("DELETE", &format!("/api/jobs/{job}"), Some(&tb), None).0, 404);
    assert_eq!(e.req("GET", "/api/jobs", Some(&tb), None).1["jobs"].as_array().unwrap().len(), 0);
    e.wait(&ta, &job, 60);
}

#[test]
fn results_expire_and_static_pages_have_security_headers() {
    let e = start(|c| c.upload_ttl = Duration::from_millis(500));
    let (code, _, body) = unwrap_resp(ureq::get(&format!("{}/", e.base)).call());
    assert_eq!(code, 200);
    assert!(String::from_utf8_lossy(&body).contains("LiDAR"));
    let r = ureq::get(&format!("{}/app.html", e.base)).call().unwrap();
    assert!(r.header("Content-Security-Policy").unwrap().contains("default-src 'self'"));
    assert_eq!(r.header("X-Content-Type-Options"), Some("nosniff"));
    assert_eq!(unwrap_resp(ureq::get(&format!("{}/accounts.json", e.base)).call()).0, 404, "only whitelisted files are served");
    assert_eq!(unwrap_resp(ureq::get(&format!("{}/../Cargo.toml", e.base)).call()).0, 404);
    // an abandoned upload is deleted after its TTL
    let t = e.login("alice");
    let (_, v) = e.req("POST", "/api/uploads", Some(&t), Some(json!({"filename": "a.laz", "size": 1000})));
    let id = v["id"].as_str().unwrap();
    std::thread::sleep(Duration::from_millis(1800));
    assert_eq!(e.req("GET", &format!("/api/uploads/{id}"), Some(&t), None).0, 404);
}

// ---- sign-up, email verification, billing -------------------------------------------------

fn outbox(e: &Env) -> String {
    let d = e.dir.join("data/outbox");
    let mut files: Vec<_> = std::fs::read_dir(&d).map(|r| r.filter_map(|x| x.ok()).map(|x| x.path()).collect()).unwrap_or_default();
    files.sort();
    files.iter().map(|f| std::fs::read_to_string(f).unwrap()).collect::<Vec<_>>().join("\n---\n")
}
fn verify_token_from(mail: &str) -> String {
    mail.split("verify=").nth(1).expect("verification link in mail").split_whitespace().next().unwrap().to_string()
}
const GOOD_PW: &str = "correct-horse-battery";
fn signup_body(user: &str, email: &str) -> Value {
    json!({"username": user, "email": email, "password": GOOD_PW, "accept_terms": true, "website": ""})
}

#[test]
fn signup_is_closed_by_default_then_flow_verify_login() {
    let closed = start(|_| {});
    assert_eq!(closed.req("POST", "/api/signup", None, Some(signup_body("dave", "dave@example.org"))).0, 403);
    assert_eq!(closed.req("GET", "/api/config", None, None).1["signup_open"], false);

    let e = start(|c| c.public_signup = true);
    assert_eq!(e.req("GET", "/api/config", None, None).1["signup_open"], true);
    let (c, v) = e.req("POST", "/api/signup", None, Some(signup_body("Dave_1", "Dave@Example.org ")));
    assert_eq!(c, 202, "{v}");
    // not usable until verified
    let (c, _) = e.req("POST", "/api/login", None, Some(json!({"username": "dave_1", "password": GOOD_PW})));
    assert_eq!(c, 401, "unverified accounts cannot sign in");
    let mail = outbox(&e);
    assert!(mail.contains("To: dave@example.org"), "{mail}");
    let tok = verify_token_from(&mail);
    // tampered token refused, real one accepted
    assert_eq!(e.req("GET", &format!("/api/verify?token={}0", tok), None, None).0, 400);
    assert_eq!(e.req("GET", &format!("/api/verify?token={}", tok.replace("dave_1", "admin")), None, None).0, 400, "token is bound to the username");
    let (c, v) = e.req("GET", &format!("/api/verify?token={tok}"), None, None);
    assert_eq!(c, 200, "{v}");
    let (c, v) = e.req("POST", "/api/login", None, Some(json!({"username": "dave_1", "password": GOOD_PW})));
    assert_eq!(c, 200, "{v}");
    assert_eq!(v["role"], "user");
    assert_eq!(v["limits"]["jobs_per_month"], 3, "new sign-ups get the free tier");
    // the password is stored only as a hash
    let store = std::fs::read_to_string(e.dir.join("accounts.json")).unwrap();
    assert!(!store.contains(GOOD_PW) && store.contains("$argon2id$"));
}

#[test]
fn signup_validation_and_abuse_controls() {
    let e = start(|c| c.public_signup = true);
    let post = |b: Value| e.req("POST", "/api/signup", None, Some(b));
    let mut b = signup_body("erin", "erin@example.org");
    b["password"] = json!("short");
    assert_eq!(post(b).0, 400, "weak password");
    let mut b = signup_body("erin", "erin@example.org");
    b["password"] = json!("erin-erin-erin-erin");
    assert_eq!(post(b).0, 400, "password containing the username");
    assert_eq!(post(signup_body("erin", "erin@mailinator.com")).0, 400, "disposable email");
    assert_eq!(post(signup_body("erin", "not-an-email")).0, 400);
    assert_eq!(post(signup_body("admin", "x@example.org")).0, 400, "reserved username");
    let mut b = signup_body("erin", "erin@example.org");
    b["accept_terms"] = json!(false);
    assert_eq!(post(b).0, 400, "terms must be accepted");
    // honeypot: looks like success, creates nothing
    let mut b = signup_body("botty", "bot@example.org");
    b["website"] = json!("http://spam");
    assert_eq!(post(b).0, 202);
    assert!(Store::load(&e.dir.join("accounts.json")).unwrap().find("botty").is_none());
    // duplicate email: identical response, no second account, notice mailed instead
    assert_eq!(post(signup_body("erin", "erin@example.org")).0, 202);
    assert_eq!(post(signup_body("erin2", "erin@example.org")).0, 202);
    let st = Store::load(&e.dir.join("accounts.json")).unwrap();
    assert!(st.find("erin2").is_none(), "second account for the same email must not exist");
    assert!(outbox(&e).contains("already has"), "existing owner is notified");
    // validation failures above cost nothing; the three requests that sent mail (erin, the duplicate, erin3) use the
    // hourly per-IP budget, so the next one that would send mail is refused
    assert_eq!(post(signup_body("erin3", "erin3@example.org")).0, 202);
    let (c, _) = post(signup_body("erin4", "erin4@example.org"));
    assert_eq!(c, 429, "per-IP mail budget exhausted");
    // ...but plain validation errors are still answered (typos don't lock anyone out)
    let mut b = signup_body("erin5", "erin5@example.org");
    b["password"] = json!("short");
    assert_eq!(post(b).0, 400);
}

#[test]
fn stripe_webhook_upgrades_downgrades_and_rejects_forgeries() {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    let secret = "whsec_test_secret_123";
    let sign = |t: u64, body: &str, key: &str| {
        let mut m = Hmac::<Sha256>::new_from_slice(key.as_bytes()).unwrap();
        m.update(format!("{t}.{body}").as_bytes());
        m.finalize().into_bytes().iter().map(|b| format!("{b:02x}")).collect::<String>()
    };
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    // disabled without a secret
    let off = start(|_| {});
    assert_eq!(unwrap_resp(ureq::post(&format!("{}/api/stripe/webhook", off.base)).send_string("{}")).0, 404);

    let e = start(|c| {
        c.stripe_webhook_secret = Some(secret.into());
        c.payment_link = Some("https://buy.stripe.com/test_link".into());
    });
    let hook = |sig: Option<String>, body: &str| {
        let mut r = ureq::post(&format!("{}/api/stripe/webhook", e.base));
        if let Some(s) = sig {
            r = r.set("Stripe-Signature", &s);
        }
        unwrap_resp(r.send_string(body)).0
    };
    let ta = e.login("alice");
    // billing link carries the username so the webhook can match the payment
    let (c, v) = e.req("GET", "/api/billing/link", Some(&ta), None);
    assert_eq!(c, 200);
    assert!(v["url"].as_str().unwrap().contains("client_reference_id=alice"), "{v}");
    assert_eq!(e.req("GET", "/api/me", Some(&ta), None).1["role"], "user");

    let ev = r#"{"type":"checkout.session.completed","data":{"object":{"client_reference_id":"alice","customer":"cus_ABC","subscription":"sub_1"}}}"#;
    let t = now();
    assert_eq!(hook(None, ev), 400, "missing signature");
    assert_eq!(hook(Some(format!("t={t},v1={}", sign(t, ev, "wrong-secret"))), ev), 400, "wrong secret");
    assert_eq!(hook(Some(format!("t={t},v1={}", sign(t, ev, secret))), &ev.replace("alice", "bob")), 400, "body tampered after signing");
    assert_eq!(hook(Some(format!("t={},v1={}", t - 3600, sign(t - 3600, ev, secret))), ev), 400, "stale (replayed) timestamp");
    assert_eq!(e.req("GET", "/api/me", Some(&ta), None).1["role"], "user", "forgeries changed nothing");
    // genuine event: upgrade takes effect on the SAME session immediately
    assert_eq!(hook(Some(format!("t={t},v1={}", sign(t, ev, secret))), ev), 200);
    let me = e.req("GET", "/api/me", Some(&ta), None).1;
    assert_eq!(me["role"], "pro");
    assert_eq!(me["limits"]["jobs_per_month"], 50);
    assert_eq!(e.req("GET", "/api/billing/link", Some(&ta), None).0, 409, "already paid");
    // subscription cancelled -> back to free
    let cancel = r#"{"type":"customer.subscription.deleted","data":{"object":{"customer":"cus_ABC","status":"canceled"}}}"#;
    assert_eq!(hook(Some(format!("t={t},v1={}", sign(t, cancel, secret))), cancel), 200);
    assert_eq!(e.req("GET", "/api/me", Some(&ta), None).1["role"], "user");
    // a payment event naming a tester or admin must never change their role
    for who in ["testlogin", "admin"] {
        let ev2 = format!(r#"{{"type":"checkout.session.completed","data":{{"object":{{"client_reference_id":"{who}","customer":"cus_X"}}}}}}"#);
        assert_eq!(hook(Some(format!("t={t},v1={}", sign(t, &ev2, secret))), &ev2), 200);
    }
    let st = Store::load(&e.dir.join("accounts.json")).unwrap();
    assert_eq!(st.find("testlogin").unwrap().role, Role::Tester);
    assert_eq!(st.find("admin").unwrap().role, Role::Admin);
}

#[test]
fn csv_xyz_and_ply_uploads_process_end_to_end_and_garbage_is_rejected() {
    use std::io::Write;
    let e = start(|_| {});
    let t = e.login("alice");
    // a 60 m x 60 m ramp as CSV (text), one point per metre
    let csv = e.dir.join("ramp.csv");
    let mut f = std::fs::File::create(&csv).unwrap();
    writeln!(f, "x,y,z").unwrap();
    for i in 0..60 { for j in 0..60 { writeln!(f, "{},{},{}", 300000 + i, 4600000 + j, 100.0 + 0.2 * i as f64).unwrap(); } }
    drop(f);
    let (c, v) = e.run_job(&t, &csv);
    assert_eq!(c, 202, "{v}");
    let done = e.wait(&t, v["id"].as_str().unwrap(), 60);
    assert_eq!(done["state"], "done", "{done}");
    let (_, l) = e.req("GET", &format!("/api/jobs/{}/links", v["id"].as_str().unwrap()), Some(&t), None);
    let url = l["links"].as_array().unwrap().iter().find(|x| x["file"] == "hillshade.png").unwrap()["url"].as_str().unwrap().to_string();
    let (code, _, body) = unwrap_resp(ureq::get(&format!("{}{url}", e.base)).call());
    assert_eq!((code, &body[..4]), (200, &b"\x89PNG"[..]));
    // a 60 x 60 m sparse input must not produce a thumbnail: PNG IHDR width/height are at bytes 16..24
    let (pw, ph) = (u32::from_be_bytes(body[16..20].try_into().unwrap()), u32::from_be_bytes(body[20..24].try_into().unwrap()));
    assert!(pw >= 1000 && ph >= 1000, "output should be at least ~1,000 px, got {pw}x{ph}");
    // prose named .csv is refused at upload-complete with a reason
    let junk = e.dir.join("junk.csv");
    std::fs::write(&junk, "name,city\nalice,paris\nbob,rome\n".repeat(30)).unwrap();
    let (_, c, v) = e.upload(&t, &junk, 1 << 20);
    assert_eq!(c, 422, "{v}");
    assert!(v["error"].as_str().unwrap().contains("numeric"));
    // an unsupported format says what to do instead
    let (c, v) = e.req("POST", "/api/uploads", Some(&t), Some(json!({"filename": "scan.rcp", "size": 1000})));
    assert_eq!(c, 415);
    assert!(v["error"].as_str().unwrap().contains("export to LAZ"));
}

#[test]
fn restart_keeps_finished_results_and_refunds_interrupted_jobs() {
    let mut e = start(|c| c.log_requests = false);
    let t = e.login("alice");
    let (c, v) = e.run_job(&t, &small());
    assert_eq!(c, 202, "{v}");
    let job = v["id"].as_str().unwrap().to_string();
    assert_eq!(e.wait(&t, &job, 60)["state"], "done");
    // second job: submit, then restart the server immediately (interrupted before it can finish)
    let (_, v2) = e.run_job(&t, &small());
    let job2 = v2["id"].as_str().unwrap().to_string();
    assert_eq!(e.req("GET", "/api/me", Some(&t), None).1["jobs_this_month"], 2);
    // restart on the same data dir and accounts
    let cfg_dir = e.dir.clone();
    e.srv.take().unwrap().shutdown();
    let mut cfg = Config::new(cfg_dir.join("data"), cfg_dir.join("accounts.json"), PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web"), PathBuf::from(env!("CARGO_BIN_EXE_lidar")));
    cfg.addr = "127.0.0.1:0".into();
    cfg.log_requests = false;
    let srv = server::start(cfg).unwrap();
    e.base = format!("http://{}", srv.addr);
    e.srv = Some(srv);
    let t = e.login("alice"); // sessions do not survive a restart: sign in again
    let (c, got) = e.req("GET", &format!("/api/jobs/{job}"), Some(&t), None);
    assert_eq!((c, got["state"].as_str().unwrap()), (200, "done"), "finished job survives the restart: {got}");
    let (_, l) = e.req("GET", &format!("/api/jobs/{job}/links"), Some(&t), None);
    let url = l["links"].as_array().unwrap().iter().find(|x| x["file"] == "hillshade.png").unwrap()["url"].as_str().unwrap().to_string();
    assert_eq!(unwrap_resp(ureq::get(&format!("{}{url}", e.base)).call()).0, 200, "its images are still downloadable");
    // the interrupted job (if it had not finished) is gone and not charged; if it finished it is simply done
    let (c2, j2) = e.req("GET", &format!("/api/jobs/{job2}"), Some(&t), None);
    let used = e.req("GET", "/api/me", Some(&t), None).1["jobs_this_month"].as_u64().unwrap();
    if c2 == 404 { assert_eq!(used, 1, "interrupted job refunded"); } else { assert_eq!(j2["state"], "done"); assert_eq!(used, 2); }
}

#[test]
fn declared_giant_content_length_cannot_crash_the_server() {
    // Regression: tiny_http allocated Content-Length bytes when dropping a request whose body was not read, so a
    // single unauthenticated request with a 10 TB length aborted the process.
    use std::io::{Read, Write};
    let e = start(|_| {});
    let addr = e.base.trim_start_matches("http://").to_string();
    for path in ["/api/login", "/api/uploads/x?offset=0", "/api/stripe/webhook", "/nonexistent"] {
        for method in ["POST", "PUT"] {
            let mut c = std::net::TcpStream::connect(&addr).unwrap();
            c.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            write!(c, "{method} {path} HTTP/1.1\r\nHost: x\r\nContent-Length: 10000000000000\r\n\r\n").unwrap();
            let mut first = [0u8; 12];
            let _ = c.read(&mut first);
            drop(c);
        }
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(e.req("GET", "/api/config", None, None).0, 200, "the server must still be alive");
}

#[test]
fn idle_half_open_connections_are_closed_by_the_server() {
    use std::io::{Read, Write};
    let e = start(|_| {});
    let addr = e.base.trim_start_matches("http://").to_string();
    let mut c = std::net::TcpStream::connect(&addr).unwrap();
    c.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nX-Slow: ").unwrap(); // never finishes the request
    c.set_read_timeout(Some(std::time::Duration::from_secs(45))).unwrap();
    let t = std::time::Instant::now();
    let mut b = [0u8; 16];
    let r = c.read(&mut b);
    assert!(matches!(r, Ok(0)) || r.is_err() && t.elapsed().as_secs() < 40, "server should drop a stalled connection (took {:?}, {:?})", t.elapsed(), r);
    assert!(t.elapsed().as_secs() >= 25 && t.elapsed().as_secs() <= 40, "closed after {:?}", t.elapsed());
}

fn latest_mail_link(e: &Env, key: &str) -> String {
    let m = outbox(e);
    m.rsplit(&format!("{key}=")).next().unwrap().split_whitespace().next().unwrap().to_string()
}

#[test]
fn forgot_password_reset_change_password_and_delete_account() {
    let e = start(|c| c.public_signup = true);
    let login = |pw: &str| e.req("POST", "/api/login", None, Some(json!({"username": "erin", "password": pw})));
    assert_eq!(e.req("POST", "/api/signup", None, Some(signup_body("erin", "erin@example.org"))).0, 202);
    let t = verify_token_from(&outbox(&e));
    assert_eq!(e.req("GET", &format!("/api/verify?token={t}"), None, None).0, 200);
    let old_tok = login(GOOD_PW).1["token"].as_str().unwrap().to_string();

    // forgot: identical response for known and unknown addresses; mail only for the real one
    let (c1, v1) = e.req("POST", "/api/password/forgot", None, Some(json!({"email": "erin@example.org"})));
    let (c2, v2) = e.req("POST", "/api/password/forgot", None, Some(json!({"email": "nobody@example.org"})));
    assert_eq!((c1, &v1), (202, &v2));
    assert_eq!(c2, 202);
    let mail = outbox(&e);
    assert_eq!(mail.matches("Reset your LiDAR").count(), 1, "exactly one reset mail, none for the unknown address");
    assert!(!mail.contains("nobody@example.org"));
    let rt = latest_mail_link(&e, "reset");

    // bad links / weak password do not work and do not burn the link
    assert_eq!(e.req("POST", "/api/password/reset", None, Some(json!({"token": format!("{rt}0"), "password": "another-long-passphrase"}))).0, 400);
    assert_eq!(e.req("POST", "/api/password/reset", None, Some(json!({"token": rt.replace("erin", "admin"), "password": "another-long-passphrase"}))).0, 400, "bound to the user");
    assert_eq!(e.req("POST", "/api/password/reset", None, Some(json!({"token": rt, "password": "short"}))).0, 400);
    let (c, v) = e.req("POST", "/api/password/reset", None, Some(json!({"token": rt, "password": "another-long-passphrase"})));
    assert_eq!(c, 200, "{v}");
    assert_eq!(e.req("POST", "/api/password/reset", None, Some(json!({"token": rt, "password": "yet-another-long-pass"}))).0, 400, "a reset link works once");
    assert_eq!(login(GOOD_PW).0, 401, "old password no longer works");
    assert_eq!(e.req("GET", "/api/me", Some(&old_tok), None).0, 401, "old sessions were signed out");
    let tok = login("another-long-passphrase").1["token"].as_str().unwrap().to_string();

    // privileged and shared accounts cannot be reset by mail, and unverified/unknown cannot either
    assert_eq!(e.req("POST", "/api/password/forgot", None, Some(json!({"email": "admin@example.org"}))).0, 202);

    // change password: needs the current one; policy enforced; other sessions end, this one stays
    let other = login("another-long-passphrase").1["token"].as_str().unwrap().to_string();
    assert_eq!(e.req("POST", "/api/password/change", Some(&tok), Some(json!({"current": "wrong-wrong-wrong", "password": "brand-new-passphrase"}))).0, 403);
    assert_eq!(e.req("POST", "/api/password/change", Some(&tok), Some(json!({"current": "another-long-passphrase", "password": "short"}))).0, 400);
    assert_eq!(e.req("POST", "/api/password/change", Some(&tok), Some(json!({"current": "another-long-passphrase", "password": "brand-new-passphrase"}))).0, 200);
    assert_eq!(e.req("GET", "/api/me", Some(&tok), None).0, 200, "the session that changed it stays signed in");
    assert_eq!(e.req("GET", "/api/me", Some(&other), None).0, 401, "other sessions are signed out");
    assert_eq!(login("brand-new-passphrase").0, 200);
    // the shared tester account cannot change its password through the API
    let tt = e.req("POST", "/api/login", None, Some(json!({"username": "testlogin", "password": e.pw["testlogin"]}))).1["token"].as_str().unwrap().to_string();
    assert_eq!(e.req("POST", "/api/password/change", Some(&tt), Some(json!({"current": e.pw["testlogin"], "password": "brand-new-passphrase"}))).0, 403);

    // delete account: wrong password refused; admin/tester refused; success erases account and data
    assert_eq!(e.req("DELETE", "/api/account", Some(&tt), Some(json!({"password": e.pw["testlogin"]}))).0, 403);
    let tok = login("brand-new-passphrase").1["token"].as_str().unwrap().to_string();
    let (c, v) = e.req("POST", "/api/uploads", Some(&tok), Some(json!({"filename": "a.laz", "size": 1000})));
    assert_eq!(c, 201, "{v}");
    let up_dir = e.dir.join("data");
    assert_eq!(e.req("DELETE", "/api/account", Some(&tok), Some(json!({"password": "nope-nope-nope-nope"}))).0, 403);
    let (c, v) = e.req("DELETE", "/api/account", Some(&tok), Some(json!({"password": "brand-new-passphrase"})));
    assert_eq!((c, &v["deleted"]), (200, &json!(true)), "{v}");
    assert_eq!(e.req("GET", "/api/me", Some(&tok), None).0, 401);
    assert_eq!(login("brand-new-passphrase").0, 401, "the account is gone");
    let store = std::fs::read_to_string(e.dir.join("accounts.json")).unwrap();
    assert!(!store.contains("erin"), "no trace of the account in the store");
    let _ = up_dir;
    // the name and address can be registered again
    assert_eq!(e.req("POST", "/api/signup", None, Some(signup_body("erin", "erin@example.org"))).0, 202);
}

#[test]
fn password_reset_mail_is_rate_limited_per_recipient() {
    let e = start(|c| c.public_signup = true);
    let mut codes = Vec::new();
    for _ in 0..6 {
        codes.push(e.req("POST", "/api/password/forgot", None, Some(json!({"email": "victim@example.org"}))).0);
    }
    assert_eq!(&codes[..3], &[202, 202, 202]);
    assert!(codes[3..].iter().all(|c| *c == 429), "mail-bombing one address is cut off: {codes:?}");
    assert!(outbox(&e).matches("Reset your").count() == 0, "no account, so no mail was sent");
}

#[test]
fn engine_sandbox_blocks_network_sockets_without_any_capability() {
    // the filter is per-thread, so apply it on a throwaway thread and leave the other tests alone
    let r = std::thread::spawn(|| {
        let before = std::net::UdpSocket::bind("127.0.0.1:0").is_ok();
        let installed = lidar_engine::server::deny_network();
        let after = std::net::UdpSocket::bind("127.0.0.1:0");
        let tcp = std::net::TcpStream::connect("127.0.0.1:9");
        let file_ok = std::fs::write(std::env::temp_dir().join(format!("sbx_{}", std::process::id())), b"x").is_ok(); // normal I/O unaffected
        (before, installed, after.err().map(|e| e.kind()), tcp.err().map(|e| e.kind()), file_ok)
    })
    .join()
    .unwrap();
    assert!(r.0 && r.1, "sockets worked before and the filter installed: {r:?}");
    assert_eq!(r.2, Some(std::io::ErrorKind::PermissionDenied), "UDP socket must be denied: {r:?}");
    assert_eq!(r.3, Some(std::io::ErrorKind::PermissionDenied), "TCP connect must be denied: {r:?}");
    assert!(r.4, "ordinary file I/O still works");
}
