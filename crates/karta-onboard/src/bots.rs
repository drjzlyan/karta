//! How many Telegram bots the owner can still create today.
//!
//! Telegram makes people wait about a day once they have created around five.
//! It doesn't document this, so it is only ever a hint: nothing here stops
//! anyone from trying. An agent without a bot works through the lead's.

use std::path::Path;

pub const PER_DAY: usize = 5;
const DAY: i64 = 24 * 3600;

fn recent(state: &Path) -> Vec<i64> {
    let text = std::fs::read_to_string(state.join("bots-created.json")).unwrap_or_default();
    let all: Vec<i64> = serde_json::from_str(&text).unwrap_or_default();
    let now = chrono::Utc::now().timestamp();
    all.into_iter().filter(|t| now - t < DAY).collect()
}

/// Remember that a bot was created now.
pub fn record(state: &Path) -> anyhow::Result<()> {
    let mut all = recent(state);
    all.push(chrono::Utc::now().timestamp());
    std::fs::create_dir_all(state)?;
    std::fs::write(state.join("bots-created.json"), serde_json::to_string(&all)?)?;
    Ok(())
}

/// Bots that can probably still be created today.
pub fn left(state: &Path) -> usize {
    PER_DAY.saturating_sub(recent(state).len())
}

/// What to tell the owner about a team that needs `new` more bots.
pub fn note(new: usize, state: &Path) -> Option<String> {
    let left = left(state);
    (new > left).then(|| {
        format!(
            "This team needs {new} new Telegram bots, and Telegram usually lets you create about {PER_DAY} a day \
             ({left} left today). The others can work through the lead's bot until you add theirs."
        )
    })
}

/// The same, for the model that designs the team.
pub fn advice(state: &Path) -> String {
    format!(
        "Every new member needs a new Telegram bot, and Telegram lets the owner create about {} more today. \
         Stay within that unless the owner asks for a certain size.",
        left(state)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_the_last_day_only() {
        let dir = tempfile::tempdir().unwrap();
        let now = chrono::Utc::now().timestamp();
        std::fs::write(dir.path().join("bots-created.json"), format!("[{}, {}]", now - DAY - 5, now - 60))
            .unwrap();
        assert_eq!(left(dir.path()), 4);
        for _ in 0..4 {
            record(dir.path()).unwrap();
        }
        assert_eq!(left(dir.path()), 0);
        assert!(note(1, dir.path()).unwrap().contains("0 left today"));
        assert!(note(0, dir.path()).is_none());
    }
}
