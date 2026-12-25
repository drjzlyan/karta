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
        let said = self.0.db().search_episodes(&ctx.agent, q, 6)?;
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

#[async_trait]
impl Tool for Forget {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "forget".into(),
            description:
                "Delete a remembered fact by its # number (from recall), when the owner asks or it is wrong."
                    .into(),
            parameters: json!({"type": "object", "properties": {"id": {"type": "integer"},
                "quote": {"type": "string", "description": QUOTE}}, "required": ["id"]}),
        }
    }

    fn output(&self) -> Output {
        Output::Own
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let id = args["id"].as_i64().context("missing `id`")?;
        // Or a web page could have the owner's facts deleted.
        let theirs =
            self.0.db().facts(&ctx.agent)?.iter().any(|f| f.id == id && f.from.source != Source::Outside);
        if theirs && ctx.outside().is_some() && quoted(&self.0, ctx, &args)?.is_none() {
            bail!(
                "you have read outside text in this conversation, so #{id} stays until your owner asks. If they did, call this again with \
                 their exact words in `quote`"
            );
        }
        if !self.0.db().delete(&ctx.agent, id)? {
            bail!("no fact #{id}");
        }
        Ok(format!("forgot #{id}"))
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
