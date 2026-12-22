//! Telegram: one long-polling dispatcher per member bot, all in one process.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use karta_core::Agent;
use karta_core::guard::{Action, ApprovalBroker, Approver};
use teloxide::prelude::*;
use teloxide::types::{ChatAction, InlineKeyboardButton, InlineKeyboardMarkup};
use tracing::{error, info, warn};

use crate::Owners;

type HandlerResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const TG_LIMIT: usize = 4000;

/// Shared state for one member bot.
#[derive(Clone)]
pub struct BotCtx {
    pub agent: Arc<Agent>,
    pub owners: Arc<Owners>,
    pub broker: ApprovalBroker,
}

/// Sends approval requests to every owner through a member's bot.
pub struct TelegramApprover {
    pub bot: Bot,
    pub owners: Arc<Owners>,
}

#[async_trait]
impl Approver for TelegramApprover {
    async fn request(&self, id: &str, action: &Action) -> anyhow::Result<()> {
        let owners = self.owners.all().await;
        if owners.is_empty() {
            anyhow::bail!("no paired owner to ask (run `karta pair`)");
        }
        let text = format!(
            "🔐 {} wants to run {}:\n\n{}\n\nAllow?",
            action.agent, action.tool, action.summary
        );
        let kb = InlineKeyboardMarkup::new(vec![vec![
            InlineKeyboardButton::callback("✅ Approve", format!("ap:{id}:1")),
            InlineKeyboardButton::callback("❌ Deny", format!("ap:{id}:0")),
        ]]);
        let mut sent = false;
        for o in owners {
            match self
                .bot
                .send_message(ChatId(o as i64), &text)
                .reply_markup(kb.clone())
                .await
            {
                Ok(_) => sent = true,
                Err(e) => warn!("approval message to {o} failed: {e}"),
            }
        }
        if !sent {
            anyhow::bail!("could not reach any owner on Telegram");
        }
        Ok(())
    }
}

/// Run one member bot until the process stops.
/// Why a bot stopped.
#[derive(Debug, PartialEq, Eq)]
pub enum BotExit {
    /// Telegram rejected the token: this bot stays off, the others keep running.
    InvalidToken,
    /// The dispatcher returned (shutdown, or an unexpected stop).
    Stopped,
}

/// Run one member bot until the process stops. Network failures at start-up
/// (e.g. boot before the network is up) are retried with backoff.
pub async fn run_bot(bot: Bot, ctx: BotCtx) -> BotExit {
    let mut delay = Duration::from_secs(2);
    loop {
        match bot.get_me().await {
            Ok(me) => {
                info!(agent = %ctx.agent.spec.name, bot = %me.username(), "telegram bot online");
                break;
            }
            Err(teloxide::RequestError::Api(teloxide::ApiError::InvalidToken)) => {
                error!(agent = %ctx.agent.spec.name, "telegram rejected this bot token; fix it with `karta secret add`");
                return BotExit::InvalidToken;
            }
            Err(e) => {
                warn!(agent = %ctx.agent.spec.name, "telegram not reachable ({e}); retrying in {}s", delay.as_secs());
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(60));
            }
        }
    }
    let handler = dptree::entry()
        .branch(Update::filter_message().endpoint(on_message))
        .branch(Update::filter_callback_query().endpoint(on_callback));
    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![ctx])
        .build()
        .dispatch()
        .await;
    BotExit::Stopped
}

