//! The owner's rules: instructions for everything the agents do, in front of
//! them with every message. Only the owner makes one, in their own words.

use karta_core::{Button, Notice};

use crate::store::{Fact, Provenance, Source, plain};
use crate::{Memory, NewFact};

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

fn one_line(text: &str) -> String {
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
pub(crate) fn list(mut rules: Vec<Fact>, first: &[i64]) -> (String, Vec<i64>) {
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
    rules.iter().for_each(|f| out.push_str(&line(f)));
    let more = all - rules.len();
    if more > 0 {
        let s = if more == 1 { "" } else { "s" };
        out.push_str(&format!(
            "There {} {more} more rule{s} that don't fit here. Look with `recall` for one about what you are doing.\n",
            if more == 1 { "is" } else { "are" }
        ));
    }
    (format!("{out}\n"), rules.iter().map(|f| f.id).collect())
}

/// May this be a rule? Else why not, for the agent.
pub(crate) fn check(text: &str, from: &Provenance, outside: bool) -> Result<(), &'static str> {
    // A page could use an "ok" that was about something else.
    let enough = !from.quote.is_empty() && (!outside || plain(&from.quote).chars().count() >= 10);
    if from.source != Source::Owner || !enough {
        return Err(
            "only your owner makes rules: call this again with their exact words in `quote`, a whole sentence. If they \
                    didn't say it, ask them, or leave out `rule`",
        );
    }
    if text.chars().count() > MAX_RULE {
        return Err(
            "too long for a rule, which every agent reads with every message: make it one short sentence",
        );
    }
    Ok(())
}

/// Tell the owner about new rules. `found`: they were facts until now.
pub fn notices(rules: &[Fact], found: bool) -> Vec<Notice> {
    let prefix = if found { "rf" } else { "ru" };
    let notice = |rules: &[Fact]| {
        let several = rules.len() > 1;
        let mut text = match (found, several) {
            (true, _) => "📌 I already knew these about you. From now on they are rules, which every agent sees with every message:\n".to_string(),
            (_, true) => "📌 New rules, from now on for every message:\n".into(),
            (_, false) => "📌 New rule, from now on for every message:\n".into(),
        };
        let mut buttons = vec![];
        for (i, f) in rules.iter().enumerate() {
            let n = if several { format!("{}", i + 1) } else { String::new() };
            let whose = if f.agent.is_empty() { String::new() } else { format!(" (only for {})", f.agent) };
            let said: String = one_line(&f.from.quote).chars().take(200).collect();
            let dot = if several { ". " } else { "" };
            text.push_str(&format!("\n{n}{dot}{}{whose}\nYou said: “{said}”\n", one_line(&f.text)));
            let label = format!("Undo {n}").trim_end().to_string();
            buttons.push(Button::Callback { label, data: format!("{prefix}:{}:{}", f.id, f.created) });
        }
        text.push_str("\nIf that's not what you meant, press Undo or tell me.");
        Notice { text, buttons: buttons.chunks(4).map(<[_]>::to_vec).collect(), photo: None }
    };
    // Telegram takes 4,096 characters.
    rules.chunks(6).map(notice).collect()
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

    pub(crate) async fn save_rule(&self, f: NewFact, shared: bool) -> anyhow::Result<i64> {
        self.save_new(NewFact { rule: true, ..f }, shared).await
    }

    /// The owner pressed a button. `None`: it isn't one of the memory's.
    pub fn pressed(&self, data: &str) -> Option<String> {
        let (found, rest) = match data.split_once(':')? {
            ("ru", rest) => (false, rest),
            ("rf", rest) => (true, rest),
            _ => return None,
        };
        let (id, created) = rest.split_once(':')?;
        Some(match self.db().undo_rule(id.parse().ok()?, created.parse().ok()?, found) {
            Ok(true) => "Undone ✅ It is no longer a rule.".into(),
            Ok(false) => "This rule has already been undone or changed.".into(),
            Err(e) => format!("I couldn't undo it: {e:#}"),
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
