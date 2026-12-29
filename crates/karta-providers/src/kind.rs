//! The providers Karta knows, and what each needs.

use std::path::Path;

use karta_core::config::{BUILT_IN_EMBEDDING, KartaConfig, MODEL_ROLES, ModelsConfig, load_agents};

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
    },
    Choice {
        kind: "openai",
        title: "OpenAI",
        base_url: "https://api.openai.com/v1",
        key: "openai",
        key_page: "https://platform.openai.com/api-keys",
    },
    Choice {
        kind: "anthropic",
        title: "Claude",
        base_url: "https://api.anthropic.com/v1",
        key: "anthropic",
        key_page: "https://platform.claude.com/settings/keys",
    },
];

/// One entry of a provider's own list of models.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Listed {
    pub id: String,
    /// Whether it can look at pictures, if the provider says so.
    pub sees: Option<bool>,
    /// It turns text into vectors, for memory search.
    pub embeds: bool,
}

/// What the owner can choose from: what the provider lists right now. Only
/// memory search also has Karta's own two.
#[derive(Debug, Default, PartialEq, serde::Serialize)]
pub struct Offer {
    pub chat: Vec<String>,
    /// Those of `chat` that may look at pictures.
    pub vision: Vec<String>,
    pub search: Vec<String>,
    /// The provider lists no model for memory search but may have one, so the
    /// owner can type its id.
    pub type_search: bool,
}

impl Offer {
    pub fn new(live: Vec<Listed>, can_embed: bool) -> Self {
        let (search, chat): (Vec<_>, Vec<_>) = live.into_iter().partition(|m| m.embeds);
        let ids = |l: Vec<Listed>| {
            let mut ids: Vec<String> = l.into_iter().map(|m| m.id).collect();
            ids.sort();
            ids
        };
        let vision = chat.iter().filter(|m| m.sees != Some(false)).cloned().collect();
        let type_search = can_embed && search.is_empty();
        let own = [BUILT_IN_EMBEDDING, NO_EMBEDDING].map(String::from);
        Self {
            chat: ids(chat),
            vision: ids(vision),
            search: ids(search).into_iter().chain(own).collect(),
            type_search,
        }
    }
}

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

/// Use another provider. The owner then has to choose models: see [`forget_models`].
pub fn switch_to(cfg: &mut KartaConfig, to: &Choice, agents: &Path) -> anyhow::Result<Vec<String>> {
    cfg.provider.kind = to.kind.into();
    cfg.provider.base_url = to.base_url.into();
    cfg.provider.api_key = karta_core::secret::handle(to.key);
    forget_models(cfg, agents)
}

/// Model ids mean nothing to another provider, so none stays chosen. Agents that
/// had one of their own go back to `main`; their names are returned.
pub fn forget_models(cfg: &mut KartaConfig, agents: &Path) -> anyhow::Result<Vec<String>> {
    let mut changed = Vec::new();
    for mut a in load_agents(agents)? {
        if !MODEL_ROLES.contains(&a.file.model.as_str()) {
            a.file.model = "main".into();
            a.save()?;
            changed.push(a.file.name);
        }
    }
    cfg.models = ModelsConfig::default();
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_task_offers_what_the_provider_lists() {
        let m = |id: &str, sees, embeds| Listed { id: id.into(), sees, embeds };
        let o = Offer::new(vec![m("z", None, false), m("e", None, true), m("a", Some(false), false)], true);
        assert_eq!((o.chat, o.vision), (vec!["a".to_string(), "z".into()], vec!["z".to_string()]));
        assert_eq!(o.search, ["e", BUILT_IN_EMBEDDING, NO_EMBEDDING]);
        assert!(!o.type_search);
        let nothing = Offer::new(vec![], true);
        assert!(nothing.chat.is_empty() && nothing.type_search, "nothing that the provider doesn't have");
        assert!(!Offer::new(vec![], false).type_search, "Claude has none");
    }

    #[test]
    fn another_provider_needs_new_choices() {
        let d = tempfile::tempdir().unwrap();
        for c in &CHOICES {
            let mut cfg = KartaConfig::default();
            cfg.models.choose("main", &["of-another".into(), "provider".into()]);
            switch_to(&mut cfg, c, d.path()).unwrap();
            assert_eq!(cfg.models.missing(), MODEL_ROLES);
            assert!(cfg.models.backup.is_empty());
            let b = crate::Backend::from_config(&cfg, "k".into()).unwrap();
            assert!(!b.embeds(), "not without a choice");
        }
    }
}
