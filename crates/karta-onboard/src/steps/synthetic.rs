//! Step 3: Synthetic API key → vault, checked with a live call.

use karta_core::SecretStore;
use karta_core::secret::parse_handle;
use karta_providers::OpenAiCompat;
use secrecy::SecretString;

use crate::{Onboard, ui};

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    let vault = ob.vault()?;
    let name = parse_handle(&ob.cfg.provider.api_key).unwrap_or("synthetic").to_string();
    let exists = vault.list().await?.iter().any(|m| m.name == name);
    if exists && !ui::confirm(&format!("secret://{name} is already in the vault. Replace it?"), false)? {
        ui::ok("keeping the existing key");
        return check(ob).await;
    }
    ui::info(
        "Get a key at https://synthetic.new (dashboard → API keys). It goes straight into the encrypted vault.",
    );
    loop {
        let key = ui::secret("Synthetic API key (hidden)")?;
        let key = key.trim().to_string();
        if key.is_empty() {
            anyhow::bail!("no key entered");
        }
        let p = OpenAiCompat::new(
            "synthetic",
            ob.cfg.provider.base_url.clone(),
            SecretString::from(key.clone()),
            60,
        );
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
    check(ob).await
}

async fn check(ob: &Onboard) -> anyhow::Result<()> {
    let p = ob.provider().await?;
    match p.quotas().await {
        Ok(q) => ui::info(
            &karta_providers::describe_quota(&q).unwrap_or_else(|| q.to_string().chars().take(300).collect()),
        ),
        Err(_) => ui::info("quota info not available (non-fatal)"),
    }
    Ok(())
}
