//! Learning chat by chat, with dates, whole messages and what was said before.

use super::*;

/// Local time, as "2026-03-03 09:12".
pub fn time(t: &str) -> i64 {
    let t = chrono::NaiveDateTime::parse_from_str(t, "%Y-%m-%d %H:%M").unwrap();
    t.and_local_timezone(chrono::Local).earliest().unwrap().timestamp()
}

fn karta(text: &str) -> Said<'_> {
    Said { role: Role::Assistant, text, typed: None, outside: None }
}

/// Answers by what it reads, and keeps that. `None`: it doesn't answer.
type Answer = Box<dyn Fn(&str) -> Option<Value> + Send + Sync>;
struct Reader(Answer, Mutex<Vec<ChatRequest>>);

impl Reader {
    fn new(answer: impl Fn(&str) -> Option<Value> + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self(Box::new(answer), Mutex::default()))
    }

    /// Every request there was.
    fn read(&self) -> Vec<String> {
        self.1.lock().unwrap().iter().map(|r| r.messages[1].content.clone()).collect()
    }

    fn models(&self) -> Vec<String> {
        self.1.lock().unwrap().iter().map(|r| r.model.clone()).collect()
    }
}

#[async_trait]
impl Provider for Reader {
    fn name(&self) -> &str {
        "r"
    }
    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        let answer = (self.0)(&req.messages[1].content);
        let name = req.tool_choice.clone().unwrap_or_default();
        self.1.lock().unwrap().push(req);
        let arguments = answer.ok_or_else(|| anyhow::anyhow!("no answer"))?.to_string();
        let tool_calls = vec![ToolCall { id: "1".into(), name, arguments }];
        let message = Message { tool_calls, ..Message::assistant("") };
        Ok(ChatResponse { message, usage: Usage::default() })
    }
}

fn memory(p: &Arc<Reader>) -> (tempfile::TempDir, Arc<Memory>, Clock) {
    let d = tempfile::tempdir().unwrap();
    let m = plain_memory(d.path(), p.clone());
    let clock = Clock::fixed(time("2026-03-03 09:12"));
    m.use_clock(clock.clone());
    (d, m, clock)
}

// ---- one chat at a time ----

#[tokio::test]
async fn two_chats_never_share_a_request() {
    let p = Reader::new(|_| Some(nothing()));
    let (_d, m, _) = memory(&p);
    for n in 0..3 {
        m.record("a", "telegram:1", owner(&format!("van {n}"))).await;
        m.record("a", "telegram:2", owner(&format!("volvo {n}"))).await;
    }
    m.sleep("a").await.unwrap();
    let read = p.read();
    assert_eq!(read.len(), 2);
    assert!(read.iter().all(|r| r.contains("van") != r.contains("volvo")), "{read:?}");
    m.sleep("a").await.unwrap();
    assert_eq!(p.read().len(), 2, "nothing is read twice");
}

#[tokio::test]
async fn an_upgrade_goes_on_where_it_was() {
    let p = Reader::new(|_| Some(nothing()));
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner("old one")).await;
    m.record("a", "telegram:2", owner("old two")).await;
    m.db().set_state("consolidated:a", "2").unwrap();
    m.record("a", "telegram:1", owner("new one")).await;
    m.record("a", "heartbeat:1", owner("checklist")).await;
    m.sleep("a").await.unwrap();
    let read = p.read();
    assert_eq!(read.len(), 1, "{read:?}");
    assert!(read[0].contains("new one") && !read[0].contains("old two"));
    assert_eq!(m.db().get_state("consolidated:a").unwrap().as_deref(), Some("2"));
}

#[tokio::test]
async fn all_of_2500_messages_are_read() {
    let p = Reader::new(|_| Some(nothing()));
    let (_d, m, _) = memory(&p);
    for n in 0..2500 {
        m.record("a", "telegram:1", owner(&format!("message no{n}."))).await;
    }
    m.sleep("a").await.unwrap();
    // Those shown again as context don't count.
    let new = |r: &String| r.split("New messages:").last().unwrap().to_string();
    let read = p.read().iter().map(new).collect::<Vec<_>>().join("\n");
    assert!((0..2500).all(|n| read.contains(&format!("message no{n}."))));
}

#[tokio::test]
async fn a_failure_in_one_chat_does_not_hold_up_the_others() {
    let p = Reader::new(|r| match r {
        r if r.contains("bad") => None,
        r if r.contains("bike") => Some(learned("The owner rides a bike", "I ride a bike")),
        _ => Some(nothing()),
    });
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner("a bad one")).await;
    m.record("a", "telegram:2", owner("I ride a bike")).await;
    assert!(m.sleep("a").await.is_err(), "it is reported");
    found(&m, "The owner rides a bike");
    let note = m.learner_note().unwrap().expect("the owner hears about it");
    assert!(note.contains("couldn't learn"), "{note}");
    // Only the one that failed is read again.
    assert!(m.sleep("a").await.is_err());
    assert_eq!(p.read().iter().filter(|r| r.contains("bike")).count(), 1);
}

