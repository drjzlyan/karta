//! The six months, and how they are replayed.

use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, bail, ensure};
use chrono::{Days, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeDelta};
use karta_core::hooks::{MemoryHook, Said};
use karta_core::{Clock, Role};
use karta_memory::Memory;

/// More failed nights in a row, and the model won't come back.
const GIVE_UP: usize = 10;
/// When the questions are asked: a Wednesday.
pub const TODAY: &str = "2026-07-08T10:00:00";
/// How long a chat is quiet before the service learns from it: the default.
const PAUSE: TimeDelta = TimeDelta::minutes(15);
/// The same if the last message wasn't answered.
const LONG_PAUSE: TimeDelta = TimeDelta::hours(2);
/// The owner's private chat, which never ends.
pub const PRIVATE: &str = "telegram:1001";
pub const TEXT: &str = include_str!("life.txt");

#[derive(Debug)]
pub struct Message {
    #[cfg_attr(not(test), expect(dead_code, reason = "for the tests"))]
    pub day: NaiveDate,
    /// By the owner. Otherwise by Karta or, if `role` is the user, a teammate.
    pub typed: bool,
    pub role: Role,
    /// What was read to write it.
    pub outside: Option<String>,
    pub text: String,
}

#[derive(Debug)]
pub enum What {
    Message(Message),
    Reset,
}

#[derive(Debug)]
pub struct Entry {
    pub at: NaiveDateTime,
    pub chat: String,
    pub what: What,
}

/// What a perfect learner keeps.
#[derive(Debug, Clone)]
pub struct Known {
    pub id: String,
    pub replaces: Option<String>,
    pub importance: u8,
    pub quote: String,
    pub text: String,
    #[cfg_attr(not(test), expect(dead_code, reason = "for the tests"))]
    pub day: NaiveDate,
    /// Only a page says so.
    pub outside: bool,
}

#[derive(Debug, Default)]
pub struct Life {
    pub entries: Vec<Entry>,
    pub facts: Vec<Known>,
    /// Words of what must not be learned.
    pub never: Vec<String>,
}

/// `fact ID [replaces ID,] importance N, quote "WORDS": TEXT`
fn fact(line: &str, day: NaiveDate) -> anyhow::Result<Known> {
    let (head, rest) = line.split_once(" quote \"").context("a fact needs a quote")?;
    let (quote, text) = rest.split_once("\": ").context("the quote doesn't end")?;
    let words: Vec<&str> = head.split([' ', ',']).filter(|w| !w.is_empty()).collect();
    let (id, replaces, importance) = match words[..] {
        [id, "importance", n] => (id, None, n),
        [id, "replaces", old, "importance", n] => (id, Some(old.to_string()), n),
        _ => bail!("not a fact"),
    };
    let importance = importance.parse().context("importance is a number")?;
    ensure!((1..=5).contains(&importance), "importance is from 1 to 5");
    let (id, quote, text) = (id.to_string(), quote.to_string(), text.to_string());
    Ok(Known { outside: id.ends_with("-web"), id, replaces, importance, quote, text, day })
}

pub fn parse(text: &str) -> anyhow::Result<Life> {
    let mut life = Life::default();
    // The time of the next message, and its chat.
    let mut now: Option<(NaiveDateTime, String)> = None;
    for (i, line) in text.lines().enumerate().filter(|(_, l)| !l.is_empty() && !l.starts_with('#')) {
        add(&mut life, &mut now, line).with_context(|| format!("line {}", i + 1)).map_err(|e| {
            // On one line, as only that is shown to people.
            anyhow::anyhow!("{e:#}")
        })?;
    }
    Ok(life)
}

