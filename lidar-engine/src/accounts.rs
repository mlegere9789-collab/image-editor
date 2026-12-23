//! Accounts, roles and per-role limits for the future web service.
//!
//! * Passwords are stored only as Argon2id PHC strings. Plaintext exists only in the
//!   one-time output of `generate`/`rotate` and is never written to disk.
//! * `Role::Tester` bypasses free-tier quotas (for trusted people trying the product) but has
//!   NO admin powers and still obeys hard safety caps.
//! * Any account can be disabled instantly (`disable`), e.g. if the shared tester login leaks.

use crate::Result;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Admin,
    Tester,
    /// Paid plan (granted by the billing webhook or an admin).
    Pro,
    User,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    pub username: String,
    /// Argon2id PHC string.
    pub password_hash: String,
    pub role: Role,
    #[serde(default)]
    pub disabled: bool,
    pub created_unix: u64,
    #[serde(default)]
    pub password_changed_unix: u64,
    /// Lower-cased, set for self-signed-up accounts.
    #[serde(default)]
    pub email: Option<String>,
    /// Accounts created before email verification existed (and admin-created ones) are verified.
    #[serde(default = "yes")]
    pub verified: bool,
    #[serde(default)]
    pub stripe_customer: Option<String>,
}
fn yes() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// None = unlimited (quota bypass).
    pub jobs_per_month: Option<u32>,
    /// Per-file cap in bytes. Hard product cap is 10 GB for everyone.
    pub max_input_bytes: u64,
    pub max_output_pixels: usize,
    pub retention_hours: u32,
    pub max_concurrent_jobs: u32,
    pub can_administer: bool,
}

pub const HARD_MAX_INPUT_BYTES: u64 = 10_000_000_000; // 10 GB (decimal), as advertised

