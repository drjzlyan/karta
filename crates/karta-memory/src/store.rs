//! The SQLite store: episodes (what happened) and facts (what was learned),
//! with full-text search, vectors and an entity graph.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Context;
use karta_core::Clock;
use karta_core::hooks::{Said, Summary};
use karta_core::llm::{Message, Role};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

/// The first version. Later changes are in [`MIGRATIONS`].
const SCHEMA: &str = "
PRAGMA synchronous = NORMAL;
PRAGMA busy_timeout = 5000;
-- overwrite what is deleted
PRAGMA secure_delete = ON;
CREATE TABLE IF NOT EXISTS episodes(
  id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, agent TEXT NOT NULL,
  conversation TEXT NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL);
CREATE INDEX IF NOT EXISTS episodes_conv ON episodes(agent, conversation, id);
CREATE VIRTUAL TABLE IF NOT EXISTS episodes_fts USING fts5(text, tokenize='porter unicode61');
CREATE TABLE IF NOT EXISTS cleared(
  agent TEXT, conversation TEXT, upto INTEGER, PRIMARY KEY(agent, conversation));
-- agent = '' means shared by the whole team
CREATE TABLE IF NOT EXISTS facts(
  id INTEGER PRIMARY KEY, agent TEXT NOT NULL, text TEXT NOT NULL,
  importance REAL NOT NULL, strength REAL NOT NULL DEFAULT 1, uses INTEGER NOT NULL DEFAULT 0,
  created INTEGER NOT NULL, last_used INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'active', replaced_by INTEGER, embedding BLOB);
CREATE VIRTUAL TABLE IF NOT EXISTS facts_fts USING fts5(text, tokenize='porter unicode61');
CREATE TABLE IF NOT EXISTS entities(fact INTEGER NOT NULL, name TEXT NOT NULL, PRIMARY KEY(fact, name));
CREATE INDEX IF NOT EXISTS entities_name ON entities(name);
CREATE TABLE IF NOT EXISTS state(key TEXT PRIMARY KEY, value TEXT);
";

/// `user_version` counts how many of these a database has had.
const MIGRATIONS: &[&str] = &["
-- what the owner typed; NULL if Karta or a teammate wrote the message
ALTER TABLE episodes ADD COLUMN typed TEXT;
-- where outside text in the conversation came from; '' = none, NULL = not known
ALTER TABLE episodes ADD COLUMN outside TEXT;
ALTER TABLE facts ADD COLUMN source TEXT NOT NULL DEFAULT 'unknown';
ALTER TABLE facts ADD COLUMN origin TEXT NOT NULL DEFAULT '';
ALTER TABLE facts ADD COLUMN quote TEXT NOT NULL DEFAULT '';
", "
-- an instruction of the owner for everything the agents do; -1: they said it isn't one
ALTER TABLE facts ADD COLUMN rule INTEGER NOT NULL DEFAULT 0;
-- when it was said, if that isn't when it was saved
ALTER TABLE facts ADD COLUMN said INTEGER;
-- since when a newer one holds; NULL = still true, or replaced before Karta kept track
ALTER TABLE facts ADD COLUMN ended INTEGER;
-- it holds until then by itself
ALTER TABLE facts ADD COLUMN until INTEGER;
-- a rule the owner still has to hear about: see `Tell`
ALTER TABLE facts ADD COLUMN tell INTEGER NOT NULL DEFAULT 0;
-- a fact that may have changed this rule
ALTER TABLE facts ADD COLUMN doubt INTEGER;
-- what replaced this one was a rule; undoing that brings it back
ALTER TABLE facts ADD COLUMN by_rule INTEGER NOT NULL DEFAULT 0;
-- the message with the quote
CREATE TABLE sources(fact INTEGER NOT NULL, episode INTEGER NOT NULL, PRIMARY KEY(fact, episode));
CREATE INDEX sources_episode ON sources(episode);
-- facts still to be compared; old = 0: with whatever is similar
CREATE TABLE compare(new INTEGER NOT NULL, old INTEGER NOT NULL, tries INTEGER NOT NULL DEFAULT 0, tried INTEGER, PRIMARY KEY(new, old));
-- nothing fades any more
INSERT INTO compare(new, old) SELECT id, 0 FROM facts WHERE status='faded';
UPDATE facts SET status='active', strength=max(strength, 1) WHERE status='faded';
-- some of them are rules
INSERT OR REPLACE INTO state SELECT 'find_rules', '1' WHERE EXISTS(SELECT 1 FROM facts);
", "
-- parts of messages, in bytes; numbers are never used again, as a vector may come late
CREATE TABLE passages(
  id INTEGER PRIMARY KEY AUTOINCREMENT, episode INTEGER NOT NULL, start INTEGER NOT NULL, stop INTEGER NOT NULL,
  model TEXT, embedding BLOB);
CREATE INDEX passages_episode ON passages(episode);
CREATE INDEX passages_model ON passages(model);
", "
-- what stands for the older part of a chat; forgets: how often something was forgotten when it was made
CREATE TABLE summaries(
  agent TEXT NOT NULL, conversation TEXT NOT NULL, text TEXT NOT NULL, upto INTEGER NOT NULL,
  outside TEXT, forgets INTEGER NOT NULL, PRIMARY KEY(agent, conversation));
"];

/// A chat is loaded again with messages of this many seconds, at most.
pub(crate) const LOADED: i64 = 7 * 86_400;
/// So many of the last messages are surely in front of the agent.
pub(crate) const IN_VIEW: usize = 10;
/// So many of each way of searching are compared.
pub(crate) const CANDIDATES: usize = 60;
/// The copy made before an upgrade also has what was forgotten since.
const KEEP_COPY: std::time::Duration = std::time::Duration::from_secs(30 * 86_400);

/// Who a fact comes from. A later one may replace those before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Source {
    /// Learned in a conversation that contained outside text.
    Outside,
    /// Saved before Karta kept track.
    #[default]
    Unknown,
    Owner,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Self::Outside => "outside",
            Self::Unknown => "unknown",
            Self::Owner => "owner",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "outside" => Self::Outside,
            "owner" => Self::Owner,
            _ => Self::Unknown,
        }
    }
}

/// A [`Source`] with its evidence.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Provenance {
    pub source: Source,
    /// For `Outside`: where it came from, if known.
    pub origin: String,
    /// The owner's own words, checked.
    pub quote: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Fact {
    pub id: i64,
    pub agent: String,
    pub text: String,
    pub importance: f64,
    pub strength: f64,
    pub uses: i64,
    pub created: i64,
    pub last_used: i64,
    pub from: Provenance,
    /// An instruction for everything the agents do.
    pub rule: bool,
    /// When the owner said it, or it was learned.
    pub said: i64,
    /// Since when a newer one holds.
    pub ended: Option<i64>,
    /// It holds until then by itself.
    pub until: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct NewFact {
    /// Empty = shared by the team.
    pub agent: String,
    pub text: String,
    /// 1 (trivia) to 5 (must never be forgotten).
    pub importance: f64,
    pub entities: Vec<String>,
    pub embedding: Option<Vec<f32>>,
    pub from: Provenance,
    pub rule: bool,
    /// `None` = now.
    pub said: Option<i64>,
    pub until: Option<i64>,
    /// The message with the quote.
    pub heard_in: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Episode {
    pub id: i64,
    pub agent: String,
    pub ts: i64,
    pub conversation: String,
    pub role: String,
    pub text: String,
    pub typed: Option<String>,
    /// `Some("")` = no outside text, `None` = not known.
    pub outside: Option<String>,
}

/// How far learning has read a chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mark {
    /// The last message read.
    pub id: i64,
    /// So many parts of the next one, which is long, were read too.
    pub parts: usize,
}

impl Mark {
    fn parse(s: &str) -> Self {
        let (id, parts) = s.split_once('+').unwrap_or((s, "0"));
        Self { id: id.parse().unwrap_or(0), parts: parts.parse().unwrap_or(0) }
    }

    fn text(self) -> String {
        if self.parts == 0 { self.id.to_string() } else { format!("{}+{}", self.id, self.parts) }
    }
}

/// A chat with messages that nobody has learned from.
#[derive(Debug, Clone, PartialEq)]
pub struct Unread {
    pub conversation: String,
    /// The last message, and when it was written.
    pub last: i64,
    pub last_ts: i64,
    /// It is an answer. Else an agent may still be working on one.
    pub answered: bool,
}

/// How a rule came about, for the note to the owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tell {
    New = 1,
    /// It was a fact until they said it as a rule.
    Known = 2,
    /// Found among the facts after an upgrade.
    Found = 3,
}

/// A fact that holds, unless the search was for history.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub fact: Fact,
    /// The older version that led to it, if it doesn't match by itself.
    pub was: Option<Fact>,
}

pub(crate) struct Row {
    pub(crate) fact: Fact,
    /// Not replaced; but it may have ended by itself.
    pub(crate) active: bool,
    holds: bool,
    merged: bool,
    pub(crate) by: Option<i64>,
    embedding: Option<Vec<f32>>,
}

/// The last version of a fact that is in `all`. `None` if it isn't known
/// whether that one ever was wrong.
pub(crate) fn newest(all: &HashMap<i64, Row>, mut id: i64) -> Option<i64> {
    let mut seen = HashSet::new();
    loop {
        let r = all.get(&id)?;
        match r.by.filter(|by| !r.active && all.contains_key(by) && seen.insert(id)) {
            Some(by) => id = by,
            None => return (r.active || r.fact.ended.is_some()).then_some(id),
        }
    }
}

/// The older versions, the last one first, by what holds now.
fn older(rows: Vec<Row>) -> HashMap<i64, Vec<Fact>> {
    let all: HashMap<i64, Row> = rows.into_iter().map(|r| (r.fact.id, r)).collect();
    let mut found: HashMap<i64, Vec<Fact>> = HashMap::new();
    for r in all.values().filter(|r| !r.active && !r.merged) {
        if let Some(now) = newest(&all, r.fact.id).filter(|now| *now != r.fact.id) {
            found.entry(now).or_default().push(r.fact.clone());
        }
    }
    for old in found.values_mut() {
        old.sort_by_key(|f| std::cmp::Reverse((f.ended, f.said, f.id)));
    }
    found
}

