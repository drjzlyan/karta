//! Forgetting for good: finding every trace of something, and removing it from
//! the chats, the facts, the search and the copies made before upgrades.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use rusqlite::{Connection, TransactionBehavior, params};

use crate::Memory;
use crate::passages;
use crate::store::{
    EPISODE_COLS, Episode, FACT_COLS, Fact, NEXT_COL, Store, episode, forget_links, plain, row_to_fact,
};

/// What a removed message says from then on. Its row stays, so that numbers
/// aren't used again and the chat keeps its order.
pub const REMOVED: &str = "[removed at the owner's request]";

/// Everything that belongs to what is to be forgotten.
#[derive(Debug, Clone, Default)]
pub struct Traces {
    pub facts: Vec<Fact>,
    pub messages: Vec<Episode>,
    /// What only the copies made before upgrades still have.
    pub copies: usize,
    /// Chats with a summary that has the words. A list wouldn't help: the
    /// summaries are removed anyway, as they could say it in other words.
    pub summaries: usize,
    pub words: Vec<String>,
}

/// More can't be checked in one question.
const MAX_ITEMS: usize = 20;
/// Telegram shows 3,000 characters of a question.
const MAX_LIST: usize = 2_800;
const EXCERPT: usize = 120;

impl Traces {
    pub fn is_empty(&self) -> bool {
        self.facts.is_empty() && self.messages.is_empty() && self.copies == 0 && self.summaries == 0
    }

    /// "2 memories and 1 message"
    pub fn count(&self) -> String {
        let n = |n: usize, one: &str, more: &str| match n {
            0 => None,
            1 => Some(format!("1 {one}")),
            n => Some(format!("{n} {more}")),
        };
        let parts = [
            n(self.facts.len(), "memory", "memories"),
            n(self.messages.len(), "message", "messages"),
            n(self.copies, "old entry in Karta's copies", "old entries in Karta's copies"),
            n(self.summaries, "summary of a chat", "summaries of chats"),
        ];
        parts.into_iter().flatten().collect::<Vec<_>>().join(" and ")
    }

    /// What `agent` may know about, and the rest.
    pub fn split(self, agent: &str) -> (Self, Self) {
        let (facts, others_facts) =
            self.facts.into_iter().partition(|f| f.agent.is_empty() || f.agent == agent);
        let (messages, others_messages) = self.messages.into_iter().partition(|m| m.agent == agent);
        let others = Self {
            facts: others_facts,
            messages: others_messages,
            words: self.words.clone(),
            ..Default::default()
        };
        (Self { facts, messages, ..self }, others)
    }

    /// Changes with any of the texts.
    pub fn mark(&self) -> String {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut h = DefaultHasher::new();
        self.facts.iter().for_each(|f| (f.id, &f.text).hash(&mut h));
        self.messages.iter().for_each(|m| (m.id, &m.text).hash(&mut h));
        format!("{:016x}", h.finish())
    }

    /// Only those the owner was shown, when they had this `mark`.
    pub fn only(self, facts: &[i64], messages: &[i64], mark: &str) -> anyhow::Result<Self> {
        let facts: Vec<Fact> = self.facts.into_iter().filter(|f| facts.contains(&f.id)).collect();
        let messages: Vec<Episode> = self.messages.into_iter().filter(|m| messages.contains(&m.id)).collect();
        let only = Self { facts, messages, ..self };
        if only.mark() != mark {
            bail!("the list has changed in the meantime; look at it again");
        }
        Ok(only)
    }

    /// For the owner, who decides about each of them. An error if there are too
    /// many for that. `chat` is the one they are in.
    pub fn list(&self, chat: Option<&str>) -> anyhow::Result<String> {
        let too_many = || {
            anyhow::anyhow!(
                "{} match, which is more than your owner can check at once. Be more specific: use rarer words or a phrase",
                self.count()
            )
        };
        if self.facts.len() + self.messages.len() > MAX_ITEMS {
            return Err(too_many());
        }
        let lines: Vec<String> =
            self.items(chat).into_iter().enumerate().map(|(i, l)| format!("{}. {l}", i + 1)).collect();
        let list = lines.join("\n");
        if list.chars().count() > MAX_LIST {
            return Err(too_many());
        }
        Ok(list)
    }

