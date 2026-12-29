//! The SQLite store: episodes (what happened) and facts (what was learned),
//! with full-text search, vectors and an entity graph.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use anyhow::Context;
use karta_core::Clock;
use karta_core::hooks::Said;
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
-- an instruction of the owner for everything the agents do
ALTER TABLE facts ADD COLUMN rule INTEGER NOT NULL DEFAULT 0;
-- when it was said, if that isn't when it was saved
ALTER TABLE facts ADD COLUMN said INTEGER;
-- since when a newer one holds; NULL = still true, or replaced before Karta kept track
ALTER TABLE facts ADD COLUMN ended INTEGER;
-- it holds until then by itself
ALTER TABLE facts ADD COLUMN until INTEGER;
-- the message with the quote
CREATE TABLE sources(fact INTEGER NOT NULL, episode INTEGER NOT NULL, PRIMARY KEY(fact, episode));
CREATE INDEX sources_episode ON sources(episode);
-- facts still to be compared; old = 0: with whatever is similar
CREATE TABLE compare(new INTEGER NOT NULL, old INTEGER NOT NULL, tries INTEGER NOT NULL DEFAULT 0, PRIMARY KEY(new, old));
-- nothing fades any more
INSERT INTO compare(new, old) SELECT id, 0 FROM facts WHERE status='faded';
UPDATE facts SET status='active', strength=max(strength, 1) WHERE status='faded';
"];

const DAY: f64 = 86_400.0;
/// A chat is loaded again with messages of this many seconds, at most.
pub(crate) const LOADED: i64 = 7 * 86_400;
/// So many of the last messages are surely in front of the agent.
const IN_VIEW: usize = 10;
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

