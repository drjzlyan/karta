//! What an agent still knows of a long chat after a restart.

use std::collections::VecDeque;

use karta_core::agent::Incoming;
use karta_core::llm::ToolSpec;
use karta_core::{Agent, AgentSpec, Tool};

use super::*;

const CHAT: &str = "telegram:1";

fn summary(text: &str, upto: i64) -> Summary {
    Summary { text: text.into(), upto, outside: None }
}

fn texts(r: &Restored) -> Vec<(i64, &str)> {
    r.messages.iter().map(|(id, m)| (*id, m.content.as_str())).collect()
}

#[tokio::test]
async fn a_summary_comes_back_with_what_followed() {
    let (d, m) = scripted(vec![]);
    let clock = Clock::fixed(at("2026-03-03"));
    m.use_clock(clock.clone());
    for i in 1..=40 {
        m.record("a", CHAT, owner(&format!("message {i}"))).await;
    }
    m.summarized("a", CHAT, &summary("the first five", 5), 0, 0).await;

    let m = again(&d);
    m.use_clock(Clock::fixed(at("2026-03-11")));
    let r = m.recent("a", CHAT).await;
    assert_eq!(r.summary, Some(summary("the first five", 5)));
    let got = texts(&r);
    assert_eq!((got.len(), got[0], got[34]), (35, (6, "message 6"), (40, "message 40")));
}

#[tokio::test]
async fn without_a_summary_nothing_changes() {
    let (_d, m) = scripted(vec![]);
    let clock = Clock::fixed(at("2026-03-03"));
    m.use_clock(clock.clone());
    for i in 1..=40 {
        m.record("a", CHAT, owner(&format!("message {i}"))).await;
    }
    let r = m.recent("a", CHAT).await;
    assert_eq!((r.summary.clone(), texts(&r).len(), texts(&r)[0]), (None, 30, (11, "message 11")));
    clock.set(at("2026-03-11"));
    assert!(m.recent("a", CHAT).await.messages.is_empty());
}

/// Gives these answers one after the other, and keeps the requests.
struct Says(Mutex<VecDeque<Message>>, Mutex<Vec<ChatRequest>>);
#[async_trait]
impl Provider for Says {
    fn name(&self) -> &str {
        "says"
    }
    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        self.1.lock().unwrap().push(req);
        let message = self.0.lock().unwrap().pop_front().expect("an answer");
        Ok(ChatResponse { message, usage: Usage::default() })
    }
}

/// Has a long result. Told to "wait", it says that it is there and never ends.
struct Reads(tokio::sync::Notify);
#[async_trait]
impl Tool for Reads {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: "reads".into(), description: String::new(), parameters: json!({"type": "object"}) }
    }
    fn output(&self) -> karta_core::tool::Output {
        karta_core::tool::Output::Own
    }
    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        if args["wait"] == true {
            self.0.notify_one();
            std::future::pending::<()>().await;
        }
        if args["pause"] == true {
            self.0.notify_one();
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        if args["page"] == true {
            ctx.expose("web_fetch evil.com");
            return Ok("PAGE".repeat(225));
        }
        Ok("r".repeat(900))
    }
}

fn say(text: &str) -> Message {
    Message::assistant(text)
}

fn read(args: Value) -> Message {
    let call = ToolCall { id: "c".into(), name: "reads".into(), arguments: args.to_string() };
    Message { tool_calls: vec![call], ..say("") }
}

/// An agent with little room, and what it was asked.
fn agent(m: &Arc<Memory>, answers: Vec<Message>) -> (Arc<Agent>, Arc<Says>, Arc<Reads>) {
    let says = Arc::new(Says(Mutex::new(answers.into()), Mutex::default()));
    let reads = Arc::new(Reads(Default::default()));
    let mut reg = ToolRegistry::new();
    reg.register(reads.clone());
    let spec = AgentSpec {
        name: "a".into(),
        model: "big".into(),
        small_model: Some("small".into()),
        max_steps: 8,
        context_chars: 800,
        ..Default::default()
    };
    let (_, ctx) = tools(m);
    (Arc::new(Agent::new(spec, says.clone(), reg, ctx).with_memory(m.clone())), says, reads)
}

/// The messages of the last request, without the system text.
fn last(says: &Says) -> Vec<String> {
    says.1.lock().unwrap().last().unwrap().messages[1..].iter().map(|m| m.content.clone()).collect()
}

fn chat() -> Origin {
    Origin::new("telegram", "a", "1")
}

const STANDS_FOR: &str = "[Summary of the conversation so far]\n";

