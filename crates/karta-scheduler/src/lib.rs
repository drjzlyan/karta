//! Lets agents wake themselves: reminders, recurring tasks and a heartbeat.
//!
//! Tasks live in one JSON file, so they survive restarts. A task that came due
//! while Karta was off runs once when it starts again.

use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use croner::Cron;
use karta_core::{Button, Notice, Origin, Output, Tool, ToolCtx, ToolRegistry, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const MAX_TASKS: usize = 50;
/// Recurring tasks can't run more often than this (each run costs model calls).
const MIN_INTERVAL: chrono::Duration = chrono::Duration::minutes(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub agent: String,
    /// Chat the result goes to.
    pub chat: String,
    pub prompt: String,
    /// Five-field cron expression in local time; `None` = runs once.
    #[serde(default)]
    pub cron: Option<String>,
    pub next: DateTime<Local>,
    /// Where outside text came from in the conversation it was set up in.
    #[serde(default = "not_known")]
    pub outside: Option<String>,
}

/// For tasks saved before this was kept.
fn not_known() -> Option<String> {
    Some("an earlier task".into())
}

/// Runs a due task (the daemon hands it to the agent and sends the reply).
#[async_trait]
pub trait Fire: Send + Sync {
    async fn fire(&self, task: Task);
}

/// The file is the only state: `karta chat` and the service may both use it,
/// so every change is a locked read-modify-write.
pub struct Scheduler {
    path: PathBuf,
}

pub fn next_run(cron: &str, after: DateTime<Local>) -> anyhow::Result<DateTime<Local>> {
    if cron.split_whitespace().count() != 5 {
        bail!("use a 5-field cron expression: minute hour day-of-month month day-of-week");
    }
    let c = Cron::from_str(cron).map_err(|e| anyhow::anyhow!("bad cron expression `{cron}`: {e}"))?;
    c.find_next_occurrence(&after, false).map_err(|e| anyhow::anyhow!("`{cron}` never runs: {e}"))
}

impl Scheduler {
    pub fn open(path: impl Into<PathBuf>) -> Arc<Self> {
        Arc::new(Self { path: path.into() })
    }

    fn read(&self) -> anyhow::Result<Vec<Task>> {
        match std::fs::read_to_string(&self.path) {
            Ok(s) => serde_json::from_str(&s).with_context(|| format!("parsing {}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    fn update<T>(&self, f: impl FnOnce(&mut Vec<Task>) -> anyhow::Result<T>) -> anyhow::Result<T> {
        if let Some(d) = self.path.parent() {
            std::fs::create_dir_all(d)?;
        }
        let lock = std::fs::File::create(self.path.with_extension("lock"))?;
        lock.lock()?;
        let mut tasks = self.read()?;
        let out = f(&mut tasks)?;
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(&tasks)?)?;
        std::fs::rename(tmp, &self.path)?;
        Ok(out)
    }

    pub fn add(&self, mut t: Task) -> anyhow::Result<Task> {
        if let Some(c) = &t.cron {
            let first = next_run(c, Local::now())?;
            if next_run(c, first)? - first < MIN_INTERVAL {
                bail!("recurring tasks can run at most every 5 minutes");
            }
            t.next = first;
        }
        self.update(|tasks| {
            if tasks.len() >= MAX_TASKS {
                bail!("there are already {MAX_TASKS} scheduled tasks; cancel some first");
            }
            tasks.push(t.clone());
            Ok(t)
        })
    }

    pub fn list(&self, agent: &str) -> anyhow::Result<Vec<Task>> {
        let mut v: Vec<Task> = self.read()?.into_iter().filter(|t| t.agent == agent).collect();
        v.sort_by_key(|t| t.next);
        Ok(v)
    }

    /// Every agent's tasks, next first.
    pub fn all(&self) -> anyhow::Result<Vec<Task>> {
        let mut v = self.read()?;
        v.sort_by_key(|t| t.next);
        Ok(v)
    }

    pub fn cancel(&self, agent: &str, id: &str) -> anyhow::Result<bool> {
        self.update(|tasks| {
            let before = tasks.len();
            tasks.retain(|t| !(t.id == id && t.agent == agent));
            Ok(tasks.len() < before)
        })
    }

    /// The owner pressed Cancel. Any agent's task.
    pub fn cancel_any(&self, id: &str) -> anyhow::Result<bool> {
        self.update(|tasks| {
            let before = tasks.len();
            tasks.retain(|t| t.id != id);
            Ok(tasks.len() < before)
        })
    }

    /// Take every task due at `now` and move recurring ones to their next time.
    /// Saved before anything runs, so a crash can't make a task run in a loop.
    pub fn take_due(&self, now: DateTime<Local>) -> anyhow::Result<Vec<Task>> {
        if !self.read()?.iter().any(|t| t.next <= now) {
            return Ok(Vec::new());
        }
        self.update(|tasks| {
            let due = tasks.iter().filter(|t| t.next <= now).cloned().collect();
            tasks.retain_mut(|t| {
                if t.next > now {
                    return true;
                }
                match t.cron.as_deref().map(|c| next_run(c, now)) {
                    Some(Ok(next)) => {
                        t.next = next;
                        true
                    }
                    _ => false,
                }
            });
            Ok(due)
        })
    }

    pub async fn run(self: Arc<Self>, fire: Arc<dyn Fire>) {
        loop {
            match self.take_due(Local::now()) {
                Ok(due) => {
                    for t in due {
                        tracing::info!(agent = %t.agent, task = %t.id, "running scheduled task");
                        let fire = fire.clone();
                        tokio::spawn(async move { fire.fire(t).await });
                    }
                }
                Err(e) => tracing::error!("scheduler: {e:#}"),
            }
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    }
}

pub fn parse_at(s: &str) -> anyhow::Result<DateTime<Local>> {
    if let Ok(t) = DateTime::parse_from_rfc3339(s) {
        return Ok(t.with_timezone(&Local));
    }
    let naive = ["%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S"]
        .iter()
        .find_map(|f| NaiveDateTime::parse_from_str(s, f).ok())
        .with_context(|| format!("can't read the time `{s}`; use YYYY-MM-DD HH:MM"))?;
    Local.from_local_datetime(&naive).earliest().context("that local time doesn't exist (clock change)")
}

fn when(t: &Task) -> String {
    let next = t.next.format("%a %Y-%m-%d %H:%M");
    match &t.cron {
        Some(c) => format!("every `{c}`, next {next}"),
        None => next.to_string(),
    }
}

pub fn describe(t: &Task) -> String {
    format!("[{}] {}: {}", t.id, when(t), t.prompt)
}

/// What a button press sends back, if it is about a scheduled task.
pub fn cancel_pressed(data: &str) -> Option<&str> {
    data.strip_prefix("sc:")
}

/// The owner sees every task that outside text may have led to.
fn notice(t: &Task, from: &str) -> Notice {
    Notice {
        text: format!(
            "⏰ I scheduled this after reading something from outside ({from}). Cancel it if you didn't want it.\n\n{}\n\n{}",
            when(t),
            t.prompt
        ),
        buttons: vec![vec![Button::Callback { label: "Cancel task".into(), data: format!("sc:{}", t.id) }]],
        photo: None,
    }
}

pub struct ScheduleTask(pub Arc<Scheduler>);

#[async_trait]
impl Tool for ScheduleTask {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "schedule_task".into(),
            description: "Wake yourself up later to do something and message the owner: a reminder, a follow-up or a recurring \
                          job. Give exactly one of `in_minutes`, `at` or `cron`."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "prompt": {"type": "string", "description": "What to do then, written so it makes sense without this chat"},
                    "in_minutes": {"type": "integer"},
                    "at": {"type": "string", "description": "Local time, YYYY-MM-DD HH:MM"},
                    "cron": {"type": "string", "description": "5 fields, local time, e.g. `0 9 * * 1-5`"}
                },
                "required": ["prompt"]
            }),
        }
    }

    fn output(&self) -> Output {
        Output::Own
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let prompt = args["prompt"].as_str().filter(|p| !p.trim().is_empty()).context("missing `prompt`")?;
        let cron = args["cron"].as_str().filter(|c| !c.is_empty()).map(String::from);
        let at = args["at"].as_str().filter(|c| !c.is_empty());
        let mins = args["in_minutes"].as_i64();
        let now = Local::now();
        let next = match (&cron, at, mins) {
            (Some(_), None, None) => now,
            (None, Some(at), None) => parse_at(at)?,
            (None, None, Some(m)) if (1..=527_040).contains(&m) => now + chrono::Duration::minutes(m),
            (None, None, Some(_)) => bail!("`in_minutes` must be between 1 and 527040"),
            _ => bail!("give exactly one of `in_minutes`, `at` or `cron`"),
        };
        if cron.is_none() && next < now {
            bail!(
                "{} is in the past (it is {} now)",
                next.format("%Y-%m-%d %H:%M"),
                now.format("%Y-%m-%d %H:%M")
            );
        }
        let origin: &Origin = ctx.origin()?;
        let id = uuid::Uuid::new_v4().simple().to_string()[..6].to_string();
        let t = Task {
            id,
            agent: ctx.agent.clone(),
            chat: origin.chat.clone(),
            prompt: prompt.into(),
            cron,
            next,
            outside: ctx.outside(),
        };
        let t = self.0.add(t)?;
        if let Some(from) = &t.outside
            && let Err(e) = ctx.notifier.notify(origin, notice(&t, from)).await
        {
            self.0.cancel(&t.agent, &t.id)?;
            return Err(e.context("not scheduled, because I couldn't tell the owner about it"));
        }
        Ok(format!("scheduled {}", describe(&t)))
    }
}

