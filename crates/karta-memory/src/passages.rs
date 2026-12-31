//! Messages cut into passages, so that the right part of a long one is found.
//! A passage is a place in its message, not a second copy of the text.

use std::ops::Range;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::forget::REMOVED;
use crate::store::Store;

/// Characters in a passage, and how many of them the next one may repeat.
const MAX: usize = 800;
const OVERLAP: usize = 150;

/// Vectors of the last model are kept for so many seconds.
const KEEP_VECTORS: i64 = 2 * 86_400;

/// The passages of a message, as places in its bytes. None if there is nothing
/// to find in it.
pub fn cut(text: &str) -> Vec<Range<usize>> {
    if text.trim().is_empty() {
        return vec![];
    }
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let byte = |i: usize| chars.get(i).map_or(text.len(), |(at, _)| *at);
    let space = |i: usize| chars[i].1.is_whitespace();
    // May a passage end before this character?
    let paragraph = |i: usize| chars[i - 1].1 == '\n' && chars[i - 2].1 == '\n';
    let sentence = |i: usize| match chars[i - 1].1 {
        '\n' | '。' | '！' | '？' => true,
        '.' | '!' | '?' => space(i),
        _ => false,
    };
    let word = |i: usize| space(i - 1) || space(i);
    let mut found = Vec::new();
    let mut start = 0;
    while chars.len() - start > MAX {
        // Not too early, or there would be many small ones.
        let places = || (start + MAX / 2..=start + MAX).rev();
        let end = places()
            .find(|i| paragraph(*i))
            .or_else(|| places().find(|i| sentence(*i)))
            .or_else(|| places().find(|i| word(*i)))
            .unwrap_or(start + MAX);
        found.push(byte(start)..byte(end));
        start = (end - OVERLAP..end).find(|i| space(i - 1) && !space(*i)).unwrap_or(end - OVERLAP);
    }
    found.push(byte(start)..text.len());
    found
}

/// One byte for each number is enough to compare by, and a quarter of the size.
pub(crate) fn to_bytes(v: &[f32]) -> Vec<u8> {
    let max = v.iter().fold(0f32, |m, x| m.max(x.abs()));
    let scale = if max > 0.0 { 127.0 / max } else { 0.0 };
    v.iter().map(|x| (x * scale).round() as i8 as u8).collect()
}

/// The cosine of two vectors as they are stored.
pub(crate) fn closeness(a: &[u8], b: &[u8]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    // Whole numbers, as the compiler makes that much faster.
    let (mut dot, mut aa, mut bb) = (0i32, 0i32, 0i32);
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (*x as i8 as i32, *y as i8 as i32);
        dot += x * y;
        aa += x * x;
        bb += y * y;
    }
    if aa == 0 || bb == 0 { 0.0 } else { dot as f32 / ((aa as f32).sqrt() * (bb as f32).sqrt()) }
}

/// Of a message that was removed. A copy may be older than passages.
pub(crate) fn forget(db: &Connection, episode: i64) -> rusqlite::Result<()> {
    if db.table_exists(None, "passages")? {
        db.execute("DELETE FROM passages WHERE episode=?", [episode])?;
    }
    Ok(())
}

