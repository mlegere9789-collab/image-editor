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
            Some(a) if ok && !a.disabled => Some(a),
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
            None => self.accounts.push(Account { username: u, password_hash: h, role, disabled: false, created_unix: t, password_changed_unix: t }),
        }
        Ok(pw)
    }
}

static DUMMY_PHC: std::sync::OnceLock<String> = std::sync::OnceLock::new();
