//! Reading updates from Telegram.
//!
//! teloxide doesn't know about bots that manage other bots yet and drops the
//! news that one was created. So updates are fetched here, that one is taken
//! out, and teloxide's dispatcher gets the rest.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::time::Duration;

use anyhow::{Context, bail};
use futures::StreamExt;
use futures::stream::{BoxStream, unfold};
use serde_json::{Value, json};
use teloxide::Bot;
use teloxide::stop::{StopFlag, StopToken, mk_stop_token};
use teloxide::types::Update;
use teloxide::update_listeners::{AsUpdateStream, UpdateListener};
use tokio::sync::mpsc::UnboundedSender;
use tracing::warn;

/// Someone created a bot through a [`creation_link`], or gave one a new token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBot {
    /// Who did. Anyone can open such a link, so this must be checked.
    pub creator: u64,
    pub id: u64,
    pub name: String,
    pub username: String,
}

pub enum Event {
    Update(Box<Update>),
    NewBot(NewBot),
}

/// Telegram remembers this list, so everyone who reads updates asks for the same.
const KINDS: [&str; 4] = ["message", "callback_query", "my_chat_member", "managed_bot"];

/// Call a method teloxide doesn't have. Errors never contain the token.
async fn call(bot: &Bot, method: &str, body: Value, limit: Duration) -> anyhow::Result<Value> {
    let url = format!("{}/bot{}/{method}", bot.api_url().as_str().trim_end_matches('/'), bot.token());
    let r = bot.client().post(url).timeout(limit).json(&body).send().await;
    let r = r.map_err(|e| e.without_url()).context("Telegram can't be reached")?;
    let mut v: Value = r.json().await.map_err(|e| e.without_url()).context("Telegram's answer")?;
    if v["ok"] != json!(true) {
        bail!("Telegram: {}", v["description"].as_str().unwrap_or("unknown error"));
    }
    Ok(v["result"].take())
}

/// Let this bot create and control others for its owner.
pub async fn allow_creating_bots(bot: &Bot) -> anyhow::Result<()> {
    call(bot, "setMySettings", json!({"can_manage_bots": true}), Duration::from_secs(15)).await.map(|_| ())
}

/// The owner opens this, confirms the name, and `manager` gets the new bot.
pub fn creation_link(manager: &str, username: &str, name: &str) -> String {
    let mut u = url::Url::parse("https://t.me/newbot").expect("a valid address");
    u.path_segments_mut().expect("has a path").extend([manager, username]);
    u.query_pairs_mut().append_pair("name", name);
    u.into()
}

/// The token of a bot that `manager` controls.
pub async fn token_of(manager: &Bot, id: u64) -> anyhow::Result<String> {
    let v = call(manager, "getManagedBotToken", json!({"user_id": id}), Duration::from_secs(15)).await?;
    Ok(v.as_str().context("Telegram sent no token")?.to_string())
}

/// Wait up to `wait` seconds for updates from `offset` on, and move it past them.
pub async fn fetch(bot: &Bot, offset: &mut i64, wait: u64) -> anyhow::Result<Vec<Event>> {
    let body = json!({"offset": *offset, "timeout": wait, "allowed_updates": KINDS});
    let v = call(bot, "getUpdates", body, Duration::from_secs(wait + 15)).await?;
    let mut events = Vec::new();
    for u in v.as_array().into_iter().flatten() {
        if let Some(id) = u["update_id"].as_i64() {
            *offset = (*offset).max(id + 1);
        }
        let m = &u["managed_bot"];
        if let (Some(creator), Some(id)) = (m["user"]["id"].as_u64(), m["bot"]["id"].as_u64()) {
            let text = |k: &str| m["bot"][k].as_str().unwrap_or_default().to_string();
            events.push(Event::NewBot(NewBot {
                creator,
                id,
                name: text("first_name"),
                username: text("username"),
            }));
            continue;
        }
        // From text: teloxide can't read updates from a `Value`.
        match serde_json::from_str::<Update>(&u.to_string()) {
            Ok(u) => events.push(Event::Update(Box::new(u))),
            Err(e) => warn!("skipped an update I can't read: {e}"),
        }
    }
    Ok(events)
}

/// Feeds a teloxide dispatcher; new bots go to `new_bots`.
pub struct Listener {
    bot: Bot,
    offset: i64,
    ready: VecDeque<Update>,
    failures: u32,
    new_bots: UnboundedSender<NewBot>,
    token: StopToken,
    stop: StopFlag,
}

impl Listener {
    pub fn new(bot: Bot, new_bots: UnboundedSender<NewBot>) -> Self {
        let (token, stop) = mk_stop_token();
        Self { bot, offset: 0, ready: VecDeque::new(), failures: 0, new_bots, token, stop }
    }

    async fn next(&mut self) -> Option<Update> {
        loop {
            if let Some(u) = self.ready.pop_front() {
                return Some(u);
            }
            if self.stop.is_stopped() {
                // Asking from the offset on marks what came before as done.
                let body = json!({"offset": self.offset, "timeout": 0, "limit": 1, "allowed_updates": KINDS});
                let _ = call(&self.bot, "getUpdates", body, Duration::from_secs(5)).await;
                return None;
            }
            let pause = Duration::from_secs(if self.failures == 0 { 0 } else { 1 << self.failures.min(6) });
            let read = async {
                tokio::time::sleep(pause).await;
                fetch(&self.bot, &mut self.offset, 20).await
            };
            let events = tokio::select! {
                _ = self.stop.clone() => continue,
                r = read => r,
            };
            match events {
                Ok(events) => {
                    self.failures = 0;
                    for e in events {
                        match e {
                            Event::Update(u) => self.ready.push_back(*u),
                            Event::NewBot(b) => {
                                let _ = self.new_bots.send(b);
                            }
                        }
                    }
                }
                Err(e) => {
                    self.failures += 1;
                    warn!("no updates from Telegram, trying again: {e:#}");
                }
            }
        }
    }
}

impl<'a> AsUpdateStream<'a> for Listener {
    type StreamErr = Infallible;
    type Stream = BoxStream<'a, Result<Update, Infallible>>;

    fn as_stream(&'a mut self) -> Self::Stream {
        unfold(self, |l| async move { l.next().await.map(|u| (Ok(u), l)) }).boxed()
    }
}

impl UpdateListener for Listener {
    type Err = Infallible;

    fn stop_token(&mut self) -> StopToken {
        self.token.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_name_both_bots() {
        assert_eq!(
            creation_link("lead_bot", "karta_scout_ab12_bot", "Scout"),
            "https://t.me/newbot/lead_bot/karta_scout_ab12_bot?name=Scout"
        );
    }

    #[tokio::test]
    async fn errors_hide_the_token() {
        let bot = Bot::new("1:very-secret").set_api_url("http://127.0.0.1:9".parse().unwrap());
        let e = format!("{:#}", fetch(&bot, &mut 0, 0).await.err().unwrap());
        assert!(e.contains("can't be reached") && !e.contains("very-secret"), "{e}");
    }
}