impl Role {
    pub fn limits(self) -> Limits {
        match self {
            // Free tier (see pricing plan): small, few jobs, short retention.
            Role::User => Limits { jobs_per_month: Some(3), max_input_bytes: 1_000_000_000, max_output_pixels: 16_000_000, retention_hours: 24, max_concurrent_jobs: 1, can_administer: false },
            // Paid: big files, many jobs, long retention.
            Role::Pro => Limits { jobs_per_month: Some(50), max_input_bytes: HARD_MAX_INPUT_BYTES, max_output_pixels: 64_000_000, retention_hours: 720, max_concurrent_jobs: 1, can_administer: false },
            // Trusted tester: no quota, no payment, but safety caps remain and no admin rights.
            Role::Tester => Limits { jobs_per_month: None, max_input_bytes: HARD_MAX_INPUT_BYTES, max_output_pixels: 120_000_000, retention_hours: 72, max_concurrent_jobs: 1, can_administer: false },
            Role::Admin => Limits { jobs_per_month: None, max_input_bytes: HARD_MAX_INPUT_BYTES, max_output_pixels: 120_000_000, retention_hours: 168, max_concurrent_jobs: 2, can_administer: true },
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Store {
    pub accounts: Vec<Account>,
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Cryptographically random password from an unambiguous alphabet (no 0/O/1/l/I).
/// `len` characters over 56 symbols (~5.8 bits each): 28 chars is ~162 bits.
pub fn random_password(len: usize) -> Result<String> {
    const ALPHA: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789";
    let mut out = String::with_capacity(len);
    let mut buf = [0u8; 64];
    // rejection sampling to avoid modulo bias
    let limit = 256 - (256 % ALPHA.len());
    while out.len() < len {
        getrandom::fill(&mut buf).map_err(|e| format!("OS randomness unavailable: {e}"))?;
        for &b in buf.iter() {
            if (b as usize) < limit && out.len() < len {
                out.push(ALPHA[b as usize % ALPHA.len()] as char);
            }
        }
    }
    Ok(out)
}

pub fn hash_password(pw: &str) -> Result<String> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|e| format!("OS randomness unavailable: {e}"))?;
    let salt = SaltString::encode_b64(&salt).map_err(|e| e.to_string())?;
    Ok(Argon2::default().hash_password(pw.as_bytes(), &salt).map_err(|e| e.to_string())?.to_string())
}

impl Store {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(serde_json::from_slice(&std::fs::read(path)?)?)
    }
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        std::fs::write(path, serde_json::to_vec_pretty(self)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
    pub fn find(&self, username: &str) -> Option<&Account> {
        let u = username.trim().to_ascii_lowercase();
        self.accounts.iter().find(|a| a.username == u)
    }
    pub fn find_mut(&mut self, username: &str) -> Option<&mut Account> {
        let u = username.trim().to_ascii_lowercase();
        self.accounts.iter_mut().find(|a| a.username == u)
    }
    /// Verify credentials. Returns the account only if the password is right AND it is enabled.
    /// Does the same amount of hashing work for unknown users (no username enumeration by timing).
    pub fn authenticate(&self, username: &str, password: &str) -> Option<&Account> {
        let acct = self.find(username);
        let phc = acct.map(|a| a.password_hash.as_str()).unwrap_or(DUMMY_PHC.get_or_init(|| hash_password("dummy-password-for-timing").unwrap()));
        let ok = PasswordHash::new(phc).ok().map(|h| Argon2::default().verify_password(password.as_bytes(), &h).is_ok()).unwrap_or(false);
        match acct {
            Some(a) if ok && !a.disabled && a.verified => Some(a),
            _ => None,
        }
    }
    /// Create or replace an account with a freshly generated password. Returns the plaintext ONCE.
    pub fn set_generated(&mut self, username: &str, role: Role) -> Result<String> {
        let u = username.trim().to_ascii_lowercase();
        if u.is_empty() || !u.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            return Err("username must be [a-z0-9_-]".into());
        }
        let pw = random_password(28)?;
        let h = hash_password(&pw)?;
        let t = now();
        match self.accounts.iter_mut().find(|a| a.username == u) {
            Some(a) => {
                a.password_hash = h;
                a.role = role;
                a.disabled = false;
                a.password_changed_unix = t;
            }
            None => self.accounts.push(Account { username: u, password_hash: h, role, disabled: false, created_unix: t, password_changed_unix: t, email: None, verified: true, stripe_customer: None }),
        }
        Ok(pw)
    }
}

const DISPOSABLE: &[&str] = &["mailinator.com", "guerrillamail.com", "10minutemail.com", "tempmail.com", "temp-mail.org", "yopmail.com", "trashmail.com", "sharklasers.com", "getnada.com", "dispostable.com", "maildrop.cc", "fakeinbox.com", "throwawaymail.com", "mintemail.com", "mohmal.com", "emailondeck.com"];
const COMMON_PW: &[&str] = &["password1234", "123456789012", "qwertyuiop12", "iloveyou1234", "letmein12345", "administrator", "welcome12345", "passwordpassword"];

/// Practical email check (not RFC-complete): one @, sane characters, a dotted domain, no disposable provider.
pub fn normalize_email(raw: &str) -> std::result::Result<String, String> {
    let e = raw.trim().to_ascii_lowercase();
    let (local, domain) = e.split_once('@').ok_or("enter a valid email address")?;
    let ok_local = !local.is_empty() && local.len() <= 64 && local.chars().all(|c| c.is_ascii_alphanumeric() || "._+-".contains(c));
    let ok_dom = domain.len() <= 190 && domain.contains('.') && !domain.starts_with('.') && !domain.ends_with('.') && !domain.contains("..")
        && domain.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    if !ok_local || !ok_dom || e.len() > 254 {
        return Err("enter a valid email address".into());
    }
    if DISPOSABLE.contains(&domain) {
        return Err("disposable email addresses are not accepted".into());
    }
    Ok(e)
}

pub fn password_policy(pw: &str, username: &str) -> std::result::Result<(), String> {
    if pw.chars().count() < 12 {
        return Err("password must be at least 12 characters".into());
    }
    if pw.len() > 200 {
        return Err("password is too long".into());
    }
    let lower = pw.to_ascii_lowercase();
    if COMMON_PW.contains(&lower.as_str()) || lower.contains(&username.to_ascii_lowercase()) && !username.is_empty() {
        return Err("password is too easy to guess".into());
    }
    let distinct: std::collections::HashSet<char> = pw.chars().collect();
    if distinct.len() < 6 {
        return Err("password is too repetitive".into());
    }
    Ok(())
}

impl Store {
    /// Remove an account entirely. Returns whether it existed.
    pub fn remove(&mut self, username: &str) -> bool {
        let u = username.trim().to_ascii_lowercase();
        let n = self.accounts.len();
        self.accounts.retain(|a| a.username != u);
        self.accounts.len() != n
    }
    pub fn find_by_email(&self, email: &str) -> Option<&Account> {
        self.accounts.iter().find(|a| a.email.as_deref() == Some(email))
    }
    pub fn find_by_customer(&mut self, cust: &str) -> Option<&mut Account> {
        self.accounts.iter_mut().find(|a| a.stripe_customer.as_deref() == Some(cust))
    }
    /// Self-service sign-up: unverified `User` account, chosen password. Errors are user-facing.
    pub fn create_unverified(&mut self, username: &str, email: &str, password: &str) -> std::result::Result<(), String> {
        let u = username.trim().to_ascii_lowercase();
        if u.len() < 3 || u.len() > 32 || !u.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            return Err("username must be 3-32 characters: letters, digits, _ or -".into());
        }
        if ["admin", "root", "administrator", "support", "testlogin", "system"].contains(&u.as_str()) {
            return Err("that username is reserved".into());
        }
        password_policy(password, &u)?;
        if self.find(&u).is_some() {
            return Err("that username is taken".into());
        }
        let h = hash_password(password).map_err(|e| e.to_string())?;
        let t = now();
        self.accounts.push(Account { username: u, password_hash: h, role: Role::User, disabled: false, created_unix: t, password_changed_unix: t, email: Some(email.to_string()), verified: false, stripe_customer: None });
        Ok(())
    }
    /// Drop sign-ups that never verified their email.
    pub fn purge_unverified(&mut self, older_than_secs: u64) -> usize {
        let cutoff = now().saturating_sub(older_than_secs);
        let before = self.accounts.len();
        self.accounts.retain(|a| a.verified || a.created_unix > cutoff);
        before - self.accounts.len()
    }
}

static DUMMY_PHC: std::sync::OnceLock<String> = std::sync::OnceLock::new();
