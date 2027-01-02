//! Chrome, for screenshots and the browser tools.

use std::time::Duration;

use super::which;
use crate::{Onboard, ui};

/// Google's package for this processor, if they make one.
fn chrome_deb(arch: &str) -> Option<&'static str> {
    match arch {
        "x86_64" => Some("https://dl.google.com/linux/direct/google-chrome-stable_current_amd64.deb"),
        "aarch64" => Some("https://dl.google.com/linux/direct/google-chrome-stable_current_arm64.deb"),
        _ => None,
    }
}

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
    if let Some(url) = chrome_deb(std::env::consts::ARCH)
        && which("apt-get").is_some()
        && ui::allow("Install Google Chrome from dl.google.com (sudo apt-get)?")?
    {
        // Not in /tmp, where another user could swap it before root installs it.
        std::fs::create_dir_all(ob.paths.state_dir())?;
        let deb = ob.paths.state_dir().join("google-chrome-stable.deb").display().to_string();
        let deb = deb.as_str();
        ob.sys("curl", &["-fsSL", "-o", deb, url], Duration::from_secs(300)).await?;
        ob.sys("sudo", &["apt-get", "install", "-y", deb], Duration::from_secs(600)).await?;
        ui::ok("Google Chrome installed");
    } else {
        ui::info("Install a non-snap Chrome or Chromium later, then re-run `karta onboard browser`.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_is_offered_on_both_released_processors() {
        assert!(chrome_deb("x86_64").unwrap().ends_with("_amd64.deb"));
        assert!(chrome_deb("aarch64").unwrap().ends_with("_arm64.deb"));
        assert_eq!(chrome_deb("riscv64"), None);
    }
}
