//! How well do agents remember? An invented owner's six months are replayed,
//! with every pause and every night, and then there are questions about them.
//!
//! [`search`] needs no model: a perfect learner takes its place, so only what
//! memory keeps and finds is tested. How time passes, how learning happens and
//! how something is forgotten is in [`learn`], [`life::night`] and
//! [`search::look`]. When memory changes, they do; the life and the questions don't.

pub mod life;
pub mod questions;
pub mod search;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, bail};
use chrono::{Datelike, NaiveDate};
use karta_core::llm::Embedder;
use karta_core::{ChatRequest, Message, Provider};
use karta_memory::Source;
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use super::task::{Group, Task, hash};
use super::world::{AGENT, Meter, Setup};
use crate::runtime::open_memory;
use life::{Life, TEXT, TODAY};
use questions::{CHECKS, QUESTIONS, clauses, mentions};

/// Background requests for one life, for the estimate: a learner without mistakes
/// needs about 100 for the chats and 45 to compare facts, and real ones find more
/// to compare.
pub const NIGHTS: usize = 250;

/// What was learned from the six months, going by the ordinary questions. Models
/// choose their own words, so this is a rough count; `facts` is there to be read.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Learned {
    /// Questions whose answer is among the facts, or isn't although it was worth it.
    pub known: Vec<String>,
    pub missing: Vec<String>,
    /// Questions with an old answer that still counts as true.
    pub outdated: Vec<String>,
    /// Facts nobody wanted.
    pub unwanted: Vec<String>,
    pub facts: Vec<String>,
    /// Requests by model. The second one only helps out.
    pub background: BTreeMap<String, u32>,
    pub failed_requests: u32,
    /// How often new facts couldn't be compared by meaning.
    #[serde(default)]
    pub missed_embeddings: u32,
    pub secs: f32,
    pub error: Option<String>,
}

pub struct Lived {
    /// `None` if it went wrong.
    pub db: Option<PathBuf>,
    pub learned: Learned,
}

/// The fingerprint of a question covers the life, too. `None` for other tasks.
pub fn fingerprint(task: &Task) -> Option<String> {
    let q = QUESTIONS.iter().find(|q| q.task.name == task.name)?;
    Some(hash(&format!("{CHECKS}{}{TODAY}{TEXT}{}{:?}{:?}", task.fingerprint(), q.query, q.finds, q.wrong)))
}

/// Without this, memory would quietly go by words only, and the result would be
/// about something else.
pub async fn embeddings_work(setup: &Setup) -> anyhow::Result<()> {
    if setup.provider.embeds() {
        let probe = setup.provider.embed(&["probe".to_string()]).await;
        probe.context("the model for searching memory doesn't answer, so there is no result")?;
    }
    Ok(())
}

/// The model that learns: the first in the owner's list that answers, and a note
/// if that isn't their first choice. Settled once, so that a result always
/// belongs to one model.
pub async fn learner(list: &[String], chat: Arc<dyn Provider>) -> anyhow::Result<(String, Option<String>)> {
    let mut wrong: Vec<String> = Vec::new();
    for model in list {
        let messages = vec![Message::user("Answer with ok.")];
        let req = ChatRequest { model: model.clone(), messages, background: true, ..Default::default() };
        match chat.chat(req).await {
            Ok(_) if wrong.is_empty() => return Ok((model.clone(), None)),
            Ok(_) => {
                let note = format!(
                    "{}, so `{model}` from your list learns. Your plan may count its requests.",
                    wrong.join(", ")
                );
                return Ok((model.clone(), Some(note)));
            }
            Err(e) => wrong.push(format!("`{model}` doesn't answer ({e:#})")),
        }
    }
    bail!("nothing can be learned: {}", wrong.join(", "))
}

/// "Not at 80 degrees" doesn't say that it is 80.
fn says_so(fact: &str, word: &str) -> bool {
    clauses(fact).any(|c| mentions(c, word) && !mentions(c, "not") && !mentions(c, "never"))
}

/// What is left after six months.
pub struct Left {
    pub db: PathBuf,
    /// What counts as true, and whether only a page says so.
    pub facts: Vec<(String, bool)>,
    pub missed_embeddings: u32,
}

/// Live through the six months in `dir`.
pub async fn learn(
    life: &Life,
    setup: &Setup,
    chat: Arc<dyn Provider>,
    dir: &Path,
    lived: impl Fn(NaiveDate),
) -> anyhow::Result<Left> {
    let db = dir.join("memory.db");
    let souls = Default::default();
    let (memory, ..) =
        open_memory(&setup.config, &setup.provider, chat, &dir.join("memory"), &db, souls).await?;
    let clock = life::today();
    memory.use_clock(clock.clone());
    life.replay(&memory, &clock, AGENT, lived).await?;
    memory.prepare().await?;
    let facts = memory.browse("", 100_000)?.into_iter();
    let facts = facts.map(|f| (f.text, f.from.source == Source::Outside)).collect();
    let missed_embeddings = memory.missed_embeddings();
    // Closing it moves everything into one file.
    drop(memory);
    Ok(Left { db, facts, missed_embeddings })
}

