//! Encrypted on-disk secret vault.
//!
//! File format (`vault.enc`): `b"KV1"` + 24-byte nonce + XChaCha20-Poly1305
//! ciphertext of a JSON document. Writes are atomic (unique tmp file +
//! rename, mode 0600) and serialized across processes with an exclusive lock
//! on `vault.lock`. Every write re-reads the file under that lock first, so the
//! CLI and the running daemon never overwrite each other's changes. Readers
//! reload when the file's mtime/size changes.
//!
//! `last_used_at` is not secret, so it lives in `vault.usage.json` and resolving
//! a secret never rewrites the vault.
//!
//! Key (32 raw bytes) lookup order:
//! 1. `$CREDENTIALS_DIRECTORY/karta-vault-key`: the systemd unit uses
//!    `LoadCredentialEncrypted=karta-vault-key:...` (sealed with systemd-creds,
//!    TPM-bound when available), so the key is never stored unencrypted on disk.
//! 2. `<karta home>/vault.key` (mode 0600): dev machines, and before sealing.
//!
//! Only `karta init` creates a key. Every other command fails if none is found,
//! so a stray CLI run can't encrypt the vault with a key the service doesn't have.

use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, bail};
use async_trait::async_trait;
use chacha20poly1305::aead::{Aead, AeadCore, KeyInit, OsRng};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use karta_core::secret::{SecretMeta, SecretStore};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use zeroize::{Zeroize, Zeroizing};

const MAGIC: &[u8; 3] = b"KV1";
const NONCE_LEN: usize = 24;
pub const CREDENTIAL_NAME: &str = "karta-vault-key";

#[derive(Serialize, Deserialize, Default)]
struct Data {
    entries: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    value: String,
    scopes: Vec<String>,
    created_at: String,
}

impl Drop for Data {
    fn drop(&mut self) {
        for e in self.entries.values_mut() {
            e.value.zeroize();
        }
    }
}

type Stamp = Option<(SystemTime, u64)>;

struct Loaded {
    data: Data,
    stamp: Stamp,
}

pub struct FileVault {
    path: PathBuf,
    cipher: XChaCha20Poly1305,
    state: Mutex<Loaded>,
}

/// Where the key came from (shown by `karta doctor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    SystemdCredential(PathBuf),
    /// Decrypted on demand with `systemd-creds decrypt` (CLI run as root).
    SealedFile(PathBuf),
    File(PathBuf),
}

/// Where `karta onboard` seals the vault key.
pub const SEALED_KEY_PATH: &str = "/etc/karta/vault-key.cred";

/// True if the key is sealed and only root (or the service) can open it.
pub fn needs_sudo(home: &Path) -> bool {
    std::env::var_os("CREDENTIALS_DIRECTORY").is_none()
        && !home.join("vault.key").is_file()
        && Path::new(SEALED_KEY_PATH).is_file()
        && !running_as_root()
}

