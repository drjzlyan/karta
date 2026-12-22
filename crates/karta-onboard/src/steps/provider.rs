//! Step 3: which AI provider, and its API key → vault, checked with a live call.

use anyhow::Context;
use karta_core::SecretStore;
use karta_core::secret::parse_handle;
use karta_providers::{Backend, CHOICES, Choice, choice, switch_to};
use secrecy::SecretString;

use crate::{Onboard, ui};

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    // Saved only once the key works, so stopping half-way changes nothing.
    let to = choose(ob)?;
    let mut next = ob.cfg.clone();
    if let Some(c) = to {
        next.provider.kind = c.kind.into();
        next.provider.base_url = c.base_url.into();
        next.provider.api_key = karta_core::secret::handle(c.key);
    }
    let vault = ob.vault()?;
    let name = parse_handle(&next.provider.api_key).unwrap_or("synthetic").to_string();
    let exists = vault.list().await?.iter().any(|m| m.name == name);
    if exists && !ui::confirm(&format!("secret://{name} is already in the vault. Replace it?"), false)? {
        if to.is_some() {
            let key = vault.resolve(&name, "provider").await?;
            Backend::from_config(&next, key)?.check_key().await.context("the saved key didn't work")?;
        }
        ui::ok("keeping the existing key");
        switch(ob, to)?;
        return check(ob).await;
    }
    let title = match choice(&next.provider.kind) {
        Some(c) => {
            ui::info(&format!("Get a key at {}. It goes straight into the encrypted vault.", c.key_page));
            c.title
        }
        None => "Provider",
    };
    if next.provider.kind == "anthropic" {
        ui::info("This is billed by use to a Claude Console account, separately from a claude.ai plan.");
    }
    loop {
        let key = ui::secret(&format!("{title} API key (hidden)"))?;
        let key = key.trim().to_string();
        if key.is_empty() {
            anyhow::bail!("no key entered");
        }
        let p = Backend::from_config(&next, SecretString::from(key.clone()))?;
        let checked = async { p.check_key().await.and(p.list_models().await) };
        match checked.await {
            Ok(models) => {
                vault.put(&name, SecretString::from(key), vec!["provider".into()]).await?;
                ui::ok(&format!(
                    "key works ({} models available) and is saved as secret://{name}",
                    models.len()
                ));
                break;
            }
            Err(e) => {
                ui::warn(&format!("that key didn't work: {e:#}"));
                if !ui::confirm("Try again?", true)? {
                    anyhow::bail!("no working key");
                }
            }
        }
    }
    switch(ob, to)?;
    check(ob).await
}

/// The provider to change to, if it is another one.
fn choose(ob: &Onboard) -> anyhow::Result<Option<&'static Choice>> {
    let now = ob.cfg.provider.kind.clone();
    let mut options: Vec<String> = CHOICES.iter().map(|c| c.title.to_string()).collect();
    if choice(&now).is_none() {
        options.push(format!("the server at {}", ob.cfg.provider.base_url));
    }
    let current = CHOICES.iter().position(|c| c.kind == now).unwrap_or(CHOICES.len());
    let i = ui::select("Which AI provider should your agents use?", &options, current)?;
    Ok(CHOICES.get(i).filter(|_| i != current))
}

fn switch(ob: &mut Onboard, to: Option<&Choice>) -> anyhow::Result<()> {
    let Some(to) = to else { return Ok(()) };
    let changed = {
        let agents = ob.cfg.agents_dir();
        switch_to(&mut ob.cfg, to, &agents)
    }?;
    ob.save()?;
    ui::ok(&format!("using {}, with its usual models", to.title));
    if !changed.is_empty() {
        ui::info(&format!("{} had a model of the old provider and now use `main`", changed.join(", ")));
    }
    Ok(())
}

async fn check(ob: &Onboard) -> anyhow::Result<()> {
    let p = ob.provider().await?;
    match p.quotas().await {
        Ok(q) => ui::info(
            &karta_providers::describe_quota(&q).unwrap_or_else(|| q.to_string().chars().take(300).collect()),
        ),
        Err(_) if ob.cfg.provider.kind == "synthetic" => ui::info("quota info not available (non-fatal)"),
        Err(_) => {}
    }
    Ok(())
}
