//! Step 11: end-to-end test: a model call, a real `request_secret` round trip
//! through the tailnet page, and a preview sent to Telegram.

use std::time::Duration;

use karta_channels::Owners;
use karta_channels::telegram::{TelegramNotifier, make_bot};
use karta_core::SecretStore;
use karta_core::config::load_agents;
use karta_core::llm::{ChatRequest, Message, Provider};
use karta_core::notify::{Button, Notice, Notifier, Origin};
use karta_core::secret::parse_handle;
use secrecy::ExposeSecret;

use super::{local_gateway, with_service_paused};
use crate::{Onboard, ui};

const TEST_SECRET: &str = "karta-onboard-test";

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    // 1. Model.
    let p = ob.provider().await?;
    let model = ob.cfg.models.resolve("main");
    let r = p
        .chat(ChatRequest {
            model: model.clone(),
            messages: vec![Message::user("Reply with just: ready")],
            max_tokens: Some(1_000),
            ..Default::default()
        })
        .await?;
    ui::ok(&format!("{model} answered: {}", r.message.content.trim()));

    // The rest needs a phone that can open Karta's pages.
    if ob.cfg.gateway.owner_base().is_none() {
        anyhow::bail!("set up Tailscale first (`karta onboard tailscale`)");
    }

    // Telegram lead + owner.
    let agents = load_agents(&ob.cfg.agents_dir())?;
    let lead =
        agents.iter().find(|a| a.file.lead).or(agents.first()).ok_or_else(|| anyhow::anyhow!("no agents"))?;
    let vault = ob.vault()?;
    let handle = lead
        .file
        .telegram_bot
        .as_deref()
        .and_then(parse_handle)
        .ok_or_else(|| anyhow::anyhow!("lead has no bot"))?;
    let token = vault.resolve(handle, "telegram").await?;
    let owner = Owners::load(ob.paths.state_dir(), &ob.cfg.telegram.owners)
        .all()
        .await
        .first()
        .copied()
        .ok_or_else(|| anyhow::anyhow!("not paired yet; run `karta onboard telegram`"))?;
    let notifier =
        TelegramNotifier { bot: Some(make_bot(token.expose_secret(), &ob.cfg.telegram)), fallback: None };
    let origin = Origin::new("telegram", lead.file.name.clone(), owner.to_string());

    with_service_paused(ob, async |ob| round_trips(ob, &notifier, &origin).await).await
}

async fn round_trips(ob: &mut Onboard, notifier: &TelegramNotifier, origin: &Origin) -> anyhow::Result<()> {
    let vault = ob.vault()?;
    let local = local_gateway(ob).await?;
    let gw = &local.gw;

    // 2. Secret round trip.
    let (url, rx) = gw
        .open_secret_request(
            TEST_SECRET,
            vec!["none".into()],
            "Setup test: type anything (it is deleted right after)",
            "onboard",
        )
        .await;
    notifier
        .notify(
            origin,
            Notice {
                text: "🔑 Setup test: tap, type anything, Save.".into(),
                buttons: vec![vec![Button::Url { label: "Open key page".into(), url }]],
                photo: None,
            },
        )
        .await?;
    ui::info("Check Telegram: open the key page from your phone and submit anything…");
    match tokio::time::timeout(Duration::from_secs(600), rx).await {
        Ok(Ok(_)) => {
            vault.remove(TEST_SECRET).await.ok();
            // The gateway uses its own vault handle; make sure the test value is gone there too.
            let _ = gw.vault.remove(TEST_SECRET).await;
            ui::ok("key page works end to end (test value deleted)");
        }
        _ => ui::warn("no submission within 10 minutes; check `karta doctor` and the Tailscale step"),
    }

    // 3. Preview.
    let dir = ob.cfg.workspace_dir().join("projects").join("karta-hello");
    // Agents can write here, also a link that leads somewhere else.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("index.html"),
        "<!doctype html><meta name=viewport content='width=device-width'><body style='font:24px system-ui;display:grid;place-items:center;height:90vh'><div>👋 Karta previews work.</div></body>",
    )?;
    let id = gw
        .add_artifact(karta_gateway::Artifact::Path { path: dir.clone(), title: "Karta hello".into() })
        .await;
    let link = format!("{}/a/{id}/", gw.base_url());
    let photo = karta_gateway::screenshot::take(
        karta_gateway::screenshot::Page::File(&dir.join("index.html")),
        &gw.policy.sites,
    )
    .await
    .and_then(|shot| shot.png);
    let had_photo = photo.is_some();
    notifier
        .notify(
            origin,
            Notice {
                text: "👀 Setup test preview".into(),
                buttons: vec![vec![Button::Url { label: "Open preview".into(), url: link }]],
                photo,
            },
        )
        .await?;
    if ui::confirm(
        &format!(
            "Did the preview open on your phone?{}",
            if had_photo {
                " (a screenshot was attached)"
            } else {
                " (no screenshot: Chromium not available)"
            }
        ),
        true,
    )? {
        ui::ok("previews work");
    } else {
        ui::warn("preview link didn't open: check `karta onboard link` and the Tailscale route");
    }
    Ok(())
}
