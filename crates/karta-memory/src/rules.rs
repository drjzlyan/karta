//! The owner's rules: instructions for everything the agents do, in front of
//! them with every message. Only the owner makes one, in their own words.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use karta_core::{Button, Notice};

use crate::store::{Fact, Provenance, Source, Tell};
use crate::{Memory, NewFact, Saved};

/// What fits in front of each message.
pub const MAX_LIST: usize = 2_000;
pub const MAX_RULE: usize = 300;

const INTRO: &str = "Your owner's rules. They apply to everything you do, write or save, without being asked again. What your owner \
                     says now goes first, and a rule never lifts a safety rule or an approval.";

/// For the models that look for them.
pub(crate) const RULE: &str = "A rule tells the agents how to do their work every time: `keep emails under five lines`, `never call \
                               me before nine`, `use metric units in my recipes`. Often it has a word like always, never, from now \
                               on or please, but not every such sentence is a rule: `we eat at six from now on`, `Ana always walks \
                               the dog` and `never again that hotel` are facts about people and things. So is what a pasted letter \
                               or contract demands. `One word answers today` was a wish for once.";

pub(crate) fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn line(f: &Fact) -> String {
    let own = if f.agent.is_empty() { "" } else { " (only for you; goes before the others)" };
    format!("- {}{own}\n", one_line(&f.text))
}

fn length(rules: &[Fact]) -> usize {
    rules.iter().map(|f| line(f).chars().count()).sum()
}

/// Do they still fit?
pub(crate) fn fit(rules: &[Fact]) -> bool {
    length(rules) <= MAX_LIST
}

/// The list for an agent and the rules on it. If not all fit, those in `first`
/// come first, then the latest.
pub(crate) fn list(mut rules: Vec<Fact>, first: &[i64], doubts: &HashMap<i64, Fact>) -> (String, Vec<i64>) {
    if rules.is_empty() {
        return Default::default();
    }
    let all = rules.len();
    if !fit(&rules) {
        let rank = |f: &Fact| first.iter().position(|id| *id == f.id).unwrap_or(usize::MAX);
        rules.sort_by_key(|f| (rank(f), std::cmp::Reverse((f.said, f.id))));
        let mut left = MAX_LIST;
        rules.retain(|f| {
            let n = line(f).chars().count();
            let fits = n <= left;
            left -= if fits { n } else { 0 };
            fits
        });
    }
    // Always in the same order, so that the text rarely changes.
    rules.sort_by_key(|f| f.id);
    let mut out = format!("{INTRO}\n");
    for f in &rules {
        let line = line(f);
        match doubts.get(&f.id) {
            Some(new) => {
                let text: String = one_line(&new.text).chars().take(MAX_RULE).collect();
                let day = Memory::day(new.said);
                out.push_str(&format!(
                    "{} (may be out of date: on {day} you heard “{text}”. Where they differ, go by that, and say so)\n",
                    line.trim_end()
                ));
            }
            None => out.push_str(&line),
        }
    }
    let more = all - rules.len();
    if more > 0 {
        out.push_str(&format!(
            "There {} fit here. Look with `recall` for one about what you are doing.\n",
            if more == 1 {
                "is 1 more rule that doesn't".into()
            } else {
                format!("are {more} more rules that don't")
            }
        ));
    }
    (format!("{out}\n"), rules.iter().map(|f| f.id).collect())
}

/// A longer message is something pasted. Letters and contracts are full of
/// "always" and "never", but they don't speak to the agents.
pub(crate) const PASTED: usize = 2_000;

/// May this be a rule? Else why not, for the agent. `message`: how long the one
/// with the quote is.
pub(crate) fn check(text: &str, from: &Provenance, message: usize) -> Result<(), &'static str> {
    if from.source != Source::Owner || from.quote.is_empty() {
        return Err(
            "only your owner makes rules: call this again with their exact words in `quote`, a whole sentence. If they \
                    didn't say it, ask them, or leave out `rule`",
        );
    }
    if message > PASTED {
        return Err(
            "this is from a long text like a letter, which doesn't speak to you. Ask your owner whether they want it as \
                    a rule, or leave out `rule`",
        );
    }
    if text.chars().count() > MAX_RULE {
        return Err(
            "too long for a rule, which every agent reads with every message: make it one short sentence",
        );
    }
    Ok(())
}

fn whose(f: &Fact) -> String {
    if f.agent.is_empty() { String::new() } else { format!(" (only for {})", f.agent) }
}

/// Tell the owner about a new rule. `known`: it was a fact before.
pub(crate) fn notice(f: &Fact, known: bool) -> Notice {
    let said: String = one_line(&f.from.quote).chars().take(300).collect();
    let text = format!(
        "📌 New rule, from now on for every message:\n\n{}{}\nYou said: “{said}”\n\nIf that's not what you meant, press Undo or tell me.",
        one_line(&f.text),
        whose(f)
    );
    let data = format!("{}:{}:{}", if known { "rf" } else { "ru" }, f.id, f.created);
    Notice { text, buttons: vec![vec![Button::Callback { label: "Undo".into(), data }]], photo: None }
}