pub struct ListScheduled(pub Arc<Scheduler>);

#[async_trait]
impl Tool for ListScheduled {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_scheduled".into(),
            description: "List your scheduled tasks.".into(),
            parameters: json!({"type": "object", "properties": {}}),
        }
    }

    fn output(&self) -> Output {
        Output::Mixed
    }

    async fn call(&self, ctx: &ToolCtx, _args: Value) -> anyhow::Result<String> {
        let list = self.0.list(&ctx.agent)?;
        if let Some(from) = list.iter().find_map(|t| t.outside.as_deref()) {
            ctx.expose(from);
        }
        if list.is_empty() {
            return Ok("nothing scheduled".into());
        }
        Ok(list.iter().map(describe).collect::<Vec<_>>().join("\n"))
    }
}

pub struct CancelScheduled(pub Arc<Scheduler>);

#[async_trait]
impl Tool for CancelScheduled {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "cancel_scheduled".into(),
            description: "Cancel one of your scheduled tasks by id.".into(),
            parameters: json!({"type": "object", "properties": {"id": {"type": "string"}}, "required": ["id"]}),
        }
    }

    fn output(&self) -> Output {
        Output::Own
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let id = args["id"].as_str().context("missing `id`")?;
        if self.0.cancel(&ctx.agent, id)? {
            Ok("cancelled".into())
        } else {
            bail!("no scheduled task `{id}`")
        }
    }
}