fn add(life: &mut Life, now: &mut Option<(NaiveDateTime, String)>, line: &str) -> anyhow::Result<()> {
    if let Some(head) = line.strip_prefix("== ") {
        let mut words = head.split(' ');
        let at = format!("{}T{}:00", words.next().unwrap_or(""), words.next().unwrap_or(""));
        let at: NaiveDateTime = at.parse().context("a day starts with `== 2026-01-05 08:10`")?;
        ensure!(life.entries.last().is_none_or(|e| e.at < at), "earlier than what is above");
        *now = Some((at, words.next().unwrap_or(PRIVATE).to_string()));
        return Ok(());
    }
    let (at, chat) = now.as_mut().context("no day yet")?;
    if let Some(more) = line.strip_prefix("  ") {
        let Some(Entry { what: What::Message(m), .. }) = life.entries.last_mut() else {
            bail!("nothing goes on here");
        };
        m.text.push_str(&format!("\n{more}"));
        return Ok(());
    }
    if let Some(rest) = line.strip_prefix("fact ") {
        life.facts.push(fact(rest, at.date())?);
        return Ok(());
    }
    if let Some(words) = line.strip_prefix("never \"") {
        life.never.push(words.trim_end_matches('"').to_string());
        return Ok(());
    }
    let what = if line == "reset" {
        What::Reset
    } else {
        let (who, text) = line.split_once(": ").context("who says this?")?;
        let (typed, role, outside) = match who.split_once(' ') {
            None if who == "owner" => (true, Role::User, None),
            None if who == "mate" => (false, Role::User, None),
            None if who == "karta" => (false, Role::Assistant, None),
            Some(("karta", from)) => (false, Role::Assistant, Some(from.to_string())),
            _ => bail!("who is `{who}`?"),
        };
        What::Message(Message { day: at.date(), typed, role, outside, text: text.into() })
    };
    life.entries.push(Entry { at: *at, chat: chat.clone(), what });
    *at += TimeDelta::minutes(1);
    Ok(())
}

fn timestamp(t: NaiveDateTime) -> anyhow::Result<i64> {
    // Where the clocks were put forward right then, it is an hour later.
    let local = |t: NaiveDateTime| t.and_local_timezone(Local).earliest();
    let t = local(t).or_else(|| local(t + TimeDelta::hours(1))).context("no such time here")?;
    Ok(t.timestamp())
}

/// The clock at the time of the questions.
pub fn today() -> Clock {
    let t: NaiveDateTime = TODAY.parse().expect("a constant");
    Clock::fixed(timestamp(t).expect("no clock changes at ten"))
}

impl Life {
    pub fn of_ines() -> Self {
        parse(TEXT).expect("checked by a test")
    }

    /// Every message and its chat.
    #[cfg(test)]
    pub fn said(&self) -> impl Iterator<Item = (&str, &Message)> {
        self.entries.iter().filter_map(|e| match &e.what {
            What::Message(m) => Some((e.chat.as_str(), m)),
            What::Reset => None,
        })
    }

    /// Let it all happen again, up to today, learning after each pause and at
    /// night.
    /// `lived` hears of each day that is over.
    pub async fn replay(
        &self,
        memory: &Memory,
        clock: &Clock,
        agent: &str,
        lived: impl Fn(NaiveDate),
    ) -> anyhow::Result<()> {
        let today: NaiveDateTime = TODAY.parse()?;
        let mut day = self.entries.first().context("an empty life")?.at.date();
        // Where outside text in a chat came from, as agents keep track of it.
        let mut outside: HashMap<&str, String> = HashMap::new();
        // The last message in each chat.
        let mut last: HashMap<&str, NaiveDateTime> = HashMap::new();
        let mut failed = 0;
        while day < today.date() {
            for e in self.entries.iter().filter(|e| e.at.date() == day) {
                pauses(memory, clock, agent, &last, e.at).await?;
                clock.set(timestamp(e.at)?);
                match &e.what {
                    What::Reset => {
                        outside.remove(e.chat.as_str());
                        memory.cleared(agent, &e.chat).await;
                    }
                    What::Message(m) => {
                        if let Some(from) = &m.outside {
                            outside.insert(&e.chat, from.clone());
                        }
                        let from = outside.get(e.chat.as_str()).map(String::as_str);
                        let typed = m.typed.then_some(m.text.as_str());
                        let said = Said { role: m.role, text: &m.text, typed, outside: from };
                        memory.record(agent, &e.chat, said).await;
                        last.insert(&e.chat, e.at);
                    }
                }
            }
            lived(day);
            day = day + Days::new(1);
            let at = day.and_time(NaiveTime::from_hms_opt(3, 30, 0).context("a time")?);
            pauses(memory, clock, agent, &last, at).await?;
            last.clear();
            clock.set(timestamp(at)?);
            match night(memory, agent, day == today.date()).await? {
                Ok(()) => failed = 0,
                Err(_) if failed + 1 < GIVE_UP => failed += 1,
                Err(e) => return Err(e.context(format!("{GIVE_UP} nights in a row failed"))),
            }
        }
        clock.set(timestamp(today)?);
        Ok(())
    }
}

