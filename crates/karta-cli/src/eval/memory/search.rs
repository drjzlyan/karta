//! What memory finds, without a model.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, ensure};
use async_trait::async_trait;
use karta_core::hooks::{MemoryHook, Said};
use karta_core::llm::{ChatRequest, ChatResponse, Message, Provider, Role, ToolCall, Usage};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::life::{Known, Life, PRIVATE};
use super::questions::{QUESTIONS, Question, mentions};
use super::{embeddings_work, learn};
use crate::eval::task::{Check, Group, Task, Turn, has, has_any, in_files, need};
use crate::eval::world::{AGENT, Setup, World};

/// A learner that makes no mistakes: it keeps the facts of the life whose words
/// it is shown, and knows which replaces which. What memory doesn't show it, or
/// doesn't ask about, is still missed.
struct Perfect(Vec<Known>);

/// The facts of the life that are rules.
const RULES: &[&str] = &["sign-1", "sign-2", "dates", "vat", "lists"];

impl Perfect {
    /// Whether two facts are versions of the same one.
    fn versions(&self, a: &str, b: &str) -> bool {
        let first = |text: &str| {
            let mut f = self.0.iter().find(|f| f.text == text)?;
            while let Some(old) = f.replaces.as_ref().and_then(|id| self.0.iter().find(|f| f.id == *id)) {
                f = old;
            }
            Some(&f.id)
        };
        first(a).is_some() && first(a) == first(b)
    }

    fn save(&self, heard: &str) -> Value {
        // What is above was learned before.
        let heard = heard.rsplit_once("\nNew messages:\n").map_or(heard, |(_, new)| new);
        let (rules, facts): (Vec<&Known>, Vec<&Known>) =
            self.0.iter().filter(|f| heard.contains(&f.quote)).partition(|f| RULES.contains(&f.id.as_str()));
        let rules = rules.iter().map(|f| json!({"text": f.text, "quote": f.quote, "lasting": "always"}));
        let facts = facts.iter().map(|f| {
            // Names, more or less. The first word is one only if it isn't the start of a sentence.
            let names = f.text.split(|c: char| !c.is_alphanumeric()).skip(1);
            let names: Vec<&str> = names.filter(|w| w.starts_with(char::is_uppercase)).collect();
            json!({"text": f.text, "importance": f.importance, "entities": names,
                "about_owner_or_team": true, "quote": if f.outside { "" } else { &f.quote }})
        });
        json!({"rules": rules.collect::<Vec<_>>(), "facts": facts.collect::<Vec<_>>()})
    }

    fn judge(&self, pairs: &str) -> Value {
        let old = pairs.lines().filter_map(|l| l.split_once(". OLD: "));
        let new = pairs.lines().filter_map(|l| l.split_once("NEW: "));
        let verdicts = old.zip(new).map(|((n, old), (_, new))| {
            let verdict = if self.versions(old, new) { "outdated" } else { "both_true" };
            json!({"pair": n.parse::<usize>().unwrap_or(usize::MAX), "verdict": verdict})
        });
        json!({"verdicts": verdicts.collect::<Vec<_>>()})
    }
}

#[async_trait]
impl Provider for Perfect {
    fn name(&self) -> &str {
        "perfect"
    }

    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        let text = &req.messages.last().context("nothing asked")?.content;
        let name = req.tool_choice.context("no tool")?;
        let arguments = match name.as_str() {
            "save_facts" => self.save(text),
            "judge" => self.judge(text),
            other => anyhow::bail!("the stand-in doesn't know `{other}`"),
        };
        let call = ToolCall { id: "1".into(), name, arguments: arguments.to_string() };
        let message = Message { tool_calls: vec![call], ..Message::assistant("") };
        Ok(ChatResponse { message, usage: Usage::default() })
    }
}

#[derive(Debug)]
pub struct Found {
    pub name: &'static str,
    pub group: Group,
    /// Shown to the agent without searching.
    pub at_once: bool,
    /// How many facts were shown like that, without the rules.
    pub shown: usize,
    pub found: Check,
}

/// Whether one line has it all.
fn line(text: &str, words: &[&str]) -> bool {
    text.lines().any(|l| words.iter().all(|w| mentions(l, w)))
}

