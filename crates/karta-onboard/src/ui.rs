//! Terminal helpers for the wizard.

use std::sync::OnceLock;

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

/// Set when nobody is there to answer: whether the machine may be changed, and
/// whether the vault key may be sealed.
static ANSWERS: OnceLock<(bool, bool)> = OnceLock::new();

pub fn answer_for_owner(changes: bool, seal: bool) {
    let _ = ANSWERS.set((changes, seal));
}

pub fn unattended() -> bool {
    ANSWERS.get().is_some()
}

fn need_person(prompt: &str) -> anyhow::Result<()> {
    anyhow::ensure!(!unattended(), "this needs you: “{prompt}”. Run the step without --non-interactive");
    Ok(())
}

/// Ask before changing this machine.
pub fn allow(prompt: &str) -> anyhow::Result<bool> {
    let Some((changes, _)) = ANSWERS.get() else { return confirm(prompt, true) };
    info(&format!("{prompt} {}", if *changes { "Yes" } else { "No (system_changes is off)" }));
    Ok(*changes)
}

pub fn allow_sealing(prompt: &str) -> anyhow::Result<bool> {
    match ANSWERS.get() {
        Some((_, seal)) => Ok(*seal),
        None => confirm(prompt, true),
    }
}

pub fn confirm(prompt: &str, default: bool) -> anyhow::Result<bool> {
    need_person(prompt)?;
    Ok(Confirm::with_theme(&theme()).with_prompt(prompt).default(default).interact()?)
}

pub fn input(prompt: &str, default: &str) -> anyhow::Result<String> {
    need_person(prompt)?;
    let t = theme();
    let mut i = Input::<String>::with_theme(&t).with_prompt(prompt);
    if !default.is_empty() {
        i = i.default(default.to_string());
    }
    Ok(i.interact_text()?)
}

pub fn input_allow_empty(prompt: &str) -> anyhow::Result<String> {
    need_person(prompt)?;
    Ok(Input::<String>::with_theme(&theme()).with_prompt(prompt).allow_empty(true).interact_text()?)
}

pub fn secret(prompt: &str) -> anyhow::Result<String> {
    need_person(prompt)?;
    Ok(Password::with_theme(&theme()).with_prompt(prompt).interact()?)
}

/// Like [`secret`], but Enter alone means "not now".
pub fn secret_or_skip(prompt: &str) -> anyhow::Result<Option<String>> {
    need_person(prompt)?;
    let s = Password::with_theme(&theme()).with_prompt(prompt).allow_empty_password(true).interact()?;
    Ok(Some(s).filter(|s| !s.trim().is_empty()))
}

pub fn select(prompt: &str, items: &[String], default: usize) -> anyhow::Result<usize> {
    need_person(prompt)?;
    Ok(Select::with_theme(&theme())
        .with_prompt(prompt)
        .items(items)
        .default(default.min(items.len().saturating_sub(1)))
        .interact()?)
}

/// Wait for Enter (used while the user does something in a browser/app).
pub fn pause(prompt: &str) -> anyhow::Result<()> {
    need_person(prompt)?;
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
