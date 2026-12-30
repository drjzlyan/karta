//! `remember`, `recall`, `forget` and `update_profile`.

use std::sync::Arc;

use anyhow::{Context, bail};
use async_trait::async_trait;
use chrono::NaiveDate;
use karta_core::secret::redact;
use karta_core::tool::Output;
use karta_core::{Risk, Tool, ToolCtx, ToolRegistry, ToolSpec};
use serde_json::{Value, json};

use crate::store::Tell;
use crate::{Fact, Heard, MAX_PROFILE, Memory, NewFact, Provenance, Scope, Sought, Source};
use crate::{dates, rules, said, sleep};

struct Remember(Arc<Memory>);
struct Recall(Arc<Memory>);
struct Forget(Arc<Memory>);
struct UpdateProfile(Arc<Memory>);

pub fn register(reg: &mut ToolRegistry, m: Arc<Memory>) {
    reg.register(Arc::new(Remember(m.clone())));
    reg.register(Arc::new(Recall(m.clone())));
    reg.register(Arc::new(Forget(m.clone())));
    reg.register(Arc::new(UpdateProfile(m)));
}

fn text<'a>(args: &'a Value, k: &str) -> anyhow::Result<&'a str> {
    args[k].as_str().map(str::trim).filter(|s| !s.is_empty()).with_context(|| format!("missing `{k}`"))
}

/// The owner's words the agent quotes, if they really typed them here, and in
/// which message, with its length.
fn quoted(m: &Memory, ctx: &ToolCtx, args: &Value) -> anyhow::Result<Option<(String, (i64, usize))>> {
    let (Some(quote), Some(origin)) = (args["quote"].as_str(), &ctx.origin) else { return Ok(None) };
    Ok(m.db().owner_said(&ctx.agent, &origin.key(), quote)?.map(|m| (quote.trim().to_string(), m)))
}

const QUOTE: &str = "Your owner's exact words this comes from, copied from their message";

