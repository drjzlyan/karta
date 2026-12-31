//! The first days with a new Karta: it says hello by itself once it runs. Only
//! installs made with the wizard have the file; older ones hear nothing.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use karta_core::config::KartaPaths;

use crate::steps::telegram::capitalize;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct FirstDays {
    /// When the welcome arrived.
    #[serde(default)]
    pub welcomed: Option<DateTime<Utc>>,
}

impl FirstDays {
    fn file(paths: &KartaPaths) -> PathBuf {
        paths.state_dir().join("first-days.json")
    }

    pub fn load(paths: &KartaPaths) -> Option<Self> {
        serde_json::from_str(&std::fs::read_to_string(Self::file(paths)).ok()?).ok()
    }

    pub fn save(&self, paths: &KartaPaths) -> anyhow::Result<()> {
        crate::status::write(&Self::file(paths), self)
    }

    /// Set up, but not greeted yet.
    pub fn waiting(paths: &KartaPaths) -> bool {
        Self::load(paths).is_some_and(|f| f.welcomed.is_none())
    }
}

/// Not written by a model, so it always comes, and is always right.
pub fn welcome(agent: &str) -> String {
    format!(
        "👋 Hi, I'm {}, and I'm running now. Three things to try:\n\n\
         • Remind me at 6 pm to water the plants\n\
         • Remember that I'm vegetarian\n\
         • Write me a packing list for a weekend by the sea\n\n\
         Just send one of them, or anything else you need done.",
        capitalize(agent)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::steps::TOOL_NAMES;

    #[test]
    fn the_welcome_only_promises_what_works() {
        let text = welcome("milo");
        assert!(text.contains("I'm Milo") && !text.contains("http"), "{text}");
        assert!(["schedule_task", "remember"].iter().all(|t| TOOL_NAMES.contains(t)));
        assert_eq!(crate::team::only_member("milo", "helps").tools, ["*"]);
    }

    #[test]
    fn only_a_new_install_waits_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let paths = KartaPaths::at(dir.path());
        assert!(!FirstDays::waiting(&paths));
        FirstDays::default().save(&paths).unwrap();
        assert!(FirstDays::waiting(&paths));
        FirstDays { welcomed: Some(Utc::now()) }.save(&paths).unwrap();
        assert!(!FirstDays::waiting(&paths));
    }
}
