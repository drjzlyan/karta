//! The owner's list of models for memory search.
//!
//! Vectors of different models can't be compared, so a change means making all
//! of them again. That is why the model is chosen at the start and once a
//! night, and not for each search: until then, words have to do.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use karta_core::config::{BUILT_IN_EMBEDDING, ModelsConfig};
use karta_core::llm::{Closeness, Embedder};
use karta_memory::{BuiltIn, Memory};
use karta_providers::{Backend, NO_EMBEDDING};

struct Model {
    /// As the owner knows it.
    id: String,
    /// As it is recorded with the vectors.
    recorded: String,
    embedder: Arc<dyn Embedder>,
}

pub struct SearchModels {
    list: Vec<Model>,
    now: AtomicUsize,
}

impl SearchModels {
    /// `None` if memory is searched by words only.
    pub fn open(models: &ModelsConfig, provider: &Arc<Backend>) -> anyhow::Result<Option<Arc<Self>>> {
        let mut list = Vec::new();
        for id in models.list("embedding") {
            let (recorded, embedder): (_, Arc<dyn Embedder>) = match id.as_str() {
                NO_EMBEDDING => continue,
                BUILT_IN_EMBEDDING => (BuiltIn::NAME.to_string(), Arc::new(BuiltIn::load()?)),
                _ if !provider.can_embed() => continue,
                _ => (id.clone(), provider.embedder(&id)),
            };
            list.push(Model { id, recorded, embedder });
        }
        Ok((!list.is_empty()).then(|| Arc::new(Self { list, now: AtomicUsize::new(0) })))
    }

    fn now(&self) -> &Model {
        &self.list[self.now.load(Ordering::Relaxed)]
    }

    /// Takes no time and needs no network.
    pub fn is_built_in(&self) -> bool {
        self.now().id == BUILT_IN_EMBEDDING
    }

    /// Use the first model that answers. Returns a note for the owner if that is
    /// another one than before and not their first choice.
    pub async fn choose(&self, memory: &Memory) -> anyhow::Result<Option<String>> {
        let before = memory.embeddings_are_of()?;
        let mut wrong: Option<String> = None;
        let mut chosen = None;
        // With one model there is nothing to choose, and nobody waits for it.
        for (i, m) in self.list.iter().enumerate().take_while(|_| self.list.len() > 1) {
            let probe = [String::from("probe")];
            let e = match tokio::time::timeout(Duration::from_secs(10), m.embedder.embed(&probe)).await {
                Ok(Ok(_)) => {
                    chosen = Some(i);
                    break;
                }
                Ok(Err(e)) => format!("{e:#}"),
                Err(_) => "no answer within 10 seconds".into(),
            };
            tracing::warn!(model = m.id, "a model for memory search didn't answer: {e}");
            wrong = wrong.or(Some(e));
        }
        // If none answers, the vectors there are stay useful for later.
        let i = chosen.or_else(|| self.list.iter().position(|m| m.recorded == before)).unwrap_or(0);
        // In this order: what the old one still makes is dropped.
        self.now.store(i, Ordering::Relaxed);
        memory.uses_embeddings_of(&self.now().recorded)?;
        let Some(why) = wrong.filter(|_| chosen.is_some() && self.now().recorded != before) else {
            return Ok(None);
        };
        let why: String = why.chars().take(300).collect();
        Ok(Some(format!(
            "🔎 `{}` (memory search) didn't answer, so I search my memory with `{}` from your list. Each night I try the first \
             one again. To change the list, run `karta onboard models`.\n\nWhat the provider said: {why}",
            self.list[0].id,
            self.now().id
        )))
    }
}

#[async_trait]
impl Embedder for SearchModels {
    async fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        self.now().embedder.embed(texts).await
    }

    fn model(&self) -> Option<String> {
        Some(self.now().recorded.clone())
    }

    fn closeness(&self) -> Closeness {
        self.now().embedder.closeness()
    }
}
