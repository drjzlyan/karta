//! Telegram: one long-polling dispatcher per member bot, all in one process.
//!
//! A bot can only message someone who has pressed Start on it. If a member's
//! own bot can't reach the owner, approvals and notices go through the lead
//! bot instead (the `fallback`), so nothing is lost.
//!
//! In a group, a message is for the bots it mentions, else for the bot it
//! replies to, else for the lead. Every bot decides this for itself; Telegram
//! only shows ordinary group messages to bots that are admins, so the lead is one.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use karta_core::guard::{Action, Answer, ApprovalBroker, Approver};
use karta_core::notify::{Button, Notice, Notifier, Origin};
use karta_core::{Agent, Incoming};
use teloxide::net::Download;
use teloxide::prelude::*;
use teloxide::types::{
    ChatAction, InlineKeyboardButton, InlineKeyboardMarkup, InputFile, LinkPreviewOptions, MessageEntity,
};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{error, info, warn};

use crate::Owners;
use crate::paste::{self, Next, Pastes};
use crate::updates::{Listener, NewBot};

type HandlerResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

const TG_LIMIT: usize = 4000;
const CAPTION_LIMIT: usize = 1000;

/// A bot client for this token, on the configured Bot API server.
pub fn make_bot(token: &str, cfg: &karta_core::config::TelegramConfig) -> Bot {
    let bot = Bot::new(token);
    match cfg.api_url.as_deref().and_then(|u| url::Url::parse(u).ok()) {
        Some(u) => bot.set_api_url(u),
        None => bot,
    }
}

/// Answers slash commands the bot itself doesn't know (`/team`, `/model`, ...).
#[async_trait]
pub trait CommandHandler: Send + Sync {
    /// `None` = not a command; the text goes to the agent.
    async fn command(&self, origin: &Origin, name: &str, args: &str) -> Option<Notice>;
    /// The owner pressed a button this bot doesn't know. Returns what to answer.
    async fn pressed(&self, _data: &str) -> Option<String> {
        None
    }
}

/// Shared state for one member bot.
#[derive(Clone)]
pub struct BotCtx {
    pub agent: Arc<Agent>,
    pub owners: Arc<Owners>,
    pub broker: ApprovalBroker,
    pub commands: Arc<dyn CommandHandler>,
    /// Where files sent to the bot are saved (inside the workspace).
    pub inbox: std::path::PathBuf,
    /// The lead answers group messages that are for nobody in particular.
    pub lead: bool,
    turns: Turns,
    pastes: Pastes,
}

/// Running turns per chat, so `/stop` can cancel them.
type Turns = Arc<std::sync::Mutex<Vec<(ChatId, tokio::task::AbortHandle)>>>;

impl BotCtx {
    pub fn new(
        agent: Arc<Agent>,
        owners: Arc<Owners>,
        broker: ApprovalBroker,
        commands: Arc<dyn CommandHandler>,
        inbox: std::path::PathBuf,
        lead: bool,
    ) -> Self {
        Self {
            agent,
            owners,
            broker,
            commands,
            inbox,
            lead,
            turns: Turns::default(),
            pastes: Pastes::default(),
        }
    }

    fn stop_turns(&self, chat: ChatId) -> usize {
        let mut turns = self.turns.lock().expect("lock");
        // One that was about to start.
        let mut n = usize::from(self.pastes.take(chat).is_some());
        turns.retain(|(c, h)| {
            if *c == chat && !h.is_finished() {
                h.abort();
                n += 1;
            }
            *c != chat && !h.is_finished()
        });
        n
    }
}

fn no_preview() -> LinkPreviewOptions {
    LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    }
}

/// Telegram refuses URL buttons that point at localhost.
fn telegram_accepts_url(url: &str) -> bool {
    match url::Url::parse(url) {
        Ok(u) => {
            matches!(u.scheme(), "http" | "https")
                && !matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "::1") | None)
        }
        Err(_) => false,
    }
}