    /// One line for each, the facts first.
    pub fn items(&self, chat: Option<&str>) -> Vec<String> {
        let words = &self.words;
        let facts = self.facts.iter().map(|f| {
            let whose = if f.agent.is_empty() { String::new() } else { format!(" of {}", f.agent) };
            format!("Memory{whose} ({}): {}", Memory::day(f.created), excerpt(&f.text, words))
        });
        let messages = self.messages.iter().map(|m| {
            let who = match (m.role.as_str(), &m.typed) {
                ("assistant", _) => m.agent.clone(),
                (_, Some(_)) if chat == Some(m.conversation.as_str()) => format!("You to {}", m.agent),
                // There may be several.
                (_, Some(_)) => format!("Owner to {}", m.agent),
                _ => format!("Message to {}", m.agent),
            };
            let length = m.text.chars().count();
            let whole = if length > EXCERPT {
                format!(" (the whole message, {length} characters)")
            } else {
                String::new()
            };
            format!("{who} ({}): {}{whole}", Memory::day(m.ts), excerpt(&m.text, words))
        });
        let copies = (self.copies > 0).then(|| {
            format!("{} more with these words, only in Karta's copies from before an upgrade", self.copies)
        });
        let summaries = match self.summaries {
            0 => None,
            1 => Some("A summary of a chat has".to_string()),
            n => Some(format!("{n} summaries of chats have")),
        };
        let summaries = summaries.map(|s| format!("{s} these words. All saved summaries are removed"));
        facts.chain(messages).chain(copies).chain(summaries).collect()
    }
}

/// The part of `text` around the first of `words`, on one line.
fn excerpt(text: &str, words: &[String]) -> String {
    let text: Vec<&str> = text.split_whitespace().collect();
    let text: Vec<char> = text.join(" ").chars().collect();
    if text.len() <= EXCERPT {
        return text.into_iter().collect();
    }
    let lower: Vec<char> = text.iter().map(|c| c.to_lowercase().next().unwrap_or(*c)).collect();
    let first = |w: &String| {
        let w: Vec<char> = w.trim().to_lowercase().chars().collect();
        lower.windows(w.len().max(1)).position(|part| part == w)
    };
    let at = words.iter().find_map(first).unwrap_or(0);
    let start = at.saturating_sub(EXCERPT / 3).min(text.len() - EXCERPT);
    let end = start + EXCERPT;
    let dots = |there: bool| if there { "…" } else { "" };
    let part: String = text[start..end].iter().collect();
    format!("{}{part}{}", dots(start > 0), dots(end < text.len()))
}

/// Which files in `places` have one of `words`, and whether all were looked at.
pub fn still_mentioned(places: &[PathBuf], words: &[String]) -> (Vec<String>, bool) {
    const MAX_FILES: usize = 2_000;
    const MAX_SIZE: u64 = 1_000_000;
    // Large, and made by programs.
    const SKIP: &[&str] = &[".git", "node_modules", "target", ".venv"];
    let (mut found, mut all, mut looked) = (vec![], true, 0);
    let mut left: Vec<(PathBuf, String)> = places
        .iter()
        .rev()
        .filter_map(|p| Some((p.clone(), p.file_name()?.to_string_lossy().into_owned())))
        .collect();
    while let Some((path, name)) = left.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&path) else { continue };
        if meta.is_dir() {
            let mut inside: Vec<_> = std::fs::read_dir(&path).into_iter().flatten().flatten().collect();
            inside.sort_by_key(|f| std::cmp::Reverse(f.file_name()));
            for f in inside {
                let file = f.file_name().to_string_lossy().into_owned();
                if !SKIP.contains(&file.as_str()) {
                    left.push((f.path(), format!("{name}/{file}")));
                }
            }
        } else if meta.is_file() {
            looked += 1;
            if looked > MAX_FILES {
                all = false;
                break;
            }
            if meta.len() > MAX_SIZE {
                all = false;
                continue;
            }
            match std::fs::read(&path) {
                Ok(bytes) if mentions(&String::from_utf8_lossy(&bytes), words) => found.push(name),
                Ok(_) => {}
                Err(_) => all = false,
            }
        }
    }
    (found, all)
}

/// Text as it is compared: only letters and digits count, whole words only.
/// Scripts without spaces have no words to go by.
struct Words(String);

impl Words {
    fn new(s: &str) -> anyhow::Result<Self> {
        let w = Self(plain(s));
        if w.0.chars().filter(|c| *c != ' ').count() < 3 && !w.unspaced() {
            bail!("`{}` is too short to look for; use a longer word or a phrase", s.trim());
        }
        Ok(w)
    }

    fn unspaced(&self) -> bool {
        self.0.chars().any(|c| c >= '\u{2e80}')
    }

    /// `text` is already plain.
    fn are_in(&self, text: &str) -> bool {
        if self.unspaced() {
            return text.contains(&self.0);
        }
        format!(" {text} ").contains(&format!(" {} ", self.0))
    }
}

/// What to look for: words the agent or the owner named.
fn parse(words: &[String]) -> anyhow::Result<Vec<Words>> {
    words.iter().map(|w| Words::new(w)).collect()
}

/// Does `text` contain one of `words`?
pub fn mentions(text: &str, words: &[String]) -> bool {
    let text = plain(text);
    parse(words).unwrap_or_default().iter().any(|w| w.are_in(&text))
}