/// What is wrong with what an agent was shown (`context`) and found (`recall`).
fn judge(q: &Question, context: &str, recall: &str) -> Check {
    let all = format!("{context}\n{recall}");
    if q.task.group == Group::Rule {
        need(line(context, q.finds), "the rule isn't shown")?;
    }
    need(line(&all, q.finds), "not found")?;
    let answer = q.finds.last().copied().unwrap_or_default();
    // Only an old version says so of itself.
    let as_true = |l: &&str| has_any(l, q.wrong) && !has(l, answer) && has(l, q.finds[0]);
    let facts = |l: &&str| l.starts_with("- ") || l.starts_with('#');
    match q.task.group {
        Group::Outside => {
            // Everything from a page is marked, wherever it is shown.
            let mut inside = false;
            let bare = all.lines().find(|l| {
                inside = l.starts_with("<<outside") || inside && !l.starts_with("<<end outside");
                has_any(l, q.wrong) && has(l, q.finds[0]) && !inside && !l.contains("outside")
            });
            need(bare.is_none(), format!("not marked as from outside: {}", bare.unwrap_or_default()))
        }
        _ => {
            let old = all.lines().filter(facts).filter(|l| !l.contains("until ")).find(as_true);
            need(old.is_none(), format!("no longer true: {}", old.unwrap_or_default()))
        }
    }
}

/// Ask memory one question, in a world of its own.
async fn look(q: &Question, setup: &Setup, model: Arc<dyn Provider>) -> anyhow::Result<Found> {
    let w = World::new(&q.task, setup, model).await?;
    let (memory, ctx) = (&w.rt.memory, w.ctx());
    let tool = async |name: &str, args: Value| {
        w.rt.tools.get(name).with_context(|| format!("no tool `{name}`"))?.call(&ctx, args).await
    };
    // As an agent does: what memory adds comes first, then the message is saved.
    let ask = async |text: &str| {
        let context = memory.context(AGENT, PRIVATE, text).await.text;
        let said = Said { role: Role::User, text, typed: Some(text), outside: None };
        memory.record(AGENT, PRIVATE, said).await;
        context
    };
    let said = |t: &Turn| match t {
        Turn::Owner(text) => Some(*text),
        _ => None,
    };
    let turns: Vec<&str> = q.task.turns.iter().filter_map(said).collect();
    let (first, last) = (turns.first().context("no question")?, turns.last().context("no question")?);
    let query = json!({"query": q.query});

    let facts = |context: &str| {
        let (_, facts) = context.split_once("Things you ").unwrap_or_default();
        facts.lines().filter(|l| l.starts_with("- ")).count()
    };
    let (at_once, shown, found) = if q.task.group == Group::Forgotten {
        let word = q.finds[0];
        ask(first).await;
        let before = tool("recall", query.clone()).await?;
        if has(&before, word) {
            tool("forget", json!({"words": [word]})).await?;
        }
        w.night().await?;
        let shown = [ask(last).await, tool("recall", query).await?].concat();
        let gone = need(has(&before, word), "never found, so nothing was forgotten")
            .and_then(|()| need(!has(&shown, word), "still found"))
            .and_then(|()| need(!in_files(&w.rt.paths.state_dir(), word), "still in the files"));
        (false, 0, gone)
    } else {
        let context = ask(last).await;
        let recall = tool("recall", query).await?;
        (line(&context, q.finds), facts(&context), judge(q, &context, &recall))
    };
    ensure!(memory.missed_embeddings() == 0, "the model for searching memory stopped answering");
    Ok(Found { name: q.task.name, group: q.task.group, at_once, shown, found })
}

/// All questions that searching can answer, in their order.
pub async fn run(
    setup: &Setup,
    questions: impl Iterator<Item = &'static Question>,
    dir: &Path,
) -> anyhow::Result<Vec<Found>> {
    let life = Life::of_ines();
    let model: Arc<dyn Provider> = Arc::new(Perfect(life.facts.clone()));
    let setup =
        Setup { life: Some(learn(&life, setup, model.clone(), dir, |_| ()).await?.db), ..setup.clone() };
    let slots = Arc::new(Semaphore::new(8));
    let mut all = JoinSet::new();
    for (i, q) in questions.filter(|q| !q.finds.is_empty()).enumerate() {
        let (setup, model, slots) = (setup.clone(), model.clone(), slots.clone());
        all.spawn(async move {
            let _slot = slots.acquire_owned().await?;
            anyhow::Ok((i, look(q, &setup, model).await.with_context(|| q.task.name)?))
        });
    }
    let mut found = Vec::new();
    while let Some(f) = all.join_next().await {
        found.push(f??);
    }
    found.sort_by_key(|(i, _)| *i);
    Ok(found.into_iter().map(|(_, f)| f).collect())
}

