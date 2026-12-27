//! `remember`, `recall`, `forget` and `update_profile`.

use std::sync::Arc;

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_core::secret::redact;
use karta_core::tool::Output;
use karta_core::{Risk, Tool, ToolCtx, ToolRegistry, ToolSpec};
use serde_json::{Value, json};

use crate::{MAX_PROFILE, Memory, Provenance, Source};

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

/// The owner's words the agent quotes, if they really typed them here.
fn quoted(m: &Memory, ctx: &ToolCtx, args: &Value) -> anyhow::Result<Option<String>> {
    let (Some(quote), Some(origin)) = (args["quote"].as_str(), &ctx.origin) else { return Ok(None) };
    Ok(m.db().owner_said(&ctx.agent, &origin.key(), quote)?.then(|| quote.trim().to_string()))
}

const QUOTE: &str = "Your owner's exact words this comes from, copied from their message";

#[async_trait]
impl Tool for Remember {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "remember".into(),
            description: "Save a lasting fact right away: a preference, decision, correction or how something is set up. Everyday \
                          conversation is remembered on its own, so use this for what must not be lost."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "fact": {"type": "string", "description": "One self-contained sentence, with names and absolute dates"},
                    "importance": {"type": "integer", "minimum": 1, "maximum": 5},
                    "entities": {"type": "array", "items": {"type": "string"}, "description": "People, projects, services it is about"},
                    "shared": {"type": "boolean", "description": "true if the whole team should know (default true)"},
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
        let from = match (quoted(&self.0, ctx, &args)?, ctx.outside()) {
            (Some(quote), _) => Provenance { source: Source::Owner, quote, ..Default::default() },
            (None, None) => Provenance { source: Source::Owner, ..Default::default() },
            (None, Some(origin)) => Provenance { source: Source::Outside, origin, ..Default::default() },
        };
        let source = from.source;
        let id = self.0.remember(&ctx.agent, &fact, importance, entities, shared, from).await?;
        Ok(if source == Source::Outside {
            format!(
                "remembered (#{id}) for you only, as learned from outside text. If your owner said it, call this again with their exact words in `quote`."
            )
        } else {
            format!("remembered (#{id})")
        })
    }
}

#[async_trait]
impl Tool for Recall {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "recall".into(),
            description: "Search your long-term memory and past conversations. The most relevant facts are already given to you each \
                          turn; use this to dig deeper or to find what was said."
                .into(),
            parameters: json!({"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}),
        }
    }

    fn output(&self) -> Output {
        Output::Mixed
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let q = text(&args, "query")?;
        let facts = self.0.recall(&ctx.agent, q, 12).await?;
        for f in facts.iter().take(5) {
            self.0.db().strengthen(f.id, 0.2)?;
        }
        let mut out = String::new();
        for f in &facts {
            if f.from.source == Source::Outside {
                ctx.expose(&f.from.origin);
            }
            out.push_str(&format!("#{} {}\n", f.id, Memory::line(f)));
        }
        let chat = ctx.origin.as_ref().map(|o| o.key());
        let from = self.0.first_in_view(&ctx.agent, chat.as_deref().unwrap_or_default());
        let said = self.0.db().search_episodes(&ctx.agent, q, 6, chat.as_deref().map(|c| (c, from)))?;
        if !said.is_empty() {
            out.push_str("\nFrom past conversations:\n");
            for e in said {
                match e.outside.as_deref() {
                    Some("") => {}
                    Some(from) => ctx.expose(from),
                    None => ctx.expose("earlier messages"),
                }
                let t: String = e.text.chars().take(400).collect();
                out.push_str(&format!("[{}] {}: {t}\n", Memory::day(e.ts), e.role));
            }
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
