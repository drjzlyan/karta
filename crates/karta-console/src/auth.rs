//! Who may use the console.
//!
//! Three things are needed: a linked Tailscale login, a one-time link (sent on
//! Telegram, or printed by `karta console` on the machine), and the session key
//! it is exchanged for. The page keeps that key in `localStorage` and sends it
//! in a header. Not a cookie: browsers send cookies to every port of a host,
//! and other ports here can be dev servers run by an agent.
//!
//! Only hashes are written to disk.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const LINK_SECS: i64 = 10 * 60;
const SESSION_SECS: i64 = 7 * 24 * 3600;

#[derive(Default, Serialize, Deserialize)]
struct Data {
    /// hash → expiry
    links: BTreeMap<String, i64>,
    sessions: BTreeMap<String, Session>,
}

#[derive(Serialize, Deserialize)]
struct Session {
    login: String,
    expires: i64,
}

pub struct Auth {
    path: PathBuf,
}

fn hash(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

impl Auth {
    pub fn new(state_dir: &Path) -> Self {
        Self { path: state_dir.join("console.json") }
    }

    fn update<T>(&self, f: impl FnOnce(&mut Data, i64) -> T) -> anyhow::Result<T> {
        if let Some(d) = self.path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let lock = std::fs::File::create(self.path.with_extension("lock"))?;
        lock.lock()?;
        let mut data = self.read();
        let now = chrono::Utc::now().timestamp();
        data.links.retain(|_, e| *e > now);
        data.sessions.retain(|_, s| s.expires > now);
        let out = f(&mut data, now);
        karta_vault::write_private(&self.path, &serde_json::to_vec(&data)?)?;
        Ok(out)
    }

    fn read(&self) -> Data {
        std::fs::read(&self.path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    /// A secret for one sign-in within ten minutes.
    pub fn new_link(&self) -> anyhow::Result<String> {
        let token = karta_gateway::new_token();
        self.update(|d, now| d.links.insert(hash(&token), now + LINK_SECS))?;
        Ok(token)
    }

    /// Exchange a link for a session key; `None` if it was used or is too old.
    pub fn sign_in(&self, link: &str, login: &str) -> anyhow::Result<Option<String>> {
        let key = karta_gateway::new_token();
        let ok = self.update(|d, now| {
            let ok = d.links.remove(&hash(link)).is_some();
            if ok {
                let s = Session { login: login.into(), expires: now + SESSION_SECS };
                d.sessions.insert(hash(&key), s);
            }
            ok
        })?;
        Ok(ok.then_some(key))
    }

    /// The key only works together with the login it was made for.
    pub fn valid(&self, key: &str, login: &str) -> bool {
        let now = chrono::Utc::now().timestamp();
        self.read().sessions.get(&hash(key)).is_some_and(|s| s.login == login && s.expires > now)
    }

    pub fn sign_out_everywhere(&self) -> anyhow::Result<()> {
        self.update(|d, _| *d = Data::default())
    }
}