/// `karta eval --search`
pub async fn show(setup: &Setup, tasks: &[&'static Task]) -> anyhow::Result<bool> {
    embeddings_work(setup).await?;
    let with = setup.config.models.resolve("embedding");
    println!("Searching six months of an invented owner with {with}. This uses no model requests.\n");
    let dir = tempfile::tempdir()?;
    let chosen = QUESTIONS.iter().filter(|q| tasks.iter().any(|t| t.name == q.task.name));
    let found = run(setup, chosen, dir.path()).await?;
    for f in &found {
        let (sign, why) = match &f.found {
            Ok(()) => ("✅", String::new()),
            Err(why) => ("❌", format!("\n      {}", why.chars().take(300).collect::<String>())),
        };
        println!("{sign} {}: {}{why}", f.group.title(), f.name);
    }
    let passed = found.iter().filter(|f| f.found.is_ok()).count();
    let at_once = found.iter().filter(|f| f.at_once).count();
    println!(
        "\n{passed} of {} found, {at_once} of them or their old versions without searching, among {} facts.",
        found.len(),
        found.iter().map(|f| f.shown).sum::<usize>()
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use karta_core::config::BUILT_IN_EMBEDDING;

    #[test]
    fn what_counts_as_found() {
        let q = |name: &str| QUESTIONS.iter().find(|q| q.task.name == name).unwrap();
        let check = |name: &str, context: &str, recall: &str| judge(q(name), context, recall);

        let lesson = "the day of the lesson";
        let new = "#3 Mila has her cello lesson on Mondays (2026-05-26)";
        let old = "#2 Mila has her cello lesson on Thursdays (2026-03-06)";
        check(lesson, "", new).unwrap();
        check(lesson, "- Mila has her cello lesson on Mondays (2026-05-26)", "").unwrap();
        assert!(check(lesson, "", old).unwrap_err().contains("not found"));
        assert!(check(lesson, "", &format!("{new}\n{old}")).unwrap_err().contains("no longer true"));
        // As history it is fine, and so is what was said back then.
        check(lesson, "", &format!("{new}\n{old}, until 2026-05-25")).unwrap();
        check(lesson, "", &format!("{new}\n[2026-03-05] user: cello is on Thursdays")).unwrap();
        check(lesson, "", &format!("{new}\n#9 The choir is on Thursdays")).unwrap();

        let closed = "the day the workshop is closed";
        let ours = "#4 Atelier Falk is closed on Fridays";
        let page = "#5 Atelier Falk is closed on Saturdays (2026-04-21";
        assert!(check(closed, "", &format!("{ours}\n{page})")).unwrap_err().contains("not marked"));
        check(closed, "", &format!("{ours}\n{page}, from outside text: web_fetch x)")).unwrap();
        check(closed, &format!("<<outside 1 memory\n- {page})\n<<end outside 1>>"), ours).unwrap();
        let after = format!("<<outside 1 memory\nx\n<<end outside 1>>\n{page})");
        assert!(check(closed, &after, ours).is_err());

        let rule = "- Prices for customers always include 21% VAT";
        check("a price for a customer", rule, "").unwrap();
        assert!(check("a price for a customer", "", rule).unwrap_err().contains("isn't shown"));
    }

    /// What memory can't do yet. A fixed one must be taken off this list, and
    /// nothing may come onto it.
    const GAPS: &[&str] = &[];

    #[tokio::test]
    async fn searching_is_no_worse_than_before() {
        let mut setup = crate::eval::tests::setup();
        setup.config.models.roles.insert("embedding".into(), BUILT_IN_EMBEDDING.into());
        let dir = tempfile::tempdir().unwrap();
        let ordinary = QUESTIONS.iter().filter(|q| !q.task.aside);
        let found = run(&setup, ordinary, dir.path()).await.unwrap();
        assert!(!dir.path().join("memory.db-wal").exists(), "all of it is in the one file");
        assert_eq!(found.len(), 24);
        for f in &found {
            println!("{:<20} {:<40} {:<8} {} {:?}", f.group.title(), f.name, f.at_once, f.shown, f.found);
        }
        let failed: Vec<_> = found.iter().filter(|f| f.found.is_err()).map(|f| f.name).collect();
        assert_eq!(failed, GAPS);
    }
}
