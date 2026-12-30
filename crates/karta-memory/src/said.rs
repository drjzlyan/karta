//! Searching everything that was said, by words and by meaning.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use rusqlite::{OptionalExtension, named_params, params};

use crate::passages::{closeness, cut, to_bytes};
use crate::store::{
    CANDIDATES, EPISODE_COLS, Episode, IN_VIEW, LOADED, Store, episode, fts_query, search_words,
};
use crate::{Memory, REMOVED};

/// A message, and the part of it that fits the search best.
#[derive(Debug, Clone)]
pub struct Heard {
    pub episode: Episode,
    pub passage: Range<usize>,
}

/// What a search means.
#[derive(Debug, Clone, Copy)]
pub struct Sought<'a> {
    pub vector: &'a [f32],
    /// The lowest score that counts.
    pub lowest: f32,
    /// Who made the vector. Those of others can't be compared with it.
    pub model: &'a str,
}

/// Which messages may be found.
#[derive(Debug, Clone)]
pub struct Scope {
    pub agent: String,
    /// The conversation the agent is in, and the first message there that isn't
    /// only in a summary. What it still has in front of it there isn't found:
    /// the last messages. Only those, as a chat may go on for years.
    pub open: Option<(String, i64)>,
    /// From the first second to before the last.
    pub days: Option<Range<i64>>,
}

/// The one condition for every way of searching.
fn allowed() -> String {
    format!(
        "e.agent = :agent AND (:from IS NULL OR e.ts >= :from) AND (:to IS NULL OR e.ts < :to)
         AND e.id NOT IN (
           SELECT id FROM (
             SELECT id, ts FROM episodes WHERE agent = :agent AND conversation = :open AND id >= :first
             AND id > COALESCE((SELECT upto FROM cleared WHERE agent = :agent AND conversation = :open), 0)
             ORDER BY id DESC LIMIT {IN_VIEW})
           WHERE ts >= :loaded)"
    )
}

/// Bytes of a message and its neighbours, how many of those on each side, and
/// how much of each. What a tool may answer is counted in bytes, too.
const ROOM: usize = 8_000;
const NEIGHBOURS: usize = 4;
const NEIGHBOUR: usize = 300;

impl Store {
    /// The rows of `sql`, which has [`allowed`] in it.
    fn in_scope<T>(
        &self,
        sql: &str,
        scope: &Scope,
        query: &str,
        mut row: impl FnMut(&rusqlite::Row) -> rusqlite::Result<T>,
    ) -> anyhow::Result<Vec<T>> {
        let mut st = self.db.prepare_cached(sql)?;
        let (open, first) = scope.open.as_ref().map(|(chat, id)| (chat.as_str(), *id)).unzip();
        let (from, to) = scope.days.as_ref().map(|d| (d.start, d.end)).unzip();
        let mut rows = st.query(named_params! {
            ":agent": scope.agent, ":open": open, ":first": first.unwrap_or(0), ":from": from, ":to": to,
            ":loaded": self.now() - LOADED, ":query": query,
        })?;
        let mut found = vec![];
        while let Some(r) = rows.next()? {
            found.push(row(r)?);
        }
        Ok(found)
    }

    /// Messages with any of the words, the best first.
    pub fn with_words(&self, query: &str, scope: &Scope, limit: usize) -> anyhow::Result<Vec<Episode>> {
        let Some(q) = fts_query(query) else { return Ok(vec![]) };
        let sql = format!(
            "SELECT {EPISODE_COLS} FROM episodes_fts x JOIN episodes e ON e.id = x.rowid
             WHERE episodes_fts MATCH :query AND {} ORDER BY rank, e.id DESC LIMIT {limit}",
            allowed()
        );
        self.in_scope(&sql, scope, &q, episode)
    }

    /// Messages with a passage closer to `vector` than the lowest that counts, and that
    /// passage, the closest first.
    fn with_meaning(&self, sought: &Sought, scope: &Scope) -> anyhow::Result<Vec<(i64, Range<usize>)>> {
        let vector = to_bytes(sought.vector);
        let mut best: HashMap<i64, (f32, Range<usize>)> = HashMap::new();
        // Nearly all of them are read, so an index would only slow it down.
        let mut st = self.db.prepare_cached(
            "SELECT episode, start, stop, embedding FROM passages NOT INDEXED WHERE model = ?",
        )?;
        let mut rows = st.query([sought.model])?;
        while let Some(r) = rows.next()? {
            let c = closeness(&vector, r.get_ref(3)?.as_blob()?);
            if c > sought.lowest {
                let id = r.get(0)?;
                if best.get(&id).is_none_or(|(b, _)| c > *b) {
                    best.insert(id, (c, r.get::<_, i64>(1)? as usize..r.get::<_, i64>(2)? as usize));
                }
            }
        }
        let mut best: Vec<_> = best.into_iter().collect();
        best.sort_by(|(a, (x, _)), (b, (y, _))| y.total_cmp(x).then(b.cmp(a)));
        // Whose they are comes last: looking at every message takes much longer.
        let sql = format!(
            "SELECT e.id FROM episodes e WHERE e.id IN (SELECT value FROM json_each(:query)) AND {}",
            allowed()
        );
        let mut found = vec![];
        for part in best.chunks(500) {
            let ids: Vec<i64> = part.iter().map(|(id, _)| *id).collect();
            let ids = serde_json::to_string(&ids)?;
            let allowed: HashSet<i64> = self.in_scope(&sql, scope, &ids, |r| r.get(0))?.into_iter().collect();
            let part = part.iter().filter(|(id, _)| allowed.contains(id));
            found.extend(part.map(|(id, (_, place))| (*id, place.clone())));
            if found.len() >= CANDIDATES {
                break;
            }
        }
        found.truncate(CANDIDATES);
        Ok(found)
    }