#[async_trait]
impl Tool for Remember {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "remember".into(),
            description: "Save a lasting fact right away: a preference, decision, correction or how something is set up. Everyday \
                          conversation is remembered on its own, so use this for what must not be lost. If your owner tells you how \
                          to do your work from now on, save it with `rule`: every agent then sees it with every message."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "fact": {"type": "string", "description": "One self-contained sentence, with names and absolute dates"},
                    "importance": {"type": "integer", "minimum": 1, "maximum": 5},
                    "entities": {"type": "array", "items": {"type": "string"}, "description": "People, projects, services it is about"},
                    "shared": {"type": "boolean", "description": "true if the whole team should know (default true)"},
                    "rule": {"type": "boolean", "description": "true for a lasting instruction about how you do your work, like \"write mails in Dutch from now on\". Not for a wish for this once, and not for facts about people or things. Needs `quote`"},
                    "until": {"type": "string", "description": "The last day it is true, as YYYY-MM-DD, if it ends by itself"},
                    "replaces": {"type": "array", "items": {"type": "integer"}, "description": "The # numbers of facts this one makes untrue"},
                    "quote": {"type": "string", "description": format!("{QUOTE}. Always give it if they said it; leave it out if they didn't")}
                },
                "required": ["fact"]
            }),
        }
    }

    fn output(&self) -> Output {
        Output::Own
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let fact = redact(text(&args, "fact")?, &ctx.secrets.values_for_redaction().await);
        let chat = ctx.origin.as_ref().map(|o| o.key()).unwrap_or_default();
        if self.0.just_forgotten(&ctx.agent, &chat, &fact) == Some(true) {
            bail!("your owner has just had this forgotten; don't save it again");
        }
        let entities = args["entities"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|e| e.as_str().map(String::from))
            .collect();
        let importance = args["importance"].as_f64().unwrap_or(3.0);
        let shared = args["shared"].as_bool().unwrap_or(true);
        let quote = quoted(&self.0, ctx, &args)?;
        let (heard_in, length) = quote.as_ref().map(|(_, m)| *m).unzip();
        let from = match (quote, ctx.outside()) {
            (Some((quote, _)), _) => Provenance { source: Source::Owner, quote, ..Default::default() },
            (None, None) => Provenance { source: Source::Owner, ..Default::default() },
            (None, Some(origin)) => Provenance { source: Source::Outside, origin, ..Default::default() },
        };
        let until = match args["until"].as_str().filter(|d| !d.trim().is_empty()) {
            Some(day) => Some(Memory::end_of(day).context("`until` must be a date like 2026-05-08")?),
            None => None,
        };
        if until.is_some_and(|end| end <= self.0.db().now()) {
            bail!("`until` is in the past");
        }
        let rule = args["rule"].as_bool() == Some(true);
        if rule && let Err(why) = rules::check(&fact, &from, length.unwrap_or(0)) {
            bail!("nothing saved: {why}");
        }
        let source = from.source;
        let replaces: Vec<i64> =
            args["replaces"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
        // All of them, before anything changes.
        for id in &replaces {
            let Some(old) = self.0.db().fact(&ctx.agent, *id)? else { bail!("no fact #{id}") };
            if source < old.from.source {
                bail!(
                    "nothing saved: #{id} counts more than what you read outside. If your owner said that it changed, call this \
                     again with their exact words in `quote`"
                );
            }
            if until.is_some() && old.until.is_none() {
                bail!(
                    "nothing saved: #{id} may hold again after that day. Leave out `replaces`; both are kept until then"
                );
            }
            if old.rule && !rule {
                bail!(
                    "nothing saved: #{id} is your owner's rule. Only another `rule` in their exact words replaces it"
                );
            }
            if old.rule && old.agent.is_empty() && !shared {
                bail!(
                    "nothing saved: #{id} is a rule for all agents. One only for you goes before it; leave out `replaces`"
                );
            }
        }
        // What was read may have put this into the agent's head.
        if rule && ctx.outside().is_some() {
            let whose = if shared { "all agents" } else { "this agent" };
            let question = format!(
                "make this a rule for {whose}, for every message:\n\n{fact}\n\nYou said: “{}”",
                from.quote
            );
            // It may be forgotten one day, so the log doesn't get the text.
            ctx.authorize_private("remember", question, "make a rule", Risk::High).await?;
        }
        let agent = ctx.agent.clone();
        let new =
            NewFact { agent, text: fact, importance, entities, from, until, heard_in, ..Default::default() };
        let saved =
            if rule { self.0.save_rule(new, shared).await? } else { self.0.save_new(new, shared).await? };
        let id = saved.id;
        let mut out = if source == Source::Outside {
            format!(
                "remembered (#{id}) for you only, as learned from outside text. If your owner said it, call this again with their exact words in `quote`."
            )
        } else {
            format!("remembered (#{id})")
        };
        for old in replaces.into_iter().filter(|old| *old != id) {
            let db = self.0.db();
            db.supersede(old, id, db.now())?;
            db.compared(id, old)?;
            out.push_str(&format!(", replaced #{old}"));
        }
        if rule {
            out.push_str(" as a rule");
            if saved.ruled {
                self.0.db().tell(id, Some(if saved.new { Tell::New } else { Tell::Known }))?;
                let now = self.0.db().fact(&ctx.agent, id)?.context("the rule is gone")?;
                let origin = ctx.origin.as_ref().context("no chat")?;
                match ctx.notifier.notify(origin, rules::notice(&now, !saved.new)).await {
                    Ok(()) => {
                        self.0.told(&[id])?;
                        out.push_str(". Your owner got a note about it");
                    }
                    Err(e) => {
                        tracing::warn!("could not tell the owner about a new rule yet: {e:#}");
                        out.push_str(". Your owner gets a note about it later");
                    }
                }
            }
            if !rules::fit(&self.0.db().rules(&ctx.agent)?) {
                out.push_str(". The list of rules is full now: ask your owner which to merge or remove");
            }
        }
        let db = self.0.db();
        let similar = db.uncompared(&ctx.agent, id)?;
        if !similar.is_empty() {
            out.push_str("\nYou also have:\n");
            for f in &similar {
                if f.from.source == Source::Outside {
                    ctx.expose(&f.from.origin);
                }
                out.push_str(&format!("#{} {}\n", f.id, Memory::line(f)));
            }
            out.push_str("If the new fact makes one of them untrue, call this again with the same `fact` and that number in `replaces`.");
        }
        Ok(out)
    }
}

