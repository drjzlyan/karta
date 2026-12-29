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
    let read = p.read().join("\n");
    // Those shown again as context don't count.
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