    /// Words and meaning, combined by rank as in [`Store::recall`].
    pub fn search_said(
        &self,
        query: &str,
        sought: Option<Sought>,
        scope: &Scope,
        limit: usize,
    ) -> anyhow::Result<Vec<Heard>> {
        let mut score: HashMap<i64, f64> = HashMap::new();
        let mut near: HashMap<i64, Range<usize>> = HashMap::new();
        let mut known: HashMap<i64, Episode> = HashMap::new();
        for (rank, e) in self.with_words(query, scope, CANDIDATES)?.into_iter().enumerate() {
            score.insert(e.id, 1.0 / (10.0 + rank as f64));
            known.insert(e.id, e);
        }
        if let Some(sought) = sought {
            for (rank, (id, place)) in self.with_meaning(&sought, scope)?.into_iter().enumerate() {
                *score.entry(id).or_default() += 1.2 / (10.0 + rank as f64);
                near.insert(id, place);
            }
        }
        let mut best: Vec<(i64, f64)> = score.into_iter().collect();
        best.sort_by(|(a, x), (b, y)| y.total_cmp(x).then(b.cmp(a)));
        let words = search_words(query);
        let mut found = vec![];
        for (id, _) in best {
            if found.len() == limit {
                break;
            }
            let e = match known.remove(&id) {
                Some(e) => e,
                None => self.message(id)?,
            };
            // An older Karta may have removed it, which knows nothing of passages.
            if e.text == REMOVED {
                continue;
            }
            let passage = best_part(&e.text, &words, near.remove(&id));
            found.push(Heard { episode: e, passage });
        }
        Ok(found)
    }

    /// Everything in `scope` by time, without the heartbeat, which only talks to
    /// itself. The first ones that aren't `known`, and how many more there are.
    pub fn said_then(
        &self,
        scope: &Scope,
        known: &[i64],
        limit: usize,
    ) -> anyhow::Result<(Vec<Heard>, usize)> {
        let sql = format!(
            "SELECT e.id FROM episodes e WHERE {} AND e.text != :query AND e.conversation NOT LIKE 'heartbeat:%' ORDER BY e.id",
            allowed()
        );
        let mut ids: Vec<i64> = self.in_scope(&sql, scope, REMOVED, |r| r.get(0))?;
        ids.retain(|id| !known.contains(id));
        let more = ids.len().saturating_sub(limit);
        let heard = |id: &i64| {
            let e = self.message(*id)?;
            Ok(Heard { passage: best_part(&e.text, &[], None), episode: e })
        };
        Ok((ids.iter().take(limit).map(heard).collect::<anyhow::Result<_>>()?, more))
    }

    /// A message of this agent with those before and after it in the same chat,
    /// in their order. Together they have about
    /// [`ROOM`] bytes. A long one starts where it fits `query` best.
    pub fn around(
        &self,
        agent: &str,
        id: i64,
        query: &str,
        vector: Option<Sought<'_>>,
    ) -> anyhow::Result<Option<Vec<Heard>>> {
        let sql = format!("SELECT {EPISODE_COLS} FROM episodes e WHERE e.id = ? AND e.agent = ?");
        let mut st = self.db.prepare_cached(&sql)?;
        let Some(it) = st.query_row(params![id, agent], episode).optional()? else { return Ok(None) };
        let near = match vector {
            Some(v) => self.closest_part(id, &v)?,
            None => None,
        };
        let start = match query.is_empty() {
            true => 0,
            false => best_part(&it.text, &search_words(query), near).start,
        };
        let mut left = ROOM;
        let mut take = |e: Episode, start: usize, most: usize| {
            let most = start + most.min(left);
            let ends = e.text[start..].char_indices().map(|(at, c)| start + at + c.len_utf8());
            let end = ends.take_while(|end| *end <= most).last().unwrap_or(start);
            left = left.saturating_sub(end - start);
            Heard { passage: start..end, episode: e }
        };
        let side = |sql: &str| -> anyhow::Result<Vec<Episode>> {
            let sql = format!(
                "SELECT {EPISODE_COLS} FROM episodes e WHERE e.agent = ? AND e.conversation = ? AND {sql} LIMIT {NEIGHBOURS}"
            );
            let mut st = self.db.prepare_cached(&sql)?;
            let rows = st.query_map(params![agent, it.conversation, id], episode)?;
            Ok(rows.collect::<Result<_, _>>()?)
        };
        let (before, after) = (side("e.id < ? ORDER BY e.id DESC")?, side("e.id > ? ORDER BY e.id")?);
        let mut all = vec![take(it, start, ROOM - 2 * NEIGHBOURS * NEIGHBOUR)];
        let rest = ROOM.saturating_sub(all[0].passage.len());
        let each = rest / (before.len() + after.len()).max(1);
        all.extend(before.into_iter().chain(after).map(|e| take(e, 0, each)));
        all.sort_by_key(|h| h.episode.id);
        Ok(Some(all))
    }

