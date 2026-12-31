//! The owner's list of models for each role: if one doesn't answer, the next
//! one does, and the owner hears about it.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use karta_core::config::ModelsConfig;
use karta_core::llm::{ChatRequest, ChatResponse, Provider, SearchHit, WebSearch};
use tokio::sync::Notify;
use tokio::time::Instant;
use tracing::warn;

use crate::Backend;

/// A model that failed isn't tried again for this long, or every step of a job
/// would wait for it.
const REST: Duration = Duration::from_secs(10 * 60);
/// A model that comes and goes isn't news every time.
const QUIET: Duration = Duration::from_secs(12 * 3600);

/// What the owner heard about a model.
struct Told {
    helper: String,
    at: Instant,
    /// It has answered since.
    back: bool,
}

#[derive(Default)]
struct State {
    resting: HashMap<String, Instant>,
    told: HashMap<String, Told>,
    notes: Vec<String>,
}

pub struct Backups {
    inner: Arc<dyn Provider>,
    /// Role and its models, the preferred one first.
    lists: Vec<(&'static str, Vec<String>)>,
    state: Mutex<State>,
    news: Notify,
}

impl Backups {
    pub fn new(inner: Arc<dyn Provider>, models: &ModelsConfig) -> Arc<Self> {
        // Nightly work goes through its list by itself: an answer it can't use
        // counts as none there.
        let lists = ["main", "small", "vision"].map(|r| (r, models.list(r)));
        Arc::new(Self { inner, lists: lists.into(), state: Mutex::default(), news: Notify::new() })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Something the owner should know.
    pub fn tell(&self, note: String) {
        self.state().notes.push(note);
        self.news.notify_one();
    }

    /// What there is to tell now.
    pub fn notes(&self) -> Vec<String> {
        std::mem::take(&mut self.state().notes)
    }

    /// Wait until there is something to tell.
    pub async fn next_notes(&self) -> Vec<String> {
        loop {
            let notes = self.notes();
            if !notes.is_empty() {
                return notes;
            }
            self.news.notified().await;
        }
    }

    /// The list this request belongs to. Roles may share a model, so pictures
    /// go by the list for pictures.
    fn list(&self, req: &ChatRequest) -> Option<&(&'static str, Vec<String>)> {
        let pictures = req.messages.iter().any(|m| !m.images.is_empty());
        let of = |l: &&(&str, Vec<String>)| l.1.first() == Some(&req.model);
        let own = self.lists.iter().filter(|l| pictures && l.0 == "vision").find(of);
        own.or_else(|| self.lists.iter().find(of)).filter(|_| !req.background)
    }

    fn answered(&self, role: &str, list: &[String], by: &str, why: Option<String>) {
        let mut s = self.state();
        s.resting.remove(by);
        let first = &list[0];
        if by == first {
            if let Some(t) = s.told.get_mut(first) {
                t.back = true;
            }
            return;
        }
        let known = s.told.get(first).is_some_and(|t| t.helper == by && (!t.back || t.at.elapsed() < QUIET));
        // Without a reason it is still resting, and was told about.
        let Some(why) = why.filter(|_| !known) else { return };
        s.told.insert(first.clone(), Told { helper: by.into(), at: Instant::now(), back: false });
        drop(s);
        let why: String = why.chars().take(300).collect();
        self.tell(format!(
            "🔁 `{first}` ({role}) didn't answer, so I'm using `{by}` from your list. I'll try the first one again every \
             now and then. To change the list, run `karta onboard models`.\n\nWhat the provider said: {why}"
        ));
    }
}

type Asked<'a, T> = Pin<Box<dyn Future<Output = anyhow::Result<T>> + Send + 'a>>;

impl Backups {
    /// Ask one model after the other, until one answers.
    async fn first<'a, T>(
        &self,
        role: &str,
        list: &[String],
        ask: impl Fn(String) -> Asked<'a, T> + Send,
    ) -> anyhow::Result<T> {
        let rests = |m: &String| self.state().resting.get(m).is_some_and(|t| t.elapsed() < REST);
        // Those that failed lately come last, not never.
        let (last, first): (Vec<&String>, Vec<&String>) = list.iter().partition(|m| rests(m));
        let mut wrong: Option<anyhow::Error> = None;
        for model in first.into_iter().chain(last) {
            match ask(model.clone()).await {
                Ok(r) => {
                    self.answered(role, list, model, wrong.map(|e| format!("{e:#}")));
                    return Ok(r);
                }
                Err(e) => {
                    let text = format!("{e:#}");
                    warn!(role, model, "a model didn't answer: {text}");
                    // The key is wrong, for all of them.
                    if text.contains("returned 401") {
                        return Err(e);
                    }
                    // Something about this request, not about the model.
                    if !["400", "413", "422"].iter().any(|s| text.contains(&format!("returned {s}"))) {
                        self.state().resting.insert(model.clone(), Instant::now());
                    }
                    // Whoever asked can do something about that one.
                    wrong = match wrong {
                        Some(first) if karta_core::too_long(&first) || !karta_core::too_long(&e) => {
                            Some(first)
                        }
                        _ => Some(e),
                    };
                }
            }
        }
        Err(wrong.expect("a list has a model"))
    }