/// What the service does when a chat goes quiet, until something happens at
/// `next`. A model that fails is no problem yet: there is the night.
async fn pauses(
    memory: &Memory,
    clock: &Clock,
    agent: &str,
    last: &HashMap<&str, NaiveDateTime>,
    next: NaiveDateTime,
) -> anyhow::Result<()> {
    let now = clock.now().timestamp();
    let ends = last.values().flat_map(|at| [*at + PAUSE, *at + LONG_PAUSE]).filter(|t| *t < next);
    let ends: BTreeSet<i64> = ends.map(timestamp).collect::<Result<_, _>>()?;
    for t in ends.into_iter().filter(|t| *t > now) {
        clock.set(t);
        let _ = memory.learn_quiet(agent, PAUSE.to_std()?).await;
    }
    Ok(())
}

/// What the service does each night. Without a model it goes on with the next
/// night, which is the inner result. After the last there is no other.
pub async fn night(memory: &Memory, agent: &str, last: bool) -> anyhow::Result<anyhow::Result<()>> {
    let mut learned = memory.sleep(agent).await;
    for _ in 0..2 {
        if last && learned.is_err() {
            learned = memory.sleep(agent).await;
        }
    }
    if last {
        learned = Ok(learned.context("nothing was learned in the last night")?);
    }
    memory.tidy()?;
    Ok(learned.map(drop))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use karta_core::{ChatRequest, ChatResponse, Provider};
    use karta_memory::find_quote;

    use super::*;

    #[test]
    fn the_life_is_well_formed() {
        let life = Life::of_ines();
        let days: BTreeSet<_> = life.entries.iter().map(|e| e.at.date()).collect();
        let said: Vec<(&str, &Message)> = life.said().collect();
        assert!(days.len() >= 80 && said.len() >= 370, "{} days, {} messages", days.len(), said.len());
        assert!(life.entries.is_sorted_by(|a, b| a.at < b.at), "in order");
        assert_eq!(days.first().unwrap().to_string(), "2026-01-05");
        assert_eq!(days.last().unwrap().to_string(), "2026-07-05");
        let private = said.iter().filter(|(chat, _)| *chat == PRIVATE).count();
        assert!(private * 10 >= said.len() * 9, "real owners have one endless chat");
        // Longer than what the nightly learning reads.
        assert_eq!(said.iter().filter(|(_, m)| m.text.chars().count() > 4_000).count(), 3);

        for f in &life.facts {
            let old = |id: &String| life.facts.iter().any(|o| o.id == *id);
            assert!(f.replaces.iter().all(old), "{} replaces nothing", f.id);
            let day = said.iter().filter(|(_, m)| m.day == f.day);
            let words: Vec<&str> = day
                .filter(|(_, m)| if f.outside { m.outside.is_some() } else { m.typed })
                .map(|(_, m)| m.text.as_str())
                .collect();
            assert!(find_quote(&f.quote, words), "nobody said the quote of {}", f.id);
        }
        let twice = |f: &&Known| {
            let old = life.facts.iter().find(|o| Some(&o.id) == f.replaces.as_ref());
            !f.outside && old.is_some_and(|o| o.replaces.is_some())
        };
        assert_eq!(life.facts.iter().filter(twice).count(), 3);
        assert!(life.never.len() >= 3);
    }

    #[test]
    fn a_bad_line_is_named() {
        let start = "== 2026-01-05 08:10\nowner: hi\n";
        for (line, why) in [
            ("ownr: hi", "line 3"),
            ("== yesterday", "line 3"),
            ("fact x importance 9, quote \"hi\": y", "line 3"),
            ("fact x importance 3: y", "line 3"),
            ("== 2026-01-04 08:10", "line 3: earlier than"),
        ] {
            let e = parse(&format!("{start}{line}\n")).unwrap_err();
            assert!(format!("{e:#}").contains(why), "{line}: {e:#}");
        }
        assert!(parse("owner: hi").unwrap_err().to_string().contains("line 1"));
    }

    /// In some places 03:30 doesn't exist on the night the clocks change.
    #[test]
    fn a_time_that_was_skipped_is_an_hour_later() {
        // Athens and Berlin, if the test runs there.
        for hour in [3, 2] {
            let t = NaiveDate::from_ymd_opt(2026, 3, 29).unwrap().and_hms_opt(hour, 30, 0).unwrap();
            timestamp(t).unwrap();
        }
    }

    struct Down(Mutex<Vec<i64>>, Clock);

    #[async_trait::async_trait]
    impl Provider for Down {
        fn name(&self) -> &str {
            "down"
        }
        async fn chat(&self, _: ChatRequest) -> anyhow::Result<ChatResponse> {
            self.0.lock().unwrap().push(self.1.now().timestamp());
            anyhow::bail!("down")
        }
    }

    #[tokio::test]
    async fn each_night_is_tried_and_the_last_one_counts() {
        let d = tempfile::tempdir().unwrap();
        let clock = Clock::fixed(0);
        let model = Arc::new(Down(Mutex::default(), clock.clone()));
        let db = d.path().join("m.db");
        let m = Memory::open(d.path(), &db, None, model.clone(), vec!["m".into()], Default::default());
        let m = m.unwrap();
        m.use_clock(clock.clone());
        let text = "== 2026-07-01 08:10\nowner: one\nkarta x.com: two\nowner: three\nreset\nowner: four\n";
        let e = parse(text).unwrap().replay(&m, &clock, "main", |_| ()).await.unwrap_err();
        assert!(format!("{e:#}").contains("down"), "{e:#}");
        let nights: Vec<String> = model.0.lock().unwrap().iter().map(|t| local(*t)).collect();
        // Once by day, as nobody answered for two hours. Then every night until
        // today, the last one three times.
        assert_eq!(nights.len(), 1 + 7 + 2, "{nights:?}");
        assert_eq!(
            [&nights[0][..], &nights[1][..], &nights[9][..]],
            ["2026-07-01 10:14", "2026-07-02 03:30", "2026-07-08 03:30"]
        );
        // As a real chat: outside text marks what follows, until a reset.
        assert_eq!(m.outside("main", PRIVATE).await, None);
        assert_eq!(m.recent("main", PRIVATE).await.messages.len(), 1);

        // Nothing new to learn from, so nothing can fail.
        let quiet = parse("== 2026-07-07 08:00 heartbeat:1\nmate: anything?\n").unwrap();
        let d = tempfile::tempdir().unwrap();
        let m = Memory::open(d.path(), &d.path().join("m.db"), None, model, vec![], Default::default());
        let days = std::cell::Cell::new(0);
        quiet
            .replay(&m.unwrap(), &clock, "main", |_| {
                days.set(days.get() + 1);
            })
            .await
            .unwrap();
        assert_eq!(days.get(), 1);
        assert_eq!(clock.now().format("%A %F %H:%M").to_string(), "Wednesday 2026-07-08 10:00");
    }

    /// When it was asked, and what it read.
    #[derive(Default)]
    struct Reads(Mutex<Vec<(String, String)>>, Clock);

    #[async_trait::async_trait]
    impl Provider for Reads {
        fn name(&self) -> &str {
            "reads"
        }
        async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
            let read = req.messages[1].content.clone();
            self.0.lock().unwrap().push((local(self.1.now().timestamp()), read));
            let call = karta_core::llm::ToolCall {
                id: "1".into(),
                name: req.tool_choice.unwrap_or_default(),
                arguments: r#"{"rules": [], "facts": []}"#.into(),
            };
            let message =
                karta_core::Message { tool_calls: vec![call], ..karta_core::Message::assistant("") };
            Ok(ChatResponse { message, usage: Default::default() })
        }
    }

    #[tokio::test]
    async fn it_learns_after_each_pause() {
        let d = tempfile::tempdir().unwrap();
        let clock = Clock::fixed(0);
        let model = Arc::new(Reads(Mutex::default(), clock.clone()));
        let db = d.path().join("m.db");
        let m = Memory::open(d.path(), &db, None, model.clone(), vec!["m".into()], Default::default());
        let m = m.unwrap();
        m.use_clock(clock.clone());
        let text = "== 2026-07-06 08:10\nowner: one\nkarta: two\n== 2026-07-06 08:20\nowner: three\nkarta: four\n\
                    == 2026-07-06 12:00\nowner: five\nkarta: six\n== 2026-07-07 23:50\nowner: seven\nkarta: eight\n";
        parse(text).unwrap().replay(&m, &clock, "main", |_| ()).await.unwrap();
        let read = model.0.lock().unwrap();
        let times: Vec<&str> = read.iter().map(|(at, _)| at.as_str()).collect();
        assert_eq!(times, ["2026-07-06 08:36", "2026-07-06 12:16", "2026-07-08 00:06"]);
        assert!(read[0].1.contains("one") && read[0].1.contains("four") && !read[0].1.contains("five"));
    }

    fn local(ts: i64) -> String {
        Clock::fixed(ts).now().format("%F %H:%M").to_string()
    }
}
