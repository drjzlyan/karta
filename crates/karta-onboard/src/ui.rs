//! Terminal helpers for the wizard.

use dialoguer::theme::ColorfulTheme;
use dialoguer::{Confirm, Input, Password, Select};

pub fn theme() -> ColorfulTheme {
    ColorfulTheme::default()
}

pub fn heading(n: usize, total: usize, title: &str) {
    println!("\n━━ Step {n}/{total}: {title} ━━");
}

pub fn ok(msg: &str) {
    println!("  ✅ {msg}");
}

pub fn warn(msg: &str) {
    println!("  ⚠️  {msg}");
}

pub fn info(msg: &str) {
    println!("  • {msg}");
}

pub fn confirm(prompt: &str, default: bool) -> anyhow::Result<bool> {
    Ok(Confirm::with_theme(&theme()).with_prompt(prompt).default(default).interact()?)
}

pub fn input(prompt: &str, default: &str) -> anyhow::Result<String> {
    let t = theme();
    let mut i = Input::<String>::with_theme(&t).with_prompt(prompt);
    if !default.is_empty() {
        i = i.default(default.to_string());
    }
    Ok(i.interact_text()?)
}

pub fn input_allow_empty(prompt: &str) -> anyhow::Result<String> {
    Ok(Input::<String>::with_theme(&theme()).with_prompt(prompt).allow_empty(true).interact_text()?)
}

pub fn secret(prompt: &str) -> anyhow::Result<String> {
    Ok(Password::with_theme(&theme()).with_prompt(prompt).interact()?)
}

/// Like [`secret`], but Enter alone means "not now".
pub fn secret_or_skip(prompt: &str) -> anyhow::Result<Option<String>> {
    let s = Password::with_theme(&theme()).with_prompt(prompt).allow_empty_password(true).interact()?;
    Ok(Some(s).filter(|s| !s.trim().is_empty()))
}

pub fn select(prompt: &str, items: &[String], default: usize) -> anyhow::Result<usize> {
    Ok(Select::with_theme(&theme())
        .with_prompt(prompt)
        .items(items)
        .default(default.min(items.len().saturating_sub(1)))
        .interact()?)
}

/// Wait for Enter (used while the user does something in a browser/app).
pub fn pause(prompt: &str) -> anyhow::Result<()> {
    let _ = Input::<String>::with_theme(&theme()).with_prompt(prompt).allow_empty(true).interact_text()?;
    Ok(())
}

/// Print a QR code for `data` (scan it with the phone camera).
pub fn qr(data: &str) {
    match qrcode::QrCode::new(data.as_bytes()) {
        Ok(code) => {
            let s = code.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build();
            println!("{s}");
        }
        Err(_) => println!("  (QR code unavailable)"),
    }
    println!("  {data}");
}