    /// Search the web. Where a model does that, it is the `small` one.
    pub fn web_search(self: &Arc<Self>, backend: Arc<Backend>) -> Arc<dyn WebSearch> {
        Arc::new(Web { backups: self.clone(), backend })
    }
}

#[async_trait]
impl Provider for Backups {
    fn name(&self) -> &str {
        self.inner.name()
    }

    async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
        let Some((role, list)) = self.list(&req).filter(|l| l.1.len() > 1) else {
            return self.inner.chat(req).await;
        };
        let ask = |model| self.inner.chat(ChatRequest { model, ..req.clone() });
        self.first(role, list, ask).await
    }
}

struct Web {
    backups: Arc<Backups>,
    backend: Arc<Backend>,
}

#[async_trait]
impl WebSearch for Web {
    async fn search(&self, query: &str) -> anyhow::Result<Vec<SearchHit>> {
        let small = self.backups.lists.iter().find(|l| l.0 == "small").map(|l| &l.1);
        let Some(list) = small.filter(|l| l.len() > 1 && self.backend.searches_by_model()) else {
            return self.backend.search(query).await;
        };
        let ask = |model: String| -> Asked<'_, Vec<SearchHit>> {
            Box::pin(async move { self.backend.search_with(&model, query).await })
        };
        self.backups.first("small", list, ask).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use karta_core::llm::{Message, Usage};

    /// Fails with what is said about a model.
    #[derive(Default)]
    struct Fake(Mutex<HashMap<&'static str, &'static str>>, Mutex<Vec<String>>);

    impl Fake {
        fn asked(&self) -> Vec<String> {
            std::mem::take(&mut self.1.lock().unwrap())
        }
        fn breaks(&self, model: &'static str, why: &'static str) {
            self.0.lock().unwrap().insert(model, why);
        }
        fn works(&self, model: &str) {
            self.0.lock().unwrap().remove(model);
        }
    }