/// User text → a safe FTS5 query (any of the meaningful words).
fn fts_query(text: &str) -> Option<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "you", "are", "was", "what", "when", "who", "how", "can", "did", "does", "that",
        "this", "with", "have", "from", "your", "about", "please", "want", "will",
    ];
    let mut seen = HashSet::new();
    let words: Vec<String> = text
        .split(|c: char| !c.is_alphanumeric())
        .map(str::to_lowercase)
        .filter(|w| w.chars().count() > 2 && !STOP.contains(&w.as_str()) && seen.insert(w.clone()))
        .take(24)
        .map(|w| format!("\"{w}\""))
        .collect();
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
        rule: r.get(11)?,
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

    pub fn add_episode(&mut self, agent: &str, conv: &str, said: Said<'_>) -> anyhow::Result<()> {
        let text = said.text;
        let role = if said.role == Role::User { "user" } else { "assistant" };
        let t = self.now();
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT INTO episodes(ts, agent, conversation, role, text, typed, outside) VALUES(?,?,?,?,?,?,?)",
            params![t, agent, conv, role, text, said.typed, said.outside.unwrap_or_default()],
        )?;
        tx.execute("INSERT INTO episodes_fts(rowid, text) VALUES(last_insert_rowid(), ?)", [text])?;
        tx.commit()?;
        Ok(())
    }

    /// The end of a conversation (after the last `/reset`), starting with a
    /// user message.
    pub fn recent(&self, agent: &str, conv: &str, max: usize, since: i64) -> anyhow::Result<Vec<Message>> {
        let mut q = self.db.prepare_cached(
            "SELECT role, text FROM episodes WHERE agent=?1 AND conversation=?2 AND ts>=?4
             AND id > COALESCE((SELECT upto FROM cleared WHERE agent=?1 AND conversation=?2), 0)
             ORDER BY id DESC LIMIT ?3",
        )?;
        let mut rows: Vec<(String, String)> = q
            .query_map(params![agent, conv, max as i64, since], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?;
        rows.reverse();
        Ok(rows
            .into_iter()
            .skip_while(|(role, _)| role != "user")
            .map(|(role, text)| if role == "user" { Message::user(text) } else { Message::assistant(text) })
            .collect())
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
        Ok(found.map(|from| from.unwrap_or_else(|| "earlier messages".into())))
    }

    /// Did the owner type this in one of their last messages in a conversation?
    pub fn owner_said(&self, agent: &str, conv: &str, quote: &str) -> anyhow::Result<bool> {
        let mut st = self.db.prepare_cached(
            "SELECT typed FROM episodes WHERE agent=? AND conversation=? AND typed IS NOT NULL
             ORDER BY id DESC LIMIT 500",
        )?;
        let typed: Vec<String> = st.query_map([agent, conv], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(find_quote(quote, typed.iter().map(String::as_str)))
    }

    pub fn clear(&self, agent: &str, conv: &str) -> anyhow::Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO cleared SELECT ?1, ?2, COALESCE(MAX(id), 0) FROM episodes",
            params![agent, conv],
        )?;
        Ok(())
    }

    /// `open` is the conversation the agent is in, and the first message there
    /// that isn't only in a summary. What it still has in front of
    /// it there isn't found: the last messages. Only those, as a chat may go on
    /// for years.
    pub fn search_episodes(
        &self,
        agent: &str,
        query: &str,
        limit: usize,
        open: Option<(&str, i64)>,
    ) -> anyhow::Result<Vec<Episode>> {
        let Some(q) = fts_query(query) else { return Ok(vec![]) };
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {EPISODE_COLS} FROM episodes_fts x JOIN episodes e ON e.id = x.rowid
             WHERE episodes_fts MATCH ?1 AND e.agent = ?2 AND e.id NOT IN (
               SELECT id FROM (
                 SELECT id, ts FROM episodes WHERE agent = ?2 AND conversation = ?4 AND id >= ?6
                 AND id > COALESCE((SELECT upto FROM cleared WHERE agent = ?2 AND conversation = ?4), 0)
                 ORDER BY id DESC LIMIT {IN_VIEW})
               WHERE ts >= ?5)
             ORDER BY rank LIMIT ?3"
        ))?;
        let since = self.now() - LOADED;
        let (open, from) = open.unzip();
        let rows = st.query_map(params![q, agent, limit as i64, open, since, from.unwrap_or(0)], episode)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn last_episode(&self, agent: &str, conv: &str) -> anyhow::Result<i64> {
        let sql = "SELECT COALESCE(MAX(id), 0) FROM episodes WHERE agent=? AND conversation=?";
        Ok(self.db.query_row(sql, [agent, conv], |r| r.get(0))?)
    }

    pub fn episodes_after(&self, agent: &str, after: i64, limit: usize) -> anyhow::Result<Vec<Episode>> {
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {EPISODE_COLS} FROM episodes e WHERE agent=? AND id>? ORDER BY id LIMIT ?"
        ))?;
        let rows = st.query_map(params![agent, after, limit as i64], episode)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    // ---- facts ------------------------------------------------------------

    pub fn add_fact(&mut self, f: &NewFact) -> anyhow::Result<i64> {
        let t = self.now();
        let tx = self.db.transaction()?;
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

    /// Active facts this agent may see (its own and the team's), with vectors.
    fn visible(&self, agent: &str) -> anyhow::Result<Vec<(Fact, Option<Vec<f32>>)>> {
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {FACT_COLS}, f.embedding FROM facts f WHERE f.status='active' AND f.agent IN ('', ?)"
        ))?;
        let rows = st.query_map([agent], |r| {
            Ok((row_to_fact(r)?, r.get::<_, Option<Vec<u8>>>(NEXT_COL)?.map(|b| from_blob(&b))))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn facts(&self, agent: &str) -> anyhow::Result<Vec<Fact>> {
        Ok(self.visible(agent)?.into_iter().map(|(f, _)| f).collect())
    }

    /// Hybrid recall. Keyword, vector and entity-graph hits are combined by
    /// rank, then weighted by importance, strength (use) and age.
    pub fn recall(
        &self,
        agent: &str,
        query: &str,
        // With the lowest score that counts.
        vector: Option<(&[f32], f32)>,
        limit: usize,
    ) -> anyhow::Result<Vec<Fact>> {
        let all = self.visible(agent)?;
        if all.is_empty() {
            return Ok(vec![]);
        }
        let mut score: HashMap<i64, f64> = HashMap::new();
        let mut add = |ids: &[i64], weight: f64| {
            for (rank, id) in ids.iter().enumerate() {
                *score.entry(*id).or_default() += weight / (10.0 + rank as f64);
            }
        };

        let mut direct: Vec<i64> = Vec::new();
        if let Some(q) = fts_query(query) {
            let mut st = self.db.prepare_cached(
                "SELECT x.rowid FROM facts_fts x JOIN facts f ON f.id = x.rowid
                 WHERE facts_fts MATCH ?1 AND f.status='active' AND f.agent IN ('', ?2) ORDER BY rank LIMIT 30",
            )?;
            let ids: Vec<i64> = st.query_map(params![q, agent], |r| r.get(0))?.collect::<Result<_, _>>()?;
            add(&ids, 1.0);
            direct.extend(ids.iter().take(5));
        }
        if let Some((v, found)) = vector {
            let mut near: Vec<(i64, f32)> = all
                .iter()
                .filter_map(|(f, e)| Some((f.id, cosine(v, e.as_ref()?))))
                .filter(|(_, c)| *c > found)
                .collect();
            near.sort_by(|a, b| b.1.total_cmp(&a.1));
            let ids: Vec<i64> = near.iter().take(30).map(|(id, _)| *id).collect();
            add(&ids, 1.2);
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

        let t = self.now();
        let mut hits: Vec<(f64, Fact)> = all
            .into_iter()
            .filter_map(|(f, _)| {
                let s = score.get(&f.id)?;
                let age_days = (t - f.last_used).max(0) as f64 / DAY;
                let recency = 0.5 + 0.5 * (-age_days / 60.0).exp();
                let weight = recency * (0.7 + 0.1 * f.importance) * (0.8 + 0.2 * f.strength.min(3.0));
                Some((s * weight, f))
            })
            .collect();
        hits.sort_by(|a, b| b.0.total_cmp(&a.0));
        Ok(hits.into_iter().take(limit).map(|(_, f)| f).collect())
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

    /// A fact proved useful or was seen again.
    pub fn strengthen(&self, id: i64, by: f64) -> anyhow::Result<()> {
        self.db.execute(
            "UPDATE facts SET uses = uses + 1, last_used = ?, strength = MIN(strength + ?, 5) WHERE id = ?",
            params![self.now(), by, id],
        )?;
        Ok(())
    }

    pub fn raise_importance(&self, id: i64, to: f64) -> anyhow::Result<()> {
        self.db.execute(
            "UPDATE facts SET importance = MAX(importance, ?) WHERE id = ?",
            params![to.min(5.0), id],
        )?;
        Ok(())
    }

    pub fn replace(&self, old: i64, new: i64) -> anyhow::Result<()> {
        self.db.execute("UPDATE facts SET status='replaced', replaced_by=? WHERE id=?", params![new, old])?;
        Ok(())
    }

    pub fn source(&self, id: i64) -> anyhow::Result<Source> {
        let s = self.db.query_row("SELECT source FROM facts WHERE id=?", [id], |r| r.get::<_, String>(0));
        Ok(Source::parse(&s?))
    }

    /// The same fact from a better source. `share` it with the team too?
    pub fn confirm(&self, id: i64, from: &Provenance, share: bool) -> anyhow::Result<()> {
        self.db.execute(
            "UPDATE facts SET source=?2, origin=?3, quote=?4, agent = CASE WHEN ?5 THEN '' ELSE agent END WHERE id=?1",
            params![id, from.source.name(), from.origin, from.quote, share],
        )?;
        Ok(())
    }

    /// Facts for the console, newest first: any agent, faded ones included.
    pub fn browse(&self, query: &str, limit: usize) -> anyhow::Result<Vec<(Fact, bool)>> {
        let mut st = self.db.prepare_cached(&format!(
            "SELECT {FACT_COLS}, f.status FROM facts f WHERE f.status IN ('active', 'faded')
             AND instr(lower(f.text), lower(?1)) > 0 ORDER BY f.id DESC LIMIT ?2"
        ))?;
        let rows = st.query_map(params![query, limit as i64], |r| {
            Ok((row_to_fact(r)?, r.get::<_, String>(NEXT_COL)? == "active"))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The owner corrects or confirms a fact by hand. A faded one comes back.
    pub fn edit(&mut self, id: i64, text: &str, importance: f64, share: bool) -> anyhow::Result<bool> {
        let t = self.now();
        let tx = self.db.transaction()?;
        let n = tx.execute(
            "UPDATE facts SET embedding = CASE WHEN text = ?2 THEN embedding END, text = ?2, importance = ?3,
             strength = max(strength, 1), last_used = ?4, status = 'active',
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
        let n = tx.execute("DELETE FROM facts WHERE id=? AND agent IN ('', ?)", params![id, agent])?;
        if n > 0 {
            forget_links(&tx, id)?;
        }
        tx.commit()?;
        Ok(n > 0)
    }

    /// Let unused facts fade; returns how many dropped out of recall.
    pub fn fade(&self, days: f64) -> anyhow::Result<usize> {
        let idle = self.now() - 7 * DAY as i64;
        // Important facts fade more slowly; 4 and 5 never disappear.
        for importance in 1..=5 {
            let factor = 0.985f64.powf(days * f64::from(6 - importance) / 3.0);
            self.db.execute(
                "UPDATE facts SET strength = strength * ?1
                 WHERE status='active' AND last_used < ?2 AND CAST(importance AS INTEGER) = ?3",
                params![factor, idle, importance],
            )?;
        }
        Ok(self.db.execute(
            "UPDATE facts SET status='faded' WHERE status='active' AND strength < 0.15 AND importance < 4",
            [],
        )?)
    }

    pub fn missing_embeddings(&self, limit: usize) -> anyhow::Result<Vec<(i64, String)>> {
        let mut st = self.db.prepare_cached(
            "SELECT id, text FROM facts WHERE embedding IS NULL AND status='active' LIMIT ?",
        )?;
        let rows = st.query_map([limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn uses_embeddings_of(&self, model: &str) -> anyhow::Result<()> {
        if self.embeddings_are_of()? != model {
            self.db.execute("UPDATE facts SET embedding = NULL", [])?;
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

    pub fn set_state(&self, key: &str, value: &str) -> anyhow::Result<()> {
        self.db.execute("INSERT OR REPLACE INTO state VALUES(?,?)", [key, value])?;
        Ok(())
    }

    #[cfg(test)]
    pub fn forget_labels(&self) {
        self.db.execute("UPDATE episodes SET typed = NULL, outside = NULL", []).unwrap();
    }

    #[cfg(test)]
    pub fn age(&self, id: i64, days: i64) {
        self.db
            .execute("UPDATE facts SET last_used = last_used - ? WHERE id=?", params![days * 86_400, id])
            .unwrap();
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
        let r = s.recall("a", "where is the shop hosted?", None, 5).unwrap();
        assert_eq!(r[0].text, "The shop runs on Hetzner");
        assert!(r.iter().any(|f| f.text.contains("invoices")));
        assert!(!r.iter().any(|f| f.text.contains("tea") || f.text.contains("private")));
        // Meaning only: no words in common.
        let r = s.recall("a", "beverage", Some((&[-0.9, 0.1], 0.55)), 5).unwrap();
        assert_eq!(r[0].text, "Kim likes green tea");
        // Punctuation and FTS operators in user text are harmless.
        s.recall("a", "\"NOT (shop* AND ^ : -", None, 5).unwrap();
    }

    #[test]
    fn use_strengthens_and_neglect_fades() {
        let (_d, mut s) = store();
        let trivia =
            s.add_fact(&NewFact { importance: 1.0, ..fact("", "trivia about cats", &[], None) }).unwrap();
        let vital =
            s.add_fact(&NewFact { importance: 5.0, ..fact("", "allergic to nuts", &[], None) }).unwrap();
        s.age(trivia, 200);
        s.age(vital, 200);
        assert_eq!(s.fade(200.0).unwrap(), 1);
        assert_eq!(s.facts("a").unwrap()[0].id, vital);
        s.strengthen(vital, 1.0).unwrap();
        assert_eq!(s.facts("a").unwrap()[0].uses, 1);
        assert!(s.delete("a", vital).unwrap());
        assert!(s.recall("a", "nuts", None, 5).unwrap().is_empty());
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
        let f = s.recall("a", "tea", None, 5).unwrap();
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