/// So many messages are shown, and so many if there are days to look at.
const SHOWN: usize = 8;
const SHOWN_OF_DAYS: usize = 20;
/// Bytes of an answer. Karta cuts off what a tool says after 16,000.
const FULL: usize = 14_500;

/// "m123", as `recall` shows it. `None` if there is nothing.
fn message_id(v: &Value) -> anyhow::Result<Option<i64>> {
    let s = match v {
        Value::Number(n) => n.to_string(),
        _ => v.as_str().unwrap_or_default().trim().to_string(),
    };
    if s.is_empty() {
        return Ok(None);
    }
    let id = s.trim_matches(['[', ']']).trim_start_matches('m').parse();
    Ok(Some(id.with_context(|| format!("`around` must be a message like m123, not `{s}`"))?))
}

/// The days a search is about.
struct Asked {
    first: String,
    last: String,
    range: std::ops::Range<i64>,
    /// Read from the query, which may mean something else.
    guessed: bool,
}

impl Memory {
    /// From `from` and `to`, or else from the query.
    fn days(&self, args: &Value) -> anyhow::Result<Option<Asked>> {
        let day = |k: &str| match args[k].as_str().map(str::trim).filter(|d| !d.is_empty()) {
            Some(d) => {
                d.parse::<NaiveDate>().map(Some).with_context(|| format!("`{k}` must be a day as YYYY-MM-DD"))
            }
            None => Ok(None),
        };
        let today: NaiveDate = Self::day(self.db().now()).parse()?;
        let (from, to) = (day("from")?, day("to")?);
        let guessed = from.is_none() && to.is_none();
        let (first, last) = match (from, to) {
            (None, None) => match dates::days(args["query"].as_str().unwrap_or_default(), today) {
                Some(days) => days,
                None => return Ok(None),
            },
            (from, to) => {
                (from.unwrap_or(NaiveDate::default()), to.unwrap_or(from.map_or(today, |f| f.max(today))))
            }
        };
        if first > last {
            bail!("`from` is after `to`");
        }
        let start = Self::start_of(first).context("no such day")?;
        let end = last.succ_opt().and_then(Self::start_of).context("no such day")?;
        Ok(Some(Asked { first: first.to_string(), last: last.to_string(), range: start..end, guessed }))
    }

    /// Found messages, each on one line, so that none can look like several, as
    /// long as `out` stays below `most` bytes. Whoever reads one has read outside
    /// text, if there was any. Returns how many there was no room for.
    fn quote(&self, ctx: &ToolCtx, heard: &[Heard], out: &mut String, most: usize) -> anyhow::Result<usize> {
        let known = self.db().known(&ctx.agent)?;
        for (i, h) in heard.iter().enumerate() {
            let e = &h.episode;
            let now = self.db().changed_since(e, &known)?;
            let since = now.as_ref().map(|f| {
                let text = f.text.split_whitespace().collect::<Vec<_>>().join(" ");
                format!(" (since changed: {text}, {})", Self::day(f.said))
            });
            // What an agent wrote after reading a page may come from there, and so
            // may what the owner forwarded with a word of their own.
            let part = e.text[h.passage.clone()].trim();
            let own = e.typed.as_ref().is_some_and(|t| t.contains(part));
            let who = if e.typed.is_some() && !own { "owner, with other text" } else { sleep::who(e) };
            let from = match e.outside.as_deref() {
                Some(from) if !own && !from.is_empty() => format!(" (after outside text: {from})"),
                None => " (source not known)".into(),
                _ => String::new(),
            };
            let line = format!(
                "[m{}, {}] {who}{from}: {}{}\n",
                e.id,
                Self::minute(e.ts),
                said::excerpt(&e.text, &h.passage),
                since.unwrap_or_default()
            );
            if i > 0 && out.len() + line.len() > most {
                return Ok(heard.len() - i);
            }
            out.push_str(&line);
            match e.outside.as_deref() {
                Some("") => {}
                Some(from) => ctx.expose(from),
                None => ctx.expose("earlier messages"),
            }
            if let Some(f) = now.filter(|f| f.from.source == Source::Outside) {
                ctx.expose(&f.from.origin);
            }
        }
        Ok(0)
    }
}

