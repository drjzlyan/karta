//! Step 2: ~/.karta, the vault key and the workspace folders.

use std::path::Path;

use karta_core::config::{OLD_WORKSPACE, expand_tilde};

use crate::first_days::FirstDays;
use crate::{Onboard, ui};

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    let old = old_agents(ob);
    if ob.guided {
        if !crate::status::has_key(ob) && !ob.paths.home.join("vault.enc").exists() {
            // From now on it is a new install, which Karta greets when it starts.
            FirstDays::default().save(&ob.paths)?;
        }
        if !old {
            return create(ob);
        }
    }
    say_if_old(ob);
    let ws = ui::input("Workspace folder (where agents work)", &ob.cfg.workspace)?;
    let before = std::mem::replace(&mut ob.cfg.workspace, ws);
    create(ob).inspect_err(|_| ob.cfg.workspace = before)
}

/// config.toml is gone, but not the agents.
fn old_agents(ob: &Onboard) -> bool {
    only_config_is_gone(&ob.paths.config_file(), &expand_tilde(OLD_WORKSPACE))
}

fn only_config_is_gone(config: &Path, old: &Path) -> bool {
    !config.exists() && old.join("agents").is_dir()
}

pub fn say_if_old(ob: &Onboard) {
    if old_agents(ob) {
        ui::info(&format!(
            "{OLD_WORKSPACE} has agents from an earlier install. To use them, make that the workspace folder."
        ));
    }
}

pub fn create(ob: &Onboard) -> anyhow::Result<()> {
    std::fs::create_dir_all(&ob.paths.home)?;
    let dir = expand_tilde(&ob.cfg.workspace);
    for d in ["agents", "projects", "skills", "memory"] {
        std::fs::create_dir_all(dir.join(d))?;
    }
    ob.save()?;
    ui::ok(&format!("config: {}", ob.paths.config_file().display()));
    ui::ok(&format!("workspace: {}", dir.display()));

    let (_, src) = karta_vault::FileVault::open_in(&ob.paths.home, true)?;
    ui::ok(&format!("vault key: {src:?}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_of_an_earlier_install_are_noticed() {
        let dir = tempfile::tempdir().unwrap();
        let (config, old) = (dir.path().join("config.toml"), dir.path().join("old"));
        assert!(!only_config_is_gone(&config, &old));
        std::fs::create_dir_all(old.join("agents")).unwrap();
        assert!(only_config_is_gone(&config, &old));
        std::fs::write(&config, "").unwrap();
        assert!(!only_config_is_gone(&config, &old));
    }

    #[tokio::test]
    async fn only_a_new_vault_makes_a_new_install() {
        let dir = tempfile::tempdir().unwrap();
        let paths = karta_core::config::KartaPaths::at(dir.path());
        std::fs::write(paths.config_file(), "").unwrap();
        let mut ob = Onboard::new(paths, true).unwrap();
        ob.guided = true;
        karta_vault::FileVault::open_in(dir.path(), true).unwrap();
        run(&mut ob).await.unwrap();
        assert!(FirstDays::load(&ob.paths).is_none(), "this one was there before");
        std::fs::remove_file(dir.path().join("vault.key")).unwrap();
        run(&mut ob).await.unwrap();
        assert!(FirstDays::waiting(&ob.paths));
    }
}