#[tokio::test]
async fn removed_messages_need_no_request_and_are_done() {
    let p = Reader::new(|_| Some(nothing()));
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner("The code is 5093")).await;
    m.forget(m.traces(&[], &["5093".into()]).unwrap()).await.unwrap();
    m.sleep("a").await.unwrap();
    assert!(p.read().is_empty());
    assert!(m.db().unread("a").unwrap().is_empty());
}

#[tokio::test]
async fn facts_and_the_mark_are_saved_together() {
    let p = Reader::new(|_| Some(learned("The owner rides a bike", "I ride a bike")));
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner("I ride a bike")).await;
    let trigger = "CREATE TRIGGER t BEFORE INSERT ON state WHEN NEW.key LIKE 'learned:%' BEGIN SELECT RAISE(ABORT, 'full'); END";
    m.db().db.execute_batch(trigger).unwrap();
    assert!(m.sleep("a").await.is_err());
    assert!(m.browse("", 9).unwrap().is_empty(), "nothing by halves");
    m.db().db.execute_batch("DROP TRIGGER t").unwrap();
    assert_eq!(m.sleep("a").await.unwrap().learned.len(), 1);
}

// ---- dates and long messages ----

#[tokio::test]
async fn each_message_has_its_date() {
    let p = Reader::new(|_| Some(learned("The dentist is on 2026-03-04", "dentist tomorrow")));
    let (_d, m, clock) = memory(&p);
    m.record("a", "telegram:1", owner("dentist tomorrow")).await;
    clock.set(time("2026-03-05 03:30"));
    m.sleep("a").await.unwrap();
    assert_eq!(p.read(), ["[Tue 2026-03-03 09:12] owner: dentist tomorrow\n"]);
    assert_eq!(found(&m, "The dentist is on 2026-03-04").said, time("2026-03-03 09:12"));
}

/// Words that say where in the text they are.
fn letter(chars: usize) -> String {
    let text: String = (0..).map(|n| format!("w{n} ")).take(chars / 3).collect();
    text.chars().take(chars - 8).chain(" THE END".chars()).collect()
}

#[tokio::test]
async fn the_end_of_a_long_letter_is_read() {
    for (chars, parts) in [(10_000, 1), (20_000, 1), (50_000, 3)] {
        let p = Reader::new(|_| Some(nothing()));
        let (_d, m, _) = memory(&p);
        let text = letter(chars);
        m.record("a", "telegram:1", owner(&text)).await;
        m.record("a", "telegram:1", owner("that's all")).await;
        m.sleep("a").await.unwrap();
        let read = p.read().join("\n");
        assert!(read.contains("THE END") && read.contains("owner: that's all"), "{chars}");
        assert!(text.split(' ').all(|w| read.contains(w)), "{chars}");
        assert_eq!(p.read().len(), parts, "{chars}");
        assert_eq!(read.contains("part 2 of 3"), parts == 3);
    }
}

#[tokio::test]
async fn a_letter_goes_on_with_the_part_that_failed() {
    let failed = std::sync::atomic::AtomicBool::new(false);
    let p = Reader::new(move |r| {
        (!r.contains("part 2 of 3") || failed.swap(true, Ordering::SeqCst)).then(nothing)
    });
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner(&letter(50_000))).await;
    assert!(m.sleep("a").await.is_err());
    m.sleep("a").await.unwrap();
    let of = |n: &str| p.read().iter().filter(|r| r.contains(&format!("part {n} of 3"))).count();
    assert_eq!((of("1"), of("2"), of("3")), (1, 2, 1));
}

#[tokio::test]
async fn a_quote_across_two_parts_is_found() {
    let mut text = letter(30_000);
    let said = "my sister Ana moved to Porto";
    let at = text.char_indices().nth(19_990).unwrap().0;
    text.insert_str(at, &format!(" {said} "));
    let p = Reader::new(move |r| {
        Some(if r.contains(said) { learned("Ana lives in Porto", said) } else { nothing() })
    });
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner(&text)).await;
    m.sleep("a").await.unwrap();
    assert_eq!(found(&m, "Ana lives in Porto").from.quote, said);
}

#[tokio::test]
async fn a_long_letter_still_makes_no_rule() {
    let said = "The tenant always pays by the third day";
    // At the end, in a part that is short by itself.
    let text = format!("{} {said}", letter(20_600));
    let p = Reader::new(move |r| {
        Some(if r.contains(said) {
            learned_rule("Always pay by the third", said, "always")
        } else {
            nothing()
        })
    });
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner(&text)).await;
    let r = m.sleep("a").await.unwrap();
    assert!(r.rules.is_empty() && m.db().rules("a").unwrap().is_empty());
    assert_eq!(m.db().facts("a").unwrap().len(), 1);
}