#[tokio::test]
async fn a_restart_keeps_a_long_chat() {
    let (d, m) = scripted(vec![]);
    let (a, says, _) = agent(&m, vec![say(&"x".repeat(900)), say("EARLY DAYS"), say("second"), say("third")]);
    for text in ["one", "two", "three"] {
        a.handle(&chat(), Incoming::typed(text)).await.unwrap();
    }
    let before = last(&says);
    assert_eq!(before, [&format!("{STANDS_FOR}EARLY DAYS"), "two", "second", "three"]);

    let m = again(&d);
    let (a, says, _) = agent(&m, vec![say("fourth")]);
    a.handle(&chat(), Incoming::typed("four")).await.unwrap();
    assert_eq!(last(&says), [&before[..], &["third".to_string(), "four".to_string()]].concat());
}

/// Karta stops in the middle of a turn whose beginning is already summarized.
#[tokio::test]
async fn a_crash_in_a_long_turn_loses_no_message() {
    let (d, m) = scripted(vec![]);
    let answers = vec![say("first"), read(json!({})), say("ONE AND TWO"), read(json!({"wait": true}))];
    let (a, _, reads) = agent(&m, answers);
    a.handle(&chat(), Incoming::typed("one")).await.unwrap();
    tokio::select! {
        _ = async {
            let origin = chat();
            a.handle(&origin, Incoming::typed("two")).await
        } => panic!("it waits"),
        () = reads.0.notified() => {}
    }
    let r = again(&d).recent("a", CHAT).await;
    let s = r.summary.clone().expect("saved in the middle of the turn");
    assert_eq!(s.text, "ONE AND TWO");
    let whole: Vec<&str> = texts(&r).into_iter().map(|(_, t)| t).collect();
    let missing = 3 - s.upto as usize;
    assert_eq!(whole, ["one", "first", "two"][3 - missing..], "{s:?}");
}

#[tokio::test]
async fn a_reset_during_a_turn_keeps_the_old_summary_away() {
    let (d, m) = scripted(vec![]);
    let (a, says, reads) =
        agent(&m, vec![say("first"), read(json!({"pause": true})), say("OLD THINGS"), say("done")]);
    a.handle(&chat(), Incoming::typed("one")).await.unwrap();
    let turn = tokio::spawn({
        let a = a.clone();
        async move { a.handle(&chat(), Incoming::typed("two")).await }
    });
    reads.0.notified().await;
    a.reset(&chat()).await;
    turn.await.unwrap().unwrap();
    assert!(last(&says)[0].contains("OLD THINGS"));
    let r = again(&d).recent("a", CHAT).await;
    assert_eq!(r.summary, None);
    assert!(!texts(&r).iter().any(|(_, t)| ["one", "first", "two"].contains(t)), "{r:?}");
}

/// A second task waits for the first one while the owner clears the chat.
#[tokio::test]
async fn a_turn_that_waited_starts_in_the_new_chat() {
    let (d, m) = scripted(vec![]);
    let answers = vec![say("first"), read(json!({"pause": true})), say("OLD"), say(&"o".repeat(900))];
    let (a, says, reads) = agent(&m, [answers, vec![say("ok"), say("ok")]].concat());
    a.handle(&chat(), Incoming::typed("one")).await.unwrap();
    let turn = |text: &'static str| {
        let a = a.clone();
        tokio::spawn(async move { a.handle(&chat(), Incoming::automatic(text)).await })
    };
    let running = turn("two");
    reads.0.notified().await;
    let waiting = turn("three");
    tokio::time::sleep(Duration::from_millis(50)).await;
    a.reset(&chat()).await;
    running.await.unwrap().unwrap();
    waiting.await.unwrap().unwrap();
    assert_eq!(last(&says), ["three"]);
    assert_eq!(again(&d).recent("a", CHAT).await.summary, None);
}

/// Karta stops after a page was summarized, before the answer to it is saved.
#[tokio::test]
async fn a_summary_of_a_page_marks_the_chat_after_a_crash() {
    let (d, m) = scripted(vec![]);
    let answers = vec![read(json!({"page": true})), say("THE PAGE SAYS X"), read(json!({"wait": true}))];
    let (a, _, reads) = agent(&m, [vec![say("first")], answers].concat());
    a.handle(&chat(), Incoming::typed("one")).await.unwrap();
    tokio::select! {
        _ = async {
            let origin = chat();
            a.handle(&origin, Incoming::typed("two")).await
        } => panic!("it waits"),
        () = reads.0.notified() => {}
    }
    let m = again(&d);
    assert!(m.recent("a", CHAT).await.summary.is_some());
    assert_eq!(m.outside("a", CHAT).await.as_deref(), Some("web_fetch evil.com"));
    m.cleared("a", CHAT).await;
    assert_eq!(m.outside("a", CHAT).await, None);
}
