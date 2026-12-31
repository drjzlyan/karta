//! What a running Karta has read and doesn't look at again. The wizard compares
//! it, and asks for a restart only when something is different.

use std::collections::BTreeMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::time::Duration;

use karta_core::SecretStore;
use karta_core::config::{KartaConfig, KartaPaths, load_agents};
use karta_core::secret::parse_handle;
use secrecy::ExposeSecret;

use crate::steps::service_active;
use crate::{Onboard, ui};

/// `SOUL.md` isn't part of it: Karta reads it again for each message.
#[derive(Debug, Clone, Default)]
pub struct Loaded {
    config: String,
    agents: BTreeMap<String, String>,
    /// Hashes, as a replaced key keeps its name. `None` if the vault can't be opened.
    keys: Option<BTreeMap<String, u64>>,
}

impl Loaded {
    pub async fn now(ob: &Onboard) -> Self {
        // Parsed and written again, so comments and the order don't count.
        let mut cfg = KartaConfig::load(&ob.paths.config_file()).unwrap_or_else(|_| ob.cfg.clone());
        // "Nobody steps in" is the same as nothing said about it.
        cfg.models.backup.retain(|_, list| !list.is_empty());
        let agents = load_agents(&cfg.agents_dir()).unwrap_or_default();
        let agents =
            agents.into_iter().map(|a| (a.file.name.clone(), toml::to_string(&a.file).unwrap_or_default()));
        Self {
            config: toml::to_string(&cfg).unwrap_or_default(),
            agents: agents.collect(),
            keys: keys(ob, &cfg).await.ok(),
        }
    }

    pub fn same(&self, other: &Self) -> bool {
        let keys = match (&self.keys, &other.keys) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        keys && self.config == other.config && self.agents == other.agents
    }
}

async fn keys(ob: &Onboard, cfg: &KartaConfig) -> anyhow::Result<BTreeMap<String, u64>> {
    let vault = ob.vault()?;
    let provider = parse_handle(&cfg.provider.api_key).unwrap_or("synthetic");
    let mut all = BTreeMap::new();
    for m in vault.list().await? {
        let scope = if m.name == provider {
            "provider"
        } else if m.name.starts_with("telegram/") {
            "telegram"
        } else {
            continue;
        };
        let mut h = DefaultHasher::new();
        if let Ok(v) = vault.resolve(&m.name, scope).await {
            v.expose_secret().hash(&mut h);
        }
        all.insert(m.name, h.finish());
    }
    Ok(all)
}

impl Onboard {
    /// The service has just read everything.
    pub(crate) async fn loaded_now(&self) {
        restarted(&self.paths);
        self.note_what_runs().await;
    }

    /// What the running service has read, as far as the files tell.
    pub(crate) async fn note_what_runs(&self) {
        let now = Loaded::now(self).await;
        *self.loaded.lock().expect("lock") = Some(now);
    }

    /// Is the service running with settings that are different now?
    pub(crate) async fn needs_restart(&self) -> bool {
        let before = self.loaded.lock().expect("lock").clone();
        match before {
            Some(before) => {
                service_active(self).await
                    && (mark(&self.paths).exists() || !before.same(&Loaded::now(self).await))
            }
            None => false,
        }
    }

    /// Remember it for the next run, in case this one ends before the restart.
    pub(crate) async fn mark_if_needed(&self) {
        if self.needs_restart().await {
            let file = mark(&self.paths);
            let _ = std::fs::create_dir_all(self.paths.state_dir()).and_then(|()| std::fs::write(file, ""));
        }
    }

    /// Would Karta start with what is on the disk now?
    fn can_start(&self) -> anyhow::Result<()> {
        let cfg = KartaConfig::load(&self.paths.config_file())?;
        cfg.models.ready()?;
        anyhow::ensure!(!load_agents(&cfg.agents_dir())?.is_empty(), "there are no agents");
        Ok(())
    }

    /// Offer the restart if one is needed. True if it still is afterwards.
    pub(crate) async fn restart_if_needed(&self) -> anyhow::Result<bool> {
        if !self.needs_restart().await {
            return Ok(false);
        }
        if let Err(e) = self.can_start() {
            ui::warn(&format!("Karta keeps running with the settings from before: {e:#}"));
            return Ok(true);
        }
        if !ui::allow("Karta must restart to use this. It stops tasks in progress. Restart now?")? {
            ui::info("Later: sudo systemctl restart karta");
            return Ok(true);
        }
        crate::hand_back(&self.paths);
        self.sys("sudo", &["systemctl", "restart", "karta"], Duration::from_secs(60)).await?;
        tokio::time::sleep(self.waits[0]).await;
        if self.dry_run || service_active(self).await {
            ui::ok("karta runs with the new settings");
        } else {
            ui::warn("the service didn't stay up; check `journalctl -u karta -e`");
        }
        self.loaded_now().await;
        Ok(false)
    }
}

fn mark(paths: &KartaPaths) -> PathBuf {
    paths.state_dir().join("restart-needed")
}

/// Karta has started, so nothing is waiting for that anymore.
pub fn restarted(paths: &KartaPaths) {
    let _ = std::fs::remove_file(mark(paths));
}

#[cfg(test)]
mod tests {
    use secrecy::SecretString;

    use super::*;

    #[tokio::test]
    async fn only_what_karta_reads_at_the_start_counts() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let (vault, _) = karta_vault::FileVault::open_in(&home, true).unwrap();
        let put = async |name: &str, value: &str, scope: &str| {
            vault.put(name, SecretString::from(value.to_string()), vec![scope.into()]).await.unwrap()
        };
        put("synthetic", "sk-1", "provider").await;
        put("telegram/main", "1:a", "telegram").await;
        let ob = Onboard::new(KartaPaths::at(&home), true).unwrap();
        ob.save().unwrap();
        crate::team::write_member(&crate::team::only_member("main", "helps"), &home).unwrap();

        let first = Loaded::now(&ob).await;
        let config = home.join("config.toml");
        let text = std::fs::read_to_string(&config).unwrap();
        std::fs::write(&config, format!("# mine\n{text}")).unwrap();
        std::fs::write(home.join("agents/main/SOUL.md"), "Be brief.").unwrap();
        put("stripe", "sk-x", "shell").await;
        let same = Loaded::now(&ob).await;
        assert!(first.same(&same), "{first:?} {same:?}");

        put("synthetic", "sk-2", "provider").await;
        let key = Loaded::now(&ob).await;
        assert!(!same.same(&key), "a new key under the old name");
        put("telegram/main", "1:b", "telegram").await;
        let token = Loaded::now(&ob).await;
        assert!(!key.same(&token));
        let agent = home.join("agents/main/agent.toml");
        let toml = std::fs::read_to_string(&agent).unwrap();
        std::fs::write(&agent, toml.replace("max_steps = 40", "max_steps = 41")).unwrap();
        let steps = Loaded::now(&ob).await;
        assert!(!token.same(&steps));
        let mut other = ob.clone();
        other.cfg.models.choose("main", &["hf:a/b".into()]);
        other.save().unwrap();
        let model = Loaded::now(&ob).await;
        assert!(!steps.same(&model));

        // Sealed in the meantime: this user can't look, so it doesn't count.
        std::fs::remove_file(home.join("vault.key")).unwrap();
        let closed = Loaded::now(&ob).await;
        assert!(closed.keys.is_none() && closed.same(&model) && model.same(&closed));
    }
}