/// Build the keyboard; URL buttons Telegram would reject are moved into the text.
fn keyboard(rows: &[Vec<Button>], text: &mut String) -> Option<InlineKeyboardMarkup> {
    let mut out: Vec<Vec<InlineKeyboardButton>> = Vec::new();
    for row in rows {
        let mut r = Vec::new();
        for b in row {
            match b {
                Button::Callback { label, data } => {
                    r.push(InlineKeyboardButton::callback(label.clone(), data.clone()))
                }
                Button::Url { label, url } if telegram_accepts_url(url) => {
                    if let Ok(u) = url::Url::parse(url) {
                        r.push(InlineKeyboardButton::url(label.clone(), u));
                    }
                }
                Button::Url { label, url } => text.push_str(&format!("\n{label}: {url}")),
            }
        }
        if !r.is_empty() {
            out.push(r);
        }
    }
    (!out.is_empty()).then(|| InlineKeyboardMarkup::new(out))
}

/// Telegram caps messages at 4096 characters. Never hide a cut from the person
/// approving it.
fn shorten(s: &str, max: usize) -> String {
    let total = s.chars().count();
    if total <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max - 500).collect();
    let tail: String = s.chars().skip(total - 500).collect();
    format!("{head}\n\n⚠️ …[{} characters NOT shown here]…\n\n{tail}", total - max)
}

/// Returns whether a photo arrived.
async fn send_notice(bot: &Bot, chat: ChatId, n: &Notice) -> anyhow::Result<bool> {
    let mut text = n.text.clone();
    let kb = keyboard(&n.buttons, &mut text);
    if let Some(photo) = &n.photo {
        let mut caption = text.clone();
        if caption.len() > CAPTION_LIMIT {
            let mut cut = CAPTION_LIMIT;
            while !caption.is_char_boundary(cut) {
                cut -= 1;
            }
            caption.truncate(cut);
        }
        let names = file_names(&caption);
        let mut req = bot
            .send_photo(chat, InputFile::memory(photo.clone()).file_name("preview.png"))
            .caption(caption)
            .caption_entities(names);
        if let Some(kb) = kb.clone() {
            req = req.reply_markup(kb);
        }
        if req.await.is_ok() {
            return Ok(true);
        }
        // Photo failed (size, format): fall through to a plain message.
    }
    let text = shorten(&text, TG_LIMIT);
    let names = file_names(&text);
    let mut req = bot.send_message(chat, text).entities(names).link_preview_options(no_preview());
    if let Some(kb) = kb {
        req = req.reply_markup(kb);
    }
    req.await?;
    Ok(false)
}

/// Posts tool notices into the origin chat via the member's bot, falling back
/// to the lead bot if the member's bot can't reach that chat.
pub struct TelegramNotifier {
    /// The agent's own bot. An agent without one speaks through `fallback`.
    pub bot: Option<Bot>,
    pub fallback: Option<Bot>,
}

impl TelegramNotifier {
    /// Deliver a text of any length (used for turns nobody is waiting on).
    pub async fn deliver(&self, origin: &Origin, text: &str) -> anyhow::Result<()> {
        for part in split_message(text, TG_LIMIT - 40) {
            self.notify(origin, Notice { text: part, ..Default::default() }).await?;
        }
        Ok(())
    }
}

#[async_trait]
impl Notifier for TelegramNotifier {
    async fn notify(&self, origin: &Origin, n: Notice) -> anyhow::Result<()> {
        self.show(origin, n).await.map(drop)
    }

    async fn show(&self, origin: &Origin, n: Notice) -> anyhow::Result<bool> {
        let chat = ChatId(origin.chat.parse::<i64>()?);
        let e = match &self.bot {
            Some(bot) => match send_notice(bot, chat, &n).await {
                Ok(photo) => return Ok(photo),
                Err(e) => e,
            },
            None => anyhow::anyhow!("{} has no bot", origin.agent),
        };
        let Some(lead) = &self.fallback else { return Err(e) };
        if self.bot.is_some() {
            warn!("member bot couldn't reach chat ({e}); using lead bot");
        }
        let mut n = n;
        n.text = format!("[{}] {}", origin.agent, n.text);
        send_notice(lead, chat, &n).await
    }
}

/// Sends approval requests to every owner through a member's bot (or the lead's).
pub struct TelegramApprover {
    pub bot: Bot,
    pub fallback: Option<Bot>,
    pub owners: Arc<Owners>,
}