/// A text, its vector with the lowest score that counts, and its weight.
pub type Weighted<'a> = (&'a str, Option<(&'a [f32], f32)>, f64);

pub struct Store {
    pub(crate) db: Connection,
    pub clock: Clock,
}

fn to_blob(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn from_blob(b: &[u8]) -> Vec<f32> {
    b.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect()
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0; // e.g. the embedding model was changed
    }
    let (mut dot, mut na, mut nb) = (0.0, 0.0, 0.0);
    for (x, y) in a.iter().zip(b) {
        dot += x * y;
        na += x * x;
        nb += y * y;
    }
    if na == 0.0 || nb == 0.0 { 0.0 } else { dot / (na.sqrt() * nb.sqrt()) }
}

/// The meaningful words of a text, in lower case.
pub(crate) fn search_words(text: &str) -> Vec<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "you", "are", "was", "what", "when", "who", "how", "can", "did", "does", "that",
        "this", "with", "have", "from", "your", "about", "please", "want", "will",
    ];
    let mut seen = HashSet::new();
    text.split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| w.chars().count() > 2 && !STOP.contains(&w.as_str()) && seen.insert(w.clone()))
        .take(24)
        .collect()
}

/// User text → a safe FTS5 query (any of the meaningful words).
pub(crate) fn fts_query(text: &str) -> Option<String> {
    let words: Vec<String> = search_words(text).iter().map(|w| format!("\"{w}\"")).collect();
    (!words.is_empty()).then(|| words.join(" OR "))
}

pub(crate) fn row_to_fact(r: &rusqlite::Row) -> rusqlite::Result<Fact> {
    Ok(Fact {
        id: r.get(0)?,
        agent: r.get(1)?,
        text: r.get(2)?,
        importance: r.get(3)?,
        strength: r.get(4)?,
        uses: r.get(5)?,
        created: r.get(6)?,
        last_used: r.get(7)?,
        from: Provenance {
            source: Source::parse(&r.get::<_, String>(8)?),
            origin: r.get(9)?,
            quote: r.get(10)?,
        },
        rule: r.get::<_, i64>(11)? == 1,
        said: r.get(12)?,
        ended: r.get(13)?,
        until: r.get(14)?,
    })
}

pub(crate) const FACT_COLS: &str = "f.id, f.agent, f.text, f.importance, f.strength, f.uses, f.created, f.last_used, f.source, f.origin, f.quote, f.rule, COALESCE(f.said, f.created), f.ended, f.until";
/// The first column after [`FACT_COLS`].
pub(crate) const NEXT_COL: usize = 15;

pub(crate) const EPISODE_COLS: &str =
    "e.id, e.ts, e.conversation, e.role, e.text, e.typed, e.outside, e.agent";

/// Switch to write-ahead logging, which the file then remembers. If two programs
/// do this at once, SQLite fails at once instead of waiting for the busy timeout,
/// because each could be waiting for the other.
fn use_wal(db: &Connection) -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    loop {
        match db.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(())) {
            Err(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && started.elapsed() < std::time::Duration::from_secs(5) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            done => return done.context("switching memory.db to write-ahead logging"),
        }
    }
}

/// Copy the database first, then bring it up to date. The service and
/// `karta chat` may do this at the same time.
fn migrate(db: &mut Connection, path: &Path, existed: bool) -> anyhow::Result<()> {
    let version =
        |db: &Connection| db.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0)).map(|v| v as usize);
    let from = version(db)?;
    if from >= MIGRATIONS.len() {
        return Ok(());
    }
    if existed {
        let part = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4().simple()));
        let _ = std::fs::remove_file(&part);
        // Unlike copying the file, this includes what is still in the WAL.
        db.execute("VACUUM INTO ?", [part.to_string_lossy()])
            .context("copying memory.db before an upgrade")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(part, backup(path, from))?;
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for (i, sql) in MIGRATIONS.iter().enumerate().skip(version(&tx)?) {
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", i as i64 + 1)?;
    }
    tx.commit()?;
    Ok(())
}

/// A message and its number, from `id, role, text`.
fn numbered(r: &rusqlite::Row) -> rusqlite::Result<(i64, Message)> {
    let (role, text): (String, String) = (r.get(1)?, r.get(2)?);
    Ok((r.get(0)?, if role == "user" { Message::user(text) } else { Message::assistant(text) }))
}

fn backup(path: &Path, version: usize) -> std::path::PathBuf {
    path.with_extension(format!("v{version}.db"))
}

/// Did the owner say `quote` in one of the messages they typed? Only letters
/// and digits count: phones type `’` where a model writes `'`.
pub fn find_quote<'a>(quote: &str, typed: impl IntoIterator<Item = &'a str>) -> bool {
    let quote = plain(quote);
    // Short answers count only as a whole: "in Berlin", but not any "in".
    let enough = quote.len() >= 10;
    !quote.is_empty()
        && typed.into_iter().map(plain).any(|t| t == quote || enough && t.contains(quote.as_str()))
}

/// Only the letters and digits of a text, in lower case.
pub(crate) fn plain(s: &str) -> String {
    let words = s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty());
    words.collect::<Vec<_>>().join(" ").to_lowercase()
}

/// What points to a fact that is deleted. Its number may be used again.
pub(crate) fn forget_links(db: &Connection, id: i64) -> rusqlite::Result<()> {
    db.execute("DELETE FROM facts_fts WHERE rowid=?", [id])?;
    db.execute("DELETE FROM entities WHERE fact=?", [id])?;
    db.execute("UPDATE facts SET replaced_by=NULL WHERE replaced_by=?", [id])?;
    crate::changes::forget(db, id)?;
    // A copy may be older than these.
    if db.table_exists(None, "sources")? {
        db.execute("DELETE FROM sources WHERE fact=?", [id])?;
        db.execute("DELETE FROM compare WHERE new=?1 OR old=?1", [id])?;
    }
    Ok(())
}