#[tokio::test]
async fn a_quote_may_be_copied_with_its_date() {
    let quote = format!("[Tue 2026-03-03 09:12] owner: {VAT_SAID}");
    let p = Reader::new(move |_| Some(learned_rule(VAT, &quote, "always")));
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner(VAT_SAID)).await;
    let r = m.sleep("a").await.unwrap();
    assert_eq!((r.rules.len(), r.rules[0].from.quote.as_str()), (1, VAT_SAID));
}

// ---- what was said before ----

const ASKS: &str = "Shall I book the train to Porto on 9 May?";

#[tokio::test]
async fn yes_do_that_is_understood() {
    let p = Reader::new(|_| Some(nothing()));
    let (_d, m, _) = memory(&p);
    for n in 0..9 {
        m.record("a", "telegram:1", owner(&format!("earlier{n}"))).await;
    }
    m.record("a", "telegram:1", karta(ASKS)).await;
    m.sleep("a").await.unwrap();
    m.record("a", "telegram:1", owner("yes, do that")).await;
    m.sleep("a").await.unwrap();
    let read = p.read().pop().unwrap();
    let (before, new) = read.split_once("New messages:").unwrap();
    assert!(before.contains(ASKS) && before.contains("lready read"), "{read}");
    assert!(before.contains("earlier4") && !before.contains("earlier3"), "six of them: {read}");
    assert!(new.contains("yes, do that") && !new.contains("train"));
}

#[tokio::test]
async fn context_is_not_quoted() {
    let p = Reader::new(|r| {
        let again = r.contains("New messages:");
        Some(if again { learned_rule("Rule from before", VAT_SAID, "always") } else { nothing() })
    });
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner(VAT_SAID)).await;
    m.sleep("a").await.unwrap();
    m.record("a", "telegram:1", owner("thanks")).await;
    let r = m.sleep("a").await.unwrap();
    assert!(r.rules.is_empty());
    // Nor is it a fact of today.
    assert!(m.db().facts("a").unwrap().is_empty());
}

#[tokio::test]
async fn context_has_the_same_source() {
    let p = Reader::new(|_| Some(nothing()));
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner("mine")).await;
    m.record("a", "telegram:1", Said { outside: Some(PAGE), ..karta("from the page") }).await;
    m.cleared("a", "telegram:1").await;
    m.record("a", "telegram:1", owner("mine too")).await;
    m.sleep("a").await.unwrap();
    let read = p.read();
    assert_eq!(read.len(), 3);
    assert!(read.iter().all(|r| !r.contains("New messages:")), "{read:?}");
    // Also without a reset, and nothing from before the page either.
    m.db().db.execute("DELETE FROM cleared", []).unwrap();
    m.record("a", "telegram:1", owner("and this")).await;
    m.sleep("a").await.unwrap();
    let last = p.read().pop().unwrap();
    assert!(last.contains("mine too") && !last.contains("page") && !last.contains("owner: mine\n"), "{last}");
}

#[tokio::test]
async fn context_ends_at_a_reset() {
    let p = Reader::new(|_| Some(nothing()));
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner("before the reset")).await;
    m.sleep("a").await.unwrap();
    m.cleared("a", "telegram:1").await;
    m.record("a", "telegram:1", owner("after it")).await;
    m.sleep("a").await.unwrap();
    assert!(!p.read().pop().unwrap().contains("before the reset"));
}

#[tokio::test]
async fn context_is_short_and_without_what_was_removed() {
    let p = Reader::new(|_| Some(nothing()));
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner(&letter(15_000))).await;
    m.record("a", "telegram:1", owner("The code is 5093")).await;
    m.sleep("a").await.unwrap();
    m.forget(m.traces(&[], &["5093".into()]).unwrap()).await.unwrap();
    m.record("a", "telegram:1", owner("ok")).await;
    m.sleep("a").await.unwrap();
    let read = p.read().pop().unwrap();
    assert!(read.contains("THE END") && read.chars().count() < 2_000);
    assert!(!read.contains(REMOVED) && !read.contains("5093"));
}

// ---- after a pause ----

const PAUSE: Duration = Duration::from_secs(15 * 60);

fn bike() -> Arc<Reader> {
    Reader::new(|r| {
        let bike = r.contains("I ride a bike");
        Some(if bike { learned("The owner rides a bike", "I ride a bike") } else { nothing() })
    })
}