#[async_trait]
impl Approver for TelegramApprover {
    async fn request(&self, id: &str, action: &Action) -> anyhow::Result<()> {
        let owners = self.owners.all().await;
        if owners.is_empty() {
            anyhow::bail!("no paired owner to ask (run `karta pair`)");
        }
        let summary = shorten(&action.summary, 3_000);
        let button = |label: &str, answer: u8| Button::Callback {
            label: label.into(),
            data: approval(id, answer, action.private.is_some()),
        };
        let (text, buttons) = if action.offer_always {
            let buttons = vec![button("Allow once", 1), button("Always allow", 2), button("❌ No", 0)];
            (format!("🌐 {} wants to {summary}", titled(&action.agent)), buttons)
        } else {
            let buttons = vec![button("✅ Approve", 1), button("❌ Deny", 0)];
            (
                format!("🔐 {} wants to run {}:\n\n{summary}\n\nAllow?", titled(&action.agent), action.tool),
                buttons,
            )
        };
        let notice = Notice { text, buttons: vec![buttons], photo: None };
        let mut sent = false;
        for o in ask_whom(owners.into_iter().collect(), action.private.as_ref().map(|p| p.chat.as_str())) {
            let chat = ChatId(o as i64);
            let ok = match send_notice(&self.bot, chat, &notice).await {
                Ok(_) => true,
                Err(e) => match &self.fallback {
                    Some(lead) => {
                        warn!("approval via member bot failed ({e}); using lead bot");
                        send_notice(lead, chat, &notice).await.is_ok()
                    }
                    None => false,
                },
            };
            sent |= ok;
        }
        if !sent {
            anyhow::bail!("could not reach any owner on Telegram");
        }
        Ok(())
    }
}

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
pub async fn run_bot(bot: Bot, ctx: BotCtx, new_bots: UnboundedSender<NewBot>) -> BotExit {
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
    let updates = Listener::new(bot.clone(), new_bots);
    Dispatcher::builder(bot, handler)
        .dependencies(dptree::deps![ctx])
        .build()
        .dispatch_with_listener(updates, LoggingErrorHandler::new())
        .await;
    BotExit::Stopped
}

fn origin_for(ctx: &BotCtx, chat: ChatId) -> Origin {
    Origin::new("telegram", ctx.agent.spec.name.clone(), chat.0.to_string())
}

/// Is a group message for the bot called `me`? `names` are the @names in it,
/// `reply_to` is the bot whose message it answers.
fn is_for_me(me: &str, lead: bool, names: &[String], reply_to: Option<&str>) -> bool {
    // Every bot's username ends in "bot"; mentions of people don't count.
    let is_bot = |n: &str| n.eq_ignore_ascii_case(me) || n.to_ascii_lowercase().ends_with("bot");
    let bots: Vec<&String> = names.iter().filter(|n| is_bot(n)).collect();
    if !bots.is_empty() {
        return bots.iter().any(|n| n.eq_ignore_ascii_case(me));
    }
    reply_to.map_or(lead, |r| r.eq_ignore_ascii_case(me))
}

/// The `@names` in a message or caption, including those in `/command@name`.
fn mentioned(msg: &Message) -> Vec<String> {
    use teloxide::types::MessageEntityKind::{BotCommand, Mention};
    let found = msg.parse_entities().or_else(|| msg.parse_caption_entities()).unwrap_or_default();
    found
        .iter()
        .filter(|e| matches!(e.kind(), Mention | BotCommand))
        .filter_map(|e| e.text().split_once('@').map(|(_, name)| name.to_string()))
        .collect()
}

/// "@me, do this" → "do this"
fn without_my_name(text: &str, me: &str) -> String {
    let rest = text.strip_prefix('@').and_then(|t| {
        let (name, rest) = t.split_at_checked(me.len())?;
        let ends = !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
        (name.eq_ignore_ascii_case(me) && ends).then_some(rest)
    });
    match rest.map(|r| r.trim_start_matches([',', ':', ' ', '\n'])) {
        Some(r) if !r.is_empty() => r.to_string(),
        _ => text.to_string(),
    }
}

