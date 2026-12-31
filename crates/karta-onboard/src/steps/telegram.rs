//! Step 8: one Telegram bot per team member, set up inside the wizard.
//!
//! The lead's bot is made in @BotFather. It then creates the others: the owner
//! opens a link and confirms the name. Everything else (checking the token,
//! saving it to the vault, profile, commands, pairing) happens here.

use std::time::{Duration, Instant};

use anyhow::Context;
use karta_channels::Owners;
use karta_channels::telegram::make_bot;
use karta_channels::updates::{self, Event};
use karta_core::SecretStore;
use karta_core::config::{AgentDef, load_agents};
use karta_core::secret::parse_handle;
use secrecy::{ExposeSecret, SecretString};
use teloxide::prelude::*;
use teloxide::types::{BotCommand, ChatAction, InlineKeyboardButton, InlineKeyboardMarkup, UpdateKind};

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
    let mut owner = None;
    // Until the lead works, it alone counts.
    let secret_of = |a: &AgentDef| {
        let own = a.file.telegram_bot.as_deref().and_then(parse_handle);
        own.map(String::from).unwrap_or_else(|| format!("telegram/{}", a.file.name))
    };
    if ob.guided && (!have.contains(&secret_of(&agents[0])) || crate::status::owner(ob).await.is_none()) {
        agents.truncate(1);
    }
    for a in &agents {
        let secret = secret_of(a);
        let keep = have.contains(&secret)
            && (ob.guided
                || !ui::confirm(&format!("{} already has a bot. Replace its token?", a.file.name), false)?);
        let mut token = None;
        if keep {
            let saved = vault.resolve(&secret, "telegram").await?;
            match make_bot(saved.expose_secret(), &ob.cfg.telegram).get_me().await {
                Ok(_) => token = Some(saved),
                Err(teloxide::RequestError::Api(e)) => {
                    ui::warn(&format!("Telegram rejects the saved token of {}: {e}", a.file.name));
                }
                Err(e) => return Err(e).context("Telegram doesn't answer"),
            }
        }
        let token = if let Some(token) = token {
            token
        } else {
            match create_bot(ob, a, &vault, &secret, bots.first().zip(owner)).await? {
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
        if a.file.telegram_bot.as_deref().and_then(parse_handle).is_none() {
            // Karta looks for the bot under the name in this file.
            let mut a = a.clone();
            a.file.telegram_bot = Some(karta_core::secret::handle(&secret));
            a.save()?;
        }
        bots.push((a.clone(), bot, username));
        // Now, because only the owner may create the others.
        if owner.is_none() {
            owner = Some(pair(ob, &bots[0]).await?);
        }
    }

    greet(&bots, owner.expect("there is a bot")).await;
    Ok(())
}

type Lead<'a> = (&'a (AgentDef, Bot, String), u64);

/// `None` if the owner skips it, which only the first bot doesn't allow. The
/// others get the `lead` and the owner's id.
async fn create_bot(
    ob: &Onboard,
    a: &AgentDef,
    vault: &karta_vault::FileVault,
    secret: &str,
    lead: Option<Lead<'_>>,
) -> anyhow::Result<Option<SecretString>> {
    let first = lead.is_none();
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
    if let Some(((_, bot, manager), _)) = lead
        && let Err(e) = updates::allow_creating_bots(bot).await
    {
        ui::info(&format!("{manager} can't create bots ({e:#}), so @BotFather has to."));
    } else if let Some(((_, bot, manager), owner)) = lead {
        let ways = ["Open a link and confirm the name", "Paste a token from @BotFather", "Skip it for now"];
        loop {
            match ui::select(
                &format!("How do you want to create {display}'s bot?"),
                &ways.map(String::from),
                0,
            )? {
                0 => {}
                1 => break,
                _ => return Ok(None),
            }
            println!("\n  Open this in Telegram and confirm. You can change the name.");
            ui::qr(&updates::creation_link(manager, &username, &display));
            let Some(id) = wait_for_bot(bot, owner).await else {
                ui::warn("no new bot yet");
                continue;
            };
            let token = SecretString::from(updates::token_of(bot, id).await?);
            vault.put(secret, token.clone(), vec!["telegram".into()]).await?;
            crate::bots::record(&state)?;
            return Ok(Some(token));
        }
    }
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

/// The id of the next bot the owner creates.
async fn wait_for_bot(lead: &Bot, owner: u64) -> Option<u64> {
    let mut offset = 0;
    let deadline = Instant::now() + Duration::from_secs(3 * 60);
    while Instant::now() < deadline {
        for e in events(lead, &mut offset).await {
            if let Event::NewBot(b) = e
                && b.creator == owner
            {
                // Mark it as read, or the next wait would find it again.
                let _ = updates::fetch(lead, &mut offset, 0).await;
                return Some(b.id);
            }
        }
    }
    None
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

pub fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

async fn events(bot: &Bot, offset: &mut i64) -> Vec<Event> {
    match updates::fetch(bot, offset, 20).await {
        Ok(events) => events,
        Err(e) => {
            ui::warn(&format!("{e:#}"));
            tokio::time::sleep(Duration::from_secs(3)).await;
            vec![]
        }
    }
}

/// Read updates from one bot, starting after `offset`.
pub(super) async fn poll(bot: &Bot, offset: &mut i64) -> Vec<teloxide::types::Update> {
    let update = |e| match e {
        Event::Update(u) => Some(*u),
        Event::NewBot(_) => None,
    };
    events(bot, offset).await.into_iter().filter_map(update).collect()
}

/// The owner's Telegram id.
async fn pair(ob: &Onboard, lead: &(AgentDef, Bot, String)) -> anyhow::Result<u64> {
    let owners = Owners::load(ob.paths.state_dir(), &ob.cfg.telegram.owners);
    let (lead_def, lead_bot, lead_user) = lead;

    let mut owner = owners.all().await.first().copied();
    if owner.is_none() {
        let code = Owners::new_pairing_code(&ob.paths.state_dir(), false)?;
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
        // Mark it as read, or Karta would answer the code again when it starts.
        let _ = updates::fetch(lead_bot, &mut offset, 0).await;
        if owner.is_none() {
            anyhow::bail!("pairing timed out; run `karta onboard telegram` again");
        }
    }
    let owner = owner.expect("set above");
    ui::ok(&format!("owner Telegram id: {owner}"));
    Ok(owner)
}

/// Everyone says hello. The lead comes first in `bots`.
async fn greet(bots: &[(AgentDef, Bot, String)], owner: u64) {
    // A bot can only message you after you press Start on it. The lead's may be
    // a new one, with an owner who paired with the one before.
    let chat = ChatId(owner as i64);
    let lead_can = bots[0].1.send_chat_action(chat, ChatAction::Typing).await.is_ok();
    let others = &bots[usize::from(lead_can)..];
    if !others.is_empty() {
        println!("\n  Now press Start on each of these so they can message you directly:");
        for (a, bot, user) in others {
            println!("  {}:", capitalize(&a.file.name));
            ui::qr(&format!("https://t.me/{user}?start=hi"));
            let mut offset = 0;
            let deadline = Instant::now() + Duration::from_secs(5 * 60);
            // Already started in an earlier run: this only succeeds then.
            let mut started = bot.send_chat_action(chat, ChatAction::Typing).await.is_ok();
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
}

/// A button press must reach us.
pub(super) async fn try_button(lead_bot: &Bot, owner: u64) -> anyhow::Result<()> {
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