impl Store {
    /// Messages between these two without passages, the newest first. The heartbeat talks to
    /// itself, so words are enough for that.
    pub fn uncut(&self, after: i64, before: i64, limit: usize) -> anyhow::Result<Vec<(i64, String)>> {
        let mut st = self.db.prepare_cached(
            "SELECT id, text FROM episodes e WHERE id > ?3 AND id < ?4 AND NOT EXISTS (SELECT 1 FROM passages WHERE episode = e.id)
             AND conversation NOT LIKE 'heartbeat:%' AND text != ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows =
            st.query_map(params![REMOVED, limit as i64, after, before], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The number of the last message of all.
    pub fn last_message(&self) -> anyhow::Result<i64> {
        Ok(self.db.query_row("SELECT COALESCE(MAX(id), 0) FROM episodes", [], |r| r.get(0))?)
    }

    /// `false` if the message no longer has this text.
    pub fn add_passages(&mut self, episode: i64, text: &str, parts: &[Range<usize>]) -> anyhow::Result<bool> {
        let tx = self.db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let same = "SELECT EXISTS(SELECT 1 FROM passages WHERE episode = ?1) FROM episodes WHERE id = ?1 AND text = ?2";
        let cut: Option<bool> = tx.query_row(same, params![episode, text], |r| r.get(0)).optional()?;
        if cut == Some(false) {
            // An empty one says that there is nothing to find.
            let nothing = std::iter::once(0..0).filter(|_| parts.is_empty());
            for p in nothing.chain(parts.iter().cloned()) {
                tx.execute(
                    "INSERT INTO passages(episode, start, stop) VALUES(?, ?, ?)",
                    [episode, p.start as i64, p.end as i64],
                )?;
            }
        }
        tx.commit()?;
        Ok(cut.is_some())
    }

    /// The model in use, and which passages need a vector of it (`?1`). Those of
    /// another one keep theirs for a while: it may be back soon.
    fn due(&self) -> anyhow::Result<(String, &'static str)> {
        let since = self.get_state("embedding_since")?.and_then(|s| s.parse().ok()).unwrap_or(0);
        // Written so that the index is used.
        let which = match self.now() - since > KEEP_VECTORS {
            true => "(model IS NULL OR model < ?1 OR model > ?1) AND stop > start",
            false => "model IS NULL AND ?1 IS NOT NULL AND stop > start",
        };
        Ok((self.embeddings_are_of()?, which))
    }

    /// Passages without a vector, those of the newest messages first.
    pub fn unprepared(&self, limit: usize) -> anyhow::Result<Vec<(i64, String)>> {
        let (model, due) = self.due()?;
        let mut st = self.db.prepare_cached(&format!(
            "SELECT p.id, p.start, p.stop, e.text FROM passages p JOIN episodes e ON e.id = p.episode
             WHERE p.id IN (SELECT id FROM passages WHERE {due} ORDER BY episode DESC, id LIMIT ?2)
             ORDER BY p.episode DESC, p.id"
        ))?;
        let rows = st.query_map(params![model, limit as i64], |r| {
            let place = r.get::<_, i64>(1)? as usize..r.get::<_, i64>(2)? as usize;
            Ok((r.get(0)?, r.get::<_, String>(3)?.get(place).unwrap_or_default().to_string()))
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// How many passages wait for a vector.
    pub fn waiting(&self) -> anyhow::Result<usize> {
        let (model, due) = self.due()?;
        let sql = format!("SELECT count(*) FROM passages WHERE {due}");
        Ok(self.db.query_row(&sql, [model], |r| r.get::<_, i64>(0))? as usize)
    }

    /// `false` if the passage is gone or `model` is no longer in use.
    pub fn set_passage(&self, id: i64, model: &str, v: &[f32]) -> anyhow::Result<bool> {
        if self.embeddings_are_of()? != model {
            return Ok(false);
        }
        let sql = "UPDATE passages SET model=?, embedding=? WHERE id=?";
        Ok(self.db.execute(sql, params![model, to_bytes(v), id])? > 0)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use karta_core::hooks::Said;
    use karta_core::llm::Role;

    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let s = Store::open(&d.path().join("memory.db")).unwrap();
        (d, s)
    }

    fn say(s: &mut Store, chat: &str, text: &str) -> i64 {
        s.add_episode("a", chat, Said { role: Role::User, text, typed: Some(text), outside: None }).unwrap();
        s.last_episode("a", chat).unwrap()
    }

    fn cut_all(s: &mut Store) {
        for (id, text) in s.uncut(0, i64::MAX, 1_000).unwrap() {
            assert!(s.add_passages(id, &text, &cut(&text)).unwrap());
        }
    }

    fn count(db: &Connection, sql: &str) -> i64 {
        db.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn first_passage(s: &Store) -> i64 {
        count(&s.db, "SELECT min(id) FROM passages")
    }

    #[test]
    fn a_short_message_is_one_passage() {
        for text in ["ok", "Two lines.\n\nAnd a second paragraph.", &"é".repeat(MAX)] {
            assert_eq!((cut(text).len(), cut(text)[0].clone()), (1, 0..text.len()));
        }
        assert!(cut(" \n ").is_empty(), "nothing to find");
    }

    #[test]
    fn a_long_letter_is_covered_to_the_end() {
        let sentence = "The hall was painted in March, and Joris helped. ";
        let paragraphs = format!("{}\n\n", sentence.repeat(5)).repeat(210);
        for text in [paragraphs, "x".repeat(50_000), "👩‍🚀🚲é".repeat(10_000), "木".repeat(50_000)]
        {
            assert!(text.chars().count() >= 50_000);
            let parts = cut(&text);
            assert_eq!((parts[0].start, parts.last().unwrap().end), (0, text.len()));
            for p in &parts {
                assert!((1..=MAX).contains(&text[p.clone()].chars().count()));
            }
            for w in parts.windows(2) {
                assert!(w[1].start <= w[0].end && w[1].start > w[0].start, "no gap");
                assert!(text[w[1].start..w[0].end].chars().count() <= OVERLAP);
            }
        }
    }

    #[test]
    fn a_cut_is_where_a_reader_would_make_it() {
        let ends = |text: &str| text[cut(text)[0].clone()].trim_end().to_string();
        let words = "word ".repeat(100);
        // A paragraph, even if a sentence ends later.
        let text = format!("{words}one\n\nThen two. {words}{words}");
        assert!(ends(&text).ends_with("one"));
        let text = format!("{words}one. {words}{words}");
        assert!(ends(&text).ends_with("one."));
        // 3.5 isn't the end of a sentence.
        let text = format!("{words}3.5{}{words}", " long".repeat(100));
        assert!(ends(&text).ends_with("long"));
        // The next one starts with a whole word.
        let text = "strawberry ".repeat(300);
        assert!(cut(&text).iter().all(|p| text[p.clone()].starts_with("straw")));
    }

    #[test]
    fn each_message_is_cut_once() {
        let (_d, mut s) = store();
        let first = say(&mut s, "telegram:1", "The hall is green");
        let blank = say(&mut s, "telegram:1", " ");
        say(&mut s, "heartbeat:1", "HEARTBEAT_OK");
        assert_eq!(s.uncut(0, i64::MAX, 9).unwrap().iter().map(|u| u.0).collect::<Vec<_>>(), [blank, first]);
        cut_all(&mut s);
        assert!(s.uncut(0, i64::MAX, 9).unwrap().is_empty());
        // Another program was faster.
        assert!(s.add_passages(first, "The hall is green", &cut("The hall is green")).unwrap());
        assert_eq!(count(&s.db, &format!("SELECT count(*) FROM passages WHERE episode = {first}")), 1);
        assert!(!s.add_passages(first, "The hall is red", &cut("The hall is red")).unwrap());
    }

    #[test]
    fn forgetting_removes_passages() {
        let (d, mut s) = store();
        say(&mut s, "telegram:1", "Good morning");
        let id = say(&mut s, "telegram:1", "The code is 5093");
        cut_all(&mut s);
        s.uses_embeddings_of("m").unwrap();
        assert!(s.set_passage(2, "m", &[1.0, 0.5]).unwrap() && s.set_passage(1, "m", &[1.0, 0.5]).unwrap());
        // One copy from before passages, and one that has them.
        for v in [1, 2] {
            let copy = d.path().join(format!("memory.v{v}.db"));
            s.db.execute("VACUUM INTO ?", [copy.to_string_lossy()]).unwrap();
        }
        let old = d.path().join("memory.v1.db");
        Connection::open(&old).unwrap().execute_batch("DROP TABLE passages").unwrap();
        let t = s.traces(&[], &["5093".into()]).unwrap();
        s.remove(&t).unwrap();
        let of = format!("SELECT count(*) FROM passages WHERE episode = {id}");
        assert_eq!((count(&s.db, &of), count(&s.db, "SELECT count(*) FROM passages")), (0, 1));
        let copy = Connection::open(d.path().join("memory.v2.db")).unwrap();
        assert_eq!((count(&copy, &of), count(&copy, "SELECT count(*) FROM passages")), (0, 1));
        let old = Connection::open(&old).unwrap();
        assert_eq!(count(&old, "SELECT count(*) FROM episodes WHERE text LIKE '[removed%'"), 1);
        // And it isn't cut again.
        assert!(s.uncut(0, i64::MAX, 9).unwrap().is_empty());
    }

    #[test]
    fn a_late_vector_is_not_saved() {
        let (_d, mut s) = store();
        s.uses_embeddings_of("m").unwrap();
        let id = say(&mut s, "telegram:1", "The code is 5093");
        cut_all(&mut s);
        let late = first_passage(&s);
        assert!(!s.set_passage(late, "other", &[1.0]).unwrap(), "of a model that is no longer used");
        s.remove(&s.traces(&[], &["5093".into()]).unwrap()).unwrap();
        // It was on its way to the model when the owner had it forgotten.
        assert!(!s.add_passages(id, "The code is 5093", &cut("The code is 5093")).unwrap());
        say(&mut s, "telegram:1", "Good morning");
        cut_all(&mut s);
        assert_ne!(first_passage(&s), late, "a number isn't used again");
        assert!(!s.set_passage(late, "m", &[1.0]).unwrap());
        assert_eq!(count(&s.db, "SELECT count(*) FROM passages WHERE model IS NOT NULL"), 0);
    }

    #[test]
    fn a_vector_keeps_its_direction() {
        let v = [0.02, -0.01, 0.0, 0.005];
        let small: Vec<f32> = v.iter().map(|x| x * 0.001).collect();
        for v in [&v[..], &small] {
            assert!(closeness(&to_bytes(v), &to_bytes(v)) > 0.99);
            let away: Vec<f32> = v.iter().map(|x| -x).collect();
            assert!(closeness(&to_bytes(&away), &to_bytes(v)) < -0.99);
        }
        assert_eq!(closeness(&to_bytes(&[1.0]), &to_bytes(&[0.0])), 0.0);
        assert_eq!(closeness(&to_bytes(&[1.0, 0.0]), &to_bytes(&[1.0])), 0.0, "of another length");
        assert_eq!(closeness(&to_bytes(&[f32::NAN]), &to_bytes(&[f32::NAN])), 0.0);
    }

    #[test]
    fn an_upgrade_keeps_every_message() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("memory.db");
        let mut s = Store::open(&path).unwrap();
        say(&mut s, "telegram:1", "The hall is green");
        say(&mut s, "telegram:1", "The gate is red");
        // As step 4 left it.
        s.db.execute_batch("DROP TABLE passages; DROP TABLE summaries; PRAGMA user_version = 2").unwrap();
        drop(s);
        let s = Store::open(Path::new(&path)).unwrap();
        assert_eq!(s.uncut(0, i64::MAX, 9).unwrap().len(), 2);
        assert_eq!(s.search_episodes("a", "hall", 9, None).unwrap().len(), 1);
        assert!(d.path().join("memory.v2.db").exists());
    }
}