    #[async_trait]
    impl Provider for Fake {
        fn name(&self) -> &str {
            "fake"
        }
        async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
            self.1.lock().unwrap().push(req.model.clone());
            match self.0.lock().unwrap().get(req.model.as_str()) {
                Some(why) => anyhow::bail!("{why}"),
                None => Ok(ChatResponse { message: Message::assistant(req.model), usage: Usage::default() }),
            }
        }
    }

    fn setup() -> (Arc<Fake>, Arc<Backups>) {
        let mut models = ModelsConfig::default();
        for (role, model) in [("main", "m"), ("small", "s"), ("vision", "m"), ("background", "b")] {
            models.roles.insert(role.into(), model.into());
        }
        models.backup.insert("main".into(), vec!["m2".into(), "m3".into()]);
        models.backup.insert("vision".into(), vec!["v2".into()]);
        let fake = Arc::new(Fake::default());
        (fake.clone(), Backups::new(fake, &models))
    }

    async fn ask(b: &Backups, model: &str) -> anyhow::Result<String> {
        let req =
            ChatRequest { model: model.into(), messages: vec![Message::user("hi")], ..Default::default() };
        b.chat(req).await.map(|r| r.message.content)
    }

    #[tokio::test(start_paused = true)]
    async fn the_next_model_in_the_list_answers_and_the_owner_hears_of_it_once() {
        let (fake, b) = setup();
        assert_eq!(ask(&b, "m").await.unwrap(), "m");
        assert!(b.notes().is_empty());

        fake.breaks("m", "x returned 402: not on your plan");
        fake.breaks("m2", "x returned 503: busy");
        fake.asked();
        assert_eq!(ask(&b, "m").await.unwrap(), "m3");
        assert_eq!(fake.asked(), ["m", "m2", "m3"], "in the owner's order");
        let notes = b.next_notes().await;
        assert!(
            notes.len() == 1
                && ["`m`", "main", "`m3`", "not on your plan"].iter().all(|w| notes[0].contains(w)),
            "{notes:?}"
        );

        // Not every step waits for a broken model, but it gets another chance.
        assert_eq!(ask(&b, "m").await.unwrap(), "m3");
        assert_eq!(fake.asked(), ["m3"]);
        tokio::time::advance(REST).await;
        ask(&b, "m").await.unwrap();
        assert_eq!(fake.asked(), ["m", "m2", "m3"]);
        assert!(b.notes().is_empty(), "said once");

        // Coming and going isn't news each time, but the next day it is.
        for (wait, news) in [(REST, 0), (QUIET, 1)] {
            fake.works("m");
            tokio::time::advance(wait).await;
            assert_eq!(ask(&b, "m").await.unwrap(), "m");
            fake.breaks("m", "x returned 500: oops");
            ask(&b, "m").await.unwrap();
            assert_eq!(b.notes().len(), news);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_list_fits_the_request() {
        let (fake, b) = setup();
        fake.breaks("m", "x returned 402: no");
        let picture = Message::user("what is it?").with_images(vec!["data:".into()]);
        let req = ChatRequest { model: "m".into(), messages: vec![picture], ..Default::default() };
        assert_eq!(b.chat(req).await.unwrap().message.content, "v2", "a model that can see");

        // No list, an own model, or nightly work: only what was asked for.
        for m in ["s", "b", "own"] {
            fake.breaks(m, "x returned 500: no");
            fake.asked();
            assert!(ask(&b, m).await.is_err());
            assert_eq!(fake.asked(), [m]);
        }
        let req = ChatRequest { model: "m".into(), background: true, ..Default::default() };
        assert!(b.chat(req).await.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn what_is_wrong_for_all_or_only_this_time() {
        let (fake, b) = setup();
        fake.breaks("m", "x returned 401: wrong key");
        assert!(ask(&b, "m").await.is_err());
        assert_eq!(fake.asked(), ["m"], "the key is the same for all");

        fake.breaks("m", "x returned 400: too long");
        assert_eq!(ask(&b, "m").await.unwrap(), "m2");
        fake.works("m");
        assert_eq!(ask(&b, "m").await.unwrap(), "m", "the next request may be fine");

        for m in ["m", "m2", "m3"] {
            fake.breaks(m, "x returned 503: down");
        }
        fake.breaks("m", "x returned 402: the first reason");
        assert!(ask(&b, "m").await.unwrap_err().to_string().contains("the first reason"));
        fake.breaks("m3", "x returned 400: prompt is too long");
        assert!(ask(&b, "m").await.unwrap_err().to_string().contains("prompt is too long"));
        fake.works("m2");
        assert_eq!(ask(&b, "m").await.unwrap(), "m2", "tried again if nothing else is left");
    }
}