async fn on_message(bot: Bot, msg: Message, ctx: BotCtx, me: teloxide::types::Me) -> HandlerResult {
    let Some(user) = msg.from.as_ref() else {
        return Ok(());
    };
    let uid = user.id.0;
    let mut text = msg.text().unwrap_or_default().trim().to_string();
    let in_group = msg.chat.is_group() || msg.chat.is_supergroup();
    if in_group {
        let reply_to = msg
            .reply_to_message()
            .and_then(|m| m.from.as_ref())
            .filter(|u| u.is_bot)
            .and_then(|u| u.username.as_deref());
        if !is_for_me(me.username(), ctx.lead, &mentioned(&msg), reply_to) {
            return Ok(());
        }
        text = without_my_name(&text, me.username());
    }

    // `/start <code>` pairs; it also works for an owner pressing Start on
    // another member's bot through a deep link (`t.me/<bot>?start=<code>`).
    if !in_group && let Some(code) = text.strip_prefix("/start ") {
        // First, as an earlier version let in a second owner, and one of them
        // may stay as the only one.
        if ctx.owners.try_pair(uid, code).await.unwrap_or(false) {
            info!(user = uid, "paired new owner");
            bot.send_message(
                msg.chat.id,
                format!("Paired ✅ I'm {}. Send me a task.", titled(&ctx.agent.spec.name)),
            )
            .await?;
            return Ok(());
        }
        if ctx.owners.is_owner(uid).await {
            bot.send_message(
                msg.chat.id,
                format!("Hi again, I'm {}. Send me a task.", titled(&ctx.agent.spec.name)),
            )
            .await?;
            return Ok(());
        }
    }
    if !ctx.owners.is_owner(uid).await {
        warn!(user = uid, "ignoring message from non-owner");
        return Ok(());
    }
    // The owner sent it, but someone else wrote it.
    let outside = if msg.forward_origin().is_some() {
        Some("a forwarded message".to_string())
    } else {
        msg.via_bot.as_ref().map(|_| "another bot's message".to_string())
    };
    let whose = |text: &str| match &outside {
        Some(from) => format!(
            "[Your owner forwarded this. Someone else wrote it.]\n{}",
            karta_core::outside::mark(from, text)
        ),
        None => text.to_string(),
    };
    if !text.is_empty() {
        text = whose(&text);
    }
    let mut has_file = false;
    match save_attachment(&bot, &msg, &ctx.inbox).await {
        Ok(None) => {}
        Ok(Some(name)) => {
            has_file = true;
            let caption = msg.caption().map_or("(no caption)".into(), whose);
            text = format!("[The owner sent a file, saved in the workspace as inbox/{name}]\n{caption}");
        }
        Err(e) => {
            bot.send_message(msg.chat.id, format!("I couldn't save that file: {e}")).await?;
            return Ok(());
        }
    }
    if text.is_empty() {
        // In a group this is mostly "X joined" and stickers.
        if in_group {
            return Ok(());
        }
        bot.send_message(msg.chat.id, "I can read text, photos and documents.").await?;
        return Ok(());
    }

    let origin = origin_for(&ctx, msg.chat.id);
    let typed = msg.text().or(msg.caption());
    if let Some(typed) = typed {
        ctx.agent.owner_typed(&origin, typed);
    }
    let typed = typed.filter(|_| outside.is_none()).map(String::from);
    if let Some(rest) = text.strip_prefix('/') {
        let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        // In groups Telegram sends `/status@my_bot`.
        let name = name.split('@').next().unwrap_or(name);
        let reply = match name {
            "start" => Some(Notice {
                text: format!(
                    "Hi, I'm {} ({}). Send me a task.",
                    titled(&ctx.agent.spec.name),
                    ctx.agent.spec.role
                ),
                ..Default::default()
            }),
            "stop" => {
                let n = ctx.stop_turns(msg.chat.id);
                let text = if n == 0 { "Nothing is running." } else { "Stopped." };
                Some(Notice { text: text.into(), ..Default::default() })
            }
            "reset" => {
                ctx.stop_turns(msg.chat.id);
                ctx.agent.reset(&origin).await;
                Some(Notice { text: "Conversation cleared.".into(), ..Default::default() })
            }
            "task" if !args.trim().is_empty() => {
                let task = args.trim().to_string();
                let typed = typed.map(|_| task.clone());
                spawn_turn(bot, ctx, origin, Incoming { text: task, typed, outside, ..Default::default() });
                return Ok(());
            }
            _ => ctx.commands.command(&origin, name, args.trim()).await,
        };
        if let Some(n) = reply {
            if let Err(e) = send_notice(&bot, msg.chat.id, &n).await {
                error!("command reply failed: {e}");
            }
            return Ok(());
        }
    }
    let chat = msg.chat.id;
    // In a group, only the first piece would say which bot it is for.
    if in_group || has_file || outside.is_some() {
        if let Some(before) = ctx.pastes.take(chat) {
            spawn_typed(bot.clone(), ctx.clone(), origin.clone(), before);
        }
        spawn_turn(bot, ctx, origin, Incoming { text, typed, outside, ..Default::default() });
        return Ok(());
    }
    match ctx.pastes.add(chat, &text) {
        Next::Done(text) => spawn_typed(bot, ctx, origin, text),
        // Not here: this chat's next message is only read after this returns.
        Next::More(number) => drop(tokio::spawn(async move {
            tokio::time::sleep(paste::WAIT).await;
            if let Some(text) = ctx.pastes.end(chat, number) {
                spawn_typed(bot, ctx, origin, text);
            }
        })),
    }
    Ok(())
}