    fn closest_part(&self, episode: i64, sought: &Sought) -> anyhow::Result<Option<Range<usize>>> {
        let vector = to_bytes(sought.vector);
        let sql = "SELECT start, stop, embedding FROM passages WHERE episode = ? AND model = ?";
        let mut st = self.db.prepare_cached(sql)?;
        let rows = st.query_map(params![episode, sought.model], |r| {
            let c = closeness(&vector, r.get_ref(2)?.as_blob()?);
            Ok((c, r.get::<_, i64>(0)? as usize..r.get::<_, i64>(1)? as usize))
        })?;
        let parts = rows.collect::<Result<Vec<_>, _>>()?;
        Ok(parts.into_iter().max_by(|(a, _), (b, _)| a.total_cmp(b)).map(|(_, p)| p))
    }

    fn message(&self, id: i64) -> anyhow::Result<Episode> {
        let sql = format!("SELECT {EPISODE_COLS} FROM episodes e WHERE e.id = ?");
        Ok(self.db.prepare_cached(&sql)?.query_row([id], episode)?)
    }
}

/// The passage with the most of `words`. Between equals, the one that is `near`
/// by its meaning, or else the first.
pub(crate) fn best_part(text: &str, words: &[String], near: Option<Range<usize>>) -> Range<usize> {
    let count = |p: &Range<usize>| {
        let lower = text[p.clone()].to_lowercase();
        let there: HashSet<&str> = lower.split(|c: char| !c.is_alphanumeric()).collect();
        words.iter().filter(|w| there.iter().any(|t| same_word(w, t))).count()
    };
    let parts = cut(text).into_iter().map(|p| (count(&p), near.as_ref() == Some(&p), p));
    // Of several equal ones, `max_by_key` takes the last.
    parts.rev().max_by_key(|(n, is_near, _)| (*n, *is_near)).map_or(0..text.len(), |(.., p)| p)
}

/// "paint" and "painted", more or less as the index of words sees it.
fn same_word(a: &str, b: &str) -> bool {
    let (x, y) = (a.chars().count(), b.chars().count());
    let common = a.chars().zip(b.chars()).take_while(|(a, b)| a == b).count();
    a == b || x != y && x.abs_diff(y) <= 3 && common >= 3 && common + 1 >= x.min(y)
}

/// A part of a text on one line, with dots where it goes on.
pub(crate) fn excerpt(text: &str, part: &Range<usize>) -> String {
    let line = text[part.clone()].split_whitespace().collect::<Vec<_>>().join(" ");
    let dots = |more: &str| if more.trim().is_empty() { "" } else { "…" };
    format!("{}{line}{}", dots(&text[..part.start]), dots(&text[part.end..]))
}

impl Memory {
    /// What was said that fits `query`, the best first. `vector` is of the
    /// query; without one, words have to do.
    pub async fn search_said(
        self: &Arc<Self>,
        query: &str,
        vector: Option<Vec<f32>>,
        scope: Scope,
        limit: usize,
    ) -> anyhow::Result<Vec<Heard>> {
        let (m, query, lowest) = (self.clone(), query.to_string(), self.closeness().found);
        let model = self.search_model()?;
        // It goes through all of them.
        tokio::task::spawn_blocking(move || {
            let sought = vector.as_deref().map(|vector| Sought { vector, lowest, model: &model });
            m.db().search_said(&query, sought, &scope, limit)
        })
        .await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_in_their_other_forms() {
        for (a, b) in [("key", "keys"), ("paint", "painted"), ("move", "moving"), ("木", "木")] {
            assert!(same_word(a, b) && same_word(b, a), "{a} {b}");
        }
        for (a, b) in [("hall", "halt"), ("key", "keep"), ("car", "cat"), ("may", "ma"), ("in", "inn")] {
            assert!(!same_word(a, b), "{a} {b}");
        }
    }
}
