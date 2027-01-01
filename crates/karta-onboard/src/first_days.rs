//! The first days with a new Karta: it says hello by itself once it runs, and
//! reminds the owner of open setup steps three times. Only installs made with
//! the wizard have the file; older ones hear nothing.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use karta_core::config::KartaPaths;
use karta_core::notify::{Button, Notice};

use crate::Onboard;
use crate::guide::Item;
use crate::status::{self, NotWanted};
use crate::steps::system;
use crate::steps::telegram::capitalize;

/// Days after the welcome.
const REMINDERS: [i64; 3] = [1, 7, 30];
/// What the button under a reminder sends back.
const STOP: &str = "setup:stop";

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct FirstDays {
    /// When the welcome arrived.
    #[serde(default)]
    pub welcomed: Option<DateTime<Utc>>,
    /// How many of the reminders are behind us.
    #[serde(default)]
    pub reminded: u8,
    /// When the last one arrived.
    #[serde(default)]
    pub last: Option<DateTime<Utc>>,
    /// The owner wants no more of them.
    #[serde(default)]
    pub stop: bool,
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

    /// How many reminders are behind us once the one that is due now has
    /// arrived. After a month without power that is one message, not three.
    pub fn due(&self, now: DateTime<Utc>) -> Option<u8> {
        let days = (now - self.welcomed?).num_days();
        let passed = REMINDERS.iter().filter(|d| days >= **d).count() as u8;
        // A machine that was off may be late with one, and the next is close.
        let soon = self.last.is_some_and(|l| (now - l).num_hours() < 24);
        (!self.stop && !soon && passed > self.reminded).then_some(passed)
    }

    /// Change what is there. Without the file nothing is written: a new one
    /// would bring the welcome back.
    pub fn change(paths: &KartaPaths, f: impl FnOnce(&mut Self)) -> anyhow::Result<()> {
        // The button may be pressed while a reminder is being noted.
        static ONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut now) = Self::load(paths) else { return Ok(()) };
        f(&mut now);
        now.save(paths)
    }

    /// Set up, but not greeted yet.
    pub fn waiting(paths: &KartaPaths) -> bool {
        Self::load(paths).is_some_and(|f| f.welcomed.is_none())
    }
}

/// True if it was the button under a reminder.
pub fn stop_pressed(paths: &KartaPaths, data: &str) -> anyhow::Result<bool> {
    if data != STOP {
        return Ok(false);
    }
    FirstDays::change(paths, |f| f.stop = true)?;
    Ok(true)
}

/// What matters and is still open; `None` if there is nothing.
pub async fn reminder(ob: &Onboard) -> Option<Notice> {
    let no = NotWanted::load(&ob.paths);
    let mut open = Vec::new();
    let looks = ob.clone();
    // It starts programs, and waits for them.
    let works = tokio::task::spawn_blocking(move || system::sandbox_works(&looks)).await.unwrap_or(true);
    if cfg!(target_os = "linux") && !works {
        open.push(
            "• The sandbox (karta onboard system): until it works, I ask before every shell command"
                .to_string(),
        );
    }
    // One that is only down at the moment is a matter for the checkup.
    let phone = ob.cfg.gateway.tailnet_host().is_none();
    let seal = Item::Seal.is_open(ob).await;
    for (item, open_now) in [(Item::Phone, phone), (Item::Seal, seal)] {
        if open_now && !no.has(item.name()) {
            open.push(format!("• {}: {}", item.title(), item.why()));
        }
    }
    if !open.is_empty() {
        open.push("\nThis needs a terminal on the machine where I run: karta onboard".into());
    }
    if !phone && !status::linked(ob) && !no.has(Item::Phone.name()) {
        open.insert(0, "• Your phone isn't linked yet: send me /setup".into());
    }
    (!open.is_empty()).then(|| Notice {
        text: format!("🔧 Still open in my setup:\n\n{}", open.join("\n")),
        buttons: vec![vec![Button::Callback { label: "Don't remind me".into(), data: STOP.into() }]],
        photo: None,
    })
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
    fn three_reminders_and_no_more() {
        let start = Utc::now();
        let due = |reminded: u8, hours: i64| {
            let f = FirstDays { welcomed: Some(start), reminded, ..Default::default() };
            f.due(start + chrono::Duration::hours(hours))
        };
        let day = 24;
        assert_eq!([due(0, 23), due(0, day), due(1, 6 * day)], [None, Some(1), None]);
        assert_eq!([due(1, 7 * day), due(2, 30 * day), due(3, 365 * day)], [Some(2), Some(3), None]);
        assert_eq!(due(0, 31 * day), Some(3), "one for all that were missed");
        // The clock was wrong when it was welcomed.
        assert_eq!(due(0, -day), None);
        let later = start + chrono::Duration::days(90);
        assert_eq!(FirstDays::default().due(later), None, "not welcomed yet");
        let f = FirstDays { welcomed: Some(start), stop: true, ..Default::default() };
        assert_eq!(f.due(later), None);
        // Off for almost a week: the first is late, and the second waits.
        let at = |h: i64| start + chrono::Duration::hours(h);
        let f = FirstDays { welcomed: Some(start), reminded: 1, last: Some(at(167)), stop: false };
        assert_eq!([f.due(at(169)), f.due(at(192))], [None, Some(2)]);
    }

    #[tokio::test]
    async fn only_what_matters_is_a_reminder() {
        let dir = tempfile::tempdir().unwrap();
        let mut ob = Onboard::new(KartaPaths::at(dir.path()), true).unwrap();
        // About you and Chrome are open too, but that is no reason.
        let text = reminder(&ob).await.unwrap().text;
        assert!(text.contains("Tailscale and your phone") && text.contains("karta onboard"), "{text}");
        assert!(!text.contains("About you") && !text.contains("Chrome") && !text.contains("http"), "{text}");
        ob.cfg.gateway.public_host = Some("box.ts.net".into());
        let text = reminder(&ob).await.unwrap().text;
        assert!(text.contains("send me /setup") && !text.contains("Tailscale"), "{text}");
        NotWanted::default().set(&ob.paths, "phone", true).unwrap();
        let text = reminder(&ob).await.map(|n| n.text).unwrap_or_default();
        assert!(!text.contains("phone"), "{text}");
    }

    #[test]
    fn the_button_stops_them() {
        let dir = tempfile::tempdir().unwrap();
        let paths = KartaPaths::at(dir.path());
        let f = FirstDays { welcomed: Some(Utc::now()), reminded: 1, ..Default::default() };
        assert!(stop_pressed(&paths, STOP).unwrap() && FirstDays::load(&paths).is_none());
        f.save(&paths).unwrap();
        assert!(!stop_pressed(&paths, "sc:1").unwrap() && !FirstDays::load(&paths).unwrap().stop);
        assert!(stop_pressed(&paths, STOP).unwrap());
        let now = FirstDays::load(&paths).unwrap();
        assert!(now.stop && now.reminded == 1 && now.welcomed.is_some());
    }

    #[test]
    fn only_a_new_install_waits_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let paths = KartaPaths::at(dir.path());
        assert!(!FirstDays::waiting(&paths));
        FirstDays::default().save(&paths).unwrap();
        assert!(FirstDays::waiting(&paths));
        FirstDays { welcomed: Some(Utc::now()), ..Default::default() }.save(&paths).unwrap();
        assert!(!FirstDays::waiting(&paths));
    }
}
