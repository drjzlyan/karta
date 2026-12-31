//! Chrome, for screenshots and the browser tools.

use std::time::Duration;

use super::which;
use crate::{Onboard, ui};

const CHROME_DEB: &str = "https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb";

/// It can't start inside the hardened service.
pub fn is_snap(browser: &std::path::Path) -> bool {
    browser.starts_with("/snap") || std::fs::canonicalize(browser).is_ok_and(|p| p.ends_with("snap"))
}

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    if let Some(b) = karta_tools::find_browser() {
        ui::ok(&format!("browser: {}", b.display()));
        if is_snap(&b) {
            ui::warn(
                "this is the snap build, which can't start inside the hardened service. Google Chrome's .deb works.",
            );
        } else {
            return Ok(());
        }
    } else {
        ui::warn("no Chrome/Chromium: no screenshots and no browser tools.");
    }
    if cfg!(all(target_os = "linux", target_arch = "x86_64"))
        && which("apt-get").is_some()
        && ui::allow("Install Google Chrome from dl.google.com (sudo apt-get)?")?
    {
        // Not in /tmp, where another user could swap it before root installs it.
        std::fs::create_dir_all(ob.paths.state_dir())?;
        let deb = ob.paths.state_dir().join("google-chrome-stable.deb").display().to_string();
        let deb = deb.as_str();
        ob.sys("curl", &["-fsSL", "-o", deb, CHROME_DEB], Duration::from_secs(300)).await?;
        ob.sys("sudo", &["apt-get", "install", "-y", deb], Duration::from_secs(600)).await?;
        ui::ok("Google Chrome installed");
    } else {
        ui::info("Install a non-snap Chrome or Chromium later, then re-run `karta onboard browser`.");
    }
    Ok(())
}