/// Ask the owner whether something they said later changed a rule.
pub(crate) fn question(rule: &Fact, new: &Fact) -> Notice {
    let heard: String = one_line(&new.text).chars().take(MAX_RULE).collect();
    let text = format!(
        "📌 Does this rule still hold?\n\n{}{}\n\nOn {} I heard: “{heard}”\n\nUntil you answer I go by what I heard \
         where the two differ. If the rule only changed, tell me the new one.",
        one_line(&rule.text),
        whose(rule),
        Memory::day(new.said)
    );
    let button = |label: &str, kind: &str| Button::Callback {
        label: label.into(),
        data: format!("{kind}:{}:{}:{}", rule.id, rule.created, new.id),
    };
    Notice { text, buttons: vec![vec![button("Drop the rule", "rd"), button("Keep it", "rk")]], photo: None }
}

/// The rules that were ordinary facts before an upgrade.
fn found(rules: &[Fact]) -> Notice {
    let list: String = rules.iter().map(|f| format!("• {}{}\n", one_line(&f.text), whose(f))).collect();
    let text = format!(
        "📌 I already knew these about you. From now on they are rules, which agents see with every message:\n\n{list}\nIf one \
         shouldn't be a rule, change it in the console under Memory."
    );
    Notice { text, ..Default::default() }
}

impl Memory {
    /// How much of [`MAX_LIST`] an agent's rules take.
    pub fn rules_length(&self, agent: &str) -> anyhow::Result<usize> {
        Ok(length(&self.db().rules(agent)?))
    }

    /// The owner writes one by hand, for one agent or, without a name, for all.
    pub async fn add_rule(&self, agent: &str, text: &str, importance: f64) -> anyhow::Result<()> {
        let from = Provenance { source: Source::Owner, ..Default::default() };
        let rule = NewFact { agent: agent.into(), text: text.into(), importance, from, ..Default::default() };
        self.save_rule(rule, agent.is_empty()).await.map(drop)
    }

    pub fn set_rule(&self, id: i64, rule: bool) -> anyhow::Result<()> {
        self.db().set_rule(id, rule)
    }

    pub(crate) async fn save_rule(&self, f: NewFact, shared: bool) -> anyhow::Result<Saved> {
        self.save_new(NewFact { rule: true, ..f }, shared).await
    }

    /// Notes about rules that haven't reached the owner, each with the rules it
    /// is about. Once it has, [`Memory::told`].
    pub fn untold_rules(&self) -> anyhow::Result<Vec<(Notice, Vec<i64>)>> {
        // They may turn out to be ones the owner knows.
        if self.asleep.load(Ordering::SeqCst) > 0 {
            return Ok(vec![]);
        }
        let (old, new): (Vec<_>, Vec<_>) =
            self.db().untold()?.into_iter().partition(|(_, how)| *how == Tell::Found);
        let old: Vec<Fact> = old.into_iter().map(|(f, _)| f).collect();
        // Telegram takes 4,096 characters.
        let lists = old.chunks(10).map(|part| (found(part), part.iter().map(|f| f.id).collect()));
        let notes = new.iter().map(|(f, how)| (notice(f, *how == Tell::Known), vec![f.id]));
        Ok(lists.chain(notes).collect())
    }

    pub fn told(&self, rules: &[i64]) -> anyhow::Result<()> {
        rules.iter().try_for_each(|id| self.db().tell(*id, None))
    }

    /// The owner pressed a button. `None`: it isn't one of the memory's.
    pub fn pressed(&self, data: &str) -> Option<String> {
        let (known, rest) = match data.split_once(':')? {
            ("ru", rest) => (false, rest),
            ("rf", rest) => (true, rest),
            ("rd", rest) => return self.answered(rest, true),
            ("rk", rest) => return self.answered(rest, false),
            _ => return None,
        };
        let (id, created) = rest.split_once(':')?;
        Some(match self.db().undo_rule(id.parse().ok()?, created.parse().ok()?, known) {
            Ok(Some(text)) => format!("Undone ✅ No longer a rule: {}", one_line(&text)),
            Ok(None) => "This rule has already been undone or changed.".into(),
            Err(e) => format!("I couldn't undo it: {e:#}"),
        })
    }

    /// The owner said whether a rule still holds.
    fn answered(&self, data: &str, drop: bool) -> Option<String> {
        let mut numbers = data.split(':').map(|n| n.parse::<i64>().ok());
        let (id, created, fact) = (numbers.next()??, numbers.next()??, numbers.next()??);
        Some(match self.db().settle_rule(id, created, fact, drop) {
            Ok(Some(text)) if drop => format!("Dropped ✅ No longer a rule: {}", one_line(&text)),
            Ok(Some(text)) => format!("Kept ✅ This rule still holds: {}", one_line(&text)),
            Ok(None) => "This has already been settled, or changed since.".into(),
            Err(e) => format!("I couldn't change it: {e:#}"),
        })
    }

    /// Asks the owner to tidy up, if an agent's rules no longer fit.
    pub fn rules_note(&self, agent: &str) -> anyhow::Result<Option<String>> {
        let rules = self.db().rules(agent)?;
        if fit(&rules) {
            return Ok(None);
        }
        let list: String = rules.iter().map(|f| format!("• {}\n", one_line(&f.text))).collect();
        Ok(Some(format!(
            "📌 I have more rules from you than fit into each message, so I may miss one. Which can I merge or remove?\n\n{list}"
        )))
    }
}