/// The owner typed or pasted all of this.
fn spawn_typed(bot: Bot, ctx: BotCtx, origin: Origin, text: String) {
    // An address may have been cut in two.
    ctx.agent.owner_typed(&origin, &text);
    spawn_turn(bot, ctx, origin, Incoming::typed(text));
}

/// Save a photo or document into the inbox; returns its file name.
async fn save_attachment(
    bot: &Bot,
    msg: &Message,
    inbox: &std::path::Path,
) -> anyhow::Result<Option<String>> {
    let (id, name) = if let Some(d) = msg.document() {
        (d.file.id.clone(), d.file_name.clone().unwrap_or_else(|| "file".into()))
    } else if let Some(p) = msg.photo().and_then(|p| p.last()) {
        (p.file.id.clone(), "photo.jpg".into())
    } else {
        return Ok(None);
    };
    let name = inbox_name(&name);
    tokio::fs::create_dir_all(inbox).await?;
    let file = bot.get_file(id).await?;
    // The inbox is inside the agents' workspace: `create_new` won't follow a
    // symlink someone left there.
    let mut dst = tokio::fs::OpenOptions::new().write(true).create_new(true).open(inbox.join(&name)).await?;
    bot.download_file(&file.path, &mut dst).await?;
    Ok(Some(name))
}

fn inbox_name(original: &str) -> String {
    let clean: String = original
        .chars()
        .map(|c| if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '_' })
        .collect();
    let clean = clean.trim_start_matches('.');
    let tail: String = clean.chars().rev().take(80).collect::<Vec<_>>().into_iter().rev().collect();
    format!("{}-{tail}", &uuid::Uuid::new_v4().simple().to_string()[..6])
}

/// Run a turn in the background so this bot keeps handling updates (e.g. the
/// approval button press that this very turn may be waiting for).
fn spawn_turn(bot: Bot, ctx: BotCtx, origin: Origin, msg: Incoming) {
    let chat = ChatId(origin.chat.parse::<i64>().unwrap_or_default());
    let turns = ctx.turns.clone();
    let task = tokio::spawn(async move {
        let _typing = {
            let bot = bot.clone();
            AbortOnDrop(tokio::spawn(async move {
                loop {
                    let _ = bot.send_chat_action(chat, ChatAction::Typing).await;
                    tokio::time::sleep(Duration::from_secs(4)).await;
                }
            }))
        };
        let reply = match ctx.agent.handle(&origin, msg).await {
            Ok(r) if r.trim().is_empty() => "(done)".to_string(),
            Ok(r) => r,
            Err(e) => {
                let e = ctx.agent.redact(&format!("{e:#}")).await;
                error!(agent = %ctx.agent.spec.name, "turn failed: {e}");
                format!("⚠️ Something went wrong: {e}")
            }
        };
        send_text(&bot, chat, &reply).await;
    });
    let mut turns = turns.lock().expect("lock");
    turns.retain(|(_, h)| !h.is_finished());
    turns.push((chat, task.abort_handle()));
}

/// Stops the "typing…" indicator however the turn ends, `/stop` included.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// An agent's name as a name: `ada` is Ada.
fn titled(name: &str) -> String {
    let mut c = name.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

/// File endings that are also web domain endings.
const LINKED_ENDINGS: &[&str] = &["md", "mov", "pl", "ps", "py", "rs", "sh", "so", "zip"];

/// File names such as `notes.md`, marked as code: Telegram would otherwise link
/// them to a stranger's website. Web addresses with `://` stay links.
fn file_names(text: &str) -> Vec<MessageEntity> {
    // Telegram counts in UTF-16 units.
    let units = |s: &str| s.encode_utf16().count();
    let mut found = Vec::new();
    let mut at = 0;
    for piece in text.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end();
        let from_name = word.trim_start_matches(|c| "([{<\"'“‘".contains(c));
        let name = from_name.trim_end_matches(|c| ".,:;!?)]}>\"'”’".contains(c));
        let linked = name.rsplit_once('.').is_some_and(|(stem, end)| {
            !stem.is_empty() && LINKED_ENDINGS.iter().any(|e| end.eq_ignore_ascii_case(e))
        });
        if linked && !name.contains("://") {
            let before = &word[..word.len() - from_name.len()];
            found.push(MessageEntity::code(at + units(before), units(name)));
        }
        at += units(piece);
    }
    found
}