impl Store {
    /// The facts with these numbers or words, with their older and newer
    /// versions; the messages with the words or a fact's quote; and what an
    /// agent answered to a quoted one. Of all agents.
    pub fn traces(&self, ids: &[i64], names: &[String]) -> anyhow::Result<Traces> {
        let words = parse(names)?;
        let named = |text: &str| {
            let text = plain(text);
            words.iter().any(|w| w.are_in(&text))
        };

        let mut st = self.db.prepare(&format!(
            "SELECT {FACT_COLS}, f.replaced_by,
             (SELECT group_concat(name, ', ') FROM entities WHERE fact = f.id) FROM facts f ORDER BY f.id"
        ))?;
        let all: Vec<(Fact, Option<i64>, Option<String>)> = st
            .query_map([], |r| Ok((row_to_fact(r)?, r.get(NEXT_COL)?, r.get(NEXT_COL + 1)?)))?
            .collect::<Result<_, _>>()?;
        if let Some(id) = ids.iter().find(|id| !all.iter().any(|(f, ..)| f.id == **id)) {
            bail!("no fact #{id}");
        }
        let mut wanted: HashSet<i64> = ids.iter().copied().collect();
        wanted.extend(
            all.iter()
                .filter(|(f, _, about)| {
                    named(&f.text) || named(&f.from.quote) || about.as_deref().is_some_and(named)
                })
                .map(|(f, ..)| f.id),
        );
        loop {
            let before = wanted.len();
            for (f, by, _) in &all {
                if let Some(by) = by
                    && (wanted.contains(&f.id) || wanted.contains(by))
                {
                    wanted.extend([f.id, *by]);
                }
            }
            if wanted.len() == before {
                break;
            }
        }
        let facts: Vec<Fact> = all.into_iter().map(|(f, ..)| f).filter(|f| wanted.contains(&f.id)).collect();

        // A short quote like "yes" could be anywhere.
        let quotes: Vec<String> =
            facts.iter().map(|f| plain(&f.from.quote)).filter(|q| q.chars().count() >= 10).collect();
        let mut st = self.db.prepare("SELECT fact, episode FROM sources")?;
        let links =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<(i64, i64)>, _>>()?;
        let linked: HashSet<i64> =
            links.into_iter().filter(|(f, _)| wanted.contains(f)).map(|(_, m)| m).collect();
        let mut st = self.db.prepare(&format!(
            "SELECT {EPISODE_COLS} FROM episodes e ORDER BY e.agent, e.conversation, e.id"
        ))?;
        let mut messages = vec![];
        // The conversation in which the last message was quoted by a fact.
        let mut quoted: Option<(String, String)> = None;
        for m in st.query_map([], episode)? {
            let m = m?;
            let typed = m.typed.as_deref().map(plain);
            let place = (m.agent.clone(), m.conversation.clone());
            let answers = m.role == "assistant" && quoted.as_ref() == Some(&place);
            let is_quoted = linked.contains(&m.id)
                || typed.is_some_and(|t| quotes.iter().any(|q| t.contains(q.as_str())));
            let found = is_quoted || answers || named(&m.text) || m.typed.as_deref().is_some_and(named);
            quoted = is_quoted.then_some(place);
            if found && m.text != REMOVED {
                messages.push(m);
            }
        }
        messages.sort_by_key(|m| m.id);
        let mut t = Traces { facts, messages, words: names.to_vec(), ..Default::default() };
        t.summaries = summaries_with(&self.db, &words)?;
        for copy in self.copies() {
            let db = Connection::open(&copy)?;
            let (facts, messages) =
                named_in_copy(&db, &words).with_context(|| format!("reading the copy {}", copy.display()))?;
            t.summaries += summaries_with(&db, &words)?;
            t.copies += facts.iter().filter(|k| !t.facts.iter().any(|f| (f.id, f.created) == **k)).count();
            t.copies += messages.iter().filter(|k| !t.messages.iter().any(|m| (m.id, m.ts) == **k)).count();
        }
        Ok(t)
    }

    /// Remove exactly these, or nothing if one of them has changed. Then
    /// [`Store::clean`] is needed.
    pub fn remove(&mut self, t: &Traces) -> anyhow::Result<()> {
        // First, as a failure here must not leave them behind unnoticed.
        for copy in self.copies() {
            remove_from_copy(&copy, t)
                .with_context(|| format!("removing it from the copy {}", copy.display()))?;
        }
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for f in &t.facts {
            if tx.execute("DELETE FROM facts WHERE id=? AND text=?", params![f.id, f.text])? == 0 {
                bail!("the memory #{} has changed in the meantime; nothing was removed", f.id);
            }
            forget_links(&tx, f.id)?;
        }
        for m in &t.messages {
            let n = tx.execute(
                "UPDATE episodes SET text=?1, typed=NULL WHERE id=?2 AND text=?3",
                params![REMOVED, m.id, m.text],
            )?;
            if n == 0 {
                bail!("a message has changed in the meantime; nothing was removed");
            }
            tx.execute("DELETE FROM episodes_fts WHERE rowid=?", [m.id])?;
            tx.execute("DELETE FROM sources WHERE episode=?", [m.id])?;
            passages::forget(&tx, m.id)?;
        }
        // Each could say it in other words.
        tx.execute("DELETE FROM summaries", [])?;
        tx.execute(
            "INSERT INTO state VALUES('forgets', '1') ON CONFLICT(key) DO UPDATE SET value = value + 1",
            [],
        )?;
        tx.execute("INSERT OR REPLACE INTO state VALUES('clean', 'needed')", [])?;
        tx.commit()?;
        Ok(())
    }

