//! Step 7: Karta configures Tailscale itself (even if it's already set up):
//! install/login check, HTTPS certs, operator, and Karta's own serve route.

use std::io::Write;
use std::time::Duration;

use karta_tailscale::{ADMIN_DNS_URL, Status};
use secrecy::{ExposeSecret, SecretString};

use super::which;
use crate::{Onboard, ui};

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    let ts = ob.ts_read();

    // 1. Installed?
    let version = match ts.version().await {
        Ok(v) => v,
        Err(_) => {
            ui::warn("Tailscale is not installed.");
            ui::info("It is the private network between this machine and your phone: only your own devices");
            ui::info("can open Karta's pages and previews. It is free for personal use.");
            install(ob).await?
        }
    };
    ui::ok(&format!("tailscale {version}"));

    // 2. Running and logged in?
    let mut st = match ts.status().await {
        Ok(s) => s,
        Err(e) => start_daemon(ob).await?.ok_or(e)?,
    };
    if !st.running() {
        if st.backend_state != "NeedsMachineAuth" {
            ui::warn("This machine is not connected to Tailscale yet.");
            ui::info(
                "Next you get a login link. No account? Signing in there creates one, for example with Google,",
            );
            ui::info("GitHub or Apple. Remember which one you used: your phone needs the same.");
            if let Some(key) = &ob.auth_key {
                connect(ob, key).await?;
            } else if let Some(url) = &st.auth_url {
                ui::qr(url);
            } else if ui::allow("Connect it now (sudo tailscale up)?")? {
                if ob.dry_run {
                    println!("  would run: sudo tailscale up --qr");
                } else if !std::process::Command::new("sudo")
                    .args(["tailscale", "up", "--qr"])
                    .status()?
                    .success()
                {
                    // Older versions can't draw the code.
                    std::process::Command::new("sudo").args(["tailscale", "up"]).status()?;
                }
            }
            st = ts.status().await?;
        }
        if st.backend_state == "NeedsMachineAuth" {
            ui::warn("Your tailnet wants new devices to be approved. Approve this one here:");
            ui::qr("https://login.tailscale.com/admin/machines");
        }
        if !st.running() {
            st = wait_for(ob, "Waiting for Tailscale to connect", |s| s.running()).await?;
        }
    }
    ui::ok(&format!("connected as {}", st.dns_name));
    if !st.has_phone && !ob.dry_run && !ui::unattended() {
        ui::info("Your phone needs the Tailscale app too, signed in with the same account:");
        ui::qr("https://tailscale.com/download");
        ui::pause("Press Enter when the app says it is connected (or to do it later)")?;
        st = ts.status().await?;
        if st.has_phone {
            ui::ok("your phone is on your tailnet");
        } else {
            ui::warn("no phone on your tailnet yet; you need it for the step \"Link your phone\"");
        }
    }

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
    let ask = format!("Make `{user}` a Tailscale operator (needed to add preview routes without root)?");
    if (!can_serve && !ui::unattended()) || ui::allow(&ask)? {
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
                if ui::allow(&format!("Publish Karta on https://{}:{port} (tailnet only)?", st.dns_name))? {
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

/// Log in with a key instead of a browser.
async fn connect(ob: &Onboard, key: &SecretString) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    if !ui::allow("Connect it now (sudo tailscale up)?")? {
        return Ok(());
    }
    // In a file, because everyone on this machine can read command lines.
    std::fs::create_dir_all(ob.paths.state_dir())?;
    let file = ob.paths.state_dir().join("tailscale-auth-key");
    let _ = std::fs::remove_file(&file);
    let mut f = std::fs::File::options().write(true).create_new(true).mode(0o600).open(&file)?;
    f.write_all(key.expose_secret().as_bytes())?;
    let arg = format!("--auth-key=file:{}", file.display());
    let r = ob.sys("sudo", &["tailscale", "up", &arg], Duration::from_secs(120)).await;
    let _ = std::fs::remove_file(&file);
    r.map(drop)
}

/// Install Tailscale, or explain how and wait. Returns its version.
async fn install(ob: &Onboard) -> anyhow::Result<String> {
    let ts = ob.ts_read();
    if cfg!(target_os = "linux") {
        if !ui::allow("Install it now with Tailscale's own script (tailscale.com/install.sh, uses sudo)?")? {
            anyhow::bail!(
                "install Tailscale from https://tailscale.com/download, then run `karta onboard tailscale`"
            );
        }
        std::fs::create_dir_all(ob.paths.state_dir())?;
        let script = ob.paths.state_dir().join("tailscale-install.sh").display().to_string();
        let url = "https://tailscale.com/install.sh";
        ob.sys("curl", &["-fsSL", "-o", &script, url], Duration::from_secs(60)).await?;
        println!("  Installing, this can take a few minutes…");
        ob.sys("sudo", &["sh", &script], Duration::from_secs(600)).await?;
        return ts.version().await;
    }
    ui::info("Install the app from https://tailscale.com/download, open it and sign in.");
    ui::info("Then turn on its command line tool: in the app's settings, under CLI.");
    loop {
        ui::pause("Press Enter when that's done (Ctrl+C to stop)")?;
        if let Ok(v) = ts.version().await {
            return Ok(v);
        }
        ui::warn("the `tailscale` command isn't there yet");
    }
}

/// Installed, but its service isn't running. `None` if it can't be started here.
async fn start_daemon(ob: &Onboard) -> anyhow::Result<Option<Status>> {
    if which("systemctl").is_none() {
        ui::warn("Tailscale isn't running. Open the app, then run this step again.");
        return Ok(None);
    }
    ui::warn("Tailscale is installed, but its service isn't running.");
    if !ui::allow("Start it, now and at every boot?")? {
        return Ok(None);
    }
    ob.sys("sudo", &["systemctl", "enable", "--now", "tailscaled"], Duration::from_secs(60)).await?;
    for _ in 0..10 {
        if let Ok(s) = ob.ts_read().status().await {
            return Ok(Some(s));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    Ok(None)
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
