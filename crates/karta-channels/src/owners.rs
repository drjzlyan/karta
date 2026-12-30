//! Who may talk to the bots, and one-time pairing codes.
//!
//! Karta has one owner. `karta pair` writes a short code to
//! `state/pairing.json`. The first person to send `/start <code>` to any member
//! bot becomes the owner. The code works once and expires after 15 minutes.
//! Once there is an owner, only a code made to replace them works.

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
    /// Whoever sends it takes the place of the owner there is.
    #[serde(default)]
    pub replace: bool,
}

pub struct Owners {
    state_dir: PathBuf,
    static_owners: BTreeSet<u64>,
    paired: Mutex<BTreeSet<u64>>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

impl Owners {
    /// `config_owners` come from `config.toml`. Only without one there, whoever
    /// is paired in `state/owners.json` counts.
    pub fn load(state_dir: impl Into<PathBuf>, config_owners: &[u64]) -> Self {
        let state_dir = state_dir.into();
        let paired = std::fs::read_to_string(state_dir.join("owners.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<OwnersFile>(&s).ok())
            .map(|f| f.owners)
            .filter(|_| config_owners.is_empty())
            .unwrap_or_default();
        Self { state_dir, static_owners: config_owners.iter().copied().collect(), paired: Mutex::new(paired) }
    }

    pub async fn is_owner(&self, user: u64) -> bool {
        self.static_owners.contains(&user) || self.paired.lock().await.contains(&user)
    }

    pub async fn all(&self) -> Vec<u64> {
        let mut v: BTreeSet<u64> = self.static_owners.clone();
        v.extend(self.paired.lock().await.iter());
        v.into_iter().collect()
    }

    /// Create a fresh pairing code (called by `karta pair`). One to `replace`
    /// the owner is for someone who has another Telegram account now.
    pub fn new_pairing_code(state_dir: &std::path::Path, replace: bool) -> anyhow::Result<PairingCode> {
        std::fs::create_dir_all(state_dir)?;
        // 6 digits from a random (v4) uuid.
        let n = uuid::Uuid::new_v4().as_u128() % 1_000_000;
        let code = PairingCode { code: format!("{n:06}"), expires_at: now() + PAIRING_TTL_SECS, replace };
        write_private(&state_dir.join("pairing.json"), serde_json::to_string(&code)?.as_bytes())?;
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
        let mut paired = self.paired.lock().await;
        // An owner from `config.toml` can only be changed there.
        if !self.static_owners.is_empty() || !(paired.is_empty() || pc.replace) {
            return Ok(false);
        }
        std::fs::remove_file(&path)?;
        *paired = BTreeSet::from([user]);
        std::fs::create_dir_all(&self.state_dir)?;
        std::fs::write(
            self.state_dir.join("owners.json"),
            serde_json::to_string_pretty(&OwnersFile { owners: paired.clone() })?,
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
        let owners = Owners::load(dir.path(), &[]);
        assert!(!owners.is_owner(42).await);

        let code = Owners::new_pairing_code(dir.path(), false).unwrap();
        assert!(!owners.try_pair(42, "000000x").await.unwrap());
        assert!(owners.try_pair(42, &code.code).await.unwrap());
        assert!(owners.is_owner(42).await);
        // Single use.
        assert!(!owners.try_pair(43, &code.code).await.unwrap());

        // Persisted.
        let again = Owners::load(dir.path(), &[]);
        assert!(again.is_owner(42).await);
    }

    #[tokio::test]
    async fn there_is_one_owner() {
        let dir = tempfile::tempdir().unwrap();
        let owners = Owners::load(dir.path(), &[]);
        let code = |replace| Owners::new_pairing_code(dir.path(), replace).unwrap().code;
        assert!(owners.try_pair(1, &code(false)).await.unwrap());
        assert!(!owners.try_pair(2, &code(false)).await.unwrap());
        assert_eq!(owners.all().await, [1]);
        // With another account.
        assert!(owners.try_pair(2, &code(true)).await.unwrap());
        assert_eq!(owners.all().await, [2]);
        assert_eq!(Owners::load(dir.path(), &[]).all().await, [2]);
        // The one in `config.toml` stays the only one.
        let dir = tempfile::tempdir().unwrap();
        let owners = Owners::load(dir.path(), &[1]);
        for replace in [false, true] {
            let code = Owners::new_pairing_code(dir.path(), replace).unwrap().code;
            assert!(!owners.try_pair(2, &code).await.unwrap());
        }
        assert_eq!(owners.all().await, [1]);
    }

    #[tokio::test]
    async fn an_owner_in_the_config_is_the_only_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("owners.json"), "{\"owners\": [1]}").unwrap();
        let owners = Owners::load(dir.path(), &[2]);
        assert!(!owners.is_owner(1).await);
        assert_eq!(owners.all().await, [2]);
    }

    #[tokio::test]
    async fn a_code_from_before_an_upgrade_replaces_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let old = format!("{{\"code\": \"123456\", \"expires_at\": {}}}", now() + 60);
        std::fs::write(dir.path().join("pairing.json"), old).unwrap();
        std::fs::write(dir.path().join("owners.json"), "{\"owners\": [1]}").unwrap();
        let owners = Owners::load(dir.path(), &[]);
        assert!(!owners.try_pair(2, "123456").await.unwrap());
        assert_eq!(owners.all().await, [1]);
    }
}
