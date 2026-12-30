//! Finding what was said, long ago too.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use super::learning::time;
use super::*;

/// A model for memory search that knows a few words for the same thing. Its
/// requests are kept.
#[derive(Default)]
pub struct Meaning {
    down: AtomicBool,
    requests: Mutex<Vec<Vec<String>>>,
    /// Done while it reads, once.
    meanwhile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Meaning {
    fn asked(&self) -> Vec<Vec<String>> {
        std::mem::take(&mut self.requests.lock().unwrap())
    }
}

#[async_trait]
impl Embedder for Meaning {
    async fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        const SAME: &[&[&str]] = &[
            &["volvo", "car", "vehicle"],
            &["plumber", "pipes", "leak"],
            &["cello", "music"],
            &["hall", "corridor"],
            &["5093"],
        ];
        self.requests.lock().unwrap().push(texts.to_vec());
        if let Some(work) = self.meanwhile.lock().unwrap().take() {
            work();
        }
        anyhow::ensure!(!self.down.load(Relaxed), "down");
        anyhow::ensure!(!texts.iter().any(|t| t.contains("refused")), "I can't read that");
        let vector = |t: &String| {
            let t = t.to_lowercase();
            SAME.iter().map(|w| w.iter().any(|w| t.contains(w)) as u8 as f32).collect()
        };
        Ok(texts.iter().map(vector).collect())
    }
}

/// With a clock that stands still, and "m" as the model for memory search.
fn memory() -> (tempfile::TempDir, Arc<Memory>, Clock, Arc<Meaning>) {
    let d = tempfile::tempdir().unwrap();
    let e = Arc::new(Meaning::default());
    let p = Arc::new(Script(Mutex::default(), Mutex::default()));
    let db = d.path().join("memory.db");
    let m = Memory::open(d.path(), &db, Some(e.clone()), p, vec!["small".into()], BTreeMap::new()).unwrap();
    let clock = Clock::fixed(time("2026-03-03 09:12"));
    m.use_clock(clock.clone());
    m.uses_embeddings_of("m").unwrap();
    (d, m, clock, e)
}

fn later(clock: &Clock, minutes: i64) {
    clock.set(clock.now().timestamp() + minutes * 60);
}

fn vectors(m: &Memory, model: &str) -> i64 {
    let sql = "SELECT count(*) FROM passages WHERE model = ? AND embedding IS NOT NULL";
    m.db().db.query_row(sql, [model], |r| r.get(0)).unwrap()
}

// ---- vectors in the background ----

#[tokio::test]
async fn a_new_message_has_a_vector_a_minute_later() {
    let (_d, m, _, e) = memory();
    m.record("a", "telegram:1", owner("The Volvo is red")).await;
    m.record("a", "telegram:1", owner("The hall is green")).await;
    m.record("a", "heartbeat:1", owner("checklist")).await;
    assert_eq!(m.prepare().await.unwrap(), 0);
    let first = ["search_document: The hall is green", "search_document: The Volvo is red"];
    assert_eq!(e.asked(), [first], "in one request, the newest first");
    assert_eq!(m.prepare().await.unwrap(), 0);
    assert!(e.asked().is_empty(), "nothing new, no request");
    m.record("a", "telegram:1", owner("And the gate is blue")).await;
    m.prepare().await.unwrap();
    assert_eq!((e.asked().len(), vectors(&m, "m")), (1, 3));
}

#[tokio::test]
async fn one_refused_passage_holds_up_no_other() {
    let (_d, m, clock, e) = memory();
    for t in ["one", "this is refused", "two"] {
        m.record("a", "telegram:1", owner(t)).await;
    }
    assert_eq!(m.prepare().await.unwrap(), 1);
    assert_eq!(vectors(&m, "m"), 2);
    e.asked();
    // A new one is not held up, and that one isn't tried every minute.
    m.record("a", "telegram:1", owner("three")).await;
    assert_eq!(m.prepare().await.unwrap(), 1);
    assert_eq!((e.asked().len(), vectors(&m, "m")), (1, 3));
    m.prepare().await.unwrap();
    assert!(e.asked().is_empty());
    later(&clock, 24 * 60);
    m.prepare().await.unwrap();
    assert!(!e.asked().is_empty(), "a day later it is tried again");
}