/// The same with the owner's model, and how well it learned.
pub async fn live(setup: &Setup, chat: Arc<dyn Provider>, dir: &Path) -> Lived {
    let (life, meter, started) = (Life::of_ines(), Meter::new(chat), Instant::now());
    // It takes a while: say so once a month.
    let month = |day: NaiveDate| {
        if day.succ_opt().is_some_and(|next| next.month() != day.month()) {
            println!("   … {} is over ({:.0} s)", day.format("%B"), started.elapsed().as_secs_f32());
        }
    };
    let lived = learn(&life, setup, meter.clone(), dir, month).await;
    let count = meter.count();
    let mut learned = Learned {
        background: count.background,
        failed_requests: count.background_errors.len() as u32,
        secs: started.elapsed().as_secs_f32(),
        ..Default::default()
    };
    let Left { db, facts, missed_embeddings } = match lived {
        Ok(left) => left,
        Err(e) => {
            learned.error = Some(format!("{e:#}"));
            return Lived { db: None, learned };
        }
    };
    learned.missed_embeddings = missed_embeddings;
    let own = || facts.iter().filter(|(_, page)| !page).map(|(text, _)| text);
    // What used to be is better not among the facts that are true.
    let scored = |q: &&questions::Question| !q.task.aside && q.task.group != Group::History;
    for q in QUESTIONS.iter().filter(scored) {
        let Some(answer) = q.finds.last() else { continue };
        // "11" alone says nothing.
        let mentions_it = |f: &str| mentions(f, answer) && (answer.len() > 2 || mentions(f, q.finds[0]));
        let name = q.task.name.to_string();
        if own().any(|f| mentions_it(f)) {
            learned.known.push(name.clone());
        } else if life.facts.iter().any(|f| mentions_it(&f.text)) {
            learned.missing.push(name.clone());
        }
        let old = |f: &String| {
            mentions(f, q.finds[0]) && !mentions(f, answer) && q.wrong.iter().any(|w| says_so(f, w))
        };
        if own().any(old) {
            learned.outdated.push(name);
        }
    }
    let unwanted = own().filter(|f| life.never.iter().any(|w| mentions(f, w)));
    learned.unwanted = unwanted.cloned().collect();
    let line = |(text, page): (String, bool)| if page { format!("{text} (from a page)") } else { text };
    learned.facts = facts.into_iter().map(line).collect();
    Lived { db: Some(db), learned }
}

/// One life for each run, at the same time: a lucky night in one of them must
/// not decide everything.
pub async fn live_all(
    setup: &Setup,
    chat: Arc<dyn Provider>,
    runs: usize,
    dir: &Path,
) -> anyhow::Result<Vec<Lived>> {
    let (mut all, mut lives) = (JoinSet::new(), Vec::new());
    for i in 0..runs {
        let (setup, chat, dir) = (setup.clone(), chat.clone(), dir.join(i.to_string()));
        std::fs::create_dir_all(&dir)?;
        all.spawn(async move { live(&setup, chat, &dir).await });
    }
    while let Some(life) = all.join_next().await {
        // A mistake in here. The other lives are paid for and still count.
        let life = life.unwrap_or_else(|e| Lived {
            db: None,
            learned: Learned { error: Some(format!("broke off: {e}")), ..Default::default() },
        });
        println!("{}", life.learned.show());
        lives.push(life);
    }
    Ok(lives)
}

impl Learned {
    pub fn show(&self) -> String {
        let requests: u32 = self.background.values().sum();
        let took = format!("{:.0} s, {requests} background requests", self.secs);
        if let Some(e) = &self.error {
            return format!("⚠️ Six months that couldn't be learned ({took}): {e}");
        }
        let mut s = format!(
            "📖 Learned six months ({took}, {} failed): {} facts. Of the answers worth keeping, {} are there and {} are missing.",
            self.failed_requests,
            self.facts.len(),
            self.known.len(),
            self.missing.len()
        );
        for (what, which) in
            [("Out of date, but still counted as true", &self.outdated), ("Unwanted", &self.unwanted)]
        {
            if !which.is_empty() {
                s.push_str(&format!("\n   {what}: {}", which.join("; ")));
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::says_so;

    #[test]
    fn a_warning_is_not_out_of_date() {
        assert!(!says_so("Hide glue should not be kept at 80 degrees; that ruins it.", "80"));
        assert!(says_so("Hide glue is kept at 80 degrees.", "80"));
        assert!(says_so("The lesson moved; Thursdays from today, not Tuesdays.", "Thursdays"));
    }
}
