//! Who may talk to the bots, and one-time pairing codes.
//!
//! `karta pair` writes a short code to `state/pairing.json`. The first person
//! to send `/start <code>` to any member bot becomes an owner. The code works
//! once and expires after 15 minutes.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

const PAIRING_TTL_SECS: u64 = 15 * 60;

#[derive(Serialize, Deserialize, Default)]
struct OwnersFile {
    owners: BTreeSet<u64>,
}

#[derive(Serialize, Deserialize)]
pub struct PairingCode {
    pub code: String,
    pub expires_at: u64,
}

pub struct Owners {
    state_dir: PathBuf,
    static_owners: BTreeSet<u64>,
    paired: Mutex<BTreeSet<u64>>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl Owners {
    /// `config_owners` come from `config.toml`; paired owners from `state/owners.json`.
    pub fn load(state_dir: impl Into<PathBuf>, config_owners: &[u64]) -> Self {
        let state_dir = state_dir.into();
        let paired = std::fs::read_to_string(state_dir.join("owners.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<OwnersFile>(&s).ok())
            .map(|f| f.owners)
            .unwrap_or_default();
        Self {
            state_dir,
            static_owners: config_owners.iter().copied().collect(),
            paired: Mutex::new(paired),
        }
    }

    pub async fn is_owner(&self, user: u64) -> bool {
        self.static_owners.contains(&user) || self.paired.lock().await.contains(&user)
    }

    pub async fn all(&self) -> Vec<u64> {
        let mut v: BTreeSet<u64> = self.static_owners.clone();
        v.extend(self.paired.lock().await.iter());
        v.into_iter().collect()
    }

    /// Create a fresh pairing code (called by `karta pair`).
    pub fn new_pairing_code(state_dir: &std::path::Path) -> anyhow::Result<PairingCode> {
        std::fs::create_dir_all(state_dir)?;
        // 6 digits from a random (v4) uuid.
        let n = uuid::Uuid::new_v4().as_u128() % 1_000_000;
        let code = PairingCode {
            code: format!("{n:06}"),
            expires_at: now() + PAIRING_TTL_SECS,
        };
        write_private(
            &state_dir.join("pairing.json"),
            serde_json::to_string(&code)?.as_bytes(),
        )?;
        Ok(code)
    }

    /// Try to pair `user` with `code`. On success the code is consumed.
    pub async fn try_pair(&self, user: u64, code: &str) -> anyhow::Result<bool> {
        let path = self.state_dir.join("pairing.json");
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Ok(false);
        };
        let pc: PairingCode = serde_json::from_str(&raw)?;
        if pc.expires_at < now() {
            let _ = std::fs::remove_file(&path);
            return Ok(false);
        }
        if !constant_time_eq(pc.code.as_bytes(), code.trim().as_bytes()) {
            return Ok(false);
        }
        std::fs::remove_file(&path)?;
        let mut paired = self.paired.lock().await;
        paired.insert(user);
        std::fs::create_dir_all(&self.state_dir)?;
        std::fs::write(
            self.state_dir.join("owners.json"),
            serde_json::to_string_pretty(&OwnersFile {
                owners: paired.clone(),
            })?,
        )?;
        Ok(true)
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn write_private(path: &std::path::Path, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)?.write_all(bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pairing_flow() {
        let dir = tempfile::tempdir().unwrap();
        let owners = Owners::load(dir.path(), &[1]);
        assert!(owners.is_owner(1).await);
        assert!(!owners.is_owner(42).await);

        let code = Owners::new_pairing_code(dir.path()).unwrap();
        assert!(!owners.try_pair(42, "000000x").await.unwrap());
        assert!(owners.try_pair(42, &code.code).await.unwrap());
        assert!(owners.is_owner(42).await);
        // Single use.
        assert!(!owners.try_pair(43, &code.code).await.unwrap());

        // Persisted.
        let again = Owners::load(dir.path(), &[]);
        assert!(again.is_owner(42).await);
    }
}
