//! Step 10: link your phone's Tailscale login to Karta (the allowlist for
//! previews and the key-entry page).

use std::time::{Duration, Instant};

use super::{local_gateway, with_service_paused};
use crate::{Onboard, ui};

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    if ob.cfg.gateway.tailnet_host().is_none() {
        anyhow::bail!("set up Tailscale first (`karta onboard tailscale`)");
    }
    with_service_paused(ob, link).await
}

async fn link(ob: &mut Onboard) -> anyhow::Result<()> {
    let local = local_gateway(ob).await?;
    let gw = &local.gw;
    let before = gw.logins().await;
    if !before.is_empty() {
        ui::info(&format!("already linked: {}", before.join(", ")));
        if !ui::confirm("Link another device or login?", false)? {
            return Ok(());
        }
    }
    super::firewall::run(ob).await?;
    println!("  On your phone (Tailscale app connected), open this and tap Allow:");
    ui::qr(&gw.open_link_token().await);
    let start = Instant::now();
    let deadline = start + Duration::from_secs(10 * 60);
    let mut hinted = false;
    loop {
        let now = gw.logins().await;
        if let Some(new) = now.iter().find(|l| !before.contains(l)) {
            ui::ok(&format!("linked {new}"));
            break;
        }
        if !hinted && start.elapsed() > Duration::from_secs(60) {
            hinted = true;
            ui::info("Still waiting. If the page doesn't open on your phone:");
            ui::info("  - is the Tailscale app connected, with the same account as this machine?");
            ui::info(&format!(
                "  - does a firewall here, or an access rule at login.tailscale.com, block port {}?",
                ob.cfg.gateway.public_port
            ));
        }
        if Instant::now() > deadline {
            ui::warn("no device linked (link expired); run `karta onboard link` later");
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    Ok(())
}
