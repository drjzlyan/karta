//! The providers Karta knows, and what each needs.

use std::path::Path;

use karta_core::config::{BUILT_IN_EMBEDDING, KartaConfig, load_agents};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Synthetic, or any server that speaks OpenAI's chat completions.
    Compatible,
    /// OpenAI itself, through its Responses API.
    OpenAi,
    Claude,
}

/// A provider the owner can choose.
pub struct Choice {
    /// `provider.kind` in `config.toml`
    pub kind: &'static str,
    pub title: &'static str,
    pub base_url: &'static str,
    /// Name of its key in the vault.
    pub key: &'static str,
    pub key_page: &'static str,
    /// role → model
    pub models: [(&'static str, &'static str); 5],
}

/// Stands for "no embeddings": memory then finds things by words.
pub const NO_EMBEDDING: &str = "none";

pub const CHOICES: [Choice; 3] = [
    Choice {
        kind: "synthetic",
        title: "Synthetic",
        base_url: "https://api.synthetic.new/openai/v1",
        key: "synthetic",
        key_page: "https://synthetic.new (dashboard → API keys)",
        models: [
            ("main", "syn:large:text"),
            ("small", "syn:small:text"),
            ("vision", "syn:large:vision"),
            ("background", "infinite:small:vision"),
            ("embedding", "hf:nomic-ai/nomic-embed-text-v1.5"),
        ],
    },
    Choice {
        kind: "openai",
        title: "OpenAI",
        base_url: "https://api.openai.com/v1",
        key: "openai",
        key_page: "https://platform.openai.com/api-keys",
        models: [
            ("main", "gpt-6.2-sol"),
            ("small", "gpt-6-luna"),
            ("vision", "gpt-6.1-terra"),
            ("background", "gpt-6-luna"),
            ("embedding", "text-embedding-3-small"),
        ],
    },
    Choice {
        kind: "anthropic",
        title: "Claude",
        base_url: "https://api.anthropic.com/v1",
        key: "anthropic",
        key_page: "https://platform.claude.com/settings/keys",
        models: [
            ("main", "claude-opus-5-6"),
            ("small", "claude-haiku-5-5"),
            ("vision", "claude-sonnet-5-6"),
            ("background", "claude-haiku-5-5"),
            ("embedding", BUILT_IN_EMBEDDING),
        ],
    },
];

pub fn choice(kind: &str) -> Option<&'static Choice> {
    CHOICES.iter().find(|c| c.kind == kind)
}

impl Kind {
    pub fn parse(kind: &str) -> Option<Self> {
        match kind {
            "synthetic" | "openai-compatible" => Some(Kind::Compatible),
            "openai" => Some(Kind::OpenAi),
            "anthropic" => Some(Kind::Claude),
            _ => None,
        }
    }
}

/// Use another provider, with its usual models. Model ids mean nothing to
/// another provider, so agents that had one of their own go back to `main`;
/// their names are returned.
pub fn switch_to(cfg: &mut KartaConfig, to: &Choice, agents: &Path) -> anyhow::Result<Vec<String>> {
    cfg.provider.kind = to.kind.into();
    cfg.provider.base_url = to.base_url.into();
    cfg.provider.api_key = karta_core::secret::handle(to.key);
    let mut changed = Vec::new();
    for mut a in load_agents(agents)? {
        if !cfg.models.roles.contains_key(&a.file.model) {
            a.file.model = "main".into();
            a.save()?;
            changed.push(a.file.name);
        }
    }
    cfg.models.backup.clear();
    for (role, model) in to.models {
        cfg.models.roles.insert(role.into(), model.into());
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_providers_own_embeddings_come_first() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = KartaConfig::default();
        let own = [
            ("openai", "text-embedding-3-small"),
            ("anthropic", BUILT_IN_EMBEDDING),
            ("synthetic", "hf:nomic-ai/nomic-embed-text-v1.5"),
        ];
        for (kind, model) in own {
            cfg.models.backup.insert("main".into(), vec!["of-another-provider".into()]);
            switch_to(&mut cfg, choice(kind).unwrap(), d.path()).unwrap();
            assert_eq!(cfg.models.resolve("embedding"), model);
            assert!(cfg.models.backup.is_empty());
            let b = crate::Backend::from_config(&cfg, "k".into()).unwrap();
            assert_eq!(b.embeds(), model != BUILT_IN_EMBEDDING);
        }
    }
}
