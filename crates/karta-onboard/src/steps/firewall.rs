//! Ubuntu's firewall (ufw) can drop connections to Karta's port even from the
//! tailnet. The phone then just sees "server not reachable", and nothing on this
//! machine notices, because connections from itself are always let through.

use std::time::Duration;

use super::which;
use crate::{Onboard, ui};

/// Offer to let tailnet devices through to Karta. Previews use the same port.
pub async fn run(ob: &Onboard) -> anyhow::Result<()> {
    let on = std::fs::read_to_string("/etc/ufw/ufw.conf").is_ok_and(|c| enabled(&c));
    if !on || which("ufw").is_none() {
        return Ok(());
    }
    let port = ob.cfg.gateway.public_port;
    if ui::unattended() && !ui::allow("Check the firewall (sudo ufw)?")? {
        return Ok(());
    }
    if !ob.dry_run {
        let t = Duration::from_secs(15);
        let status = ob.sys("sudo", &["ufw", "status"], t).await?.stdout;
        if allows(&status, port) {
            ui::ok("the firewall (ufw) lets your tailnet reach Karta");
            return Ok(());
        }
    }
    ui::warn("The firewall (ufw) is on and may keep your phone from reaching Karta.");
    let port = port.to_string();
    if ui::allow(&format!("Allow port {port} for tailnet devices only (sudo ufw)?"))? {
        let rule = ["ufw", "allow", "in", "on", "tailscale0", "to", "any", "port", &port, "proto", "tcp"];
        ob.sys("sudo", &rule, Duration::from_secs(30)).await?;
        ui::ok("firewall rule added");
    }
    Ok(())
}

fn enabled(conf: &str) -> bool {
    conf.lines().any(|l| l.trim().eq_ignore_ascii_case("ENABLED=yes"))
}

/// Does a line of `ufw status` let every tailnet device reach this TCP port?
/// `8080,8081:8099/tcp on tailscale0   ALLOW   Anywhere`
fn allows(status: &str, port: u16) -> bool {
    status.lines().any(|l| {
        let Some((to, from)) = l.split_once(" ALLOW ") else { return false };
        let from = from.trim().trim_start_matches("IN ").trim();
        if from != "Anywhere" {
            return false;
        }
        let (what, on) = to.trim().split_once(" on ").unwrap_or((to.trim(), "tailscale0"));
        if on.trim() != "tailscale0" {
            return false;
        }
        let (ports, proto) = what.trim().split_once('/').unwrap_or((what.trim(), "tcp"));
        let hit = |p: &str| {
            let (a, b) = p.split_once(':').unwrap_or((p, p));
            matches!((a.parse::<u16>(), b.parse::<u16>()), (Ok(a), Ok(b)) if (a..=b).contains(&port))
        };
        proto == "tcp" && (ports == "Anywhere" || ports.split(',').any(hit))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_ufw_status() {
        let s = "Status: active\n\nTo                         Action      From\n--                         ------      ----\n\
                 22/tcp                     ALLOW       Anywhere\n\
                 3389                       ALLOW       Anywhere\n\
                 8443/tcp                   ALLOW       192.168.1.0/24\n\
                 9000/tcp on eth0           ALLOW       Anywhere\n\
                 9100/udp                   ALLOW       Anywhere\n\
                 9200/tcp                   DENY        Anywhere\n\
                 8080,8081:8099/tcp on tailscale0 ALLOW       Anywhere\n\
                 22/tcp (v6)                ALLOW       Anywhere (v6)\n";
        for p in [22, 3389, 8080, 8081, 8099] {
            assert!(allows(s, p), "{p}");
        }
        for p in [80, 8100, 8443, 9000, 9100, 9200] {
            assert!(!allows(s, p), "{p}");
        }
        assert!(allows("Anywhere on tailscale0     ALLOW       Anywhere", 8080));
        assert!(!allows("Status: inactive", 8080));
        assert!(enabled("# x\nENABLED=yes\nLOGLEVEL=low") && !enabled("ENABLED=no"));
    }
}
