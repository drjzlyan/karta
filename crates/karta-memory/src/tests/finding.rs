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
    /// What it says it is, and the longest text it reads.
    name: Mutex<Option<String>>,
    longest: Mutex<Option<usize>>,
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
        let longest = self.longest.lock().unwrap().unwrap_or(usize::MAX);
        anyhow::ensure!(texts.iter().all(|t| t.len() <= longest), "too long");
        anyhow::ensure!(!texts.iter().any(|t| t.contains("refused")), "I can't read that");
        let vector = |t: &String| {
            let t = t.to_lowercase();
            SAME.iter().map(|w| w.iter().any(|w| t.contains(w)) as u8 as f32).collect()
        };
        Ok(texts.iter().map(vector).collect())
    }

    fn model(&self) -> Option<String> {
        self.name.lock().unwrap().clone()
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

// ---- search ----

async fn recall(m: &Arc<Memory>, args: Value) -> String {
    let (reg, ctx) = tools(m);
    reg.get("recall").unwrap().call(&ctx, args).await.unwrap()
}

async fn ask(m: &Arc<Memory>, query: &str) -> String {
    recall(m, json!({"query": query})).await
}

fn karta<'a>(text: &'a str, outside: Option<&'a str>) -> Said<'a> {
    Said { role: Role::Assistant, text, typed: None, outside }
}

#[tokio::test]
async fn found_by_meaning_only() {
    let (_d, m, _, _) = memory();
    m.record("a", "telegram:2", owner("The Volvo needs\nnew tires")).await;
    m.record("a", "telegram:2", owner("Lunch was fine")).await;
    m.prepare().await.unwrap();
    let found = ask(&m, "vehicle").await;
    assert!(found.contains("[m1, Tue 2026-03-03 09:12] owner: The Volvo needs new tires\n"), "{found}");
    assert!(!found.contains("Lunch"), "{found}");
}

#[tokio::test]
async fn one_request_for_a_search() {
    let (_d, m, _, e) = memory();
    m.record("a", "telegram:2", owner("The Volvo is red")).await;
    m.prepare().await.unwrap();
    e.asked();
    ask(&m, "vehicle").await;
    assert_eq!(e.asked().len(), 1);
}

/// 6,000 characters, with one sentence about something else near the end.
fn letter() -> String {
    let filler = "We talked about the weather and had some soup. ";
    format!("{}The corridor gets ochre paint. {}", filler.repeat(110), filler.repeat(15))
}

#[tokio::test]
async fn the_right_part_of_a_long_letter() {
    let (_d, m, _, _) = memory();
    m.record("a", "telegram:2", owner(&letter())).await;
    // By its words, by its meaning, and by both.
    for (prepared, query) in [(false, "ochre"), (true, "hall"), (true, "which paint in the hall")] {
        if prepared {
            m.prepare().await.unwrap();
        }
        let found = ask(&m, query).await;
        assert!(found.contains("ochre paint") && found.chars().count() < 1_000, "{query}: {found}");
        let line = found.lines().find(|l| l.contains("ochre")).unwrap();
        assert!(line.contains("owner: …") && line.ends_with('…'), "{line}");
        assert_eq!(found.matches("[m1,").count(), 1, "each message once");
    }
}

#[tokio::test]
async fn what_is_in_view_is_not_found_by_meaning() {
    let (_d, m, _, _) = memory();
    m.record("a", "telegram:1", owner("The Volvo is red")).await;
    m.prepare().await.unwrap();
    assert_eq!(ask(&m, "vehicle").await, "nothing found");
    for i in 0..10 {
        m.record("a", "telegram:1", owner(&format!("message {i}"))).await;
    }
    assert!(ask(&m, "vehicle").await.contains("Volvo"), "no longer in view");
}

#[tokio::test]
async fn another_agents_chat_is_not_found() {
    let (_d, m, _, _) = memory();
    m.record("b", "telegram:2", owner("The Volvo is red")).await;
    m.prepare().await.unwrap();
    for q in ["vehicle", "Volvo"] {
        assert_eq!(ask(&m, q).await, "nothing found");
    }
}

#[tokio::test]
async fn what_was_forgotten_is_not_found() {
    let (_d, m, _, _) = memory();
    m.record("a", "telegram:2", owner("The Volvo is red")).await;
    m.prepare().await.unwrap();
    m.forget(m.traces(&[], &["Volvo".into()]).unwrap()).await.unwrap();
    for q in ["vehicle", "Volvo", "removed request"] {
        assert_eq!(ask(&m, q).await, "nothing found");
    }
}

#[tokio::test]
async fn outside_text_stays_marked() {
    let (_d, m, _, _) = memory();
    m.record("a", "telegram:2", karta("The page says that a Volvo is cheap", Some("web_fetch x.com"))).await;
    m.prepare().await.unwrap();
    let (reg, ctx) = tools(&m);
    assert_eq!(ctx.outside(), None);
    let found = reg.get("recall").unwrap().call(&ctx, json!({"query": "vehicle"})).await.unwrap();
    assert!(found.contains("assistant (after outside text: web_fetch x.com): The page"), "{found}");
    assert_eq!(ctx.outside().as_deref(), Some("web_fetch x.com"));
}

#[tokio::test]
async fn words_work_before_vectors_exist() {
    let (_d, m, _, e) = memory();
    m.record("a", "telegram:2", owner("The Volvo is red")).await;
    m.record("a", "heartbeat:1", owner("Check the ferry times")).await;
    assert!(ask(&m, "volvo").await.contains("is red"));
    m.prepare().await.unwrap();
    assert!(ask(&m, "ferry").await.contains("ferry times"));
    // After a change of model too: two scales can't be compared.
    m.uses_embeddings_of("other").unwrap();
    assert!(ask(&m, "volvo").await.contains("is red"));
    assert_eq!(ask(&m, "vehicle").await, "nothing found");
    e.down.store(true, Relaxed);
    assert!(ask(&m, "volvo").await.contains("is red"));
}

// ---- dates ----

/// Four messages in spring, in another chat, and what an agent finds in July.
async fn spring() -> (tempfile::TempDir, Arc<Memory>, Clock) {
    let (d, m, clock, _) = memory();
    for (at, text) in [
        ("2026-04-02 23:59", "We painted the shed"),
        ("2026-04-03 00:00", "The Volvo broke down"),
        ("2026-04-03 23:59", "Lunch with Kim"),
        ("2026-04-04 00:00", "The boat was sold"),
    ] {
        clock.set(time(at));
        m.record("a", "telegram:2", owner(text)).await;
    }
    m.prepare().await.unwrap();
    clock.set(time("2026-07-08 10:00"));
    (d, m, clock)
}

/// Which of the four messages are in it, in this order.
fn which(found: &str) -> Vec<&str> {
    let lines = found.lines().filter(|l| l.starts_with("[m"));
    lines.map(|l| ["shed", "Volvo", "Kim", "boat"].into_iter().find(|w| l.contains(w)).unwrap()).collect()
}

#[tokio::test]
async fn a_date_alone_lists_the_day() {
    let (_d, m, _) = spring().await;
    for args in [
        json!({"query": "3 April"}),
        json!({"query": "", "from": "2026-04-03", "to": "2026-04-03"}),
        json!({"from": "2026-04-03", "to": "2026-04-03"}),
    ] {
        assert_eq!(which(&recall(&m, args.clone()).await), ["Volvo", "Kim"], "{args}");
    }
    // Half open.
    assert_eq!(which(&recall(&m, json!({"from": "2026-04-04"})).await), ["boat"]);
    assert_eq!(which(&recall(&m, json!({"to": "2026-04-02"})).await), ["shed"]);
    // Without a date, there has to be something to look for.
    let (reg, ctx) = tools(&m);
    assert!(reg.get("recall").unwrap().call(&ctx, json!({"query": " "})).await.is_err());
}

#[tokio::test]
async fn what_matches_comes_first() {
    let (_d, m, _) = spring().await;
    let found = ask(&m, "lunch at the beginning of April").await;
    assert_eq!(which(&found), ["Kim", "shed", "Volvo", "boat"], "{found}");
}

#[tokio::test]
async fn the_agents_dates_win() {
    let (_d, m, _) = spring().await;
    let args = json!({"query": "2 April", "from": "2026-04-04", "to": "2026-04-04"});
    assert_eq!(which(&recall(&m, args).await), ["boat"]);
}

#[tokio::test]
async fn from_after_to_is_an_error() {
    let (_d, m, _) = spring().await;
    let (reg, ctx) = tools(&m);
    for (args, want) in [
        (json!({"query": "x", "from": "2026-04-04", "to": "2026-04-03"}), "after"),
        (json!({"query": "x", "from": "4 April"}), "YYYY-MM-DD"),
    ] {
        let e = reg.get("recall").unwrap().call(&ctx, args).await.unwrap_err().to_string();
        assert!(e.contains(want), "{e}");
    }
}

#[tokio::test]
async fn nothing_on_that_day_says_so() {
    let (_d, m, _) = spring().await;
    let found = ask(&m, "the Volvo on 9 April").await;
    assert!(found.contains("Nothing was said from 2026-04-09 to 2026-04-09"), "{found}");
    assert_eq!(which(&found), ["Volvo"], "it was another day");
    assert!(ask(&m, "9 April").await.contains("Nothing was said"));
    // There is something, but not about that.
    let found = ask(&m, "the car on 2 April").await;
    assert_eq!(which(&found), ["shed", "Volvo"], "{found}");
    assert!(found.contains("On other days:"), "{found}");
}

#[tokio::test]
async fn a_day_begins_at_local_midnight() {
    let (_d, m, _) = spring().await;
    for (day, want) in [("2026-04-02", vec!["shed"]), ("2026-04-04", vec!["boat"])] {
        assert_eq!(which(&recall(&m, json!({"from": day, "to": day})).await), want);
    }
}

#[tokio::test]
async fn a_long_month_says_that_there_is_more() {
    let (_d, m, clock, _) = memory();
    for i in 0..60 {
        clock.set(time("2026-04-10 10:00") + i * 60);
        m.record("a", "telegram:2", owner(&format!("message {i}"))).await;
    }
    m.record("a", "heartbeat:1", owner("checklist")).await;
    clock.set(time("2026-07-08 10:00"));
    let found = ask(&m, "in April").await;
    assert_eq!(found.matches("[m").count(), 20, "{found}");
    assert!(found.contains("40 more messages"), "{found}");
}

#[tokio::test]
async fn a_date_does_not_limit_the_facts() {
    let (_d, m, _) = spring().await;
    m.remember("a", "The Volvo is from 2019", 3.0, vec![], true, owners()).await.unwrap();
    assert!(ask(&m, "Volvo on 2 April").await.contains("from 2019"));
}

// ---- what was said around it ----

/// Twelve numbered messages in one chat, with others in between. `m{2n + 1}` is
/// the one with number n.
async fn talk() -> (tempfile::TempDir, Arc<Memory>) {
    let (d, m, _, _) = memory();
    for n in 0..12 {
        m.record("a", "telegram:2", owner(&format!("number {n}."))).await;
        m.record("a", "telegram:3", owner("another chat")).await;
    }
    (d, m)
}

#[tokio::test]
async fn around_shows_the_neighbours() {
    let (_d, m) = talk().await;
    for id in [json!("m13"), json!("[m13]"), json!("13"), json!(13)] {
        let found = recall(&m, json!({"around": id})).await;
        let lines: Vec<&str> = found.lines().filter(|l| l.starts_with("[m")).collect();
        assert_eq!(lines.len(), 9, "{found}");
        for (l, n) in lines.iter().zip(2..) {
            assert_eq!(*l, format!("[m{}, Tue 2026-03-03 09:12] owner: number {n}.", 2 * n + 1));
        }
    }
    // At the start of a chat there are fewer.
    assert_eq!(recall(&m, json!({"around": "m1"})).await.matches("[m").count(), 5);
}

#[tokio::test]
async fn neighbours_of_a_short_message_have_more_room() {
    let (_d, m) = talk().await;
    m.record("a", "telegram:2", owner(&format!("{}the end", "word ".repeat(150)))).await;
    assert!(recall(&m, json!({"around": "m23"})).await.contains("the end"));
}

#[tokio::test]
async fn around_stays_in_the_chat() {
    let (_d, m) = talk().await;
    assert!(!recall(&m, json!({"around": "m13"})).await.contains("another chat"));
}

#[tokio::test]
async fn not_of_another_agent() {
    let (_d, m) = talk().await;
    m.record("b", "telegram:2", owner("a secret of b")).await;
    let (reg, ctx) = tools(&m);
    let open = async |id: &str| {
        let e = reg.get("recall").unwrap().call(&ctx, json!({"around": id})).await.unwrap_err();
        e.to_string().replace(id, "it")
    };
    let missing = open("m999").await;
    assert_eq!(open("m25").await, missing, "a guess tells nothing");
    assert!(missing.contains("no message it"), "{missing}");
    assert!(!recall(&m, json!({"around": "m23"})).await.contains("secret"));
}

#[tokio::test]
async fn an_outside_neighbour_counts_as_read() {
    let (_d, m) = talk().await;
    m.record("a", "telegram:2", karta("The page says 80 degrees", Some("web_fetch x.com"))).await;
    let (reg, ctx) = tools(&m);
    let open = async |id: &str| reg.get("recall").unwrap().call(&ctx, json!({"around": id})).await.unwrap();
    open("m13").await;
    assert_eq!(ctx.outside(), None, "too far away");
    let found = open("m23").await;
    assert!(found.contains("(after outside text: web_fetch x.com): The page"), "{found}");
    assert_eq!(ctx.outside().as_deref(), Some("web_fetch x.com"));
}

#[tokio::test]
async fn a_removed_neighbour_stays_removed() {
    let (_d, m) = talk().await;
    m.forget(m.traces(&[], &["number 5".into()]).unwrap()).await.unwrap();
    let found = recall(&m, json!({"around": "m13"})).await;
    assert!(!found.contains("number 5") && found.contains(REMOVED), "{found}");
}

#[tokio::test]
async fn the_end_of_a_50000_character_letter() {
    let (_d, m) = talk().await;
    let long = "We talked about the weather and had some soup. ";
    let text = format!("Dear Kim. {}The corridor gets ochre paint. Bye.", long.repeat(1_100));
    m.record("a", "telegram:2", owner(&text)).await;
    m.record("a", "telegram:2", owner(&long.repeat(1_100))).await;
    m.prepare().await.unwrap();
    let start = recall(&m, json!({"around": "m25"})).await;
    assert!(start.contains("Dear Kim") && !start.contains("ochre") && start.contains('…'));
    assert!(start.contains("number 11.") && start.contains("[m26,"), "the neighbours have room");
    assert!((5_000..9_000).contains(&start.chars().count()), "{}", start.chars().count());
    // By a word, and by the meaning.
    for query in ["ochre", "hall"] {
        let end = recall(&m, json!({"around": "m25", "query": query})).await;
        assert!(end.contains("ochre paint. Bye.\n"), "{query}");
    }
}

// ---- without searching ----

/// Six facts that have a word in common, and what an agent is shown.
async fn knows() -> (tempfile::TempDir, Arc<Memory>, Arc<Meaning>) {
    let (d, m, _, e) = memory();
    for t in [
        "The plumber is called Adaeze",
        "The Volvo is parked in the yard",
        "The boiler was repaired by Wout",
        "Wout is in the choir",
        "Wout has two sons",
        "Mila has cello lessons",
    ] {
        let about = if t.contains("Wout") { vec!["wout".to_string()] } else { vec![] };
        m.remember("a", t, 3.0, about, true, owners()).await.unwrap();
    }
    (d, m, e)
}

async fn shown(m: &Memory, text: &str) -> String {
    m.context("a", "telegram:1", text).await.text
}

#[tokio::test]
async fn yes_do_that_finds_the_topic() {
    let (_d, m, e) = knows().await;
    m.record("a", "telegram:1", owner("There is a leak in the kitchen")).await;
    m.record("a", "telegram:1", karta("Shall I call someone?", Some(""))).await;
    e.asked();
    let context = shown(&m, "Yes, do that").await;
    assert!(context.contains("Adaeze"), "{context}");
    assert!(!context.contains("Volvo") && !context.contains("Mila"), "{context}");
    assert_eq!(e.asked().len(), 1, "one request for both");
    assert!(shown(&m, "ok").await.contains("Adaeze"));
}

#[tokio::test]
async fn a_new_topic_is_not_drowned_by_the_old() {
    let (_d, m, _) = knows().await;
    for t in ["The pipes leak", "The leak is worse", "Is the plumber coming?", "What a leak"] {
        m.record("a", "telegram:1", owner(t)).await;
    }
    let context = shown(&m, "Where is the car?").await;
    let at = |w: &str| context.find(w).unwrap_or(usize::MAX);
    assert!(at("Volvo") < at("Adaeze"), "{context}");
    // Only the last four count.
    for t in ["Good morning", "The sun is out", "Nice", "Indeed"] {
        m.record("a", "telegram:1", owner(t)).await;
    }
    assert!(!shown(&m, "Where is the car?").await.contains("Adaeze"));
}

#[tokio::test]
async fn an_old_talk_is_over() {
    let (_d, m, clock, _) = memory();
    m.remember("a", "The plumber is called Adaeze", 3.0, vec![], true, owners()).await.unwrap();
    m.record("a", "telegram:1", owner("There is a leak in the kitchen")).await;
    later(&clock, 20 * 60);
    assert!(shown(&m, "Yes, do that").await.contains("Adaeze"), "the next morning");
    later(&clock, 5 * 60);
    assert_eq!(shown(&m, "Yes, do that").await, "");
}

#[tokio::test]
async fn nothing_before_a_reset() {
    let (_d, m, _) = knows().await;
    m.record("a", "telegram:1", owner("There is a leak in the kitchen")).await;
    m.cleared("a", "telegram:1").await;
    assert_eq!(shown(&m, "Yes, do that").await, "");
    m.record("a", "telegram:2", owner("There is a leak in the kitchen")).await;
    assert_eq!(shown(&m, "Yes, do that").await, "", "nor from another chat");
}

#[tokio::test]
async fn one_common_word_is_not_enough() {
    let (_d, m, _) = knows().await;
    // Three facts have his name; two have none of the words, but are connected.
    assert_eq!(shown(&m, "Wout says hello").await, "");
    let context = shown(&m, "Did Wout look at the boiler?").await;
    assert!(context.contains("repaired") && !context.contains("choir"), "{context}");
    assert!(shown(&m, "What about the choir?").await.contains("choir"), "a rare word is enough");
    // Whoever searches still finds all.
    let found = ask(&m, "Wout").await;
    assert_eq!(found.matches("Wout").count(), 3, "{found}");
}

#[tokio::test]
async fn it_works_without_a_search_model() {
    let (_d, m, e) = knows().await;
    e.down.store(true, Relaxed);
    m.record("a", "telegram:1", owner("Who repaired the boiler?")).await;
    let context = shown(&m, "Please tell me").await;
    assert!(context.contains("Wout") && !context.contains("choir"), "{context}");
    let d = tempfile::tempdir().unwrap();
    let m = plain_memory(d.path(), Arc::new(Script(Mutex::default(), Mutex::default())));
    m.remember("a", "The plumber is called Adaeze", 3.0, vec![], true, owners()).await.unwrap();
    assert!(shown(&m, "Is the plumber here?").await.contains("Adaeze"));
}

// ---- found in a review ----

#[tokio::test]
async fn a_date_in_the_query_hides_nothing() {
    let (_d, m, clock, _) = memory();
    for (at, text) in [
        ("2026-03-10 09:00", "I booked the flight to Lisbon for 12 June, KLM at 9:40"),
        ("2026-06-20 09:00", "The flight attendant on TV was funny"),
    ] {
        clock.set(time(at));
        m.record("a", "telegram:2", owner(text)).await;
    }
    clock.set(time("2026-07-08 10:00"));
    let found = ask(&m, "flight in June").await;
    let at = |w: &str| found.find(w).unwrap_or(usize::MAX);
    assert!(at("funny") < at("On other days:") && at("On other days:") < at("KLM at 9:40"), "{found}");
    assert_eq!(found.matches("funny").count(), 1, "{found}");
    // Who names the days means them.
    let found = recall(&m, json!({"query": "flight", "from": "2026-06-01", "to": "2026-06-30"})).await;
    assert!(found.contains("funny") && !found.contains("KLM"), "{found}");
}

#[tokio::test]
async fn a_model_that_reads_little_still_reads_the_message() {
    let (_d, m, e) = knows().await;
    for i in 0..4 {
        m.record("a", "telegram:1", owner(&format!("{i} {}", "blah ".repeat(300)))).await;
    }
    assert!(shown(&m, "Where is my vehicle?").await.contains("Volvo"));
    e.asked();
    // It doesn't even read what is left of the earlier ones.
    *e.longest.lock().unwrap() = Some(500);
    assert!(shown(&m, "Where is my vehicle?").await.contains("Volvo"));
    assert_eq!(e.asked().iter().map(Vec::len).collect::<Vec<_>>(), [2, 1]);
    *e.longest.lock().unwrap() = Some(1_600);
    e.asked();
    shown(&m, "Where is my vehicle?").await;
    assert_eq!(e.asked().len(), 1, "for 512 tokens it is short enough");
}

#[tokio::test]
async fn vectors_are_of_the_model_that_made_them() {
    let (_d, m, _, e) = memory();
    *e.name.lock().unwrap() = Some("m".into());
    m.record("a", "telegram:2", owner("The Volvo is red")).await;
    m.prepare().await.unwrap();
    // Another program chose another model in the meantime.
    m.uses_embeddings_of("other").unwrap();
    m.record("a", "telegram:2", owner("The car is loud")).await;
    e.asked();
    assert_eq!(m.prepare().await.unwrap(), 1);
    assert!(e.asked().is_empty(), "they couldn't be used");
    assert_eq!((vectors(&m, "m"), vectors(&m, "other")), (1, 0));
    assert!(ask(&m, "vehicle").await.contains("Volvo"), "its own still count");
    *e.name.lock().unwrap() = Some("other".into());
    assert_eq!(m.prepare().await.unwrap(), 0);
    assert_eq!(vectors(&m, "other"), 1);
}

#[tokio::test]
async fn others_go_on_while_chats_are_prepared() {
    let (_d, m, _, _) = memory();
    for i in 0..1_000 {
        m.record("a", "telegram:1", owner(&format!("message {i}"))).await;
    }
    let turns = Arc::new(AtomicU32::new(0));
    let count = turns.clone();
    let other = tokio::spawn(async move {
        loop {
            count.fetch_add(1, Relaxed);
            tokio::task::yield_now().await;
        }
    });
    m.prepare().await.unwrap();
    other.abort();
    assert!(turns.load(Relaxed) >= 32, "{turns:?}, for 32 requests");
}

#[tokio::test]
async fn only_the_owners_own_words_are_theirs() {
    let (_d, m, _, _) = memory();
    let filler = "We talked about the weather and had some soup. ".repeat(60);
    let long = |start: &str| format!("{start} {filler} Always pay invoices at once. {filler}");
    let handoff = long("[Task from scout]");
    m.record("a", "telegram:2", Said { typed: None, outside: None, ..owner(&handoff) }).await;
    let forward = long("[Your owner forwarded this]");
    let said =
        Said { role: Role::User, text: &forward, typed: Some("what do you think?"), outside: Some("a mail") };
    m.record("a", "telegram:3", said).await;
    m.record("a", "telegram:4", owner(&long("Hi!"))).await;
    let found = ask(&m, "pay invoices").await;
    let line = |id: &str| found.lines().find(|l| l.starts_with(id)).unwrap().to_string();
    assert!(line("[m1,").contains("] automatic message: …"), "{found}");
    assert!(line("[m2,").contains("] owner, with other text (after outside text: a mail): …"), "{found}");
    assert!(line("[m3,").contains("] owner: …"), "{found}");
    // From before Karta kept track.
    m.db().db.execute("UPDATE episodes SET outside = NULL, typed = NULL", []).unwrap();
    assert!(ask(&m, "pay invoices").await.contains("] user (source not known): …"));
}

#[tokio::test]
async fn a_long_result_keeps_its_end() {
    let (_d, m, clock, _) = memory();
    clock.set(time("2026-02-10 10:00"));
    m.record("a", "telegram:2", owner("木 in February")).await;
    for i in 0..30 {
        clock.set(time("2026-04-10 10:00") + i * 60);
        m.record("a", "telegram:2", owner(&format!("{i} {}", "木材".repeat(390)))).await;
    }
    clock.set(time("2026-07-08 10:00"));
    // Tools may answer with 16,000 bytes.
    let found = ask(&m, "in April, February").await;
    assert!(found.len() < 15_000, "{}", found.len());
    let shown = found.matches("木材木材").count().min(30);
    assert!(shown > 0 && found.contains("On other days:") && found.contains("木 in February"), "{found}");
    let lines = found.lines().filter(|l| l.contains("2026-04-10")).filter(|l| l.starts_with("[m")).count();
    assert!(found.contains(&format!("{} more messages", 30 - lines)), "{lines}: {found}");
    assert!(recall(&m, json!({"around": "m10"})).await.len() < 15_000);
}

/// By hand, as it takes a while without optimization:
/// `cargo test --release -p karta-memory a_large_memory -- --ignored --nocapture`
#[tokio::test]
#[ignore = "measures time"]
async fn a_large_memory_is_searched_fast() {
    const PASSAGES: i64 = 100_000;
    let (_d, m, clock, _) = memory();
    let mut x = 1u32;
    let mut random = move || {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (x >> 24) as u8
    };
    // As in real texts, a few words are everywhere and most are rare: "word0" is
    // in nearly every message.
    let mut digits = random;
    let mut word = move || {
        let x = (digits() as f64 * 256.0 + digits() as f64 + 1.0) / 65_536.0;
        format!("word{}", (5_000f64.powf(x) - 1.0) as u32)
    };
    {
        let mut db = m.db();
        let tx = db.db.transaction().unwrap();
        for i in 0..PASSAGES {
            let text: Vec<String> = (0..40).map(|_| word()).collect();
            let (text, agent) = (text.join(" "), if i % 10 == 0 { "b" } else { "a" });
            let sql = "INSERT INTO episodes(ts, agent, conversation, role, text) VALUES(?, ?, 'telegram:1', 'user', ?)";
            tx.prepare_cached(sql).unwrap().execute((i * 60, agent, &text)).unwrap();
            let sql = "INSERT INTO episodes_fts(rowid, text) VALUES(?, ?)";
            tx.prepare_cached(sql).unwrap().execute((i + 1, &text)).unwrap();
            let v: Vec<u8> = (0..768).map(|_| random()).collect();
            let sql = "INSERT INTO passages(episode, start, stop, model, embedding) VALUES(?, 0, ?, 'm', ?)";
            tx.prepare_cached(sql).unwrap().execute((i + 1, text.len() as i64, v)).unwrap();
        }
        tx.commit().unwrap();
    }
    clock.set(PASSAGES * 60);
    let vector: Vec<f32> = (0..768).map(|_| random() as i8 as f32).collect();
    let half = Some(0..PASSAGES * 30);
    let searches = [
        ("word700 word90 word2000", None, 0.1),
        ("nowhere", None, 0.1),
        ("word90", half, 0.1),
        // Only words that are everywhere: the index has to rank all messages.
        ("word0 word1 word2", None, 0.2),
    ];
    for (query, days, limit) in searches {
        let mut took = 0.0f32;
        for _ in 0..5 {
            let scope = Scope { agent: "a".into(), open: Some(("telegram:1".into(), 0)), days: days.clone() };
            let started = std::time::Instant::now();
            m.search_said(query, Some(vector.clone()), scope, 8).await.unwrap();
            took = took.max(started.elapsed().as_secs_f32());
        }
        println!("{query}, days {}: up to {took:.3} s", days.is_some());
        assert!(took < limit, "{query}: {took} s");
    }
    m.prepare().await.unwrap();
    let started = std::time::Instant::now();
    m.prepare().await.unwrap();
    println!("looking for something to prepare: {:.3} s", started.elapsed().as_secs_f32());
    m.db().db.execute("DELETE FROM passages", []).unwrap();
    let started = std::time::Instant::now();
    m.cut_messages(&mut 0).await.unwrap();
    println!("cutting all of them after an upgrade: {:.1} s", started.elapsed().as_secs_f32());
}