/// Find the vault key. Only `karta init` should pass `create = true`.
pub fn load_key(home: &Path, create: bool) -> anyhow::Result<(Zeroizing<Vec<u8>>, KeySource)> {
    if let Some(dir) = std::env::var_os("CREDENTIALS_DIRECTORY") {
        let p = PathBuf::from(dir).join(CREDENTIAL_NAME);
        if p.is_file() {
            let k = Zeroizing::new(std::fs::read(&p)?);
            check_key(&k)?;
            return Ok((k, KeySource::SystemdCredential(p)));
        }
    }
    let p = home.join("vault.key");
    if p.is_file() {
        let k = Zeroizing::new(std::fs::read(&p)?);
        check_key(&k)?;
        return Ok((k, KeySource::File(p)));
    }
    let sealed = PathBuf::from(SEALED_KEY_PATH);
    if sealed.is_file() {
        if !running_as_root() {
            bail!(
                "the vault key is sealed in {SEALED_KEY_PATH}; for setup commands use \
                 sudo (`sudo karta secret add`, `sudo karta onboard …`); to talk to an agent, use Telegram"
            );
        }
        let out = std::process::Command::new("systemd-creds")
            .args(["decrypt", &format!("--name={CREDENTIAL_NAME}"), SEALED_KEY_PATH, "-"])
            .output()
            .context("running systemd-creds decrypt")?;
        if !out.status.success() {
            bail!("systemd-creds decrypt failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let k = Zeroizing::new(out.stdout);
        check_key(&k)?;
        return Ok((k, KeySource::SealedFile(sealed)));
    }
    if !create {
        bail!(
            "vault key not found (looked in $CREDENTIALS_DIRECTORY/{CREDENTIAL_NAME} and {}). \
             Run `karta init` first, and run the CLI as the same user as the service",
            p.display()
        );
    }
    std::fs::create_dir_all(home)?;
    let key = XChaCha20Poly1305::generate_key(&mut OsRng);
    let k = Zeroizing::new(key.to_vec());
    write_private(&p, &k)?;
    Ok((k, KeySource::File(p)))
}

fn check_key(k: &[u8]) -> anyhow::Result<()> {
    if k.len() != 32 {
        bail!("vault key must be exactly 32 bytes, got {}", k.len());
    }
    Ok(())
}

/// True when the effective user is root (Linux: owner of /proc/self).
pub fn running_as_root() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata("/proc/self").map(|m| m.uid() == 0).unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Atomically write `bytes` to `path` with mode 0600. When running as root
/// (e.g. `sudo karta secret add`), the file is handed back to the owner of the
/// directory so the service user can still read it.
pub fn write_private(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let unique = format!(
        "tmp.{}.{}",
        std::process::id(),
        SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
    );
    let tmp = path.with_extension(unique);
    {
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    #[cfg(unix)]
    if running_as_root()
        && let Some(dir) = path.parent()
    {
        use std::os::unix::fs::MetadataExt;
        let m = std::fs::metadata(dir)?;
        std::os::unix::fs::chown(&tmp, Some(m.uid()), Some(m.gid()))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn stamp(path: &Path) -> Stamp {
    std::fs::metadata(path).ok().and_then(|m| Some((m.modified().ok()?, m.len())))
}

impl FileVault {
    /// Open (or start empty) the vault at `path` with a 32-byte key.
    pub fn open(path: impl Into<PathBuf>, key: &[u8]) -> anyhow::Result<Self> {
        check_key(key)?;
        let path = path.into();
        let cipher = XChaCha20Poly1305::new(Key::from_slice(key));
        let (data, st) = read_file(&path, &cipher)?;
        Ok(Self { path, cipher, state: Mutex::new(Loaded { data, stamp: st }) })
    }

    /// Open using the standard key lookup under `home`.
    pub fn open_in(home: &Path, create_key: bool) -> anyhow::Result<(Self, KeySource)> {
        let file = home.join("vault.enc");
        // A new key can't open it, and would hide that the right one is missing.
        let key_there = [&home.join("vault.key"), Path::new(SEALED_KEY_PATH)].iter().any(|k| k.is_file());
        let lost = create_key && file.exists() && !key_there;
        let (key, src) = load_key(home, create_key && !lost).map_err(|e| match lost {
            true => e.context(format!(
                "{} has your keys, but the key that opens it is missing. Put `vault.key` back from a backup, \
                 or move that file away to start with an empty vault",
                file.display()
            )),
            false => e,
        })?;
        Ok((Self::open(file, &key)?, src))
    }

    fn lock_path(&self) -> PathBuf {
        self.path.with_extension("lock")
    }

    fn usage_path(&self) -> PathBuf {
        self.path.with_extension("usage.json")
    }

    /// Reload from disk if another process changed the file.
    fn refresh(&self, st: &mut Loaded) -> anyhow::Result<()> {
        if stamp(&self.path) != st.stamp {
            let (data, s) = read_file(&self.path, &self.cipher)?;
            st.data = data;
            st.stamp = s;
        }
        Ok(())
    }

    /// Run `f` on the freshest data under an exclusive cross-process lock, then persist.
    fn mutate<R>(
        &self,
        st: &mut Loaded,
        f: impl FnOnce(&mut Data) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let lock = File::options().create(true).truncate(false).write(true).open(self.lock_path())?;
        #[cfg(unix)]
        if running_as_root()
            && let Some(dir) = self.path.parent()
        {
            use std::os::unix::fs::MetadataExt;
            let m = std::fs::metadata(dir)?;
            std::os::unix::fs::chown(self.lock_path(), Some(m.uid()), Some(m.gid()))?;
        }
        lock.lock().context("locking vault")?;
        let (data, _) = read_file(&self.path, &self.cipher)?;
        st.data = data;
        let r = f(&mut st.data)?;
        let plain = Zeroizing::new(serde_json::to_vec(&st.data)?);
        let nonce = XChaCha20Poly1305::generate_nonce(&mut OsRng);
        let ct = self
            .cipher
            .encrypt(&nonce, plain.as_slice())
            .map_err(|_| anyhow::anyhow!("encryption failed"))?;
        let mut out = Vec::with_capacity(3 + NONCE_LEN + ct.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        write_private(&self.path, &out)?;
        st.stamp = stamp(&self.path);
        drop(lock); // releases the lock
        Ok(r)
    }

    fn read_usage(&self) -> BTreeMap<String, String> {
        std::fs::read_to_string(self.usage_path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    fn touch_usage(&self, name: &str) {
        let mut u = self.read_usage();
        u.insert(name.to_string(), now());
        if let Ok(json) = serde_json::to_vec(&u) {
            let _ = write_private(&self.usage_path(), &json);
        }
    }
}

impl FileVault {
    /// Change who may use a secret, without touching its value.
    pub async fn set_scopes(&self, name: &str, scopes: Vec<String>) -> anyhow::Result<()> {
        if scopes.is_empty() {
            bail!("name at least one tool or server, or * for all");
        }
        let mut st = self.state.lock().await;
        self.mutate(&mut st, |data| {
            data.entries.get_mut(name).with_context(|| format!("no secret `{name}`"))?.scopes = scopes;
            Ok(())
        })
    }
}

fn read_file(path: &Path, cipher: &XChaCha20Poly1305) -> anyhow::Result<(Data, Stamp)> {
    if !path.is_file() {
        return Ok((Data::default(), None));
    }
    let st = stamp(path);
    let raw = std::fs::read(path)?;
    if raw.len() < MAGIC.len() + NONCE_LEN || &raw[..3] != MAGIC {
        bail!("{} is not a Karta vault", path.display());
    }
    let nonce = XNonce::from_slice(&raw[3..3 + NONCE_LEN]);
    let plain = Zeroizing::new(
        cipher
            .decrypt(nonce, &raw[3 + NONCE_LEN..])
            .map_err(|_| anyhow::anyhow!("cannot decrypt vault: wrong key or corrupted file"))?,
    );
    Ok((serde_json::from_slice(&plain)?, st))
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
}

#[async_trait]
impl SecretStore for FileVault {
    async fn resolve(&self, name: &str, scope: &str) -> anyhow::Result<SecretString> {
        let mut st = self.state.lock().await;
        self.refresh(&mut st)?;
        let Some(e) = st.data.entries.get(name) else {
            bail!("secret://{name} is not in the vault (use request_secret)");
        };
        if !e.scopes.iter().any(|s| s == "*" || s == scope) {
            bail!("secret://{name} is not allowed for `{scope}` (allowed: {})", e.scopes.join(", "));
        }
        let v = SecretString::from(e.value.clone());
        self.touch_usage(name);
        Ok(v)
    }

    async fn put(&self, name: &str, value: SecretString, scopes: Vec<String>) -> anyhow::Result<()> {
        if !valid_name(name) {
            bail!("invalid secret name `{name}` (letters, digits, - _ . / only)");
        }
        let scopes = if scopes.is_empty() { vec!["*".to_string()] } else { scopes };
        let mut st = self.state.lock().await;
        self.mutate(&mut st, |data| {
            let created_at = data.entries.get(name).map(|e| e.created_at.clone()).unwrap_or_else(now);
            if let Some(mut old) = data.entries.insert(
                name.to_string(),
                Entry { value: value.expose_secret().to_string(), scopes, created_at },
            ) {
                old.value.zeroize();
            }
            Ok(())
        })
    }

    async fn list(&self) -> anyhow::Result<Vec<SecretMeta>> {
        let mut st = self.state.lock().await;
        self.refresh(&mut st)?;
        let usage = self.read_usage();
        Ok(st
            .data
            .entries
            .iter()
            .map(|(name, e)| SecretMeta {
                name: name.clone(),
                scopes: e.scopes.clone(),
                created_at: e.created_at.clone(),
                last_used_at: usage.get(name).cloned(),
            })
            .collect())
    }

    async fn remove(&self, name: &str) -> anyhow::Result<bool> {
        let mut st = self.state.lock().await;
        if !st.data.entries.contains_key(name) {
            self.refresh(&mut st)?;
            if !st.data.entries.contains_key(name) {
                return Ok(false);
            }
        }
        self.mutate(&mut st, |data| Ok(data.entries.remove(name).map(|mut e| e.value.zeroize()).is_some()))
    }

    async fn values_for_redaction(&self) -> Vec<SecretString> {
        let mut st = self.state.lock().await;
        let _ = self.refresh(&mut st);
        st.data.entries.values().map(|e| SecretString::from(e.value.clone())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_lost_key_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, _) = FileVault::open_in(dir.path(), true).unwrap();
        vault.put("a", SecretString::from("b".to_string()), vec!["shell".into()]).await.unwrap();
        std::fs::remove_file(dir.path().join("vault.key")).unwrap();
        let e = FileVault::open_in(dir.path(), true).err().unwrap().to_string();
        assert!(e.contains("Put `vault.key` back"), "{e}");
        assert!(!dir.path().join("vault.key").exists());
    }

    #[tokio::test]
    async fn roundtrip_scopes_and_encryption_at_rest() {
        let dir = tempfile::tempdir().unwrap();
        let (vault, src) = FileVault::open_in(dir.path(), true).unwrap();
        assert!(matches!(src, KeySource::File(_)));
        vault
            .put("github", SecretString::from("ghp_supersecret".to_string()), vec!["shell".into()])
            .await
            .unwrap();

        let raw = std::fs::read(dir.path().join("vault.enc")).unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains("ghp_supersecret"));

        let (vault, _) = FileVault::open_in(dir.path(), false).unwrap();
        assert_eq!(vault.resolve("github", "shell").await.unwrap().expose_secret(), "ghp_supersecret");
        assert!(vault.resolve("github", "other-mcp").await.is_err());
        assert!(vault.resolve("missing", "shell").await.is_err());

        let list = vault.list().await.unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].last_used_at.is_some());

        assert!(vault.remove("github").await.unwrap());
        assert!(vault.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn two_handles_never_lose_each_others_writes() {
        let dir = tempfile::tempdir().unwrap();
        let key = [7u8; 32];
        let path = dir.path().join("vault.enc");
        let a = FileVault::open(&path, &key).unwrap(); // e.g. the daemon
        a.put("one", SecretString::from("value-one".to_string()), vec![]).await.unwrap();
        let b = FileVault::open(&path, &key).unwrap(); // e.g. `karta secret add`
        b.put("two", SecretString::from("value-two".to_string()), vec![]).await.unwrap();

        // A sees B's secret without reopening, and A's own write keeps it.
        assert_eq!(a.resolve("two", "x").await.unwrap().expose_secret(), "value-two");
        a.put("three", SecretString::from("value-three".to_string()), vec![]).await.unwrap();
        let c = FileVault::open(&path, &key).unwrap();
        let names: Vec<String> = c.list().await.unwrap().into_iter().map(|m| m.name).collect();
        assert_eq!(names, vec!["one", "three", "two"]);
    }

    #[test]
    fn missing_key_is_not_created_unless_asked() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_key(dir.path(), false).is_err());
        assert!(!dir.path().join("vault.key").exists());
    }

    #[tokio::test]
    async fn wrong_key_fails_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let v = FileVault::open(dir.path().join("v.enc"), &[1u8; 32]).unwrap();
        v.put("a", SecretString::from("value123".to_string()), vec![]).await.unwrap();
        assert!(FileVault::open(dir.path().join("v.enc"), &[2u8; 32]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn key_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        load_key(dir.path(), true).unwrap();
        let mode = std::fs::metadata(dir.path().join("vault.key")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn names() {
        assert!(valid_name("telegram/forge"));
        assert!(!valid_name("bad name"));
        assert!(!valid_name(""));
    }
}