    /// How often something was removed. Whoever loaded a chat before the last
    /// time has to load it again.
    pub fn forgets(&self) -> anyhow::Result<u64> {
        Ok(self.get_state("forgets")?.and_then(|s| s.parse().ok()).unwrap_or(0))
    }

    pub fn needs_cleaning(&self) -> anyhow::Result<bool> {
        Ok(self.get_state("clean")?.is_some())
    }

    /// Overwrite what is left of removed things in the files. `false` if someone
    /// else is using the database; then it has to be done later.
    pub fn clean(&self) -> anyhow::Result<bool> {
        // Everyone waits for this, and it is tried again.
        self.db.busy_timeout(std::time::Duration::from_millis(500))?;
        let done = self.try_to_clean();
        self.db.busy_timeout(std::time::Duration::from_secs(5))?;
        done
    }

    fn try_to_clean(&self) -> anyhow::Result<bool> {
        let busy = |e: &rusqlite::Error| {
            matches!(
                e.sqlite_error_code(),
                Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
            )
        };
        // The search index keeps the words of removed rows until its parts are merged.
        let work = "INSERT INTO episodes_fts(episodes_fts) VALUES('optimize');
                    INSERT INTO facts_fts(facts_fts) VALUES('optimize');
                    VACUUM;";
        match self.db.execute_batch(work) {
            Err(e) if busy(&e) => return Ok(false),
            done => done?,
        }
        // This still counts as unfinished until the old pages are gone.
        match self.db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get::<_, i64>(0)) {
            Ok(0) => {}
            Ok(_) => return Ok(false),
            Err(e) if busy(&e) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
        self.db.execute("DELETE FROM state WHERE key='clean'", [])?;
        Ok(true)
    }
}

/// How many summaries have one of `words`. Older copies have none.
fn summaries_with(db: &Connection, words: &[Words]) -> anyhow::Result<usize> {
    if words.is_empty() || !db.table_exists(None, "summaries")? {
        return Ok(0);
    }
    let mut st = db.prepare("SELECT text FROM summaries")?;
    let texts = st.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
    Ok(texts.iter().map(|t| plain(t)).filter(|t| words.iter().any(|w| w.are_in(t))).count())
}

/// The number and second of a row. They stay when its text changes.
type Key = (i64, i64);

/// The facts and messages of a copy that have one of `words`. It may be older
/// than some columns, and have what was deleted or changed since.
fn named_in_copy(db: &Connection, words: &[Words]) -> anyhow::Result<(Vec<Key>, Vec<Key>)> {
    if words.is_empty() {
        return Ok((vec![], vec![]));
    }
    let find = |sql: &str| -> anyhow::Result<Vec<Key>> {
        let mut found = vec![];
        let mut st = db.prepare(sql)?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let text = plain(&r.get::<_, String>(2)?);
            if words.iter().any(|w| w.are_in(&text)) {
                found.push((r.get(0)?, r.get(1)?));
            }
        }
        Ok(found)
    };
    let quote = if db.column_exists(None, "facts", "quote")? { "quote" } else { "''" };
    let typed = if db.column_exists(None, "episodes", "typed")? { "COALESCE(typed, '')" } else { "''" };
    let about = "COALESCE((SELECT group_concat(name, ' . ') FROM entities WHERE fact = facts.id), '')";
    Ok((
        find(&format!("SELECT id, created, text || ' . ' || {quote} || ' . ' || {about} FROM facts"))?,
        find(&format!("SELECT id, ts, text || ' . ' || {typed} FROM episodes"))?,
    ))
}

