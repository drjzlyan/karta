//! One note a day about what changed. Until the owner has it, `state` keeps only
//! the numbers of the facts, so that nothing forgotten is left there.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use karta_core::Notice;
use rusqlite::params;

use crate::Memory;
use crate::rules::{self, one_line};
use crate::store::{Fact, Row, Source, Store, newest};

/// So many of each kind fit into one note. The others wait for the next.
const MAX: usize = 10;

/// A note for the owner. Once it has arrived, [`Memory::changes_told`].
#[derive(Debug, Clone, PartialEq)]
pub struct Changes {
    pub text: String,
    keys: Vec<String>,
}

/// Two facts the owner should know about, and the entries that say so.
type Told = (Fact, Fact, Vec<String>);

/// The facts that replaced this one, one after the other.
fn versions(all: &HashMap<i64, Row>, id: i64) -> Vec<i64> {
    let mut found = vec![id];
    while let Some(next) = found.last().and_then(|id| all.get(id)).filter(|r| !r.active).and_then(|r| r.by) {
        if found.contains(&next) {
            break;
        }
        found.push(next);
    }
    found
}

impl Store {
    /// `kind`: `changed`, `kept` or `unsure`. See [`crate::SleepReport`].
    pub(crate) fn note(&self, kind: &str, old: i64, new: i64) -> anyhow::Result<()> {
        self.set_state(&format!("note:{kind}:{old}:{new}"), "")
    }

    /// Key, kind and the two facts.
    fn noted(&self) -> anyhow::Result<Vec<(String, String, i64, i64)>> {
        let mut st =
            self.db.prepare_cached("SELECT key FROM state WHERE key LIKE 'note:%' ORDER BY rowid")?;
        let keys: Vec<String> = st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        let parse = |key: String| {
            let mut p = key.split(':').skip(1);
            let (kind, old, new) = (p.next()?.to_string(), p.next()?.parse().ok()?, p.next()?.parse().ok()?);
            Some((key, kind, old, new))
        };
        Ok(keys.into_iter().filter_map(parse).collect())
    }
}

impl Memory {
    /// What changed since the last note that reached the owner. The texts are
    /// read now: what was changed again or forgotten since doesn't show up.
    pub fn changes_note(&self) -> anyhow::Result<Option<Changes>> {
        let db = self.db();
        let noted = db.noted()?;
        if noted.is_empty() {
            return Ok(None);
        }
        let all: HashMap<i64, Row> = db.rows(None)?.into_iter().map(|r| (r.fact.id, r)).collect();
        let now =
            |id: i64| newest(&all, id).and_then(|id| all.get(&id)).filter(|r| r.active).map(|r| &r.fact);
        let (mut changed, mut kept): (Vec<Told>, Vec<Told>) = Default::default();
        let mut keys = vec![];
        for (key, kind, old, new) in &noted {
            let key = || vec![key.clone()];
            if kind == "changed" {
                let is_changed = |k: &str| k == "changed";
                // One in the middle is told with the first.
                let middle = noted
                    .iter()
                    .any(|(_, k, o, n)| is_changed(k) && o != old && versions(&all, *n).contains(old));
                let first = all.get(old).filter(|r| !r.active).map(|r| &r.fact);
                let way = versions(&all, *old);
                let on_it = |(_, k, o, n): &&(String, String, i64, i64)| {
                    is_changed(k) && way.contains(o) && way.contains(n)
                };
                let with = noted.iter().filter(on_it).map(|(key, ..)| key.clone()).chain(key());
                match first.zip(now(*new)).filter(|(a, b)| a.id != b.id) {
                    Some(_) if middle => {}
                    // Changed, and changed back.
                    Some((a, b)) if a.text == b.text => keys.extend(with),
                    Some((a, b)) => changed.push((a.clone(), b.clone(), with.collect())),
                    None => keys.extend(key()),
                }
                continue;
            }
            // Those are asked one by one: `rule_questions`.
            if kind == "unsure" {
                continue;
            }
            let both = now(*old).zip(now(*new)).filter(|(a, b)| a.id != b.id);
            // The owner may have cleared it up themselves since.
            match both.filter(|(a, b)| b.from.source < a.from.source) {
                Some((a, b)) => kept.push((a.clone(), b.clone(), key())),
                None => keys.extend(key()),
            }
        }
        let mut text = String::new();
        let mut list = |intro: &str, pairs: Vec<Told>, line: &dyn Fn(&Fact, &Fact) -> String| {
            for (i, (old, new, told)) in pairs.into_iter().take(MAX).enumerate() {
                if i == 0 {
                    text.push_str(&format!("\n🌙 {intro}:\n"));
                }
                text.push_str(&line(&old, &new));
                keys.extend(told);
            }
        };
        let t = |f: &Fact| one_line(&f.text);
        list(
            "While tidying my memory I found things that changed. Tell me if I got one wrong",
            changed,
            &|old, new| format!("\n• was: {}\n  now: {}\n", t(old), t(new)),
        );
        list(
            "Something I read doesn't fit what I knew. I kept what I knew. Tell me if it changed",
            kept,
            &|old, new| {
                let from = match new.from.origin.as_str() {
                    "" if new.from.source == Source::Outside => "outside text",
                    "" => "an old message",
                    from => from,
                };
                format!("\n• I know: {}\n  I read: {} ({from})\n", t(old), t(new))
            },
        );
        drop(db);
        let changes = Changes { text: text.trim_start().into(), keys };
        if changes.text.is_empty() {
            self.changes_told(&changes)?;
            return Ok(None);
        }
        Ok(Some(changes))
    }

    /// Rules that something said later may have changed, each with a question
    /// for the owner. Once that has arrived, [`Memory::changes_told`].
    pub fn rule_questions(&self) -> anyhow::Result<Vec<(Notice, Changes)>> {
        // They may turn out to be settled.
        if self.asleep.load(Ordering::SeqCst) > 0 {
            return Ok(vec![]);
        }
        let db = self.db();
        let mut open: Vec<(i64, Vec<String>)> = vec![];
        for (key, _, rule, _) in db.noted()?.into_iter().filter(|(_, kind, ..)| kind == "unsure") {
            match open.iter_mut().find(|(id, _)| *id == rule) {
                Some((_, keys)) => keys.push(key),
                None => open.push((rule, vec![key])),
            }
        }
        let mut questions = vec![];
        for (rule, keys) in open {
            // The owner may have cleared it up themselves since.
            match db.doubted(rule)? {
                Some((rule, new)) => {
                    questions.push((rules::question(&rule, &new), Changes { text: String::new(), keys }))
                }
                None => keys.iter().try_for_each(|key| db.drop_state(key))?,
            }
        }
        Ok(questions)
    }

    /// It reached the owner. What came up since waits for the next one.
    pub fn changes_told(&self, c: &Changes) -> anyhow::Result<()> {
        let db = self.db();
        c.keys.iter().try_for_each(|key| db.drop_state(key))
    }
}

/// The number of a fact that is deleted may be used again.
pub(crate) fn forget(db: &rusqlite::Connection, id: i64) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM state WHERE key LIKE 'note:%:' || ?1 || ':%' OR key LIKE 'note:%:' || ?1",
        params![id],
    )?;
    Ok(())
}
