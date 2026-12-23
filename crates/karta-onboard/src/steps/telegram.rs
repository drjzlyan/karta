//! Step 8: one Telegram bot per team member, set up inside the wizard.
//!
//! The Bot API can't create bots, so each one is made in @BotFather (about
//! 20 seconds each). Everything else (checking the token, saving it to the
//! vault, profile, commands, pairing, a test button) happens here.

use std::time::{Duration, Instant};

use karta_channels::Owners;
use karta_channels::telegram::make_bot;
use karta_core::SecretStore;
use karta_core::config::{AgentDef, load_agents};
use secrecy::{ExposeSecret, SecretString};
use teloxide::prelude::*;
use teloxide::types::{
    AllowedUpdate, BotCommand, ChatAction, InlineKeyboardButton, InlineKeyboardMarkup, UpdateKind,
};

use super::with_service_paused;
use crate::team::suggest_username;
use crate::{Onboard, ui};

fn commands(lead: bool) -> Vec<BotCommand> {
    let mut c = vec![
        BotCommand::new("start", "Say hi / pair"),
        BotCommand::new("status", "Who I am, model, tools"),
        BotCommand::new("task", "Give me a task"),
        BotCommand::new("stop", "Stop what I'm doing"),
        BotCommand::new("reset", "Clear our conversation"),
        BotCommand::new("model", "Show or change my model"),
        BotCommand::new("previews", "Running previews"),
        BotCommand::new("secrets", "Names of saved keys"),
        BotCommand::new("console", "Change agents, skills, memory, settings"),
    ];
    if lead {
        c.push(BotCommand::new("team", "Show or change the team"));
        c.push(BotCommand::new("agent", "Add an agent"));
        c.push(BotCommand::new("setup", "Link a device, check the setup"));
    }
    c
}

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    with_service_paused(ob, setup).await
}

async fn setup(ob: &mut Onboard) -> anyhow::Result<()> {
    let mut agents = load_agents(&ob.cfg.agents_dir())?;
    // The others can work through the lead's bot, so that one comes first.
    agents.sort_by_key(|a| !a.file.lead);
    if agents.is_empty() {
        anyhow::bail!("no agents yet; run `karta onboard team` first");
    }
    let vault = ob.vault()?;
    let have: Vec<String> = vault.list().await?.into_iter().map(|m| m.name).collect();

    let mut bots: Vec<(AgentDef, Bot, String)> = Vec::new();
    for a in &agents {
        let secret = format!("telegram/{}", a.file.name);
        let token = if have.contains(&secret)
            && !ui::confirm(&format!("{} already has a bot. Replace its token?", a.file.name), false)?
        {
            vault.resolve(&secret, "telegram").await?
        } else {
            match create_bot(ob, a, &vault, &secret, bots.is_empty()).await? {
                Some(token) => token,
                None => {
                    ui::info(&format!(
                        "{} works through {} for now. `karta onboard telegram` adds its bot later.",
                        a.file.name, bots[0].0.file.name
                    ));
                    continue;
                }
            }
        };
        let bot = make_bot(token.expose_secret(), &ob.cfg.telegram);
        let me = bot.get_me().await?;
        let username = me.username().to_string();
        configure(&bot, a).await;
        ui::ok(&format!("{} → @{username}", a.file.name));
        bots.push((a.clone(), bot, username));
    }

    pair(ob, &bots).await
}

/// `None` if the owner skips it, which only the first bot doesn't allow.
async fn create_bot(
    ob: &Onboard,
    a: &AgentDef,
    vault: &karta_vault::FileVault,
    secret: &str,
    first: bool,
) -> anyhow::Result<Option<SecretString>> {
    let state = ob.paths.state_dir();
    if !first && crate::bots::left(&state) == 0 {
        let n = crate::bots::PER_DAY;
        ui::warn(&format!(
            "You created {n} bots in the last day. Telegram often asks for a day's wait after that."
        ));
        if !ui::confirm(&format!("Try to create the one for {} anyway?", a.file.name), false)? {
            return Ok(None);
        }
    }
    let username = suggest_username(&a.file.name);
    let display = capitalize(&a.file.name);
    println!("\n  Create a bot for {} ({}):", display, a.file.role);
    println!("   1. Open @BotFather (scan or tap):");
    ui::qr("https://t.me/BotFather");
    println!("   2. Send /newbot");
    println!("   3. Name:     {display}");
    println!("   4. Username: {username}   (any free name ending in 'bot' works)");
    println!("   5. Copy the token BotFather sends back.");
    if !first {
        println!("  If BotFather asks you to wait, press Enter to skip this one for now.");
    }
    loop {
        let token = if first {
            ui::secret(&format!("Token for {display} (hidden)"))?
        } else {
            match ui::secret_or_skip(&format!("Token for {display} (hidden, Enter to skip)"))? {
                Some(t) => t,
                None => return Ok(None),
            }
        };
        let token = token.trim().to_string();
        match make_bot(&token, &ob.cfg.telegram).get_me().await {
            Ok(me) => {
                vault.put(secret, SecretString::from(token.clone()), vec!["telegram".into()]).await?;
                ui::ok(&format!("token works (@{}) and is saved as secret://{secret}", me.username()));
                crate::bots::record(&state)?;
                return Ok(Some(SecretString::from(token)));
            }
            Err(e) => {
                ui::warn(&format!("Telegram rejected that token: {e}"));
                if !ui::confirm("Try again?", true)? {
                    anyhow::ensure!(!first, "no token for {}", a.file.name);
                    return Ok(None);
                }
            }
        }
    }
}