fn remove_from_copy(path: &Path, t: &Traces) -> anyhow::Result<()> {
    let made = std::fs::metadata(path)?.modified()?;
    let mut db = Connection::open(path)?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    db.execute_batch("PRAGMA secure_delete = ON")?;
    let typed = db.column_exists(None, "episodes", "typed")?;
    let (mut facts, mut messages) = named_in_copy(&db, &parse(&t.words)?)?;
    facts.extend(t.facts.iter().map(|f| (f.id, f.created)));
    messages.extend(t.messages.iter().map(|m| (m.id, m.ts)));
    let summaries = db.table_exists(None, "summaries")?;
    let tx = db.transaction()?;
    if summaries {
        tx.execute("DELETE FROM summaries", [])?;
    }
    for (id, created) in facts {
        if tx.execute("DELETE FROM facts WHERE id=? AND created=?", [id, created])? > 0 {
            forget_links(&tx, id)?;
        }
    }
    for (id, ts) in messages {
        if tx.execute("UPDATE episodes SET text=? WHERE id=? AND ts=?", params![REMOVED, id, ts])? > 0 {
            tx.execute("DELETE FROM episodes_fts WHERE rowid=?", [id])?;
            passages::forget(&tx, id)?;
            if typed {
                tx.execute("UPDATE episodes SET typed=NULL WHERE id=?", [id])?;
            }
        }
    }
    tx.commit()?;
    // Always: the last time may have been cut off before this.
    db.execute_batch(
        "INSERT INTO episodes_fts(episodes_fts) VALUES('optimize');
         INSERT INTO facts_fts(facts_fts) VALUES('optimize');
         VACUUM;",
    )?;
    drop(db);
    // Or it would be kept for another 30 days.
    std::fs::File::options().write(true).open(path)?.set_modified(made)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::{Duration, SystemTime};

    use karta_core::hooks::{Said, Summary};
    use karta_core::llm::Role;
    use rusqlite::Connection;

    use super::*;
    use crate::store::{NewFact, Provenance, Source};

    const CHAT: &str = "telegram:1";

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("memory.db")).unwrap();
        (d, s)
    }

    fn owner(s: &mut Store, agent: &str, text: &str) {
        s.add_episode(agent, CHAT, Said { role: Role::User, text, typed: Some(text), outside: None })
            .unwrap();
    }

    fn reply(s: &mut Store, agent: &str, text: &str) {
        s.add_episode(agent, CHAT, Said { role: Role::Assistant, text, typed: None, outside: Some("a.com") })
            .unwrap();
    }

    fn fact(s: &mut Store, agent: &str, text: &str, quote: &str) -> i64 {
        let from = Provenance { source: Source::Owner, quote: quote.into(), ..Default::default() };
        s.add_fact(&NewFact {
            agent: agent.into(),
            text: text.into(),
            importance: 3.0,
            from,
            ..Default::default()
        })
        .unwrap()
    }

    fn texts(t: &Traces) -> Vec<&str> {
        t.messages.iter().map(|m| m.text.as_str()).collect()
    }

    fn words(w: &[&str]) -> Vec<String> {
        w.iter().map(|w| w.to_string()).collect()
    }

    /// The storage unit from the memory test, between two other messages.
    fn unit(s: &mut Store) -> i64 {
        owner(s, "a", "Good morning to you");
        owner(s, "a", "I also rented a storage unit. The code there is 5093.");
        reply(s, "a", "Storage unit, code 5093. Got it.");
        owner(s, "a", "Thanks, see you tomorrow");
        fact(s, "", "The code of the owner's storage unit is 5093", "The code there is 5093")
    }

    #[test]
    fn finds_the_message_the_reply_and_the_fact() {
        let (_d, mut s) = store();
        let id = unit(&mut s);
        let t = s.traces(&[id], &[]).unwrap();
        assert_eq!(t.facts.iter().map(|f| f.id).collect::<Vec<_>>(), [id]);
        assert_eq!(
            texts(&t),
            ["I also rented a storage unit. The code there is 5093.", "Storage unit, code 5093. Got it."]
        );
        assert!(s.traces(&[id + 1], &[]).unwrap_err().to_string().contains("no fact"));
    }

    #[test]
    fn finds_other_messages_by_word() {
        let (_d, mut s) = store();
        owner(&mut s, "a", "I don't want to accuse WANNES, of something.");
        owner(&mut s, "a", "We drove through Wannesberg");
        owner(&mut s, "a", "the hall in the old town");
        let id = fact(&mut s, "", "The owner suspects Wannes", "");
        let t = s.traces(&[], &words(&["Wannes"])).unwrap();
        assert_eq!(texts(&t), ["I don't want to accuse WANNES, of something."]);
        assert_eq!(t.facts[0].id, id);
        // A phrase counts as a whole.
        assert_eq!(texts(&s.traces(&[], &words(&["old town"])).unwrap()), ["the hall in the old town"]);
        assert!(s.traces(&[], &words(&["town old"])).unwrap().messages.is_empty());
    }

    #[test]
    fn finds_words_in_scripts_without_spaces() {
        let (_d, mut s) = store();
        owner(&mut s, "a", "我给他买了望远镜作为礼物");
        assert_eq!(s.traces(&[], &words(&["望远镜"])).unwrap().messages.len(), 1);
    }

    #[test]
    fn finds_older_versions() {
        let (_d, mut s) = store();
        let ids: Vec<i64> =
            ["Lives in Leuven", "Lives in Ghent", "Lives in Bruges"].map(|t| fact(&mut s, "", t, "")).into();
        s.supersede(ids[0], ids[1], 5).unwrap();
        s.merge(ids[1], ids[2]).unwrap();
        for id in &ids {
            let found = s.traces(&[*id], &[]).unwrap();
            assert_eq!(found.facts.iter().map(|f| f.id).collect::<Vec<_>>(), ids);
        }
        // A number that is used again doesn't join two stories.
        s.delete("", ids[2]).unwrap();
        let new = fact(&mut s, "", "Likes tea", "");
        assert_eq!(s.traces(&[new], &[]).unwrap().facts.len(), 1);
    }

    #[test]
    fn a_short_answer_is_found_by_its_link() {
        let (_d, mut s) = store();
        owner(&mut s, "a", "yes");
        reply(&mut s, "a", "Fine, the gift is a telescope then.");
        owner(&mut s, "a", "yes");
        let from = Provenance { source: Source::Owner, quote: "yes".into(), ..Default::default() };
        let new = NewFact {
            text: "Joris gets a present".into(),
            importance: 3.0,
            from,
            heard_in: Some(1),
            ..Default::default()
        };
        let id = s.add_fact(&new).unwrap();
        let t = s.traces(&[id], &[]).unwrap();
        assert_eq!(texts(&t), ["yes", "Fine, the gift is a telescope then."]);
        s.remove(&t).unwrap();
        assert_eq!(s.db.query_row("SELECT count(*) FROM sources", [], |r| r.get::<_, i64>(0)).unwrap(), 0);
    }

    #[test]
    fn the_copy_of_the_last_version_is_cleaned_too() {
        let (d, mut s) = store();
        let id = unit(&mut s);
        s.db.execute("VACUUM INTO ?", [d.path().join("memory.v1.db").to_string_lossy()]).unwrap();
        s.remove(&s.traces(&[id], &words(&["5093"])).unwrap()).unwrap();
        s.clean().unwrap();
        assert_eq!(in_files(d.path(), "5093"), [""; 0]);
        assert_eq!(in_files(d.path(), "good morning").len(), 2);
    }

    #[test]
    fn finds_it_for_all_agents() {
        let (_d, mut s) = store();
        owner(&mut s, "b", "The telescope is at Joris's place");
        fact(&mut s, "b", "A telescope is hidden", "");
        let t = s.traces(&[], &words(&["telescope"])).unwrap();
        assert_eq!((t.facts.len(), t.messages[0].agent.as_str()), (1, "b"));
    }

    #[test]
    fn short_words_and_short_quotes_find_nothing() {
        let (_d, mut s) = store();
        owner(&mut s, "a", "yes");
        let id = fact(&mut s, "", "The owner agreed", "yes");
        assert!(s.traces(&[id], &[]).unwrap().messages.is_empty());
        for w in ["at", " .5 ", ""] {
            assert!(s.traces(&[], &words(&[w])).is_err(), "{w}");
        }
    }

    fn in_files(dir: &Path, word: &str) -> Vec<String> {
        let files = std::fs::read_dir(dir).unwrap().flatten();
        files
            .filter(|f| {
                let bytes = std::fs::read(f.path()).unwrap().to_ascii_lowercase();
                bytes.windows(word.len()).any(|w| w == word.as_bytes())
            })
            .map(|f| f.file_name().to_string_lossy().into_owned())
            .collect()
    }

    fn indexed(s: &Store, word: &str) -> i64 {
        ["episodes_fts", "facts_fts"]
            .iter()
            .map(|t| {
                s.db.execute_batch(&format!(
                    "DROP TABLE IF EXISTS temp.v; CREATE VIRTUAL TABLE temp.v USING fts5vocab('main', '{t}', 'row')"
                ))
                .unwrap();
                s.db.query_row("SELECT count(*) FROM temp.v WHERE term = ?", [word], |r| r.get::<_, i64>(0)).unwrap()
            })
            .sum()
    }

    #[test]
    fn nothing_is_left_in_the_files() {
        let (d, mut s) = store();
        for i in 0..300 {
            owner(&mut s, "a", &format!("message {i} about oak, wax and glue"));
        }
        let id = unit(&mut s);
        assert!(!in_files(d.path(), "5093").is_empty());
        assert_eq!(indexed(&s, "5093"), 2);
        let t = s.traces(&[id], &[]).unwrap();
        s.remove(&t).unwrap();
        assert!(s.clean().unwrap());
        assert_eq!(indexed(&s, "5093"), 0);
        assert!(s.traces(&[], &words(&["5093"])).unwrap().messages.is_empty());
        // Also while Karta is running, and not only after it closed the file.
        assert_eq!(in_files(d.path(), "5093"), Vec::<String>::new());
        drop(s);
        assert_eq!(in_files(d.path(), "5093"), Vec::<String>::new());
        let s = Store::open(&d.path().join("memory.db")).unwrap();
        assert_eq!(s.search_episodes("a", "oak", 500, None).unwrap().len(), 300);
    }

    #[test]
    fn the_chat_keeps_its_order() {
        let (_d, mut s) = store();
        let id = unit(&mut s);
        let t = s.traces(&[id], &[]).unwrap();
        assert_eq!(s.forgets().unwrap(), 0);
        s.remove(&t).unwrap();
        assert_eq!(s.forgets().unwrap(), 1);
        let chat: Vec<String> =
            s.recent("a", CHAT, 30, 0).unwrap().into_iter().map(|(_, m)| m.content).collect();
        assert_eq!(chat, ["Good morning to you", REMOVED, REMOVED, "Thanks, see you tomorrow"]);
        assert_eq!(s.outside("a", CHAT).unwrap().as_deref(), Some("a.com"));
        assert!(s.owner_said("a", CHAT, "The code there is 5093").unwrap().is_none());
    }

    #[test]
    fn searches_leave_out_what_the_agent_still_sees() {
        let (_d, mut s) = store();
        let found = |s: &Store, chat: Option<&str>| {
            let found = s.search_episodes("a", "varnish", 50, chat.map(|c| (c, 0))).unwrap();
            found.into_iter().map(|e| e.text).collect::<Vec<_>>()
        };
        let days_ago = |s: &mut Store, days: i64| {
            let sql = "UPDATE episodes SET ts = ts - ? WHERE id = (SELECT MAX(id) FROM episodes)";
            s.db.execute(sql, [days * 86_400]).unwrap();
        };
        owner(&mut s, "a", "varnish of May");
        days_ago(&mut s, 60);
        // The same chat never ends, so older messages must be found.
        for i in 0..10 {
            owner(&mut s, "a", &format!("varnish {i}"));
        }
        assert_eq!(found(&s, Some(CHAT)), ["varnish of May"]);
        assert_eq!(found(&s, Some("web:1")).len(), 11);
        // After a summary the agent has only the last one word for word.
        let last = s.last_episode("a", CHAT).unwrap();
        assert_eq!(s.search_episodes("a", "varnish", 50, Some((CHAT, last))).unwrap().len(), 10);
        assert_eq!(found(&s, None).len(), 11);
        s.clear("a", CHAT).unwrap();
        assert_eq!(found(&s, Some(CHAT)).len(), 11, "after a reset the agent doesn't see them any more");
        owner(&mut s, "a", "varnish of last week");
        days_ago(&mut s, 8);
        owner(&mut s, "a", "which varnish was it?");
        assert_eq!(found(&s, Some(CHAT)).len(), 12);

        let t = s.traces(&[], &words(&["varnish of May"])).unwrap();
        s.remove(&t).unwrap();
        assert_eq!(found(&s, Some(CHAT)).len(), 11);
    }

    #[test]
    fn a_changed_memory_is_left_alone() {
        let (_d, mut s) = store();
        let id = unit(&mut s);
        let t = s.traces(&[id], &[]).unwrap();
        s.edit(id, "The unit is gone", 3.0, false).unwrap();
        let e = s.remove(&t).unwrap_err().to_string();
        assert!(e.contains(&format!("#{id}")), "{e}");
        assert_eq!(s.traces(&[], &words(&["5093"])).unwrap().messages.len(), 2, "all or nothing");
        assert_eq!(s.forgets().unwrap(), 0);
    }

    #[test]
    fn copies_are_cleaned_too() {
        let (d, mut s) = store();
        let id = unit(&mut s);
        // As it was before the first upgrade, with an older wording.
        let copy = d.path().join("memory.v0.db");
        let gone = fact(&mut s, "", "The gate has 5093, too", "");
        s.db.execute("VACUUM INTO ?", [copy.to_str().unwrap()]).unwrap();
        s.delete("", gone).unwrap();
        let old = Connection::open(&copy).unwrap();
        old.execute_batch(
            "ALTER TABLE episodes DROP COLUMN typed; ALTER TABLE episodes DROP COLUMN outside;
             ALTER TABLE facts DROP COLUMN source; ALTER TABLE facts DROP COLUMN origin;
             ALTER TABLE facts DROP COLUMN quote; UPDATE facts SET text = 'code 5093, I think' WHERE id = 1; PRAGMA user_version = 0;",
        )
        .unwrap();
        drop(old);
        let then = SystemTime::now() - Duration::from_secs(20 * 86_400);
        std::fs::File::options().write(true).open(&copy).unwrap().set_modified(then).unwrap();
        let t = s.traces(&[id], &words(&["5093"])).unwrap();
        assert_eq!(t.copies, 1, "the one deleted since");
        s.remove(&t).unwrap();
        assert!(s.clean().unwrap());
        assert_eq!(in_files(d.path(), "5093"), Vec::<String>::new());
        assert_eq!(s.traces(&[], &words(&["5093"])).unwrap().copies, 0);
        let age = std::fs::metadata(&copy).unwrap().modified().unwrap().elapsed().unwrap();
        assert!(age > Duration::from_secs(19 * 86_400), "{age:?}");
        let old = Connection::open(&copy).unwrap();
        let left: i64 = old.query_row("SELECT count(*) FROM episodes", [], |r| r.get(0)).unwrap();
        assert_eq!(left, 4);
    }

    #[test]
    fn only_what_was_shown_is_removed() {
        let (_d, mut s) = store();
        let id = unit(&mut s);
        let shown = s.traces(&[id], &[]).unwrap();
        let ids: Vec<i64> = shown.messages.iter().map(|m| m.id).collect();
        owner(&mut s, "a", "5093 again");
        let now = |s: &Store| s.traces(&[id], &words(&["5093"])).unwrap();
        assert_eq!(now(&s).only(&[id], &ids, &shown.mark()).unwrap().messages.len(), 2);
        assert!(now(&s).only(&[id], &ids[..1], &shown.mark()).is_err());
        s.edit(id, "The code 5093 is Joris's", 3.0, false).unwrap();
        assert!(now(&s).only(&[id], &ids, &shown.mark()).is_err(), "it says something else now");
    }

    fn summary(text: &str, upto: i64) -> Summary {
        Summary { text: text.into(), upto, outside: None }
    }

    #[test]
    fn forgetting_removes_all_summaries() {
        let (d, mut s) = store();
        let id = unit(&mut s);
        assert!(
            s.save_summary("a", CHAT, &summary("The locker opens with fifty-ninety-three", 3), 0, 0).unwrap()
        );
        assert!(s.save_summary("b", "telegram:2", &summary("Talked about a violin", 2), 0, 0).unwrap());
        // As a copy made before a later upgrade will be.
        let copy = d.path().join("memory.v3.db");
        s.db.execute("VACUUM INTO ?", [copy.to_str().unwrap()]).unwrap();
        let t = s.traces(&[id], &[]).unwrap();
        s.remove(&t).unwrap();
        assert_eq!(s.summary("a", CHAT).unwrap(), None);
        assert_eq!(s.summary("b", "telegram:2").unwrap(), None);
        // From a turn that began before.
        assert!(!s.save_summary("a", CHAT, &summary("5093", 4), 0, 0).unwrap());
        assert!(s.save_summary("a", CHAT, &summary("fine", 4), 1, 0).unwrap());
        assert!(s.clean().unwrap());
        for word in ["fifty-ninety", "violin", "5093"] {
            assert_eq!(in_files(d.path(), word), Vec::<String>::new(), "{word}");
        }
    }

    #[test]
    fn a_word_only_in_a_summary_is_a_trace() {
        let (_d, mut s) = store();
        owner(&mut s, "a", "What does the page say?");
        s.save_summary("a", CHAT, &summary("The page says 5093", 1), 0, 0).unwrap();
        let find = |s: &Store| s.traces(&[], &words(&["5093"])).unwrap();
        let (own, others) = find(&s).split("a");
        assert!(!own.is_empty() && others.is_empty());
        assert_eq!((own.summaries, own.count().as_str()), (1, "1 summary of a chat"));
        assert_eq!(
            own.list(None).unwrap(),
            "1. A summary of a chat has these words. All saved summaries are removed"
        );
        s.save_summary("b", CHAT, &summary("5093!", 1), 0, 0).unwrap();
        assert_eq!(find(&s).count(), "2 summaries of chats");
        let t = find(&s);
        s.remove(&t).unwrap();
        assert!(find(&s).is_empty());
        assert!(s.traces(&[], &words(&["page"])).unwrap().summaries == 0);
    }

    #[test]
    fn an_older_program_forgot_something() {
        let (_d, mut s) = store();
        owner(&mut s, "a", "hello");
        s.save_summary("a", CHAT, &summary("x", 1), 0, 0).unwrap();
        s.db.execute("INSERT INTO state VALUES('forgets', '1')", []).unwrap();
        assert_eq!(s.summary("a", CHAT).unwrap(), None);
    }

    #[test]
    fn a_busy_database_is_cleaned_later() {
        let (d, mut s) = store();
        let id = unit(&mut s);
        let reader = Connection::open(d.path().join("memory.db")).unwrap();
        reader.execute_batch("BEGIN; SELECT count(*) FROM episodes;").unwrap();
        let t = s.traces(&[id], &[]).unwrap();
        s.remove(&t).unwrap();
        assert!(!s.clean().unwrap());
        assert!(s.needs_cleaning().unwrap());
        reader.execute_batch("COMMIT").unwrap();
        assert!(s.clean().unwrap());
        assert!(!s.needs_cleaning().unwrap());
        assert_eq!(in_files(d.path(), "5093"), Vec::<String>::new());
    }
}
