//! Step 2: ~/.karta, the vault key and the workspace folders.

use karta_core::config::{OLD_WORKSPACE, expand_tilde};

use crate::{Onboard, ui};

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    say_if_old(ob);
    let ws = ui::input("Workspace folder (where agents work)", &ob.cfg.workspace)?;
    ob.cfg.workspace = ws;
    create(ob)
}

/// config.toml is gone, but not the agents.
pub fn say_if_old(ob: &Onboard) {
    if !ob.paths.config_file().exists() && expand_tilde(OLD_WORKSPACE).join("agents").is_dir() {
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
