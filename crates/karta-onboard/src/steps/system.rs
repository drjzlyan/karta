//! Step 1: OS, sandbox, git, free ports.

use std::time::Duration;

use super::which;
use crate::status::{NotWanted, SANDBOX};
use crate::{Onboard, ui};

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    let os = std::fs::read_to_string("/etc/os-release")
        .ok()
        .and_then(|s| {
            s.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_string()))
        })
        .unwrap_or_else(|| std::env::consts::OS.to_string());
    ui::info(&format!("OS: {os}, user: {}", ob.whoami()));
    if !cfg!(target_os = "linux") {
        ui::warn("Not Linux: fine for development; the always-on setup targets Ubuntu.");
    }

    sandbox(ob).await?;

    if which("git").is_some() {
        ui::ok("git found (needed for change previews)");
    } else {
        ui::warn("git not found; diff previews won't work (sudo apt-get install -y git)");
    }

    match std::net::TcpListener::bind(&ob.cfg.gateway.listen) {
        Ok(_) => ui::ok(&format!("gateway port {} is free", ob.cfg.gateway.listen)),
        Err(_) if super::service_active(ob).await => {
            ui::ok("gateway port in use by the running karta service")
        }
        Err(_) => {
            ui::warn(&format!("{} is in use by another program.", ob.cfg.gateway.listen));
            // Then it may well be Karta in a terminal, and a new port would only
            // break the way from the phone to it.
            let same = ob.cfg.gateway.listen.rsplit(':').next().unwrap_or("18080").to_string();
            let works = crate::status::lead_works(ob).await;
            if works {
                ui::info("If that is Karta in a terminal, keep the port.");
            }
            let port = ui::input("Local port for the gateway", if works { &same } else { "18081" })?;
            ob.cfg.gateway.listen = format!("127.0.0.1:{}", port.trim());
            ob.save()?;
        }
    }
    Ok(())
}

pub(crate) fn sandbox_works(ob: &Onboard) -> bool {
    let network = karta_tools::sandbox::Network::from_config(&ob.cfg.network);
    network.is_ok_and(|n| karta_tools::detect_sandbox(&ob.paths.state_dir(), &[], n).isolated())
}

const APPARMOR_SYSCTL: &str = "/proc/sys/kernel/apparmor_restrict_unprivileged_userns";
const APPARMOR_PROFILE: &str = include_str!("karta-bwrap.apparmor");

async fn sandbox(ob: &mut Onboard) -> anyhow::Result<()> {
    if sandbox_works(ob) {
        ui::ok("bubblewrap sandbox works");
        return Ok(());
    }
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    ui::warn("bubblewrap is missing or blocked; without it every shell command needs your approval.");
    if which("bwrap").is_none()
        && which("apt-get").is_some()
        && ui::allow("Install it now (sudo apt-get install -y bubblewrap)?")?
    {
        ob.sys("sudo", &["apt-get", "install", "-y", "bubblewrap"], Duration::from_secs(300)).await?;
    }
    // Ubuntu 23.10+ only lets programs with an AppArmor profile create user namespaces.
    let restricted = std::fs::read_to_string(APPARMOR_SYSCTL).is_ok_and(|s| s.trim() == "1");
    if !sandbox_works(ob) && restricted {
        ui::info("Ubuntu's AppArmor blocks bubblewrap from creating user namespaces.");
        ui::info(
            "Fix: an AppArmor profile that allows it for /usr/bin/bwrap. Any local program could then use bwrap this way too.",
        );
        if ui::allow("Install /etc/apparmor.d/karta-bwrap and load it (sudo)?")? {
            std::fs::create_dir_all(ob.paths.state_dir())?;
            let tmp = ob.paths.state_dir().join("karta-bwrap.apparmor");
            std::fs::write(&tmp, APPARMOR_PROFILE)?;
            let tmp = tmp.display().to_string();
            let dst = "/etc/apparmor.d/karta-bwrap";
            ob.sys("sudo", &["install", "-m", "644", &tmp, dst], Duration::from_secs(30)).await?;
            ob.sys("sudo", &["apparmor_parser", "-r", dst], Duration::from_secs(30)).await?;
        }
    }
    if sandbox_works(ob) {
        ui::ok("bubblewrap sandbox works now");
    } else {
        ui::warn("still no working sandbox. Karta runs, but asks before every shell command.");
    }
    if !ui::unattended() {
        NotWanted::load(&ob.paths).set(&ob.paths, SANDBOX, !sandbox_works(ob))?;
    }
    Ok(())
}