impl Store {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let mut db = Connection::open(path)?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let existed = db.table_exists(None, "facts")?;
        use_wal(&db)?;
        db.execute_batch(SCHEMA)?;
        migrate(&mut db, path, existed)?;
        let store = Self { db, clock: Clock::default() };
        store.remove_old_copies();
        Ok(store)
    }

    /// The copies made before upgrades that are still there.
    pub(crate) fn copies(&self) -> Vec<std::path::PathBuf> {
        let Some(path) = self.db.path().filter(|p| !p.is_empty()) else { return vec![] };
        let copies = (0..MIGRATIONS.len()).map(|v| backup(Path::new(path), v));
        copies.filter(|c| c.exists()).collect()
    }

    /// Copies made before upgrades, once they are old.
    pub fn remove_old_copies(&self) {
        for copy in self.copies() {
            let age = std::fs::metadata(&copy).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
            if age.is_some_and(|a| a > KEEP_COPY) {
                let _ = std::fs::remove_file(copy);
            }
        }
    }

    pub fn now(&self) -> i64 {
        self.clock.now().timestamp()
    }

    // ---- episodes ---------------------------------------------------------

    pub fn add_episode(&mut self, agent: &str, conv: &str, said: Said<'_>) -> anyhow::Result<i64> {
        let text = said.text;
        let role = if said.role == Role::User { "user" } else { "assistant" };
        let t = self.now();
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO episodes(ts, agent, conversation, role, text, typed, outside) VALUES(?,?,?,?,?,?,?)",
            params![t, agent, conv, role, text, said.typed, said.outside.unwrap_or_default()],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute("INSERT INTO episodes_fts(rowid, text) VALUES(?, ?)", params![id, text])?;
        tx.commit()?;
        Ok(id)
    }

    /// The end of a conversation (after the last `/reset`), starting with a
    /// user message. Each with its number.
    pub fn recent(
        &self,
        agent: &str,
        conv: &str,
        max: usize,
        since: i64,
    ) -> anyhow::Result<Vec<(i64, Message)>> {
        let mut q = self.db.prepare_cached(
            "SELECT id, role, text FROM episodes WHERE agent=?1 AND conversation=?2 AND ts>=?4
             AND id > COALESCE((SELECT upto FROM cleared WHERE agent=?1 AND conversation=?2), 0)
             ORDER BY id DESC LIMIT ?3",
        )?;
        let mut rows: Vec<(i64, Message)> =
            q.query_map(params![agent, conv, max as i64, since], numbered)?.collect::<Result<_, _>>()?;
        rows.reverse();
        Ok(rows.into_iter().skip_while(|(_, m)| m.role != Role::User).collect())
    }

    /// Everything said in a conversation after the message `upto`.
    pub fn after(&self, agent: &str, conv: &str, upto: i64) -> anyhow::Result<Vec<(i64, Message)>> {
        let mut q = self.db.prepare_cached(
            "SELECT id, role, text FROM episodes WHERE agent=?1 AND conversation=?2 AND id>?3
             AND id > COALESCE((SELECT upto FROM cleared WHERE agent=?1 AND conversation=?2), 0) ORDER BY id",
        )?;
        Ok(q.query_map(params![agent, conv, upto], numbered)?.collect::<Result<_, _>>()?)
    }

    /// Keep the summary of a conversation instead of the last one. `false` if
    /// something was forgotten since there were `forgets`, or the conversation
    /// was reset since `cleared`: then it may have what must be gone.
    pub fn save_summary(
        &self,
        agent: &str,
        conv: &str,
        s: &Summary,
        forgets: u64,
        cleared: i64,
    ) -> anyhow::Result<bool> {
        let n = self.db.execute(
            "INSERT OR REPLACE INTO summaries(agent, conversation, text, upto, outside, forgets)
             SELECT ?1, ?2, ?3, ?4, ?6, ?5 WHERE ?5 = COALESCE((SELECT CAST(value AS INTEGER) FROM state WHERE key='forgets'), 0)
             AND ?7 = COALESCE((SELECT upto FROM cleared WHERE agent=?1 AND conversation=?2), 0) AND ?4 > ?7",
            params![agent, conv, s.text, s.upto, forgets as i64, s.outside, cleared],
        )?;
        Ok(n > 0)
    }

    /// The summary of a conversation. An older version of Karta doesn't remove
    /// it when something is forgotten, or on `/reset`.
    pub fn summary(&self, agent: &str, conv: &str) -> anyhow::Result<Option<Summary>> {
        let sql = "SELECT text, upto, outside FROM summaries WHERE agent=?1 AND conversation=?2
             AND forgets = COALESCE((SELECT CAST(value AS INTEGER) FROM state WHERE key='forgets'), 0)
             AND upto > COALESCE((SELECT upto FROM cleared WHERE agent=?1 AND conversation=?2), 0)";
        let row = |r: &rusqlite::Row| Ok(Summary { text: r.get(0)?, upto: r.get(1)?, outside: r.get(2)? });
        Ok(self.db.query_row(sql, [agent, conv], row).optional()?)
    }

    /// Where outside text in a conversation came from, since the last `/reset`.
    pub fn outside(&self, agent: &str, conv: &str) -> anyhow::Result<Option<String>> {
        let found: Option<Option<String>> = self
            .db
            .query_row(
                "SELECT outside FROM episodes WHERE agent=?1 AND conversation=?2 AND outside IS NOT ''
                 AND id > COALESCE((SELECT upto FROM cleared WHERE agent=?1 AND conversation=?2), 0)
                 ORDER BY id DESC LIMIT 1",
                params![agent, conv],
                |r| r.get(0),
            )
            .optional()?;
        // Karta may have stopped before the answer to that text was saved.
        let summarized = || Ok::<_, anyhow::Error>(self.summary(agent, conv)?.and_then(|s| s.outside));
        match found {
            Some(from) => Ok(Some(from.unwrap_or_else(|| "earlier messages".into()))),
            None => summarized(),
        }
    }

    /// The message in which the owner typed this, if it is one of their last
    /// in a conversation, and its length.
    pub fn owner_said(&self, agent: &str, conv: &str, quote: &str) -> anyhow::Result<Option<(i64, usize)>> {
        let mut st = self.db.prepare_cached(
            "SELECT id, typed FROM episodes WHERE agent=? AND conversation=? AND typed IS NOT NULL
             ORDER BY id DESC LIMIT 500",
        )?;
        let typed: Vec<(i64, String)> =
            st.query_map([agent, conv], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        Ok(typed
            .into_iter()
            .find(|(_, t)| find_quote(quote, [t.as_str()]))
            .map(|(id, t)| (id, t.chars().count())))
    }

    /// Returns [`Store::cleared`] from now on.
    pub fn clear(&self, agent: &str, conv: &str) -> anyhow::Result<i64> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO cleared SELECT ?1, ?2, COALESCE(MAX(id), 0) FROM episodes",
            params![agent, conv],
        )?;
        tx.execute("DELETE FROM summaries WHERE agent=? AND conversation=?", [agent, conv])?;
        tx.commit()?;
        self.cleared(agent, conv)
    }

    /// The last message before the last reset of a conversation.
    pub fn cleared(&self, agent: &str, conv: &str) -> anyhow::Result<i64> {
        let sql = "SELECT COALESCE((SELECT upto FROM cleared WHERE agent=? AND conversation=?), 0)";
        Ok(self.db.query_row(sql, [agent, conv], |r| r.get(0))?)
    }

    /// As [`Store::with_words`].
    #[cfg(test)]
    pub fn search_episodes(
        &self,
        agent: &str,
        query: &str,
        limit: usize,
        open: Option<(&str, i64)>,
    ) -> anyhow::Result<Vec<Episode>> {
        let open = open.map(|(chat, first)| (chat.to_string(), first));
        self.with_words(query, &crate::said::Scope { agent: agent.into(), open, days: None }, limit)
    }

    #[cfg(test)]
    pub fn last_episode(&self, agent: &str, conv: &str) -> anyhow::Result<i64> {
        let sql = "SELECT COALESCE(MAX(id), 0) FROM episodes WHERE agent=? AND conversation=?";
        Ok(self.db.query_row(sql, [agent, conv], |r| r.get(0))?)
    }

    /// Messages of a chat after `after`, up to `last`.
    pub fn messages(
        &self,
        agent: &str,
        conv: &str,
        after: i64,
        last: i64,
        limit: usize,
    ) -> anyhow::Result<Vec<Episode>> {
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {EPISODE_COLS} FROM episodes e WHERE agent=? AND conversation=? AND id>? AND id<=?
             ORDER BY id LIMIT ?"
        ))?;
        let rows = st.query_map(params![agent, conv, after, last, limit as i64], episode)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Messages of a chat before `id`, back to the last `/reset`, the last one first.
    pub fn messages_before(
        &self,
        agent: &str,
        conv: &str,
        id: i64,
        limit: usize,
    ) -> anyhow::Result<Vec<Episode>> {
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {EPISODE_COLS} FROM episodes e WHERE agent=?1 AND conversation=?2 AND id<?3
             AND id > COALESCE((SELECT upto FROM cleared WHERE agent=?1 AND conversation=?2), 0)
             ORDER BY id DESC LIMIT ?4"
        ))?;
        let rows = st.query_map(params![agent, conv, id, limit as i64], episode)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// When the owner got an answer to the last thing they typed after `after`.
    /// The inner `None`: not yet. The outer: they typed nothing.
    pub fn answered(&self, agent: &str, conv: &str, after: i64) -> anyhow::Result<Option<Option<i64>>> {
        let sql =
            "SELECT MAX(id) FROM episodes WHERE agent=? AND conversation=? AND id>? AND typed IS NOT NULL";
        let typed: Option<i64> =
            self.db.prepare_cached(sql)?.query_row(params![agent, conv, after], |r| r.get(0))?;
        let Some(typed) = typed else { return Ok(None) };
        let sql = "SELECT ts FROM episodes WHERE agent=? AND conversation=? AND id>? AND role='assistant' ORDER BY id LIMIT 1";
        let mut st = self.db.prepare_cached(sql)?;
        Ok(Some(st.query_row(params![agent, conv, typed], |r| r.get(0)).optional()?))
    }

    fn mark_key(agent: &str, conv: &str) -> String {
        format!("learned:{agent}:{conv}")
    }

    /// How far a chat was read. Before Karta kept that for each chat, there was
    /// one number for all of an agent's.
    pub fn read_upto(&self, agent: &str, conv: &str) -> anyhow::Result<Mark> {
        let state = |key: &str| anyhow::Ok(self.get_state(key)?.map(|s| Mark::parse(&s)).unwrap_or_default());
        let (all, own) = (state(&format!("consolidated:{agent}"))?, state(&Self::mark_key(agent, conv))?);
        Ok(if own.id >= all.id { own } else { all })
    }

    pub fn set_read_upto(&self, agent: &str, conv: &str, to: Mark) -> anyhow::Result<()> {
        self.set_state(&Self::mark_key(agent, conv), &to.text())
    }

    /// The chats with something new. The heartbeat talks to itself; there's
    /// nothing to learn from it.
    pub fn unread(&self, agent: &str) -> anyhow::Result<Vec<Unread>> {
        let mut st = self.db.prepare_cached(
            "SELECT e.conversation, e.id, e.ts, e.role FROM
             (SELECT MAX(id) AS last FROM episodes WHERE agent=?1 GROUP BY conversation) m JOIN episodes e ON e.id = m.last
             WHERE e.conversation NOT LIKE 'heartbeat:%' ORDER BY e.id",
        )?;
        let chat = |r: &rusqlite::Row| {
            let answered = r.get::<_, String>(3)? == "assistant";
            Ok(Unread { conversation: r.get(0)?, last: r.get(1)?, last_ts: r.get(2)?, answered })
        };
        let mut chats: Vec<Unread> = st.query_map([agent], chat)?.collect::<Result<_, _>>()?;
        let mut failed = None;
        chats.retain(|c| match self.read_upto(agent, &c.conversation) {
            Ok(mark) => mark.id < c.last,
            Err(e) => {
                failed = Some(e);
                false
            }
        });
        failed.map_or(Ok(chats), Err)
    }

    /// All of `work` is saved, or nothing. No other program writes meanwhile.
    pub(crate) fn at_once<T>(
        &mut self,
        work: impl FnOnce(&mut Self) -> anyhow::Result<T>,
    ) -> anyhow::Result<T> {
        self.db.execute_batch("BEGIN IMMEDIATE")?;
        let done = work(self).and_then(|v| {
            self.db.execute_batch("COMMIT")?;
            Ok(v)
        });
        if done.is_err() && !self.db.is_autocommit() {
            self.db.execute_batch("ROLLBACK")?;
        }
        done
    }

    // ---- facts ------------------------------------------------------------

    pub fn add_fact(&mut self, f: &NewFact) -> anyhow::Result<i64> {
        let t = self.now();
        let tx = self.db.savepoint()?;
        tx.execute(
            "INSERT INTO facts(agent, text, importance, created, last_used, embedding, source, origin, quote, rule, said, until)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                f.agent,
                f.text,
                f.importance.clamp(1.0, 5.0),
                t,
                t,
                f.embedding.as_deref().map(to_blob),
                f.from.source.name(),
                f.from.origin,
                f.from.quote,
                f.rule,
                f.said.unwrap_or(t),
                f.until
            ],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute("INSERT INTO facts_fts(rowid, text) VALUES(?, ?)", params![id, f.text])?;
        if let Some(episode) = f.heard_in {
            tx.execute("INSERT OR IGNORE INTO sources VALUES(?, ?)", [id, episode])?;
        }
        for e in &f.entities {
            let e = e.trim().to_lowercase();
            if !e.is_empty() {
                tx.execute("INSERT OR IGNORE INTO entities VALUES(?, ?)", params![id, e])?;
            }
        }
        tx.commit()?;
        Ok(id)
    }

    /// Every fact this agent may see (its own and the team's), older versions too.
    fn all(&self, agent: &str) -> anyhow::Result<Vec<Row>> {
        self.rows(Some(agent))
    }

    /// The same by number.
    pub(crate) fn known(&self, agent: &str) -> anyhow::Result<HashMap<i64, Row>> {
        Ok(self.all(agent)?.into_iter().map(|r| (r.fact.id, r)).collect())
    }

    /// Of all agents, without one.
    pub(crate) fn rows(&self, agent: Option<&str>) -> anyhow::Result<Vec<Row>> {
        let now = self.now();
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {FACT_COLS}, f.embedding, f.status, f.replaced_by FROM facts f
             WHERE f.status IN ('active', 'replaced', 'merged') AND (?1 IS NULL OR f.agent IN ('', ?1))"
        ))?;
        let rows = st.query_map([agent], |r| {
            let fact = row_to_fact(r)?;
            let status: String = r.get(NEXT_COL + 1)?;
            Ok(Row {
                holds: status == "active" && fact.until.is_none_or(|end| end > now),
                active: status == "active",
                merged: status == "merged",
                by: r.get(NEXT_COL + 2)?,
                embedding: r.get::<_, Option<Vec<u8>>>(NEXT_COL)?.map(|b| from_blob(&b)),
                fact,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// What holds now, with vectors.
    fn visible(&self, agent: &str) -> anyhow::Result<Vec<(Fact, Option<Vec<f32>>)>> {
        Ok(self.all(agent)?.into_iter().filter(|r| r.holds).map(|r| (r.fact, r.embedding)).collect())
    }

    /// What holds now.
    pub fn facts(&self, agent: &str) -> anyhow::Result<Vec<Fact>> {
        Ok(self.visible(agent)?.into_iter().map(|(f, _)| f).collect())
    }

    /// Hybrid recall. Keyword, vector and entity-graph hits are combined by
    /// rank, then weighted by importance. An older version counts for the one
    /// that holds now. With `history`, also what no longer holds and has no
    /// newer version.
    pub fn recall(
        &self,
        agent: &str,
        query: &str,
        // With the lowest score that counts.
        vector: Option<(&[f32], f32)>,
        limit: usize,
        history: bool,
    ) -> anyhow::Result<Vec<Found>> {
        let all: HashMap<i64, Row> = self.all(agent)?.into_iter().map(|r| (r.fact.id, r)).collect();
        self.recall_in(&all, agent, query, vector, limit, history)
    }

    /// What an agent is shown without asking: facts that hold and fit one of
    /// `texts` by themselves, not only through others. Each text has its weight.
    pub fn fitting(&self, agent: &str, texts: &[Weighted<'_>], limit: usize) -> anyhow::Result<Vec<Found>> {
        let all: HashMap<i64, Row> = self.all(agent)?.into_iter().map(|r| (r.fact.id, r)).collect();
        let mut best: Vec<(f64, Found)> = vec![];
        for (text, vector, weight) in texts {
            let fits = self.fits(&all, agent, text, *vector)?;
            let mut found = self.recall_in(&all, agent, text, *vector, CANDIDATES, false)?;
            // All rules apply anyway; this is about which go first.
            found.retain(|f| f.fact.rule || fits.contains(&f.fact.id));
            for (rank, f) in found.into_iter().enumerate() {
                let score = weight / (10.0 + rank as f64);
                match best.iter_mut().find(|(_, b)| b.fact.id == f.fact.id) {
                    Some((s, _)) => *s += score,
                    None => best.push((score, f)),
                }
            }
        }
        best.sort_by(|(a, x), (b, y)| {
            b.total_cmp(a).then((y.fact.said, y.fact.id).cmp(&(x.fact.said, x.fact.id)))
        });
        Ok(best.into_iter().take(limit).map(|(_, f)| f).collect())
    }

    /// The facts of which this version or an older one is close enough to
    /// `text`, or has two of its words, or one that hardly any other has.
    fn fits(
        &self,
        all: &HashMap<i64, Row>,
        agent: &str,
        text: &str,
        vector: Option<(&[f32], f32)>,
    ) -> anyhow::Result<HashSet<i64>> {
        const RARE: usize = 2;
        let mut fits = HashSet::new();
        if let Some((v, found)) = vector {
            let close = |r: &&Row| r.embedding.as_ref().is_some_and(|e| cosine(v, e) > found);
            fits.extend(all.values().filter(close).filter_map(|r| newest(all, r.fact.id)));
        }
        let mut st = self.db.prepare_cached(
            "SELECT x.rowid FROM facts_fts x JOIN facts f ON f.id = x.rowid
             WHERE facts_fts MATCH ?1 AND f.agent IN ('', ?2)",
        )?;
        let mut words: HashMap<i64, usize> = HashMap::new();
        for w in search_words(text) {
            let ids = st.query_map(params![format!("\"{w}\""), agent], |r| r.get(0))?;
            let ids = ids.collect::<Result<Vec<i64>, _>>()?;
            let now: HashSet<i64> = ids.into_iter().filter_map(|id| newest(all, id)).collect();
            now.iter().for_each(|id| *words.entry(*id).or_default() += 1);
            if now.len() <= RARE {
                fits.extend(now);
            }
        }
        fits.extend(words.into_iter().filter(|(_, n)| *n >= 2).map(|(id, _)| id));
        Ok(fits)
    }

    fn recall_in(
        &self,
        all: &HashMap<i64, Row>,
        agent: &str,
        query: &str,
        vector: Option<(&[f32], f32)>,
        limit: usize,
        history: bool,
    ) -> anyhow::Result<Vec<Found>> {
        if all.is_empty() {
            return Ok(vec![]);
        }
        let mut score: HashMap<i64, f64> = HashMap::new();
        // Those that match themselves, and the older version that led to a fact.
        let mut hit: HashSet<i64> = HashSet::new();
        let mut through: HashMap<i64, i64> = HashMap::new();
        let mut add = |ids: &[i64], weight: f64| {
            let mut seen = HashSet::new();
            let now = ids.iter().filter_map(|id| newest(all, *id)).filter(|id| seen.insert(*id));
            for (rank, id) in now.enumerate() {
                *score.entry(id).or_default() += weight / (10.0 + rank as f64);
            }
        };
        let mut matches = |ids: &[i64]| {
            hit.extend(ids);
            for id in ids.iter().filter(|id| all.get(id).is_some_and(|r| !r.active && !r.merged)) {
                if let Some(now) = newest(all, *id).filter(|now| now != id) {
                    through.entry(now).or_insert(*id);
                }
            }
        };

        let mut direct: Vec<i64> = Vec::new();
        if let Some(q) = fts_query(query) {
            let mut st = self.db.prepare_cached(
                "SELECT x.rowid FROM facts_fts x JOIN facts f ON f.id = x.rowid
                 WHERE facts_fts MATCH ?1 AND f.agent IN ('', ?2)
                 ORDER BY rank, COALESCE(f.said, f.created) DESC LIMIT 60",
            )?;
            let ids: Vec<i64> = st.query_map(params![q, agent], |r| r.get(0))?.collect::<Result<_, _>>()?;
            add(&ids, 1.0);
            matches(&ids);
            direct.extend(ids.iter().take(5));
        }
        if let Some((v, found)) = vector {
            let mut near: Vec<(&Fact, f32)> = all
                .values()
                .filter_map(|r| Some((&r.fact, cosine(v, r.embedding.as_ref()?))))
                .filter(|(_, c)| *c > found)
                .collect();
            near.sort_by(|a, b| b.1.total_cmp(&a.1).then((b.0.said, b.0.id).cmp(&(a.0.said, a.0.id))));
            let ids: Vec<i64> = near.iter().take(60).map(|(f, _)| f.id).collect();
            add(&ids, 1.2);
            matches(&ids);
            direct.extend(ids.iter().take(5));
        }
        // Graph: entities named in the question or attached to the best hits
        // pull in the facts connected to them.
        let mut names: HashSet<String> = HashSet::new();
        let lower = format!(" {} ", query.to_lowercase());
        let mut st = self.db.prepare_cached("SELECT DISTINCT name FROM entities WHERE instr(?, name) > 0")?;
        names.extend(st.query_map([&lower], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?);
        let mut st = self.db.prepare_cached("SELECT name FROM entities WHERE fact = ?")?;
        for id in &direct {
            names.extend(st.query_map([id], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?);
        }
        let mut linked: HashMap<i64, usize> = HashMap::new();
        let mut st = self.db.prepare_cached("SELECT fact FROM entities WHERE name = ? LIMIT 200")?;
        for n in &names {
            for id in st.query_map([n], |r| r.get::<_, i64>(0))?.collect::<Result<Vec<_>, _>>()? {
                *linked.entry(id).or_default() += 1;
            }
        }
        let mut ids: Vec<(i64, usize)> = linked.into_iter().collect();
        ids.sort_by_key(|(id, n)| (std::cmp::Reverse(*n), std::cmp::Reverse(*id)));
        add(&ids.iter().take(20).map(|(id, _)| *id).collect::<Vec<_>>(), 0.4);

        let mut hits: Vec<(f64, &Row)> = score
            .iter()
            .filter_map(|(id, s)| Some((s, all.get(id)?)))
            .filter(|(_, r)| r.holds || history)
            .map(|(s, r)| (s * (0.7 + 0.1 * r.fact.importance), r))
            .collect();
        hits.sort_by(|(a, x), (b, y)| {
            b.total_cmp(a).then((y.fact.said, y.fact.id).cmp(&(x.fact.said, x.fact.id)))
        });
        let was = |id: &i64| {
            let old = through.get(id).filter(|_| !hit.contains(id))?;
            Some(all.get(old)?.fact.clone())
        };
        Ok(hits
            .into_iter()
            .take(limit)
            .map(|(_, r)| Found { was: was(&r.fact.id), fact: r.fact.clone() })
            .collect())
    }

    /// The older versions of every fact that this agent may see, the last one
    /// first, by the current one. Of all agents, without one.
    pub fn history(&self, agent: Option<&str>) -> anyhow::Result<HashMap<i64, Vec<Fact>>> {
        Ok(older(self.rows(agent)?))
    }

    /// What holds now instead of a fact that came from this message, or that an
    /// agent repeated in it: the newer version.
    /// `all` is what the agent knows.
    pub(crate) fn changed_since(&self, m: &Episode, all: &HashMap<i64, Row>) -> anyhow::Result<Option<Fact>> {
        // The answer to a message repeats it.
        let asked = match m.role.as_str() {
            "assistant" => self
                .db
                .prepare_cached(&format!(
                    "SELECT {EPISODE_COLS} FROM episodes e WHERE agent=? AND conversation=? AND id<? ORDER BY id DESC LIMIT 1"
                ))?
                .query_row(params![m.agent, m.conversation, m.id], episode)
                .optional()?,
            _ => None,
        };
        let said = asked.as_ref().unwrap_or(m);
        let Some(typed) = said.typed.as_deref() else { return Ok(None) };
        let mut st = self.db.prepare_cached("SELECT fact FROM sources WHERE episode=?")?;
        let linked: HashSet<i64> = st.query_map([said.id], |r| r.get(0))?.collect::<Result<_, _>>()?;
        // A quote could also be in a message from after the change.
        let from_here = |r: &&Row| {
            let quoted = || r.fact.from.quote.len() >= 10 && find_quote(&r.fact.from.quote, [typed]);
            linked.contains(&r.fact.id) || quoted()
        };
        // It, or what it was merged into, was replaced since.
        let changed = |r: &&Row| {
            let (mut r, mut left) = (*r, 100);
            loop {
                if r.fact.ended.is_some_and(|end| end >= said.ts) {
                    return true;
                }
                match r.by.filter(|_| !r.active && left > 0).and_then(|by| all.get(&by)) {
                    Some(next) => (r, left) = (next, left - 1),
                    None => return false,
                }
            }
        };
        let old = all.values().filter(from_here).filter(changed);
        let now = old.filter_map(|r| all.get(&newest(all, r.fact.id)?));
        Ok(now.filter(|r| r.holds).map(|r| r.fact.clone()).max_by_key(|f| (f.said, f.id)))
    }

    /// What holds now about people and things that `text` names, the last one
    /// first. Names that many facts have say nothing.
    pub fn about(&self, agent: &str, text: &str, limit: usize) -> anyhow::Result<Vec<Fact>> {
        let mut st = self.db.prepare_cached(
            "SELECT e.fact, e.name FROM entities e WHERE length(e.name) > 3 AND instr(?1, e.name) > 0
             AND (SELECT count(*) FROM entities o WHERE o.name = e.name) <= 8",
        )?;
        let lower = text.to_lowercase();
        let named = st.query_map([&lower], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let named: Vec<(i64, String)> = named.collect::<Result<_, _>>()?;
        let plain_text = format!(" {} ", plain(text));
        let ids: HashSet<i64> = named
            .into_iter()
            .filter(|(_, name)| plain_text.contains(&format!(" {} ", plain(name))))
            .map(|(id, _)| id)
            .collect();
        let mut facts = self.facts(agent)?;
        facts.retain(|f| ids.contains(&f.id));
        facts.sort_by_key(|f| std::cmp::Reverse((f.said, f.id)));
        facts.truncate(limit);
        Ok(facts)
    }

    /// Facts closest in meaning, for merging and contradiction checks.
    pub fn similar(
        &self,
        agent: &str,
        vector: &[f32],
        min: f32,
        limit: usize,
    ) -> anyhow::Result<Vec<(Fact, f32)>> {
        let mut v: Vec<(Fact, f32)> = self
            .visible(agent)?
            .into_iter()
            .filter_map(|(f, e)| {
                let c = cosine(vector, e.as_ref()?);
                (c >= min).then_some((f, c))
            })
            .collect();
        v.sort_by(|a, b| b.1.total_cmp(&a.1));
        v.truncate(limit);
        Ok(v)
    }

    /// Facts that a new one may repeat or replace: close in meaning, with the
    /// same names, or with the same words.
    fn candidates(&self, agent: &str, id: i64, related: f32) -> anyhow::Result<Vec<i64>> {
        const EACH: usize = 3;
        const MAX: usize = 6;
        let all = self.visible(agent)?;
        let Some((new, vector)) = all.iter().find(|(f, _)| f.id == id) else { return Ok(vec![]) };
        let near = match vector {
            Some(v) => self.similar(agent, v, related, EACH + 1)?.into_iter().map(|(f, _)| f.id).collect(),
            None => vec![],
        };
        // A name that few facts have says more.
        let mut st = self.db.prepare_cached(
            "SELECT o.fact FROM entities n JOIN entities o ON o.name = n.name WHERE n.fact = ?1 AND o.fact != ?1
             GROUP BY o.fact ORDER BY sum(1.0 / (SELECT count(*) FROM entities c WHERE c.name = n.name)) DESC, o.fact DESC LIMIT 50",
        )?;
        let named = st.query_map([id], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
        let mut worded = vec![];
        if let Some(q) = fts_query(&new.text) {
            let mut st = self.db.prepare_cached(
                "SELECT rowid FROM facts_fts WHERE facts_fts MATCH ? ORDER BY rank LIMIT 50",
            )?;
            worded = st.query_map([q], |r| r.get(0))?.collect::<Result<Vec<i64>, _>>()?;
        }
        let holds: HashSet<i64> = all.iter().map(|(f, _)| f.id).filter(|f| *f != id).collect();
        let mut lists = [near, named, worded].map(|l| l.into_iter().filter(|f| holds.contains(f)).take(EACH));
        let mut found = vec![];
        for _ in 0..EACH {
            for l in &mut lists {
                if let Some(f) = l.next()
                    && !found.contains(&f)
                {
                    found.push(f);
                }
            }
        }
        found.truncate(MAX);
        Ok(found)
    }

    /// Note that a fact has to be compared with similar ones. They are asked
    /// about at night, or the agent that saved it says what it replaces.
    pub fn compare_later(&mut self, agent: &str, id: i64, related: f32) -> anyhow::Result<()> {
        let found = self.candidates(agent, id, related)?;
        let tx = self.db.savepoint()?;
        for old in found {
            tx.execute("INSERT OR IGNORE INTO compare(new, old) VALUES(?, ?)", [id, old])?;
        }
        tx.execute("DELETE FROM compare WHERE new = ? AND old = 0", [id])?;
        tx.commit()?;
        Ok(())
    }

    /// Facts that came back with the upgrade, and weren't compared since.
    pub fn never_compared(&self) -> anyhow::Result<Vec<i64>> {
        let mut st = self.db.prepare_cached("SELECT new FROM compare WHERE old = 0")?;
        Ok(st.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?)
    }

    /// The facts this one is still to be compared with.
    pub fn uncompared(&self, agent: &str, id: i64) -> anyhow::Result<Vec<Fact>> {
        let pairs = self.pairs(agent)?.into_iter();
        Ok(pairs
            .filter_map(|(a, b)| match (a.id == id, b.id == id) {
                (true, _) => Some(b),
                (_, true) => Some(a),
                _ => None,
            })
            .collect())
    }

    /// Pairs still to be compared, the older fact first, the latest pairs first.
    /// One of them may have a newer version by now: then that one counts.
    pub fn pairs(&self, agent: &str) -> anyhow::Result<Vec<(Fact, Fact)>> {
        let all: HashMap<i64, Row> = self.all(agent)?.into_iter().map(|r| (r.fact.id, r)).collect();
        let mut st =
            self.db.prepare_cached("SELECT new, old FROM compare WHERE old != 0 ORDER BY new DESC, rowid")?;
        let open: Vec<(i64, i64)> =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        let mut found: Vec<(Fact, Fact)> = vec![];
        for (new, old) in open {
            // Another agent's, or gone.
            if !all.contains_key(&new) || !all.contains_key(&old) {
                continue;
            }
            let now = |id| newest(&all, id).and_then(|id| all.get(&id)).filter(|r| r.holds).map(|r| &r.fact);
            let pair = now(new).zip(now(old)).filter(|(a, b)| a.id != b.id);
            let pair = pair.map(|(a, b)| if (a.said, a.id) < (b.said, b.id) { (a, b) } else { (b, a) });
            let known = |a: &Fact, b: &Fact| found.iter().any(|(x, y)| (x.id, y.id) == (a.id, b.id));
            match pair {
                Some((a, b)) if [(new, old), (old, new)].contains(&(a.id, b.id)) => {
                    if !known(a, b) {
                        found.push((a.clone(), b.clone()));
                    }
                }
                other => {
                    self.db.execute("DELETE FROM compare WHERE new=? AND old=?", [new, old])?;
                    if let Some((a, b)) = other {
                        self.db
                            .execute("INSERT OR IGNORE INTO compare(new, old) VALUES(?, ?)", [b.id, a.id])?;
                        if !known(a, b) {
                            found.push((a.clone(), b.clone()));
                        }
                    }
                }
            }
        }
        Ok(found)
    }

    pub fn compared(&self, a: i64, b: i64) -> anyhow::Result<()> {
        self.db.execute("DELETE FROM compare WHERE (new=?1 AND old=?2) OR (new=?2 AND old=?1)", [a, b])?;
        Ok(())
    }

    /// The model said nothing about this pair. It is asked on three days, by
    /// however many agents.
    pub fn no_answer(&self, a: i64, b: i64) -> anyhow::Result<()> {
        self.db.execute(
            "UPDATE compare SET tries = tries + 1, tried = ?3
             WHERE ((new=?1 AND old=?2) OR (new=?2 AND old=?1)) AND tried IS NOT ?3",
            [a, b, self.now() / 86_400],
        )?;
        self.db.execute("DELETE FROM compare WHERE tries >= 3", [])?;
        Ok(())
    }

    pub fn tell(&self, id: i64, how: Option<Tell>) -> anyhow::Result<()> {
        self.db
            .execute("UPDATE facts SET tell = ? WHERE id = ?", params![how.map_or(0, |h| h as i64), id])?;
        Ok(())
    }

    /// Rules of all agents that the owner hasn't heard about.
    pub fn untold(&self) -> anyhow::Result<Vec<(Fact, Tell)>> {
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {FACT_COLS}, f.tell FROM facts f WHERE f.tell > 0 AND f.rule = 1 AND f.status = 'active' ORDER BY f.id"
        ))?;
        let rows = st.query_map([], |r| {
            let how = match r.get(NEXT_COL)? {
                1i64 => Tell::New,
                2 => Tell::Known,
                _ => Tell::Found,
            };
            Ok((row_to_fact(r)?, how))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The owner's rules for this agent.
    pub fn rules(&self, agent: &str) -> anyhow::Result<Vec<Fact>> {
        Ok(self.facts(agent)?.into_iter().filter(|f| f.rule).collect())
    }

    /// This fact may have changed a rule.
    pub fn doubt(&self, rule: i64, fact: i64) -> anyhow::Result<()> {
        self.db.execute("UPDATE facts SET doubt = ? WHERE id = ?", [fact, rule])?;
        Ok(())
    }

    /// A rule that holds, and the latest version of what may have changed it
    /// since the owner last said it.
    pub fn doubted(&self, rule: i64) -> anyhow::Result<Option<(Fact, Fact)>> {
        let doubt: Option<i64> = self
            .db
            .query_row(
                "SELECT doubt FROM facts WHERE id = ? AND rule = 1 AND status = 'active'",
                [rule],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let Some(fact) = doubt else { return Ok(None) };
        let all: HashMap<i64, Row> = self.rows(None)?.into_iter().map(|r| (r.fact.id, r)).collect();
        let now = newest(&all, fact).and_then(|id| all.get(&id)).filter(|r| r.holds);
        let pair = all.get(&rule).zip(now).filter(|(rule, now)| now.fact.said >= rule.fact.said);
        Ok(pair.map(|(rule, now)| (rule.fact.clone(), now.fact.clone())))
    }

    /// The owner was asked whether `fact` changed this rule. `None` if that is
    /// settled, or if by now something else is the reason to ask.
    pub fn settle_rule(
        &mut self,
        rule: i64,
        created: i64,
        fact: i64,
        drop: bool,
    ) -> anyhow::Result<Option<String>> {
        self.at_once(|db| {
            let Some((rule, now)) = db.doubted(rule)?.filter(|(rule, _)| rule.created == created) else {
                return Ok(None);
            };
            let all: HashMap<i64, Row> = db.rows(None)?.into_iter().map(|r| (r.fact.id, r)).collect();
            if newest(&all, fact) != Some(now.id) {
                return Ok(None);
            }
            if drop {
                db.raise_importance(now.id, rule.importance)?;
                db.supersede(rule.id, now.id, now.said)?;
            } else {
                db.db.execute("UPDATE facts SET doubt = NULL WHERE id = ?", [rule.id])?;
            }
            Ok(Some(rule.text))
        })
    }

    /// By rule: what may have changed it since the owner last said it.
    pub fn doubts(&self, agent: &str) -> anyhow::Result<HashMap<i64, Fact>> {
        let mut st = self.db.prepare_cached(
            "SELECT id, doubt FROM facts WHERE doubt IS NOT NULL AND rule = 1 AND status = 'active'",
        )?;
        let doubted =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<Vec<(i64, i64)>, _>>()?;
        if doubted.is_empty() {
            return Ok(HashMap::new());
        }
        let all: HashMap<i64, Row> = self.all(agent)?.into_iter().map(|r| (r.fact.id, r)).collect();
        let since = |(id, fact): (i64, i64)| {
            let (rule, now) = (all.get(&id)?, all.get(&newest(&all, fact)?)?);
            (now.holds && now.fact.said >= rule.fact.said).then(|| (id, now.fact.clone()))
        };
        Ok(doubted.into_iter().filter_map(since).collect())
    }

    /// What the owner said in their own words, of all agents, and isn't a rule.
    pub fn maybe_rules(&self) -> anyhow::Result<Vec<Fact>> {
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {FACT_COLS} FROM facts f WHERE f.status = 'active' AND f.rule = 0 AND f.source = 'owner' AND f.quote != ''
             AND f.until IS NULL ORDER BY f.id"
        ))?;
        Ok(st.query_map([], row_to_fact)?.collect::<Result<_, _>>()?)
    }

    pub fn make_rule(&self, id: i64) -> anyhow::Result<()> {
        self.set_rule(id, true)
    }

    pub fn set_rule(&self, id: i64, rule: bool) -> anyhow::Result<()> {
        self.db.execute("UPDATE facts SET rule = ? WHERE id = ?", params![if rule { 1 } else { -1 }, id])?;
        Ok(())
    }

    /// The owner didn't mean it as a rule. What it replaced holds again, as does a fact that became part of it. If it
    /// was `known` as a fact before, it goes on as one. Returns its text, or
    /// `None` if there is no such rule any more.
    pub fn undo_rule(&mut self, id: i64, created: i64, known: bool) -> anyhow::Result<Option<String>> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // The night may have merged it with its own version of the same rule.
        let now: Option<i64> = tx
            .query_row(
                "WITH RECURSIVE v(id) AS (SELECT id FROM facts WHERE id = ?1 AND created = ?2 UNION
                   SELECT f.replaced_by FROM facts f JOIN v ON f.id = v.id WHERE f.status = 'merged')
                 SELECT f.id FROM facts f JOIN v ON f.id = v.id WHERE f.status = 'active' AND f.rule = 1",
                [id, created],
                |r| r.get(0),
            )
            .optional()?;
        let Some(now) = now else { return Ok(None) };
        tx.execute(
            "WITH RECURSIVE v(id) AS (SELECT ?1 UNION
               SELECT f.id FROM facts f JOIN v ON f.replaced_by = v.id WHERE f.status = 'merged')
             UPDATE facts SET status = 'active', ended = NULL, replaced_by = NULL, by_rule = 0
             WHERE replaced_by IN (SELECT id FROM v) AND (status = 'replaced' AND by_rule = 1
               OR status = 'merged' AND rule != 1
                 AND (SELECT rule FROM facts r WHERE r.id = facts.replaced_by) = 1)",
            [now],
        )?;
        // Else it stays as a hidden row, or the night would learn it again.
        let status = if known { "active" } else { "undone" };
        tx.execute("UPDATE facts SET rule = -1, tell = 0, status = ?2 WHERE id = ?1", params![now, status])?;
        let text = tx.query_row("SELECT text FROM facts WHERE id = ?", [now], |r| r.get(0))?;
        tx.commit()?;
        Ok(Some(text))
    }

    /// Did the owner undo or delete this rule, which comes from this message?
    /// Other facts in the message are fine.
    pub fn undone(&self, episode: i64, f: &NewFact) -> anyhow::Result<bool> {
        let mut st = self.db.prepare_cached(
            "SELECT f.quote, f.text FROM facts f JOIN sources s ON s.fact = f.id
             WHERE s.episode = ? AND (f.status = 'undone' OR f.rule = -1 AND f.status = 'active')",
        )?;
        let undone = st
            .query_map([episode], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<(String, String)>, _>>()?;
        let quote = plain(&f.from.quote);
        Ok(undone.iter().any(|(q, text)| {
            let q = plain(q);
            let same = !q.is_empty() && !quote.is_empty() && (q.contains(&quote) || quote.contains(&q));
            text.eq_ignore_ascii_case(&f.text) || f.rule && same
        }))
    }

    /// The same fact, if a newer one has replaced it since `said`.
    pub fn replaced_since(&self, agent: &str, text: &str, said: i64) -> anyhow::Result<Option<i64>> {
        let sql = "SELECT id FROM facts WHERE status = 'replaced' AND ended > ? AND agent IN ('', ?)
                   AND lower(text) = lower(?) ORDER BY id DESC LIMIT 1";
        Ok(self.db.query_row(sql, params![said, agent, text], |r| r.get(0)).optional()?)
    }

    pub fn share(&self, id: i64) -> anyhow::Result<()> {
        self.db.execute("UPDATE facts SET agent = '' WHERE id = ?", [id])?;
        Ok(())
    }

    /// Everything long the owner typed or pasted.
    pub fn pasted(&self, longer_than: usize) -> anyhow::Result<Vec<String>> {
        let mut st = self.db.prepare("SELECT typed FROM episodes WHERE length(typed) > ?")?;
        Ok(st.query_map([longer_than as i64], |r| r.get(0))?.collect::<Result<_, _>>()?)
    }

    /// The message a fact comes from.
    pub fn heard_in(&self, id: i64, episode: i64) -> anyhow::Result<()> {
        self.db.execute("INSERT OR IGNORE INTO sources VALUES(?, ?)", [id, episode])?;
        Ok(())
    }

    pub fn ends(&self, id: i64, until: i64) -> anyhow::Result<()> {
        self.db.execute("UPDATE facts SET until = ? WHERE id = ?", [until, id])?;
        Ok(())
    }

    /// A fact as it is now, if it holds.
    pub fn fact(&self, agent: &str, id: i64) -> anyhow::Result<Option<Fact>> {
        Ok(self.facts(agent)?.into_iter().find(|f| f.id == id))
    }

    /// A fact was looked up.
    pub fn used(&self, id: i64) -> anyhow::Result<()> {
        self.db.execute("UPDATE facts SET uses = uses + 1, last_used = ? WHERE id = ?", [self.now(), id])?;
        Ok(())
    }

    /// The owner said it again: it still holds.
    pub fn said_again(&self, id: i64, at: i64) -> anyhow::Result<()> {
        self.db.execute("UPDATE facts SET said = max(COALESCE(said, created), ?) WHERE id = ?", [at, id])?;
        Ok(())
    }

    pub fn raise_importance(&self, id: i64, to: f64) -> anyhow::Result<()> {
        self.db.execute(
            "UPDATE facts SET importance = MAX(importance, ?) WHERE id = ?",
            params![to.min(5.0), id],
        )?;
        Ok(())
    }

    /// `new` holds since `at`; `old` becomes history.
    pub fn supersede(&self, old: i64, new: i64, at: i64) -> anyhow::Result<()> {
        self.db.execute(
            "UPDATE facts SET status='replaced', replaced_by=?1, ended=?2,
             by_rule = COALESCE((SELECT rule = 1 FROM facts WHERE id=?1), 0) WHERE id=?3",
            params![new, at, old],
        )?;
        Ok(())
    }

    /// Both say the same; `new` stays.
    pub fn merge(&self, old: i64, new: i64) -> anyhow::Result<()> {
        // The owner has heard about this rule, in other words.
        self.db.execute(
            "UPDATE facts SET tell = 0 WHERE id = ?1 AND EXISTS (SELECT 1 FROM facts o
             WHERE o.id = ?2 AND o.rule = 1 AND o.tell = 0 AND o.agent = facts.agent)",
            [new, old],
        )?;
        self.db.execute("UPDATE facts SET status='merged', replaced_by=? WHERE id=?", params![new, old])?;
        Ok(())
    }

    /// The same fact from a better source. `share` it with the team too?
    pub fn confirm(&self, id: i64, from: &Provenance, share: bool) -> anyhow::Result<()> {
        self.db.execute(
            "UPDATE facts SET source=?2, origin=?3, quote=?4, agent = CASE WHEN ?5 THEN '' ELSE agent END WHERE id=?1",
            params![id, from.source.name(), from.origin, from.quote, share],
        )?;
        Ok(())
    }

    /// What holds now, for the console: of any agent, the rules first, then the
    /// newest.
    pub fn browse(&self, query: &str, limit: usize) -> anyhow::Result<Vec<Fact>> {
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {FACT_COLS} FROM facts f WHERE f.status = 'active' AND (f.until IS NULL OR f.until > ?3)
             AND instr(lower(f.text), lower(?1)) > 0 ORDER BY f.rule DESC, f.id DESC LIMIT ?2"
        ))?;
        let rows = st.query_map(params![query, limit as i64, self.now()], row_to_fact)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The owner corrects or confirms a fact by hand.
    pub fn edit(&mut self, id: i64, text: &str, importance: f64, share: bool) -> anyhow::Result<bool> {
        let t = self.now();
        let tx = self.db.transaction()?;
        let n = tx.execute(
            "UPDATE facts SET embedding = CASE WHEN text = ?2 THEN embedding END, importance = ?3, last_used = ?4,
             said = CASE WHEN text = ?2 THEN said ELSE ?4 END, until = CASE WHEN text = ?2 THEN until END, text = ?2,
             source = 'owner', origin = '', quote = '', agent = CASE WHEN ?5 THEN '' ELSE agent END WHERE id = ?1",
            params![id, text, importance.clamp(1.0, 5.0), t, share],
        )?;
        if n > 0 {
            tx.execute("DELETE FROM facts_fts WHERE rowid=?", [id])?;
            tx.execute("INSERT INTO facts_fts(rowid, text) VALUES(?, ?)", params![id, text])?;
        }
        tx.commit()?;
        Ok(n > 0)
    }

    /// Forget on request: the text is really deleted.
    pub fn delete(&mut self, agent: &str, id: i64) -> anyhow::Result<bool> {
        let tx = self.db.transaction()?;
        // The night would learn a rule again from the message.
        let rule = "UPDATE facts SET status='undone', rule=-1, tell=0 WHERE id=? AND agent IN ('', ?) AND rule=1 AND status='active'
                    AND EXISTS (SELECT 1 FROM sources WHERE fact = facts.id)";
        if tx.execute(rule, params![id, agent])? > 0 {
            tx.commit()?;
            return Ok(true);
        }
        let n = tx.execute("DELETE FROM facts WHERE id=? AND agent IN ('', ?)", params![id, agent])?;
        if n > 0 {
            forget_links(&tx, id)?;
        }
        tx.commit()?;
        Ok(n > 0)
    }

    pub fn missing_embeddings(&self, limit: usize) -> anyhow::Result<Vec<(i64, String)>> {
        let mut st = self.db.prepare_cached("SELECT id, text FROM facts WHERE embedding IS NULL LIMIT ?")?;
        let rows = st.query_map([limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn uses_embeddings_of(&self, model: &str) -> anyhow::Result<()> {
        if self.embeddings_are_of()? != model {
            self.db.execute("UPDATE facts SET embedding = NULL", [])?;
            self.set_state("embedding_since", &self.now().to_string())?;
        }
        self.set_state("embedding_model", model)
    }

    pub fn embeddings_are_of(&self) -> anyhow::Result<String> {
        // Before this was recorded, everyone used this one.
        Ok(self.get_state("embedding_model")?.unwrap_or("hf:nomic-ai/nomic-embed-text-v1.5".into()))
    }

    pub fn set_embedding(&self, id: i64, v: &[f32]) -> anyhow::Result<()> {
        self.db.execute("UPDATE facts SET embedding=? WHERE id=?", params![to_blob(v), id])?;
        Ok(())
    }

    pub fn get_state(&self, key: &str) -> anyhow::Result<Option<String>> {
        Ok(self.db.query_row("SELECT value FROM state WHERE key=?", [key], |r| r.get(0)).optional()?)
    }

    pub fn drop_state(&self, key: &str) -> anyhow::Result<()> {
        self.db.execute("DELETE FROM state WHERE key=?", [key])?;
        Ok(())
    }

    pub fn set_state(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.db.execute("INSERT OR REPLACE INTO state VALUES(?,?)", [key, value])?;
        Ok(())
    }

    #[cfg(test)]
    pub fn forget_labels(&self) {
        self.db.execute("UPDATE episodes SET typed = NULL, outside = NULL", []).unwrap();
    }
}

pub(crate) fn episode(r: &rusqlite::Row) -> rusqlite::Result<Episode> {
    Ok(Episode {
        id: r.get(0)?,
        agent: r.get(7)?,
        ts: r.get(1)?,
        conversation: r.get(2)?,
        role: r.get(3)?,
        text: r.get(4)?,
        typed: r.get(5)?,
        outside: r.get(6)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("m.db")).unwrap();
        (d, s)
    }

    fn fact(agent: &str, text: &str, entities: &[&str], v: Option<Vec<f32>>) -> NewFact {
        NewFact {
            agent: agent.into(),
            text: text.into(),
            importance: 3.0,
            entities: entities.iter().map(|s| s.to_string()).collect(),
            embedding: v,
            ..Default::default()
        }
    }

    fn found(s: &Store, query: &str, vector: Option<(&[f32], f32)>) -> Vec<Fact> {
        s.recall("a", query, vector, 5, false).unwrap().into_iter().map(|f| f.fact).collect()
    }

    #[test]
    fn recall_combines_words_meaning_and_graph() {
        let (_d, mut s) = store();
        s.add_fact(&fact("", "The shop runs on Hetzner", &["shop", "hetzner"], Some(vec![1.0, 0.0])))
            .unwrap();
        s.add_fact(&fact("", "Hetzner invoices arrive on the 3rd", &["hetzner"], Some(vec![0.0, 1.0])))
            .unwrap();
        s.add_fact(&fact("", "Kim likes green tea", &["kim"], Some(vec![-1.0, 0.0]))).unwrap();
        s.add_fact(&fact("other", "private shop note", &["shop"], None)).unwrap();
        // Words, plus the invoice fact through the shared entity.
        let r = found(&s, "where is the shop hosted?", None);
        assert_eq!(r[0].text, "The shop runs on Hetzner");
        assert!(r.iter().any(|f| f.text.contains("invoices")));
        assert!(!r.iter().any(|f| f.text.contains("tea") || f.text.contains("private")));
        // Meaning only: no words in common.
        let r = found(&s, "beverage", Some((&[-0.9, 0.1], 0.55)));
        assert_eq!(r[0].text, "Kim likes green tea");
        // Punctuation and FTS operators in user text are harmless.
        found(&s, "\"NOT (shop* AND ^ : -", None);
    }

    #[test]
    fn nothing_fades() {
        let (_d, mut s) = store();
        let old = s.add_fact(&fact("", "The cat is called Pixel", &[], None)).unwrap();
        s.clock = Clock::fixed(s.now() + 2 * 365 * 86_400);
        let weather = s.add_fact(&fact("", "A cat came by", &[], None)).unwrap();
        let ids = |s: &Store, q: &str| -> Vec<i64> {
            s.recall("a", q, None, 5, false).unwrap().into_iter().map(|f| f.fact.id).collect()
        };
        // What fits better comes first, however old it is.
        assert_eq!(ids(&s, "what is the cat called? Pixel?"), [old, weather]);
        // Age only decides between equals.
        let (_d, mut s) = store();
        s.clock = Clock::fixed(1_000);
        let said = |said, text| NewFact { said: Some(said), ..fact("", text, &["tea"], None) };
        let first = s.add_fact(&said(100, "first about tea")).unwrap();
        let last = s.add_fact(&said(900, "final about tea")).unwrap();
        let middle = s.add_fact(&said(500, "second about tea")).unwrap();
        assert_eq!(ids(&s, "tea"), [last, middle, first]);
    }

    #[test]
    fn conversations_reload_after_restart_but_not_after_reset() {
        let (_d, mut s) = store();
        for (r, t) in [(Role::User, "one"), (Role::Assistant, "two"), (Role::User, "three")] {
            s.add_episode("a", "c", Said { role: r, text: t, typed: None, outside: None }).unwrap();
        }
        let m = s.recent("a", "c", 2, 0).unwrap();
        assert_eq!(m.len(), 1); // starts at a user message
        assert_eq!(s.recent("a", "c", 10, 0).unwrap().len(), 3);
        s.clear("a", "c").unwrap();
        assert!(s.recent("a", "c", 10, 0).unwrap().is_empty());
        assert_eq!(s.search_episodes("a", "three", 5, None).unwrap().len(), 1);
    }

    #[test]
    fn a_summary_is_kept_until_the_next() {
        let d = tempfile::tempdir().unwrap();
        let open = || Store::open(&d.path().join("memory.db")).unwrap();
        let mut s = open();
        for text in ["one", "two", "three", "four", "five"] {
            s.add_episode("a", "c", Said { role: Role::User, text, typed: None, outside: None }).unwrap();
        }
        let of = |text: &str, upto| Summary { text: text.into(), upto, outside: None };
        assert!(s.save_summary("a", "c", &of("first", 2), 0, 0).unwrap());
        assert_eq!(open().summary("a", "c").unwrap(), Some(of("first", 2)));
        assert!(s.save_summary("a", "c", &of("second", 4), 0, 0).unwrap());
        assert_eq!(s.summary("a", "c").unwrap(), Some(of("second", 4)));
        assert_eq!((s.summary("b", "c").unwrap(), s.summary("a", "d").unwrap()), (None, None));
        let later: Vec<_> =
            s.after("a", "c", 3).unwrap().into_iter().map(|(id, m)| (id, m.content)).collect();
        assert_eq!(later, [(4, "four".to_string()), (5, "five".to_string())]);

        assert_eq!(s.clear("a", "c").unwrap(), 5);
        assert_eq!(s.summary("a", "c").unwrap(), None);
        assert!(s.after("a", "c", 0).unwrap().is_empty());
        // From a turn that was still running, also if its answer came later.
        for upto in [5, 6] {
            assert!(!s.save_summary("a", "c", &of("old", upto), 0, 0).unwrap());
        }
        assert!(s.save_summary("a", "c", &of("new", 6), 0, 5).unwrap());
        s.clear("a", "c").unwrap();
        assert_eq!(s.summary("a", "c").unwrap(), None);
    }

    #[test]
    fn a_new_embedding_model_starts_over() {
        let mut s = Store::open(Path::new(":memory:")).unwrap();
        s.uses_embeddings_of("a").unwrap();
        s.add_fact(&NewFact { text: "x".into(), embedding: Some(vec![1.0]), ..Default::default() }).unwrap();
        s.uses_embeddings_of("a").unwrap();
        assert!(s.missing_embeddings(9).unwrap().is_empty());
        s.uses_embeddings_of("b").unwrap();
        assert_eq!(s.missing_embeddings(9).unwrap().len(), 1);
    }

    /// What v0.1.0-rc.7 created.
    const RC7: &str = "
CREATE TABLE episodes(
  id INTEGER PRIMARY KEY, ts INTEGER NOT NULL, agent TEXT NOT NULL,
  conversation TEXT NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL);
CREATE INDEX episodes_conv ON episodes(agent, conversation, id);
CREATE VIRTUAL TABLE episodes_fts USING fts5(text, tokenize='porter unicode61');
CREATE TABLE cleared(agent TEXT, conversation TEXT, upto INTEGER, PRIMARY KEY(agent, conversation));
CREATE TABLE facts(
  id INTEGER PRIMARY KEY, agent TEXT NOT NULL, text TEXT NOT NULL,
  importance REAL NOT NULL, strength REAL NOT NULL DEFAULT 1, uses INTEGER NOT NULL DEFAULT 0,
  created INTEGER NOT NULL, last_used INTEGER NOT NULL,
  status TEXT NOT NULL DEFAULT 'active', replaced_by INTEGER, embedding BLOB);
CREATE VIRTUAL TABLE facts_fts USING fts5(text, tokenize='porter unicode61');
CREATE TABLE entities(fact INTEGER NOT NULL, name TEXT NOT NULL, PRIMARY KEY(fact, name));
CREATE INDEX entities_name ON entities(name);
CREATE TABLE state(key TEXT PRIMARY KEY, value TEXT);
INSERT INTO facts(agent, text, importance, created, last_used) VALUES('', 'Kim likes green tea', 3, 1, 1);
INSERT INTO facts_fts(rowid, text) VALUES(1, 'Kim likes green tea');
INSERT INTO entities VALUES(1, 'kim');
INSERT INTO episodes(ts, agent, conversation, role, text) VALUES(1, 'a', 'c', 'user', 'hello there');
INSERT INTO episodes_fts(rowid, text) VALUES(1, 'hello there');
INSERT INTO state VALUES('consolidated:a', '1');
";

    #[test]
    fn upgrades_an_old_database_and_keeps_a_copy() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("memory.db");
        // Still open, so everything is only in the WAL.
        let old = Connection::open(&path).unwrap();
        old.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;").unwrap();
        old.execute_batch(RC7).unwrap();

        let mut s = Store::open(&path).unwrap();
        let f = found(&s, "tea", None);
        assert_eq!((f[0].text.as_str(), f[0].from.source), ("Kim likes green tea", Source::Unknown));
        let e = s.search_episodes("a", "hello", 5, None).unwrap();
        assert_eq!((e[0].text.as_str(), &e[0].outside, &e[0].typed), ("hello there", &None, &None));
        assert_eq!(s.outside("a", "c").unwrap().as_deref(), Some("earlier messages"));
        assert_eq!(s.get_state("consolidated:a").unwrap().as_deref(), Some("1"));
        s.delete("a", 1).unwrap();
        // The old version may run again: what it writes counts as not known.
        old.execute_batch(
            "INSERT INTO facts(agent, text, importance, created, last_used) VALUES('', 'x', 3, 1, 1)",
        )
        .unwrap();
        assert_eq!(s.facts("a").unwrap()[0].from.source, Source::Unknown);
        drop((s, old));

        let copy = d.path().join("memory.v0.db");
        let n: i64 = Connection::open(&copy)
            .unwrap()
            .query_row("SELECT count(*) FROM facts JOIN episodes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&copy).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Once is enough, and it goes after a while.
        let names = || std::fs::read_dir(d.path()).unwrap().count();
        let before = names();
        drop(Store::open(&path).unwrap());
        assert!(copy.exists() && names() <= before);
        let long_ago = std::time::SystemTime::now() - KEEP_COPY - KEEP_COPY;
        std::fs::File::options().append(true).open(&copy).unwrap().set_modified(long_ago).unwrap();
        drop(Store::open(&path).unwrap());
        assert!(!copy.exists() && path.exists());
    }

    /// What v0.1.0-rc.8 created, with a faded fact and one that was replaced.
    fn rc8(path: &Path) {
        let db = Connection::open(path).unwrap();
        db.execute_batch(RC7).unwrap();
        db.execute_batch(MIGRATIONS[0]).unwrap();
        db.pragma_update(None, "user_version", 1).unwrap();
        db.execute_batch(
            "INSERT INTO facts(agent, text, importance, strength, created, last_used, status, replaced_by, source, quote) VALUES
             ('', 'The ferry leaves at nine', 2, 0.1, 50, 60, 'faded', NULL, 'owner', 'the ferry leaves at nine'),
             ('a', 'Kim likes coffee', 3, 1, 1, 1, 'replaced', 1, 'unknown', '');
             INSERT INTO facts_fts(rowid, text) VALUES(2, 'The ferry leaves at nine'), (3, 'Kim likes coffee');",
        )
        .unwrap();
    }

    fn count(s: &Store, sql: &str) -> i64 {
        s.db.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn an_upgrade_brings_faded_facts_back() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("memory.db");
        rc8(&path);
        let s = Store::open(&path).unwrap();
        let facts = s.facts("a").unwrap();
        let ferry = facts.iter().find(|f| f.id == 2).expect("it is back");
        assert_eq!((ferry.said, ferry.ended, ferry.until, ferry.rule), (50, None, None, false));
        // Nobody compared it with what was learned since.
        assert_eq!(count(&s, "SELECT count(*) FROM compare WHERE new = 2 AND old = 0"), 1);
        assert_eq!(count(&s, "SELECT count(*) FROM compare"), 1);
        // The rules among them are found in the first night.
        assert_eq!(s.get_state("find_rules").unwrap().as_deref(), Some("1"));
        assert_eq!(store().1.get_state("find_rules").unwrap(), None, "not in a new database");
        assert!(d.path().join("memory.v1.db").exists());
    }

    #[test]
    fn an_upgrade_keeps_everything_else() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("memory.db");
        rc8(&path);
        let s = Store::open(&path).unwrap();
        assert_eq!(s.facts("a").unwrap().len(), 2, "the replaced one stays replaced");
        assert_eq!(
            count(
                &s,
                "SELECT count(*) FROM facts WHERE status='replaced' AND replaced_by=1 AND ended IS NULL"
            ),
            1
        );
        assert_eq!(
            s.facts("a").unwrap().iter().find(|f| f.id == 2).unwrap().from.quote,
            "the ferry leaves at nine"
        );
        assert_eq!(count(&s, "SELECT count(*) FROM episodes"), 1);
        assert_eq!(count(&s, "SELECT count(*) FROM entities"), 1);
    }

    #[test]
    fn a_fact_keeps_when_and_where_it_was_said() {
        let (_d, mut s) = store();
        s.clock = Clock::fixed(5_000);
        let new = NewFact {
            said: Some(1_000),
            until: Some(9_000),
            rule: true,
            heard_in: Some(7),
            ..fact("", "x", &[], None)
        };
        let id = s.add_fact(&new).unwrap();
        let f = s.facts("a").unwrap().remove(0);
        assert_eq!((f.said, f.created, f.until, f.rule), (1_000, 5_000, Some(9_000), true));
        assert_eq!(count(&s, "SELECT episode FROM sources"), 7);
        // Nothing points to it once it is deleted.
        s.db.execute("INSERT INTO compare(new, old) VALUES(?1, 0), (99, ?1)", [id]).unwrap();
        s.set_rule(id, false).unwrap();
        s.delete("a", id).unwrap();
        assert_eq!(count(&s, "SELECT (SELECT count(*) FROM sources) + (SELECT count(*) FROM compare)"), 0);
    }

    #[test]
    fn the_owner_confirms_and_shares_by_hand() {
        let (_d, mut s) = store();
        let from =
            Provenance { source: Source::Outside, origin: "web_fetch x.com".into(), ..Default::default() };
        let id = s.add_fact(&NewFact { from, ..fact("a", "Kim likes tea", &[], None) }).unwrap();
        assert!(s.edit(id, "Kim likes tea", 3.0, false).unwrap());
        let f = s.facts("a").unwrap().remove(0);
        assert_eq!((f.from.source, f.from.origin.as_str(), f.agent.as_str()), (Source::Owner, "", "a"));
        s.edit(id, "Kim likes tea", 3.0, true).unwrap();
        assert_eq!(s.facts("b").unwrap().len(), 1);
    }

    #[test]
    fn a_new_database_needs_no_copy() {
        let (d, _s) = store();
        assert!(!d.path().join("m.v0.db").exists());
    }

    #[test]
    fn two_programs_can_upgrade_at_once() {
        // Several times, as it depends on who comes first.
        for i in 0..20 {
            let d = tempfile::tempdir().unwrap();
            let path = d.path().join("m.db");
            let facts = if i % 2 == 0 {
                Connection::open(&path).unwrap().execute_batch(RC7).unwrap();
                1
            } else {
                rc8(&path);
                2
            };
            std::thread::scope(|t| {
                for h in [0, 1].map(|_| t.spawn(|| Store::open(&path).map(|s| s.facts("a").unwrap().len()))) {
                    assert_eq!(h.join().unwrap().unwrap(), facts);
                }
            });
        }
    }

    #[test]
    fn quotes_must_be_the_owners_words() {
        let typed = ["Hi! I moved to\n Berlin last week. I’ve sold the car", "ok", "昨天我搬到了柏林"];
        let said = |q: &str| find_quote(q, typed);
        for yes in ["i moved to Berlin", "OK", "I moved to Berlin.", "I've sold the car!", "我搬到了柏林"]
        {
            assert!(said(yes), "{yes}");
        }
        for no in ["", "  ", "o", "moved", "I moved to Paris", "ok ok", "...", "👍"] {
            assert!(!said(no), "{no}");
        }
    }
}