#[async_trait]
impl Tool for Recall {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "recall".into(),
            description: "Search your long-term memory and past conversations, by words and by meaning. The most relevant facts are \
                          already given to you each turn; use this to dig deeper or to find what was said. If your owner asks about \
                          a time, give `from` and `to`."
                .into(),
            parameters: json!({"type": "object", "properties": {
                "query": {"type": "string", "description": "What to look for. May be left out with a date"},
                "from": {"type": "string", "description": "Only messages since this day, as YYYY-MM-DD"},
                "to": {"type": "string", "description": "Only messages up to and including this day, as YYYY-MM-DD"},
                "around": {"type": "string", "description": "Instead of searching: the number of a message, like m123, to read it \
                           with those before and after it. A long one starts at the part that fits `query`"}
            }}),
        }
    }

    fn output(&self) -> Output {
        Output::Mixed
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        if let Some(id) = message_id(&args["around"])? {
            let q = args["query"].as_str().unwrap_or_default().trim();
            let vector = if q.is_empty() { None } else { self.0.embed_query(q).await };
            let (model, lowest) = (self.0.search_model()?, self.0.closeness().found);
            let sought = vector.as_deref().map(|vector| Sought { vector, lowest, model: &model });
            let all = self.0.db().around(&ctx.agent, id, q, sought)?;
            let mut out = String::new();
            self.0.quote(ctx, &all.with_context(|| format!("no message m{id}"))?, &mut out, FULL)?;
            return Ok(out);
        }
        let days = self.0.days(&args)?;
        let q = match &days {
            Some(_) => args["query"].as_str().unwrap_or_default().trim(),
            None => text(&args, "query")?,
        };
        let vector = if q.is_empty() { None } else { self.0.embed_query(q).await };
        let facts = self.0.recall_by(&ctx.agent, q, vector.as_deref(), 12, true)?;
        let mut facts: Vec<Fact> = facts.into_iter().map(|f| f.fact).collect();
        for f in facts.iter().take(5) {
            self.0.db().used(f.id)?;
        }
        let expose = |f: &Fact| {
            if f.from.source == Source::Outside {
                ctx.expose(&f.from.origin);
            }
        };
        let chat = ctx.origin.as_ref().map(|o| o.key());
        let from = self.0.first_in_view(&ctx.agent, chat.as_deref().unwrap_or_default());
        let anywhere = Scope { agent: ctx.agent.clone(), open: chat.map(|c| (c, from)), days: None };
        let scope = Scope { days: days.as_ref().map(|d| d.range.clone()), ..anywhere.clone() };
        let mut said = self.0.search_said(q, vector.clone(), scope.clone(), SHOWN).await?;
        let (mut elsewhere, mut more) = (vec![], 0);
        if let Some(asked) = &days {
            // "The flight in June" may have been booked in March.
            if !q.is_empty() && (asked.guessed || said.is_empty()) {
                elsewhere = self.0.search_said(q, vector, anywhere, SHOWN).await?;
                elsewhere.retain(|h| !asked.range.contains(&h.episode.ts));
                elsewhere.truncate(if said.is_empty() { SHOWN } else { SHOWN / 2 });
            }
            // Whatever was said then is an answer to "what did we say in March?".
            let known: Vec<i64> = said.iter().map(|h| h.episode.id).collect();
            let rest = self.0.db().said_then(&scope, &known, SHOWN_OF_DAYS - said.len())?;
            said.extend(rest.0);
            more = rest.1;
        }
        // Messages may name someone whom only a newer fact knows more about.
        let named: Vec<&str> =
            said.iter().chain(&elsewhere).map(|h| &h.episode.text[h.passage.clone()]).collect();
        let about = self.0.db().about(&ctx.agent, &named.join("\n"), 3)?;
        let known: Vec<i64> = facts.iter().map(|f| f.id).collect();
        facts.extend(about.into_iter().filter(|f| !known.contains(&f.id)));
        let history = self.0.db().history(Some(&ctx.agent))?;
        let mut out = String::new();
        for f in &facts {
            expose(f);
            let rule = if f.rule { " [your owner's rule]" } else { "" };
            out.push_str(&format!("#{} {}{rule}\n", f.id, Memory::line(f)));
            for old in history.get(&f.id).into_iter().flatten().take(3) {
                expose(old);
                out.push_str(&Memory::before(old));
            }
        }
        if let Some(Asked { first, last, .. }) = &days {
            out.push_str(&match said.is_empty() {
                true => format!("\nNothing was said from {first} to {last}, except what you still see.\n"),
                false => format!("\nFrom past conversations, {first} to {last}:\n"),
            });
        } else if !said.is_empty() {
            out.push_str("\nFrom past conversations:\n");
        }
        more += self.0.quote(ctx, &said, &mut out, if elsewhere.is_empty() { FULL } else { FULL * 2 / 3 })?;
        if days.is_some() && more > 0 {
            out.push_str(&format!("{more} more messages in these days: use fewer days, or a `query`.\n"));
        }
        if !elsewhere.is_empty() {
            out.push_str("\nOn other days:\n");
            self.0.quote(ctx, &elsewhere, &mut out, FULL)?;
        }
        Ok(if out.is_empty() { "nothing found".into() } else { out })
    }
}