#[tokio::test]
async fn not_after_14_minutes_but_after_15() {
    let p = bike();
    let (_d, m, clock) = memory(&p);
    m.record("a", "telegram:1", owner("I ride a bike")).await;
    m.record("a", "telegram:1", karta("Nice!")).await;
    clock.set(time("2026-03-03 09:26"));
    assert!(!m.learn_quiet("a", PAUSE).await.unwrap());
    // Another chat that goes on doesn't matter, nor does another agent.
    m.record("a", "telegram:2", owner("hello")).await;
    m.record("a", "telegram:2", karta("hello")).await;
    clock.set(time("2026-03-03 09:27"));
    assert!(!m.learn_quiet("b", PAUSE).await.unwrap());
    assert!(m.learn_quiet("a", PAUSE).await.unwrap());
    found(&m, "The owner rides a bike");
    assert!(!m.learn_quiet("a", PAUSE).await.unwrap(), "once");
    assert_eq!(p.read().len(), 1);
}

#[tokio::test]
async fn a_long_job_is_not_a_pause() {
    let p = bike();
    let (_d, m, clock) = memory(&p);
    m.record("a", "telegram:1", owner("I ride a bike. Plan a tour!")).await;
    clock.set(time("2026-03-03 11:11"));
    assert!(!m.learn_quiet("a", PAUSE).await.unwrap());
    clock.set(time("2026-03-03 11:12"));
    assert!(m.learn_quiet("a", PAUSE).await.unwrap(), "Karta was stopped, or it hangs");
}

/// Something happens while the model reads, the first time.
struct Meanwhile(std::sync::OnceLock<Box<dyn Fn() + Send + Sync>>, Arc<Reader>);
#[async_trait]
impl Provider for Meanwhile {
    fn name(&self) -> &str {
        "m"
    }
    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        let first = self.1.read().is_empty();
        let answer = self.1.chat(req).await;
        if first && let Some(f) = self.0.get() {
            f();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        answer
    }
}

#[tokio::test]
async fn pause_and_night_learn_once() {
    let (d, p) = (tempfile::tempdir().unwrap(), Arc::new(Meanwhile(Default::default(), bike())));
    let m = plain_memory(d.path(), p.clone());
    let clock = Clock::fixed(time("2026-03-03 03:00"));
    m.use_clock(clock.clone());
    m.record("a", "telegram:1", owner("I ride a bike")).await;
    m.record("a", "telegram:1", karta("Nice!")).await;
    clock.set(time("2026-03-03 03:30"));
    let (by_day, night) = tokio::join!(m.learn_quiet("a", PAUSE), m.sleep("a"));
    assert!(by_day.unwrap() && night.unwrap().is_empty());
    assert_eq!(p.1.read().len(), 1);
}

#[tokio::test]
async fn another_process_was_faster() {
    let (d, p) = (tempfile::tempdir().unwrap(), Arc::new(Meanwhile(Default::default(), bike())));
    let m = plain_memory(d.path(), p.clone());
    m.record("a", "telegram:1", owner("I ride a bike")).await;
    let path = d.path().join("memory.db");
    let other = move || {
        let db = Store::open(&path).unwrap();
        db.set_read_upto("a", "telegram:1", store::Mark { id: 1, parts: 0 }).unwrap();
    };
    p.0.set(Box::new(other)).ok();
    assert!(m.sleep("a").await.unwrap().is_empty());
    assert!(m.browse("", 9).unwrap().is_empty(), "the other one saves it");
    assert_eq!(p.1.read().len(), 1);
}

#[tokio::test]
async fn forgetting_meanwhile_saves_nothing() {
    let (d, p) = (tempfile::tempdir().unwrap(), Arc::new(Meanwhile(Default::default(), bike())));
    let m = plain_memory(d.path(), p.clone());
    let clock = Clock::fixed(time("2026-03-03 09:12"));
    m.use_clock(clock.clone());
    m.record("a", "telegram:1", owner("I ride a bike")).await;
    m.record("a", "telegram:1", karta("Nice!")).await;
    clock.set(time("2026-03-03 10:00"));
    // Even by another program.
    let path = d.path().join("memory.db");
    let other = move || {
        let mut db = Store::open(&path).unwrap();
        let t = db.traces(&[], &["bike".into()]).unwrap();
        db.remove(&t).unwrap();
    };
    p.0.set(Box::new(other)).ok();
    m.learn_quiet("a", PAUSE).await.unwrap();
    assert!(m.browse("", 9).unwrap().is_empty());
    assert!(p.1.read().iter().skip(1).all(|r| !r.contains("bike")));
}