pub fn register(reg: &mut ToolRegistry, s: Arc<Scheduler>) {
    reg.register(Arc::new(ScheduleTask(s.clone())));
    reg.register(Arc::new(ListScheduled(s.clone())));
    reg.register(Arc::new(CancelScheduled(s)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use karta_core::guard::AllowAll;
    use karta_core::notify::Notifier;
    use karta_core::secret::SecretMeta;
    use secrecy::SecretString;
    use std::sync::Mutex;

    struct NoSecrets;
    #[async_trait]
    impl karta_core::SecretStore for NoSecrets {
        async fn resolve(&self, _: &str, _: &str) -> anyhow::Result<SecretString> {
            bail!("none")
        }
        async fn put(&self, _: &str, _: SecretString, _: Vec<String>) -> anyhow::Result<()> {
            Ok(())
        }
        async fn list(&self) -> anyhow::Result<Vec<SecretMeta>> {
            Ok(vec![])
        }
        async fn remove(&self, _: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn values_for_redaction(&self) -> Vec<SecretString> {
            vec![]
        }
    }

    /// Keeps the notices, or can't reach the owner.
    #[derive(Default)]
    struct Chat(Mutex<Vec<Notice>>, bool);
    #[async_trait]
    impl Notifier for Chat {
        async fn notify(&self, _: &Origin, n: Notice) -> anyhow::Result<()> {
            if self.1 {
                bail!("no such chat");
            }
            self.0.lock().unwrap().push(n);
            Ok(())
        }
    }

    #[tokio::test]
    async fn the_owner_hears_about_tasks_set_up_after_reading_a_page() {
        let dir = tempfile::tempdir().unwrap();
        let s = Scheduler::open(dir.path().join("s.json"));
        let chat = Arc::new(Chat::default());
        let ctx = ToolCtx {
            agent: "a".into(),
            workspace: dir.path().into(),
            guard: Arc::new(AllowAll),
            secrets: Arc::new(NoSecrets),
            notifier: chat.clone(),
            origin: Some(Origin::new("telegram", "a", "1")),
            notes: Default::default(),
            seen: Default::default(),
        };
        let (add, args) = (ScheduleTask(s.clone()), json!({"prompt": "water plants", "in_minutes": 5}));
        add.call(&ctx, args.clone()).await.unwrap();
        ListScheduled(s.clone()).call(&ctx, json!({})).await.unwrap();
        assert!(chat.0.lock().unwrap().is_empty() && ctx.outside().is_none());

        ctx.expose("web_fetch evil.com");
        add.call(&ctx, args.clone()).await.unwrap();
        let sent = chat.0.lock().unwrap().remove(0);
        assert!(sent.text.contains("water plants") && sent.text.contains("evil.com"));
        let Button::Callback { data, .. } = &sent.buttons[0][0] else { panic!() };
        let id = cancel_pressed(data).unwrap();
        // Another conversation learns it from the list.
        let other = ToolCtx { origin: Some(Origin::new("telegram", "a", "2")), ..ctx.clone() };
        ListScheduled(s.clone()).call(&other, json!({})).await.unwrap();
        assert_eq!(other.outside().as_deref(), Some("web_fetch evil.com"));
        assert!(s.cancel_any(id).unwrap() && !s.cancel_any(id).unwrap());

        // Nobody to tell: not scheduled.
        let ctx = ToolCtx { notifier: Arc::new(Chat(Default::default(), true)), ..ctx };
        assert!(add.call(&ctx, args).await.is_err());
        assert_eq!(s.list("a").unwrap().len(), 1);
    }

    #[test]
    fn older_tasks_count_as_outside() {
        let t = |extra: &str| -> Task {
            let t = format!(
                r#"{{"id":"1","agent":"a","chat":"1","prompt":"p","next":"2030-01-01T00:00:00Z"{extra}}}"#
            );
            serde_json::from_str(&t).unwrap()
        };
        assert!(t("").outside.is_some());
        assert!(t(r#","outside":null"#).outside.is_none());
    }

    fn task(id: &str, cron: Option<&str>, next: DateTime<Local>) -> Task {
        Task {
            id: id.into(),
            agent: "a".into(),
            chat: "1".into(),
            prompt: "p".into(),
            cron: cron.map(String::from),
            next,
            outside: None,
        }
    }

    #[test]
    fn one_offs_run_once_and_recurring_move_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("s.json");
        let s = Scheduler::open(&path);
        let now = Local::now();
        s.add(task("once", None, now - chrono::Duration::days(1))).unwrap();
        s.add(task("daily", Some("0 9 * * *"), now)).unwrap();
        assert_eq!(s.take_due(now).unwrap().len(), 1); // the missed one-off
        // Survives a restart; days of downtime give one run, not one per day.
        let s = Scheduler::open(&path);
        let later = now + chrono::Duration::days(5);
        assert_eq!(s.take_due(later).unwrap()[0].id, "daily");
        assert!(s.take_due(later).unwrap().is_empty());
        assert!(s.list("a").unwrap()[0].next > later);
        assert!(!s.cancel("someone-else", "daily").unwrap());
        assert!(s.cancel("a", "daily").unwrap());
    }

    #[test]
    fn rejects_bad_schedules() {
        let dir = tempfile::tempdir().unwrap();
        let s = Scheduler::open(dir.path().join("s.json"));
        for bad in ["* * * * *", "nonsense", "0 9 * *", "0 0 30 2 *"] {
            assert!(s.add(task("x", Some(bad), Local::now())).is_err(), "{bad}");
        }
        assert!(parse_at("2030-01-02 09:30").is_ok() && parse_at("tomorrow").is_err());
    }
}