impl Forget {
    /// May the agent delete this wrong note by itself?
    fn may_delete(&self, ctx: &ToolCtx, args: &Value, id: i64) -> anyhow::Result<()> {
        // Or a web page could have the owner's facts deleted.
        let facts = self.0.db().facts(&ctx.agent)?;
        let Some(fact) = facts.iter().find(|f| f.id == id) else { bail!("no fact #{id}") };
        if fact.from.source != Source::Outside
            && ctx.outside().is_some()
            && quoted(&self.0, ctx, args)?.is_none()
        {
            bail!(
                "you have read outside text in this conversation, so #{id} stays until your owner asks. If they did, call this again with \
                 their exact words in `quote`"
            );
        }
        Ok(())
    }

    async fn mentioned(&self, words: &[String]) -> String {
        let (files, all) = self.0.still_mentioned(words).await;
        let mut out = String::new();
        if !files.is_empty() {
            let shown = files.iter().take(20).cloned().collect::<Vec<_>>().join(", ");
            let more =
                if files.len() > 20 { format!(" and {} more", files.len() - 20) } else { String::new() };
            out.push_str(&format!(
                "\nThese files still mention it, and were not changed: {shown}{more}. Tell your owner, and offer to change them."
            ));
        }
        if !all {
            out.push_str("\nToo many or too large: not all files were looked at.");
        }
        out
    }
}

