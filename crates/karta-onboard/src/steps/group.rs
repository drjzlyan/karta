//! Step 9 (optional): one Telegram group with every bot in it.
//!
//! Bots can't create groups, so the owner does that part and Karta watches for
//! the result. The lead has to be an admin: Telegram shows ordinary group
//! messages only to bots that are (see `karta_channels::telegram` for who answers).

use std::time::{Duration, Instant};

use anyhow::Context;
use karta_channels::Owners;
use karta_channels::telegram::make_bot;
use karta_core::SecretStore;
use karta_core::config::load_agents;
use karta_core::secret::parse_handle;
use secrecy::ExposeSecret;
use teloxide::RequestError;
use teloxide::prelude::*;
use teloxide::types::{ChatMember, UpdateKind};

use super::telegram::{capitalize, poll};
use super::with_service_paused;
use crate::{Onboard, ui};

const PATIENCE: Duration = Duration::from_secs(10 * 60);

struct Member {
    name: String,
    lead: bool,
    bot: Bot,
    id: UserId,
    username: String,
}

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    if load_agents(&ob.cfg.agents_dir())?.len() < 2 {
        ui::info("Only useful with more than one agent.");
        return Ok(());
    }
    ui::info("In a group, you talk to the lead, or to any other agent by mentioning its bot.");
    if !ob.guided && !ui::confirm("Set up a Telegram group with all your agents?", false)? {
        ui::info("Skipped. `karta onboard group` does it later.");
        return Ok(());
    }
    with_service_paused(ob, setup).await
}

async fn setup(ob: &mut Onboard) -> anyhow::Result<()> {
    let owner = Owners::load(ob.paths.state_dir(), &ob.cfg.telegram.owners).all().await.first().copied();
    let owner = UserId(owner.context("pair with your lead bot first (`karta onboard telegram`)")?);
    let vault = ob.vault()?;
    let mut team = Vec::new();
    for a in load_agents(&ob.cfg.agents_dir())? {
        let handle = a.file.telegram_bot.as_deref().and_then(parse_handle);
        let token = match handle {
            Some(h) => vault.resolve(h, "telegram").await.ok(),
            None => None,
        };
        let Some(token) = token else {
            ui::warn(&format!("{} has no bot yet (`karta onboard telegram`)", a.file.name));
            continue;
        };
        let bot = make_bot(token.expose_secret(), &ob.cfg.telegram);
        let me = bot.get_me().await.with_context(|| format!("the bot of {}", a.file.name))?;
        let username = me.username().to_string();
        team.push(Member { name: a.file.name, lead: a.file.lead, bot, id: me.id, username });
    }
    let at = team.iter().position(|m| m.lead).context("the lead has no bot")?;
    let lead = team.remove(at);

    let mut chat = match ob.cfg.telegram.group.map(ChatId) {
        Some(c) if member(&lead, &mut c.clone(), lead.id).await.is_some_and(|m| m.is_administrator()) => {
            ui::ok("your group from last time is still there");
            c
        }
        _ => add_lead(&lead, owner).await?,
    };
    add_others(&lead, &mut chat, &team).await;
    ob.cfg.telegram.group = Some(chat.0);
    ob.save()?;

    let mut hello = format!("Hi! I'm {}. Write here and I'll take care of it.", capitalize(&lead.name));
    if let Some(m) = team.first() {
        hello.push_str(&format!(" To reach someone else, mention them, like @{}.", m.username));
    }
    lead.bot.send_message(chat, hello).await?;
    ui::ok("the group is ready");
    ui::info("Your agents only take orders from you, but everyone in the group can read their answers.");
    Ok(())
}

async fn add_lead(lead: &Member, owner: UserId) -> anyhow::Result<ChatId> {
    let name = capitalize(&lead.name);
    println!("\n   1. In Telegram, create a new group (only you in it is fine).");
    println!("   2. Open this link, choose the group, and confirm {name} as an admin.");
    println!("      As an admin it can read messages that don't mention it. It gets no other rights.");
    ui::qr(&format!("https://t.me/{}?startgroup&admin=manage_chat", lead.username));
    let mut offset = 0;
    let deadline = Instant::now() + PATIENCE;
    let mut told = false;
    while Instant::now() < deadline {
        for u in poll(&lead.bot, &mut offset).await {
            let UpdateKind::MyChatMember(c) = u.kind else { continue };
            // Anyone can add a bot to a group of theirs.
            if c.from.id != owner || !(c.chat.is_group() || c.chat.is_supergroup()) {
                continue;
            }
            if c.new_chat_member.is_administrator() {
                ui::ok(&format!("{name} is in “{}”", c.chat.title().unwrap_or("your group")));
                return Ok(c.chat.id);
            }
            if c.new_chat_member.is_present() && !told {
                told = true;
                ui::warn(&format!(
                    "{name} is in the group, but not as an admin yet. Open the link again, or"
                ));
                ui::info(&format!("open the group's info → Edit → Administrators → add @{}", lead.username));
            }
        }
    }
    anyhow::bail!("no group yet; run `karta onboard group` again when you have time")
}

/// Wait until the others are in the group. Not fatal: they can be added later.
async fn add_others(lead: &Member, chat: &mut ChatId, others: &[Member]) {
    let mut missing: Vec<&Member> = Vec::new();
    for m in others {
        if !member(lead, chat, m.id).await.is_some_and(|c| c.is_present()) {
            missing.push(m);
        }
    }
    if missing.is_empty() {
        return;
    }
    println!("\n   3. Add the others: open the group's info → Add members, and search for each:");
    for m in &missing {
        println!("      @{}  ({})", m.username, capitalize(&m.name));
    }
    let deadline = Instant::now() + PATIENCE;
    while !missing.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_secs(2)).await;
        let mut still = Vec::new();
        for m in missing {
            if member(lead, chat, m.id).await.is_some_and(|c| c.is_present()) {
                ui::ok(&format!("{} joined", m.name));
            } else {
                still.push(m);
            }
        }
        missing = still;
    }
    for m in missing {
        ui::warn(&format!("@{} is not in the group; you can still add it any time", m.username));
    }
}

/// What `user` is in the group. Telegram gives a group a new id when it becomes
/// a supergroup, which making someone an admin can cause; `chat` follows that.
async fn member(lead: &Member, chat: &mut ChatId, user: UserId) -> Option<ChatMember> {
    for _ in 0..2 {
        match lead.bot.get_chat_member(*chat, user).await {
            Ok(m) => return Some(m),
            Err(RequestError::MigrateToChatId(new)) => *chat = new,
            Err(_) => return None,
        }
    }
    None
}