async fn on_message(bot: Bot, msg: Message, ctx: BotCtx) -> HandlerResult {
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let uid = user.id.0;
    let text = msg.text().unwrap_or_default().trim().to_string();

    if !ctx.owners.is_owner(uid).await {
        if let Some(code) = text.strip_prefix("/start ")
            && ctx.owners.try_pair(uid, code).await.unwrap_or(false)
        {
            info!(user = uid, "paired new owner");
            bot.send_message(
                msg.chat.id,
                format!("Paired ✅ I'm {}. Send me a task.", ctx.agent.spec.name),
            )
            .await?;
            return Ok(());
        }
        warn!(user = uid, "ignoring message from non-owner");
        return Ok(());
    }

    if text.is_empty() {
        bot.send_message(msg.chat.id, "I can only read text for now.")
            .await?;
        return Ok(());
    }

    let conv = format!("tg:{}", msg.chat.id.0);
    match text.split_whitespace().next().unwrap_or("") {
        "/start" => {
            bot.send_message(
                msg.chat.id,
                format!(
                    "Hi, I'm {} ({}). Send me a task.",
                    ctx.agent.spec.name, ctx.agent.spec.role
                ),
            )
            .await?;
            return Ok(());
        }
        "/reset" => {
            ctx.agent.reset(&conv).await;
            bot.send_message(msg.chat.id, "Conversation cleared.")
                .await?;
            return Ok(());
        }
        "/status" => {
            let s = &ctx.agent.spec;
            bot.send_message(
                msg.chat.id,
                format!(
                    "{} — {}\nmodel: {}\ntools: {}",
                    s.name,
                    s.role,
                    s.model,
                    ctx.agent.tool_names().join(", ")
                ),
            )
            .await?;
            return Ok(());
        }
        _ => {}
    }

    // Run the turn in the background so this bot keeps handling updates
    // (e.g. approval button presses needed by this very turn).
    let chat = msg.chat.id;
    tokio::spawn(async move {
        let typing = {
            let bot = bot.clone();
            tokio::spawn(async move {
                loop {
                    let _ = bot.send_chat_action(chat, ChatAction::Typing).await;
                    tokio::time::sleep(Duration::from_secs(4)).await;
                }
            })
        };
        let reply = match ctx.agent.handle(&conv, &text).await {
            Ok(r) if r.trim().is_empty() => "(done)".to_string(),
            Ok(r) => r,
            Err(e) => {
                let e = ctx.agent.redact(&format!("{e:#}")).await;
                error!(agent = %ctx.agent.spec.name, "turn failed: {e}");
                format!("⚠️ Something went wrong: {e}")
            }
        };
        typing.abort();
        for part in split_message(&reply, TG_LIMIT) {
            if let Err(e) = bot.send_message(chat, part).await {
                error!("sending reply failed: {e}");
            }
        }
    });
    Ok(())
}

async fn on_callback(bot: Bot, q: CallbackQuery, ctx: BotCtx) -> HandlerResult {
    let uid = q.from.id.0;
    let data = q.data.clone().unwrap_or_default();
    if !ctx.owners.is_owner(uid).await {
        bot.answer_callback_query(q.id.clone())
            .text("Not allowed")
            .await?;
        return Ok(());
    }
    if let Some(rest) = data.strip_prefix("ap:") {
        let mut it = rest.rsplitn(2, ':');
        let (ans, id) = (it.next().unwrap_or("0"), it.next().unwrap_or(""));
        let approved = ans == "1";
        let ok = ctx.broker.resolve(id, approved).await;
        let note = match (ok, approved) {
            (false, _) => "This request already expired or was answered.",
            (true, true) => "Approved ✅",
            (true, false) => "Denied ❌",
        };
        bot.answer_callback_query(q.id.clone()).text(note).await?;
        if let Some(m) = &q.message {
            let _ = bot.edit_message_reply_markup(m.chat().id, m.id()).await;
            let _ = bot.send_message(m.chat().id, note).await;
        }
    } else {
        bot.answer_callback_query(q.id.clone()).await?;
    }
    Ok(())
}

/// Split on line boundaries where possible so each part fits Telegram's limit.
pub fn split_message(s: &str, limit: usize) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    for line in s.split_inclusive('\n') {
        if cur.len() + line.len() > limit && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        }
        if line.len() > limit {
            let mut rest = line;
            while rest.len() > limit {
                let mut cut = limit;
                while !rest.is_char_boundary(cut) {
                    cut -= 1;
                }
                parts.push(rest[..cut].to_string());
                rest = &rest[cut..];
            }
            cur.push_str(rest);
        } else {
            cur.push_str(line);
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_long_messages() {
        let s = "a".repeat(10) + "\n" + &"b".repeat(25);
        let parts = split_message(&s, 12);
        assert!(parts.iter().all(|p| p.len() <= 12), "{parts:?}");
        assert_eq!(parts.concat(), s);
        assert_eq!(split_message("hi", 10), vec!["hi"]);
    }
}