#[async_trait]
impl Tool for Forget {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "forget".into(),
            description:
                "Remove something for good when your owner wants it forgotten: the facts, and every message that mentions it, in all \
                 chats of all agents. Karta shows them the list and asks. To drop a fact that is only wrong or outdated, set \
                 `only_fact`; the chats stay then."
                    .into(),
            parameters: json!({"type": "object", "properties": {
                "words": {"type": "array", "items": {"type": "string"}, "description":
                    "Rare words or phrases that give it away, like a name, a code or a thing (not `birthday`). Each message with one of them \
                     goes. Needed unless `only_fact`"},
                "ids": {"type": "array", "items": {"type": "integer"}, "description": "The # numbers of the facts, from recall"},
                "only_fact": {"type": "boolean", "description": "true to delete just the facts in `ids` (default false)"},
                "quote": {"type": "string", "description": format!("For `only_fact`: {QUOTE}")}
            }}),
        }
    }

    fn output(&self) -> Output {
        Output::Own
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let ids: Vec<i64> = args["ids"].as_array().into_iter().flatten().filter_map(Value::as_i64).collect();
        if args["only_fact"].as_bool() == Some(true) {
            if ids.is_empty() {
                bail!("missing `ids`");
            }
            for id in &ids {
                self.may_delete(ctx, &args, *id)?;
            }
            for id in &ids {
                self.0.db().delete(&ctx.agent, *id)?;
            }
            let ids: Vec<String> = ids.iter().map(|id| format!("#{id}")).collect();
            return Ok(format!("deleted {}. What was said in the chats is still there", ids.join(", ")));
        }

        let words: Vec<String> = args["words"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|w| w.as_str().map(String::from))
            .collect();
        if words.is_empty() {
            bail!("missing `words`: which words give it away? To delete only a wrong fact, set `only_fact`");
        }
        let all = self.0.traces(&ids, &words)?;
        // The others' stay unmentioned, as if they weren't there.
        if let Some(f) =
            all.facts.iter().find(|f| ids.contains(&f.id) && !f.agent.is_empty() && f.agent != ctx.agent)
        {
            bail!("no fact #{}", f.id);
        }
        if all.is_empty() {
            let mentioned = self.mentioned(&words).await;
            return Ok(format!("Nothing in the memory or the chats has these words.{mentioned}"));
        }
        let chat = ctx.origin.as_ref().map(|o| o.key());
        let question = format!(
            "forget this for good, in all chats:\n\n{}\n\nEach whole message goes, with everything in it. This can't be undone.",
            all.list(chat.as_deref())?
        );
        ctx.authorize_private("forget", question, format!("remove {}", all.count()), Risk::High).await?;

        let cleaned = self.0.forget(all.clone()).await?;
        let (own, others) = all.split(&ctx.agent);
        let mut out = match (own.is_empty(), others.is_empty()) {
            (true, _) => format!("Removed {} of other agents", others.count()),
            (_, true) => format!("Removed {}", own.count()),
            _ => format!(
                "Removed {}, and {} more of other agents",
                own.count(),
                others.facts.len() + others.messages.len()
            ),
        };
        out.push_str(
            ", for good. Don't repeat it in your answer. Karta can't delete what is in Telegram; your owner can do that there.",
        );
        if !cleaned {
            out.push_str("\nIts files still have traces, as they are in use or the disk is full. Karta tries again every few minutes.");
        }
        // Learned or said while the owner was deciding.
        let late = self.0.traces(&[], &words)?;
        if !late.is_empty() {
            out.push_str(&format!(
                "\n{} with these words came up in the meantime; call this again.",
                late.count()
            ));
        }
        out.push_str(&self.mentioned(&words).await);
        Ok(out)
    }
}

#[async_trait]
impl Tool for UpdateProfile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "update_profile".into(),
            description: "Rewrite USER.md (who your owner is; every teammate sees it each turn) or your own SOUL.md (who you are and \
                          how you work). Send the complete new text; keep it short. The owner approves it."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "file": {"type": "string", "enum": ["user", "soul"]},
                    "content": {"type": "string"}
                },
                "required": ["file", "content"]
            }),
        }
    }

    fn output(&self) -> Output {
        Output::Own
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let content = redact(text(&args, "content")?, &ctx.secrets.values_for_redaction().await);
        if content.len() > MAX_PROFILE {
            bail!("too long ({} bytes, max {MAX_PROFILE}); keep only what matters every day", content.len());
        }
        let (path, name) = match text(&args, "file")? {
            "user" => (self.0.user_file.clone(), "USER.md"),
            "soul" => (self.0.souls.get(&ctx.agent).context("you have no SOUL.md")?.clone(), "SOUL.md"),
            other => bail!("unknown file `{other}`"),
        };
        ctx.authorize("update_profile", format!("replace {name} with:\n\n{content}"), Risk::High).await?;
        std::fs::write(path, format!("{content}\n"))?;
        Ok(format!("{name} updated"))
    }
}