/// Send a reply of any length.
pub async fn send_text(bot: &Bot, chat: ChatId, text: &str) {
    for part in split_message(text, TG_LIMIT) {
        let names = file_names(&part);
        let req = bot.send_message(chat, part).entities(names).link_preview_options(no_preview());
        if let Err(e) = req.await {
            error!("sending reply failed: {e}");
        }
    }
}

/// A private question goes to the owner in whose chat it came up, if there is
/// one, and any other to all of them.
fn ask_whom(owners: Vec<u64>, private: Option<&str>) -> Vec<u64> {
    let one = private.and_then(|chat| owners.iter().copied().find(|o| o.to_string() == chat));
    one.map_or(owners, |o| vec![o])
}

/// What a button of a question sends back. A private question is deleted once
/// it is answered.
fn approval(id: &str, answer: u8, private: bool) -> String {
    format!("{}:{id}:{answer}", if private { "app" } else { "ap" })
}

/// The id, the answer, and whether the question is private.
fn answered(data: &str) -> Option<(&str, Answer, bool)> {
    let (kind, rest) = data.split_once(':')?;
    let private = match kind {
        "ap" => false,
        "app" => true,
        _ => return None,
    };
    let (id, answer) = rest.rsplit_once(':').unwrap_or(("", rest));
    let answer = match answer {
        "1" => Answer::Once,
        "2" => Answer::Always,
        _ => Answer::No,
    };
    Some((id, answer, private))
}

