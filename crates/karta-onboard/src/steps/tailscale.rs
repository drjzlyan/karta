//! Step 6: Karta configures Tailscale itself (even if it's already set up):
//! install/login check, HTTPS certs, operator, and Karta's own serve route.

use std::time::Duration;

use karta_tailscale::{ADMIN_DNS_URL, Status};

use super::which;
use crate::{Onboard, ui};

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    let ts = ob.ts_read();

    // 1. Installed?
    let version = match ts.version().await {
        Ok(v) => v,
        Err(_) => {
            ui::warn("Tailscale is not installed.");
            if cfg!(target_os = "linux")
                && ui::confirm(
                    "Install it with the official script (curl -fsSL https://tailscale.com/install.sh | sh)?",
                    true,
                )?
            {
                std::fs::create_dir_all(ob.paths.state_dir())?;
                let script = ob.paths.state_dir().join("tailscale-install.sh").display().to_string();
                let url = "https://tailscale.com/install.sh";
                ob.sys("curl", &["-fsSL", "-o", &script, url], Duration::from_secs(60)).await?;
                ob.sys("sudo", &["sh", &script], Duration::from_secs(600)).await?;
            } else {
                anyhow::bail!(
                    "install Tailscale from https://tailscale.com/download, then run `karta onboard tailscale`"
                );
            }
            ts.version().await?
        }
    };
    ui::ok(&format!("tailscale {version}"));

    // 2. Logged in?
    let mut st = ts.status().await?;
    if !st.running() {
        ui::warn(&format!("Tailscale is not connected (state: {}).", st.backend_state));
        if let Some(url) = &st.auth_url {
            ui::info("Open this on your phone to log in:");
            ui::qr(url);
        } else if ui::confirm("Run `sudo tailscale up` now? It prints a login link.", true)? {
            if ob.dry_run {
                println!("  would run: sudo tailscale up");
            } else {
                std::process::Command::new("sudo").args(["tailscale", "up"]).status()?;
            }
        }
        st = wait_for(ob, "Waiting for Tailscale to connect", |s| s.running()).await?;
    }
    ui::ok(&format!("connected as {}", st.dns_name));

    // 3. MagicDNS + HTTPS certificates (admin-console toggles).
    if st.magic_dns == Some(false) || st.dns_name.is_empty() || !st.https_enabled() {
        ui::warn("MagicDNS and HTTPS certificates must be on for private https:// links.");
        ui::info("Open the DNS page, turn on MagicDNS, then 'Enable HTTPS' under HTTPS Certificates:");
        ui::qr(ADMIN_DNS_URL);
        st = wait_for(ob, "Waiting for HTTPS certificates", |s| s.https_enabled() && !s.dns_name.is_empty())
            .await?;
    }
    ui::ok(&format!("HTTPS certificates enabled for {}", st.dns_name));

    // 4. Operator, so the service user can manage its own serve routes.
    let user = ob.whoami();
    let can_serve = ts.serve_status().await.is_ok();
    if !can_serve
        || ui::confirm(
            &format!("Make `{user}` a Tailscale operator (needed to add preview routes without root)?"),
            true,
        )?
    {
        ob.ts_write(true).set_operator(&user).await?;
        ui::ok(&format!("{user} is a Tailscale operator"));
    }

    // 5. Karta's route: https://<host>:<port> → the local gateway.
    let serve = ts.serve_status().await?;
    let routes = serve.routes();
    if routes.is_empty() {
        ui::info("No existing serve routes.");
    } else {
        ui::info("Existing serve routes (Karta keeps them):");
        for r in &routes {
            ui::info(&format!(
                "  :{} → {}{}",
                r.port,
                r.handlers.values().cloned().collect::<Vec<_>>().join(", "),
                if r.funnel { "  (PUBLIC via Funnel)" } else { "" }
            ));
        }
    }
    let target = format!("http://{}", ob.cfg.gateway.listen);
    let mut port = ob.cfg.gateway.public_port;
    loop {
        match serve.route(port) {
            Some(r) if serve.proxies_to(port, &target) && !r.funnel => {
                ui::ok(&format!("port {port} already points at Karta's gateway"));
                break;
            }
            Some(r) if r.funnel => {
                ui::warn(&format!("port {port} is public via Funnel; Karta's port must stay private."));
                port = ui::input("Pick another tailnet port for Karta", "8443")?.trim().parse()?;
            }
            Some(r) if port_is_shared(&r) => {
                ui::warn(&format!("port {port} serves several paths; Karta needs a port of its own."));
                port = ui::input("Tailnet port for Karta", "8443")?.trim().parse()?;
            }
            Some(r) => {
                let i = ui::select(
                    &format!(
                        "port {port} is already used ({}). What should Karta do?",
                        r.handlers.values().cloned().collect::<Vec<_>>().join(", ")
                    ),
                    &["Use a different port for Karta".into(), format!("Point port {port} at Karta instead")],
                    0,
                )?;
                if i == 0 {
                    port = ui::input("Tailnet port for Karta", "8443")?.trim().parse()?;
                    continue;
                }
                ob.ts_write(false).serve_add(port, &target).await?;
                ui::ok(&format!("port {port} now points at Karta"));
                break;
            }
            None => {
                if ui::confirm(
                    &format!("Publish Karta on https://{}:{port} (tailnet only)?", st.dns_name),
                    true,
                )? {
                    ob.ts_write(false).serve_add(port, &target).await?;
                    ui::ok("route added");
                }
                break;
            }
        }
    }
    ob.cfg.gateway.public_port = port;
    ob.cfg.gateway.public_host = Some(st.dns_name.clone());
    ob.save()?;
    ui::ok(&format!("Karta's private URL: {}", ob.cfg.gateway.public_base()));
    super::firewall::run(ob).await?;
    if which("tailscale").is_none() {
        ui::warn("tailscale binary not on PATH for this user; previews need it at runtime");
    }
    Ok(())
}

fn port_is_shared(r: &karta_tailscale::ServeRoute) -> bool {
    r.handlers.len() > 1
}

async fn wait_for(ob: &Onboard, what: &str, done: impl Fn(&Status) -> bool) -> anyhow::Result<Status> {
    loop {
        ui::pause(&format!("{what}: press Enter to check again"))?;
        let st = ob.ts_read().status().await?;
        if done(&st) || ob.dry_run {
            return Ok(st);
        }
        ui::warn("not yet");
    }
}