#[tokio::test]
async fn a_failure_waits_an_hour_and_asks_no_second_model() {
    let d = tempfile::tempdir().unwrap();
    let p = Reader::new(|r| (!r.contains("bad")).then(nothing));
    let models = vec!["first".into(), "second".into()];
    let m = Memory::open(d.path(), &d.path().join("m.db"), None, p.clone(), models, BTreeMap::new()).unwrap();
    let clock = Clock::fixed(time("2026-03-03 09:00"));
    m.use_clock(clock.clone());
    m.record("a", "telegram:1", owner("a bad one")).await;
    m.record("a", "telegram:1", karta("oh")).await;
    clock.set(time("2026-03-03 09:15"));
    assert!(m.learn_quiet("a", PAUSE).await.is_err());
    clock.set(time("2026-03-03 10:14"));
    assert!(!m.learn_quiet("a", PAUSE).await.unwrap());
    assert_eq!(p.models(), ["first"]);
    clock.set(time("2026-03-03 10:15"));
    assert!(m.learn_quiet("a", PAUSE).await.is_err());
    assert_eq!(p.models(), ["first", "first"]);
    assert!(m.learner_note().unwrap().is_none(), "nothing is lost yet");
    // The night doesn't wait, and goes through the list.
    assert!(m.sleep("a").await.is_err());
    assert_eq!(p.models()[2..], ["first", "second"]);
}

#[tokio::test]
async fn a_chat_that_keeps_failing_is_asked_about_less_often() {
    let p = Reader::new(|r| (!r.contains("bad") || r.contains("fixed")).then(nothing));
    let (_d, m, clock) = memory(&p);
    let start = time("2026-03-03 09:00");
    clock.set(start);
    m.record("a", "telegram:1", owner("a bad one")).await;
    m.record("a", "telegram:1", karta("oh")).await;
    let mut tried = vec![];
    for quarter in 1..=4 * 48 {
        clock.set(start + quarter * 15 * 60);
        if m.learn_quiet("a", PAUSE).await.is_err() {
            tried.push(quarter / 4);
        }
    }
    // In hours: after 1, 2, 4, 8 and 16. Then once a day.
    assert_eq!(tried, [0, 1, 3, 7, 15, 31]);
    // The night could read it, so the next failure counts as the first.
    m.record("a", "telegram:1", owner("fixed")).await;
    m.sleep("a").await.unwrap();
    m.record("a", "telegram:1", owner("nothing new")).await;
    m.record("a", "telegram:1", karta("ok")).await;
    clock.set(start + 49 * 3600);
    assert!(m.learn_quiet("a", PAUSE).await.unwrap());
}

#[tokio::test]
async fn the_rule_note_comes_after_the_comparison() {
    struct Looks(std::sync::OnceLock<Arc<Memory>>, Mutex<Vec<usize>>);
    #[async_trait]
    impl Provider for Looks {
        fn name(&self) -> &str {
            "l"
        }
        async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
            let name = req.tool_choice.unwrap_or_default();
            let answer = if name == "judge" {
                self.1.lock().unwrap().push(self.0.get().unwrap().untold_rules()?.len());
                verdict("both_true")
            } else {
                learned_rule(VAT, VAT_SAID, "always")
            };
            let tool_calls = vec![ToolCall { id: "1".into(), name, arguments: answer.to_string() }];
            let message = Message { tool_calls, ..Message::assistant("") };
            Ok(ChatResponse { message, usage: Usage::default() })
        }
    }
    let d = tempfile::tempdir().unwrap();
    let p = Arc::new(Looks(Default::default(), Mutex::default()));
    let m = plain_memory(d.path(), p.clone());
    p.0.set(m.clone()).ok();
    let clock = Clock::fixed(time("2026-03-03 09:00"));
    m.use_clock(clock.clone());
    save(&m, "Prices for customers are in euros", &[]).await;
    m.record("a", "telegram:1", owner(VAT_SAID)).await;
    m.record("a", "telegram:1", karta("ok")).await;
    clock.set(time("2026-03-03 09:15"));
    assert!(m.learn_quiet("a", PAUSE).await.unwrap());
    assert_eq!(*p.1.lock().unwrap(), [0]);
    assert_eq!(m.untold_rules().unwrap().len(), 1);
}

// ---- one note a day ----

/// The owner says something new each time; it replaces what was known.
async fn changes(m: &Memory, clock: &Clock, at: &str, text: &str) {
    clock.set(time(at));
    m.record("a", "telegram:1", owner(text)).await;
    m.record("a", "telegram:1", karta("ok")).await;
    clock.set(time(at) + 15 * 60);
    assert!(m.learn_quiet("a", PAUSE).await.unwrap());
}

/// Learns each new message word for word; all else is out of date.
fn moves() -> Arc<Reader> {
    Reader::new(|r| {
        if r.contains("OLD:") {
            return Some(verdict("outdated"));
        }
        let new = r.split("New messages:").last()?;
        let said = new.lines().find_map(|l| l.split_once("owner: "))?.1;
        Some(learned(said, said))
    })
}

const TUE: &str = "Swimming lessons are on Tuesday";
const WED: &str = "Swimming lessons are on Wednesday";
const THU: &str = "Swimming lessons are on Thursday";