/// Give a bot its name, description and commands.
pub async fn configure(bot: &Bot, a: &AgentDef) {
    let _ = bot.delete_webhook().await;
    let _ = bot.set_my_name().name(capitalize(&a.file.name)).await;
    let desc = format!(
        "{} — {}. Part of your Karta team. Only my owner can talk to me.",
        capitalize(&a.file.name),
        a.file.role
    );
    let _ = bot.set_my_description().description(desc).await;
    let _ = bot
        .set_my_short_description()
        .short_description(a.file.role.chars().take(120).collect::<String>())
        .await;
    let _ = bot.set_my_commands(commands(a.file.lead)).await;
}

pub(super) fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

/// Read updates from one bot, starting after `offset`.
pub(super) async fn poll(bot: &Bot, offset: &mut i32) -> Vec<teloxide::types::Update> {
    // Always all three: Telegram remembers this list for the next caller.
    let kinds = [AllowedUpdate::Message, AllowedUpdate::CallbackQuery, AllowedUpdate::MyChatMember];
    match bot.get_updates().offset(*offset).timeout(20).allowed_updates(kinds).await {
        Ok(updates) => {
            if let Some(last) = updates.last() {
                *offset = last.id.0 as i32 + 1;
            }
            updates
        }
        Err(e) => {
            ui::warn(&format!("polling Telegram failed: {e}"));
            tokio::time::sleep(Duration::from_secs(3)).await;
            vec![]
        }
    }
}

async fn pair(ob: &mut Onboard, bots: &[(AgentDef, Bot, String)]) -> anyhow::Result<()> {
    let owners = Owners::load(ob.paths.state_dir(), &ob.cfg.telegram.owners);
    let lead_idx = bots.iter().position(|(a, _, _)| a.file.lead).unwrap_or(0);
    let (lead_def, lead_bot, lead_user) = &bots[lead_idx];

    let mut owner = owners.all().await.first().copied();
    if owner.is_none() {
        let code = Owners::new_pairing_code(&ob.paths.state_dir())?;
        println!(
            "\n  Pair with {} (your lead): open this link and press Start:",
            capitalize(&lead_def.file.name)
        );
        ui::qr(&format!("https://t.me/{lead_user}?start={}", code.code));
        let mut offset = 0;
        let deadline = Instant::now() + Duration::from_secs(15 * 60);
        while owner.is_none() && Instant::now() < deadline {
            for u in poll(lead_bot, &mut offset).await {
                if let UpdateKind::Message(m) = u.kind
                    && let (Some(from), Some(text)) = (m.from.as_ref(), m.text())
                    && let Some(c) = text.strip_prefix("/start ")
                    && owners.try_pair(from.id.0, c).await?
                {
                    owner = Some(from.id.0);
                    let _ = lead_bot
                        .send_message(
                            m.chat.id,
                            format!("Paired ✅ I'm {}.", capitalize(&lead_def.file.name)),
                        )
                        .await;
                }
            }
        }
        if owner.is_none() {
            anyhow::bail!("pairing timed out; run `karta onboard telegram` again");
        }
    }
    let owner = owner.expect("set above");
    ui::ok(&format!("owner Telegram id: {owner}"));

    // A bot can only message you after you press Start on it.
    let others: Vec<&(AgentDef, Bot, String)> =
        bots.iter().enumerate().filter(|(i, _)| *i != lead_idx).map(|(_, b)| b).collect();
    if !others.is_empty() {
        println!("\n  Now press Start on each teammate so they can message you directly:");
        for (a, bot, user) in &others {
            println!("  {}:", capitalize(&a.file.name));
            ui::qr(&format!("https://t.me/{user}?start=hi"));
            let mut offset = 0;
            let deadline = Instant::now() + Duration::from_secs(5 * 60);
            // Already started in an earlier run: this only succeeds then.
            let mut started = bot.send_chat_action(ChatId(owner as i64), ChatAction::Typing).await.is_ok();
            while !started && Instant::now() < deadline {
                for u in poll(bot, &mut offset).await {
                    if let UpdateKind::Message(m) = u.kind
                        && m.from.as_ref().is_some_and(|f| f.id.0 == owner)
                    {
                        started = true;
                        let _ = bot
                            .send_message(
                                m.chat.id,
                                format!(
                                    "Hi! I'm {} ({}). Message me tasks any time.",
                                    capitalize(&a.file.name),
                                    a.file.role
                                ),
                            )
                            .await;
                    }
                }
            }
            if started {
                ui::ok(&format!("{} can reach you", a.file.name));
            } else {
                ui::warn(&format!(
                    "{} not started yet; until then it messages you through the lead",
                    a.file.name
                ));
            }
        }
    }

    // Test: a button press must reach us.
    let chat = ChatId(owner as i64);
    let kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        "✅ Tap to confirm",
        "onboard:ok",
    )]]);
    lead_bot
        .send_message(chat, "Karta setup: tap the button so I know buttons work.")
        .reply_markup(kb)
        .await?;
    let mut offset = 0;
    let deadline = Instant::now() + Duration::from_secs(5 * 60);
    let mut tapped = false;
    while !tapped && Instant::now() < deadline {
        for u in poll(lead_bot, &mut offset).await {
            if let UpdateKind::CallbackQuery(q) = u.kind
                && q.data.as_deref() == Some("onboard:ok")
            {
                tapped = true;
                let _ = lead_bot.answer_callback_query(q.id.clone()).text("Buttons work ✅").await;
            }
        }
    }
    if tapped {
        ui::ok("buttons work (approvals and previews will too)");
    } else {
        ui::warn("didn't see the button press; approvals may not work");
    }
    Ok(())
}