async fn on_callback(bot: Bot, q: CallbackQuery, ctx: BotCtx) -> HandlerResult {
    let uid = q.from.id.0;
    let data = q.data.clone().unwrap_or_default();
    if !ctx.owners.is_owner(uid).await {
        bot.answer_callback_query(q.id.clone()).text("Not allowed").await?;
        return Ok(());
    }
    let chat = q.message.as_ref().map(|m| m.chat().id);

    if let Some((id, answer, private)) = answered(&data) {
        let ok = ctx.broker.resolve(id, answer).await;
        let note = match (ok, answer) {
            (false, _) => "This request already expired or was answered.",
            (true, Answer::Once) => "Approved ✅",
            (true, Answer::Always) => "Always allowed ✅",
            (true, Answer::No) => "Denied ❌",
        };
        bot.answer_callback_query(q.id.clone()).text(note).await?;
        if let Some(m) = &q.message {
            if !private || bot.delete_message(m.chat().id, m.id()).await.is_err() {
                let _ = bot.edit_message_reply_markup(m.chat().id, m.id()).await;
            }
            let _ = bot.send_message(m.chat().id, note).await;
        }
    } else if let Some(rest) = data.strip_prefix("pv:") {
        // Preview feedback becomes a new user turn, never a blocked tool call.
        let mut it = rest.rsplitn(2, ':');
        let (action, id) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
        bot.answer_callback_query(q.id.clone()).await?;
        let Some(chat) = chat else { return Ok(()) };
        match action {
            "ok" => spawn_turn(
                bot,
                ctx.clone(),
                origin_for(&ctx, chat),
                Incoming::automatic(format!("[Owner pressed \"Looks good\" on preview {id}.]")),
            ),
            "stop" => spawn_turn(
                bot,
                ctx.clone(),
                origin_for(&ctx, chat),
                Incoming::automatic(format!(
                    "[Owner pressed \"Stop\" on preview {id}. Stop it with stop_preview.]"
                )),
            ),
            "chg" => {
                bot.send_message(chat, format!("What should change in {id}? Reply with your notes.")).await?;
            }
            _ => {}
        }
    } else if let Some(note) = ctx.commands.pressed(&data).await {
        bot.answer_callback_query(q.id.clone()).text(&note).await?;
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
    fn a_name_is_greeted_with_a_capital() {
        assert_eq!(titled("ada"), "Ada");
        assert_eq!(titled(""), "");
    }

    #[test]
    fn a_private_question_goes_to_one_owner() {
        assert_eq!(ask_whom(vec![1, 22], None), [1, 22]);
        assert_eq!(ask_whom(vec![1, 22], Some("22")), [22]);
        // A group, or a scheduled task: someone has to be asked.
        assert_eq!(ask_whom(vec![1, 22], Some("-100")), [1, 22]);
    }

    #[test]
    fn buttons_say_whether_the_question_is_private() {
        assert_eq!(answered(&approval("ab12", 1, false)), Some(("ab12", Answer::Once, false)));
        assert_eq!(answered(&approval("ab12", 2, false)), Some(("ab12", Answer::Always, false)));
        assert_eq!(answered(&approval("ab12", 0, true)), Some(("ab12", Answer::No, true)));
        // Telegram allows 64 bytes.
        assert!(approval(&"x".repeat(12), 1, true).len() < 64);
        assert_eq!(answered("pv:ok:1"), None);
        assert_eq!(answered("ap:x"), Some(("", Answer::No, false)));
    }

    #[test]
    fn file_names_are_not_left_for_telegram_to_link() {
        let spans = |t: &str| {
            let units: Vec<u16> = t.encode_utf16().collect();
            file_names(t)
                .iter()
                .map(|e| String::from_utf16_lossy(&units[e.offset..e.offset + e.length]))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            spans("🌀 saved (crumb-and-co/buns.md).\nRun setup.SH, then main.py!"),
            ["crumb-and-co/buns.md", "setup.SH", "main.py"]
        );
        assert!(spans("See https://host.ts.net/p/a.md, example.com, .zip or 5.5 in total.").is_empty());
    }

    #[test]
    fn splits_long_messages() {
        let s = "a".repeat(10) + "\n" + &"b".repeat(25);
        let parts = split_message(&s, 12);
        assert!(parts.iter().all(|p| p.len() <= 12), "{parts:?}");
        assert_eq!(parts.concat(), s);
        assert_eq!(split_message("hi", 10), vec!["hi"]);
    }

    #[test]
    fn group_messages_reach_the_right_bot() {
        let names = |s: &str| s.split_whitespace().map(String::from).collect::<Vec<_>>();
        // (mentions, replying to, who answers)
        for (mentions, reply_to, lead, scout) in [
            ("", None, true, false),
            ("kim", None, true, false),
            ("Scout_Bot", None, false, true),
            ("scout_bot vega_bot", None, true, true),
            ("other_bot", None, false, false),
            ("", Some("scout_bot"), false, true),
            ("", Some("vega_bot"), true, false),
            ("vega_bot", Some("scout_bot"), true, false),
        ] {
            let m = names(mentions);
            assert_eq!(is_for_me("vega_bot", true, &m, reply_to), lead, "{mentions} {reply_to:?}");
            assert_eq!(is_for_me("scout_bot", false, &m, reply_to), scout, "{mentions} {reply_to:?}");
        }
        assert_eq!(without_my_name("@Scout_bot, look around", "scout_bot"), "look around");
        assert_eq!(without_my_name("@scout_bot", "scout_bot"), "@scout_bot");
        assert_eq!(without_my_name("@scout_bot2 hi", "scout_bot"), "@scout_bot2 hi");
        assert_eq!(without_my_name("@é", "scout_bot"), "@é");
    }

    #[test]
    fn long_approvals_show_that_something_is_missing() {
        let cmd = format!("{}; rm -rf /", "a".repeat(9_000));
        let s = shorten(&cmd, 3_000);
        assert!(s.contains("NOT shown") && s.ends_with("rm -rf /") && s.chars().count() < 3_200);
    }

    #[test]
    fn inbox_names_cannot_escape() {
        let n = inbox_name("../../etc/pass wd");
        assert!(!n.contains('/') && !n.contains(' ') && !n.starts_with('.'), "{n}");
    }

    #[test]
    fn localhost_urls_move_into_text() {
        let mut text = "Preview ready".to_string();
        let rows = vec![vec![
            Button::Url { label: "Open".into(), url: "http://127.0.0.1:3000/".into() },
            Button::Url { label: "Tailnet".into(), url: "https://box.tail1.ts.net:8081/".into() },
        ]];
        let kb = keyboard(&rows, &mut text).unwrap();
        assert!(text.contains("Open: http://127.0.0.1:3000/"));
        assert_eq!(kb.inline_keyboard[0].len(), 1);
    }
}