#[tokio::test]
async fn a_refused_message_alone_is_no_outage() {
    let (_d, m, _, _) = memory();
    m.record("a", "telegram:1", owner("this is refused")).await;
    assert_eq!(m.prepare().await.unwrap(), 1);
    m.record("a", "telegram:1", owner("one")).await;
    m.prepare().await.unwrap();
    assert_eq!(vectors(&m, "m"), 1, "at once, not ten minutes later");
}

#[tokio::test]
async fn an_outage_waits() {
    let (_d, m, clock, e) = memory();
    for i in 0..40 {
        m.record("a", "telegram:1", owner(&format!("message {i}"))).await;
    }
    e.down.store(true, Relaxed);
    assert_eq!(m.prepare().await.unwrap(), 40);
    assert!(e.asked().len() <= 2, "not each of them alone");
    later(&clock, 9);
    e.down.store(false, Relaxed);
    assert_eq!(m.prepare().await.unwrap(), 40);
    assert!(e.asked().is_empty());
    later(&clock, 2);
    assert_eq!(m.prepare().await.unwrap(), 0);
}

#[tokio::test]
async fn messages_12000_are_all_prepared() {
    let (_d, m, _, e) = memory();
    m.db()
        .db
        .execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 12000)
             INSERT INTO episodes(ts, agent, conversation, role, text) SELECT i, 'a', 'telegram:1', 'user', 'message ' || i FROM n",
        )
        .unwrap();
    assert_eq!(m.prepare().await.unwrap(), 0);
    assert_eq!((vectors(&m, "m"), e.asked().len()), (12_000, 375));
}

#[tokio::test(flavor = "multi_thread")]
async fn forgotten_while_the_model_reads() {
    let (_d, m, _, e) = memory();
    m.record("a", "telegram:1", owner("The code is 5093")).await;
    m.record("a", "telegram:1", owner("The hall is green")).await;
    let (other, words) = (m.clone(), ["5093".to_string()]);
    *e.meanwhile.lock().unwrap() = Some(Box::new(move || {
        let t = other.traces(&[], &words).unwrap();
        other.db().remove(&t).unwrap();
    }));
    assert_eq!(m.prepare().await.unwrap(), 0);
    assert_eq!(vectors(&m, "m"), 1);
    let left: i64 = m.db().db.query_row("SELECT count(*) FROM passages", [], |r| r.get(0)).unwrap();
    assert_eq!(left, 1);
}

#[tokio::test]
async fn a_new_model_starts_after_two_days() {
    let (_d, m, clock, e) = memory();
    m.record("a", "telegram:1", owner("The Volvo is red")).await;
    m.prepare().await.unwrap();
    e.asked();

    // Gone for a night, and back.
    m.uses_embeddings_of("backup").unwrap();
    later(&clock, 24 * 60);
    m.record("a", "telegram:1", owner("The hall is green")).await;
    m.prepare().await.unwrap();
    assert_eq!((vectors(&m, "m"), vectors(&m, "backup")), (1, 1), "new messages use the new one");
    assert_eq!(e.asked().len(), 1);
    m.uses_embeddings_of("m").unwrap();
    assert_eq!(m.prepare().await.unwrap(), 0);
    assert!(e.asked().is_empty(), "nothing is sent twice");
    later(&clock, 2 * 24 * 60 + 1);
    m.prepare().await.unwrap();
    assert_eq!((vectors(&m, "m"), vectors(&m, "backup")), (2, 0));

    // Gone for good.
    m.uses_embeddings_of("other").unwrap();
    later(&clock, 2 * 24 * 60 - 1);
    m.uses_embeddings_of("other").unwrap(); // Karta was restarted
    m.prepare().await.unwrap();
    assert_eq!(vectors(&m, "other"), 0);
    later(&clock, 2);
    m.prepare().await.unwrap();
    assert_eq!((vectors(&m, "m"), vectors(&m, "other")), (0, 2));
}

#[tokio::test]
async fn none_makes_no_vectors() {
    let d = tempfile::tempdir().unwrap();
    let m = plain_memory(d.path(), Arc::new(Script(Mutex::default(), Mutex::default())));
    m.record("a", "telegram:1", owner("The Volvo is red")).await;
    assert_eq!(m.prepare().await.unwrap(), 0);
    let n: i64 = m.db().db.query_row("SELECT count(*) FROM passages", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 0);
}
