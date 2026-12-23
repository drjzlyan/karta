//! Memory search for providers without embeddings, such as Claude: a small
//! model that ships inside the program. No key, no download, and memories stay on this machine.
//! It knows English; other languages are still found by words.

use anyhow::Context;
use async_trait::async_trait;
use karta_core::llm::{Closeness, Embedder};
use model2vec_rs::model::StaticModel;

pub struct BuiltIn(StaticModel);

impl BuiltIn {
    /// Recorded with the vectors, so another model starts over.
    pub const NAME: &str = "potion-base-8M";

    pub fn load() -> anyhow::Result<Self> {
        StaticModel::from_bytes(
            include_bytes!("../model/tokenizer.json"),
            include_bytes!("../model/model.safetensors"),
            include_bytes!("../model/config.json"),
            None,
        )
        .map(Self)
        .context("the built-in memory search model")
    }
}

#[async_trait]
impl Embedder for BuiltIn {
    async fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        Ok(self.0.encode(texts))
    }

    /// Measured on typical memories.
    fn closeness(&self) -> Closeness {
        Closeness { found: 0.25, related: 0.6, prefixes: ["", ""] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::cosine;

    #[tokio::test]
    async fn finds_meaning_without_shared_words() {
        let m = BuiltIn::load().unwrap();
        let v = m
            .embed(&[
                "which colours for the UI?".into(),
                "Owner wants dark themes in every app".into(),
                "The customer Acme pays late".into(),
                "The backup runs at 2 am".into(),
                "The backup runs at 4 am".into(),
                String::new(),
            ])
            .await
            .unwrap();
        let c = m.closeness();
        assert!(cosine(&v[0], &v[1]) > c.found);
        assert!(cosine(&v[0], &v[2]) < c.found);
        assert!(cosine(&v[3], &v[4]) > c.related, "goes to the judge");
        assert!(v[5].iter().all(|x| x.is_finite()));
    }
}