#[tokio::test]
async fn changes_of_the_day_are_in_the_nights_note() {
    let d = tempfile::tempdir().unwrap();
    let clock = Clock::fixed(0);
    {
        let m = plain_memory(d.path(), moves());
        m.use_clock(clock.clone());
        assert!(m.changes_note().unwrap().is_none());
        changes(&m, &clock, "2026-03-03 09:00", TUE).await;
        changes(&m, &clock, "2026-03-03 11:00", WED).await;
    }
    // Karta was started again.
    let m = plain_memory(d.path(), moves());
    m.sleep("a").await.unwrap();
    let note = m.changes_note().unwrap().unwrap();
    assert!(note.text.contains(TUE) && note.text.contains(WED), "{}", note.text);
    // One that didn't arrive comes again.
    assert_eq!(m.changes_note().unwrap().unwrap().text, note.text);
    m.changes_told(&note).unwrap();
    assert!(m.changes_note().unwrap().is_none());
    let left: i64 =
        m.db().db.query_row("SELECT count(*) FROM state WHERE key LIKE 'note:%'", [], |r| r.get(0)).unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn a_forgotten_fact_is_not_in_the_note() {
    let p = moves();
    let (_d, m, clock) = memory(&p);
    changes(&m, &clock, "2026-03-03 09:00", TUE).await;
    changes(&m, &clock, "2026-03-03 11:00", WED).await;
    m.forget(m.traces(&[], &["swimming".into()]).unwrap()).await.unwrap();
    assert!(m.changes_note().unwrap().is_none());
}

#[tokio::test]
async fn a_number_that_is_used_again_is_not_in_the_note() {
    let (_d, m) = scripted(vec![]);
    let page = || Provenance { source: Source::Outside, origin: PAGE.into(), ..Default::default() };
    let mine = save(&m, "The code is 5093", &[]).await;
    let read = m.remember("a", "The code 5093 is 7741", 3.0, vec![], false, page()).await.unwrap();
    m.db().note("kept", mine, read).unwrap();
    assert!(m.changes_note().unwrap().unwrap().text.contains("7741"));
    m.forget(m.traces(&[], &["5093".into()]).unwrap()).await.unwrap();
    let van = save(&m, "The van is blue", &[]).await;
    let bike = m.remember("a", "The bike is red", 3.0, vec![], false, page()).await.unwrap();
    assert_eq!((van, bike), (mine, read), "or this shows nothing");
    assert!(m.changes_note().unwrap().is_none());
}

#[tokio::test]
async fn changed_twice_is_told_once() {
    let p = moves();
    let (_d, m, clock) = memory(&p);
    changes(&m, &clock, "2026-03-03 09:00", TUE).await;
    changes(&m, &clock, "2026-03-03 11:00", WED).await;
    changes(&m, &clock, "2026-03-03 13:00", THU).await;
    let note = m.changes_note().unwrap().unwrap();
    assert!(note.text.contains(TUE) && note.text.contains(THU) && !note.text.contains(WED), "{}", note.text);
    assert_eq!(note.text.matches("was:").count(), 1);
    // What changes until this one has arrived comes with the next.
    changes(&m, &clock, "2026-03-03 15:00", "Swimming lessons are on Friday").await;
    m.changes_told(&note).unwrap();
    let note = m.changes_note().unwrap().unwrap();
    assert!(note.text.contains(THU) && note.text.contains("Friday") && !note.text.contains(TUE));
}

#[tokio::test]
async fn more_changes_than_fit_come_the_next_day() {
    let (_d, m) = scripted(vec![]);
    for n in 0..12 {
        let old = save(&m, &format!("Room {n} is blue"), &[]).await;
        let new = save(&m, &format!("Room {n} is green"), &[]).await;
        m.db().supersede(old, new, 1).unwrap();
        m.db().note("changed", old, new).unwrap();
    }
    let mut told = 0;
    for expected in [10, 2] {
        let note = m.changes_note().unwrap().unwrap();
        assert_eq!(note.text.matches("was:").count(), expected);
        m.changes_told(&note).unwrap();
        told += expected;
    }
    assert!(told == 12 && m.changes_note().unwrap().is_none());
}

#[tokio::test]
async fn a_doubt_that_was_settled_by_day_is_not_told() {
    let (_d, m) = scripted(vec![]);
    let phone = Arc::new(Phone::default());
    let clock = Clock::fixed(at("2026-03-03"));
    m.use_clock(clock.clone());
    new_rule(&m, &phone, VAT_SAID, json!({"fact": VAT})).await.unwrap();
    let rule = m.db().rules("a").unwrap()[0].id;
    let fact = save(&m, "The customers want prices without VAT", &[]).await;
    m.db().doubt(rule, fact).unwrap();
    m.db().note("unsure", rule, fact).unwrap();
    assert_eq!(m.rule_questions().unwrap().len(), 1);
    clock.set(at("2026-03-04"));
    new_rule(&m, &phone, VAT_SAID, json!({"fact": VAT})).await.unwrap();
    assert!(m.rule_questions().unwrap().is_empty());
}

/// What the buttons of a question send back: drop the rule, keep it.
fn choices(n: &karta_core::Notice) -> [String; 2] {
    let data = |b: &karta_core::Button| match b {
        karta_core::Button::Callback { data, .. } => data.clone(),
        other => panic!("{other:?}"),
    };
    assert!(n.buttons[0].iter().all(|b| data(b).len() <= 64), "Telegram takes 64 bytes");
    [data(&n.buttons[0][0]), data(&n.buttons[0][1])]
}

const SHELLAC: &str = "When the owner is out of shellac, order from Declercq";

/// A rule from January, and in March the shop it names is replaced.
async fn old_supplier() -> (tempfile::TempDir, Arc<Memory>, Clock, i64, i64) {
    let (d, m) = scripted(vec![verdict("outdated")]);
    let clock = Clock::fixed(at("2026-01-22"));
    m.use_clock(clock.clone());
    let said = "When I say I'm out of shellac, always order from Declercq";
    new_rule(&m, &Arc::new(Phone::default()), said, json!({"fact": SHELLAC})).await.unwrap();
    let rule = m.db().rules("a").unwrap()[0].id;
    clock.set(at("2026-03-25"));
    let fact = save(&m, "The shop orders shellac from Van Hool, not Declercq", &[]).await;
    let r = sleep_on(&m, "a").await;
    assert_eq!(r.unsure.len(), 1);
    (d, m, clock, rule, fact)
}

#[tokio::test]
async fn the_owner_drops_an_outdated_rule_with_a_button() {
    let (_d, m, _, _, fact) = old_supplier().await;
    assert!(m.changes_note().unwrap().is_none(), "it is asked by itself");
    let (note, told) = m.rule_questions().unwrap().remove(0);
    assert!(note.text.contains(SHELLAC) && note.text.contains("Van Hool"), "{}", note.text);
    m.changes_told(&told).unwrap();
    assert!(m.rule_questions().unwrap().is_empty(), "asked once");
    let [drop, keep] = choices(&note);
    let answer = m.pressed(&drop).unwrap();
    assert!(answer.contains(SHELLAC), "it says which: {answer}");
    assert!(m.db().rules("a").unwrap().is_empty());
    // It is history now, like any older version.
    let older = m.db().history(Some("a")).unwrap();
    assert_eq!(older[&fact].iter().map(|f| f.text.as_str()).collect::<Vec<_>>(), [SHELLAC]);
    for again in [drop, keep] {
        assert!(m.pressed(&again).unwrap().contains("already"), "only once");
    }
}

#[tokio::test]
async fn the_owner_keeps_a_rule_that_still_holds() {
    let (_d, m, _, rule, _) = old_supplier().await;
    let (note, _) = m.rule_questions().unwrap().remove(0);
    let [drop, keep] = choices(&note);
    assert!(m.pressed(&keep).unwrap().contains(SHELLAC));
    assert_eq!(m.db().rules("a").unwrap()[0].id, rule);
    assert!(m.db().doubts("a").unwrap().is_empty(), "agents see it without a remark");
    assert!(m.rule_questions().unwrap().is_empty());
    assert!(m.pressed(&drop).unwrap().contains("already"));
    assert_eq!(m.db().rules("a").unwrap().len(), 1);
}

#[tokio::test]
async fn an_old_question_about_a_rule_changes_nothing() {
    // The owner said the rule again.
    let (_d, m, clock, _, _) = old_supplier().await;
    let [drop, _] = choices(&m.rule_questions().unwrap().remove(0).0);
    clock.set(at("2026-04-01"));
    let said = "out of shellac means: always order from Declercq";
    new_rule(&m, &Arc::new(Phone::default()), said, json!({"fact": SHELLAC})).await.unwrap();
    assert!(m.pressed(&drop).unwrap().contains("already"));
    assert_eq!(m.db().rules("a").unwrap().len(), 1);
    // Something else casts doubt on it by now, which they haven't seen here.
    let (_d, m, clock, rule, _) = old_supplier().await;
    let [drop, _] = choices(&m.rule_questions().unwrap().remove(0).0);
    clock.set(at("2026-04-01"));
    let other = save(&m, "Kim takes care of all orders", &[]).await;
    m.db().doubt(rule, other).unwrap();
    assert!(m.pressed(&drop).unwrap().contains("already"));
    assert_eq!(m.db().rules("a").unwrap().len(), 1);
    // Another rule has its number.
    let made_up = drop.replacen(&format!(":{rule}:"), ":99999:", 1);
    assert!(m.pressed(&made_up).unwrap().contains("already"));
}

#[tokio::test]
async fn a_question_about_a_rule_names_the_latest_version() {
    let (_d, m, clock, _, fact) = old_supplier().await;
    let [old, _] = choices(&m.rule_questions().unwrap().remove(0).0);
    clock.set(at("2026-05-28"));
    let new = save(&m, "The shop orders shellac from Lakmeester", &[]).await;
    m.db().supersede(fact, new, at("2026-05-28")).unwrap();
    let questions = m.rule_questions().unwrap();
    assert_eq!(questions.len(), 1);
    let text = &questions[0].0.text;
    assert!(text.contains("Lakmeester") && !text.contains("Van Hool"), "{text}");
    // The rule is just as outdated, so the first question still works.
    assert!(m.pressed(&old).unwrap().contains(SHELLAC));
    assert!(m.db().rules("a").unwrap().is_empty());
}

// ---- found in the review ----

#[tokio::test]
async fn a_scheduled_task_in_the_chat_is_no_reason_to_wait() {
    let p = bike();
    let (_d, m, clock) = memory(&p);
    let start = time("2026-03-03 09:00");
    clock.set(start);
    m.record("a", "telegram:1", owner("I ride a bike")).await;
    m.record("a", "telegram:1", karta("Nice!")).await;
    let mut learned = vec![];
    for minute in 1..=180 {
        clock.set(start + minute * 60);
        if minute % 10 == 0 {
            let task = Said { typed: None, ..owner("[Scheduled task 1] check the site") };
            m.record("a", "telegram:1", task).await;
            m.record("a", "telegram:1", karta("It works.")).await;
        }
        if m.learn_quiet("a", PAUSE).await.unwrap() {
            learned.push(minute);
        }
    }
    // Then nobody but Karta says anything, which can wait for the night.
    assert_eq!((learned, p.read().len()), (vec![15], 1));
    found(&m, "The owner rides a bike");
    m.sleep("a").await.unwrap();
    assert_eq!(p.read().len(), 2);
}

#[tokio::test]
async fn a_pause_counts_from_the_answer() {
    let p = bike();
    let (_d, m, clock) = memory(&p);
    m.record("a", "telegram:1", owner("I ride a bike. Plan a tour!")).await;
    clock.set(time("2026-03-03 09:52"));
    m.record("a", "telegram:1", karta("Here it is.")).await;
    clock.set(time("2026-03-03 10:06"));
    assert!(!m.learn_quiet("a", PAUSE).await.unwrap());
    clock.set(time("2026-03-03 10:07"));
    assert!(m.learn_quiet("a", PAUSE).await.unwrap());
}

#[tokio::test]
async fn a_second_outage_is_told_too() {
    let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let is_down = down.clone();
    let p = Reader::new(move |_| (!is_down.load(Ordering::SeqCst)).then(nothing));
    let (_d, m, clock) = memory(&p);
    m.record("a", "telegram:1", owner("one")).await;
    assert!(m.sleep("a").await.is_err());
    assert!(m.learner_note().unwrap().is_some());
    // By day it works again, and the night has nothing to do.
    down.store(false, Ordering::SeqCst);
    clock.set(time("2026-03-03 12:00"));
    assert!(m.learn_quiet("a", PAUSE).await.unwrap());
    m.sleep("a").await.unwrap();
    assert!(m.learner_note().unwrap().is_none());
    down.store(true, Ordering::SeqCst);
    m.record("a", "telegram:1", owner("two")).await;
    assert!(m.sleep("a").await.is_err());
    assert!(m.learner_note().unwrap().is_some());
}

#[tokio::test]
async fn changed_and_changed_back_is_not_told() {
    let p = moves();
    let (_d, m, clock) = memory(&p);
    changes(&m, &clock, "2026-03-03 09:00", TUE).await;
    changes(&m, &clock, "2026-03-03 11:00", WED).await;
    changes(&m, &clock, "2026-03-03 13:00", TUE).await;
    assert!(m.changes_note().unwrap().is_none());
    assert!(m.changes_note().unwrap().is_none(), "nor the night after");
}

#[tokio::test]
async fn context_never_reaches_past_a_later_reset() {
    let p = Reader::new(|_| Some(nothing()));
    let (_d, m, _) = memory(&p);
    m.record("a", "telegram:1", owner("old topic")).await;
    m.sleep("a").await.unwrap();
    m.cleared("a", "telegram:1").await;
    m.record("a", "telegram:1", owner("second topic")).await;
    m.cleared("a", "telegram:1").await;
    m.record("a", "telegram:1", owner("third topic")).await;
    m.sleep("a").await.unwrap();
    assert!(!p.read().pop().unwrap().contains("old topic"));
}
