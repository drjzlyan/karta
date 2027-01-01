//! `karta onboard` without step names: first what is needed to chat, then the
//! rest. What is done already is only mentioned.

use std::time::Duration;

use anyhow::Context;
use karta_channels::telegram::make_bot;
use karta_core::SecretStore;
use karta_core::config::load_agents;
use karta_core::secret::parse_handle;
use secrecy::ExposeSecret;

use crate::first_days::FirstDays;
use crate::status::{self, NotWanted, State, state};
use crate::steps::service_active;
use crate::steps::telegram::capitalize;
use crate::{Onboard, Step, do_step, rerun_with_sudo, ui};

/// Until the first chat. Each step needs the ones before it.
pub const PART_ONE: [Step; 7] =
    [Step::System, Step::Workspace, Step::Provider, Step::Models, Step::Team, Step::Telegram, Step::Service];

/// What can wait, in the order for doing all of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Item {
    /// First, because the design of a team reads it.
    Profile,
    Browser,
    Phone,
    Team,
    Bots,
    Group,
    /// Last: afterwards everything that needs the vault needs sudo.
    Seal,
}

impl Item {
    pub const ALL: [Item; 7] =
        [Item::Profile, Item::Browser, Item::Phone, Item::Team, Item::Bots, Item::Group, Item::Seal];

    /// As in `setup.json`.
    pub fn name(self) -> &'static str {
        match self {
            Item::Profile => "profile",
            Item::Browser => "browser",
            Item::Phone => "phone",
            Item::Team => "more-agents",
            Item::Bots => "bots",
            Item::Group => "group",
            Item::Seal => "seal",
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Item::Profile => "About you",
            Item::Browser => "Chrome",
            Item::Phone => "Tailscale and your phone",
            Item::Team => "More agents",
            Item::Bots => "A bot for each agent",
            Item::Group => "A Telegram group",
            Item::Seal => "Seal the vault key",
        }
    }

    pub fn why(self) -> &'static str {
        match self {
            Item::Profile => "so you don't have to explain yourself",
            Item::Browser => "screenshots and browser tools",
            Item::Phone => "key page, previews and the console",
            Item::Team => "each with its own job",
            Item::Bots => "until then they work through the lead",
            Item::Group => "all your agents in one chat",
            Item::Seal => "until then it is a plain file on this machine",
        }
    }

    pub fn steps(self) -> &'static [Step] {
        match self {
            Item::Profile => &[Step::Profile],
            Item::Browser => &[Step::Browser],
            Item::Phone => &[Step::Tailscale, Step::Link, Step::Verify],
            Item::Team => &[Step::Team],
            Item::Bots => &[Step::Telegram],
            Item::Group => &[Step::Group],
            Item::Seal => &[Step::Seal],
        }
    }

    pub async fn is_open(self, ob: &Onboard) -> bool {
        match self {
            Item::Team => load_agents(&ob.cfg.agents_dir()).is_ok_and(|a| a.len() == 1),
            Item::Bots => status::without_bot(ob).await > 0,
            // Without the service, nothing but root could open the vault.
            Item::Seal => service_active(ob).await && state(ob, Step::Seal).await.is_open(),
            _ => {
                for s in self.steps() {
                    if state(ob, *s).await.is_open() {
                        return true;
                    }
                }
                false
            }
        }
    }
}

pub(crate) async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    ob.guided = true;
    let start = chrono::Utc::now();
    if part_one(ob).await? || FirstDays::waiting(&ob.paths) {
        ending(ob, start).await;
    }
    rest(ob).await
}

/// True if there was something to do.
async fn part_one(ob: &mut Onboard) -> anyhow::Result<bool> {
    let mut news = false;
    for (i, step) in PART_ONE.into_iter().enumerate() {
        match state(ob, step).await {
            State::Done(what) => {
                ui::ok(&what);
                continue;
            }
            State::Skip => continue,
            State::Open if step == Step::Service && NotWanted::load(&ob.paths).has(step.name()) => continue,
            State::Open => {}
        }
        if step.needs_vault() && karta_vault::needs_sudo(&ob.paths.home) {
            rerun_with_sudo(&[step], ob.dry_run, true)?;
        }
        news = true;
        ui::heading(i + 1, PART_ONE.len(), step.title());
        if let Err(e) = do_step(ob, step).await {
            // The provider counts as done, so it wouldn't come again by itself.
            let key = match step {
                Step::Models => "If your key doesn't work anymore: `karta onboard provider`. ",
                _ => "",
            };
            anyhow::bail!("{e:#}\n{key}Run `karta onboard` again; it goes on here");
        }
    }
    Ok(news)
}

/// The way to the first chat. The service may have been up long enough to have
/// written already, but not before `start`.
async fn ending(ob: &Onboard, start: chrono::DateTime<chrono::Utc>) {
    let Some(lead) = status::lead(ob) else { return };
    let name = capitalize(&lead.file.name);
    let link = username(ob, &lead).await.map(|u| format!(": https://t.me/{u}")).unwrap_or_default();
    let waiting = FirstDays::waiting(&ob.paths);
    println!();
    if !service_active(ob).await {
        println!("🎉 {name} is ready{link}");
        println!("   Start Karta with `karta run` in another terminal, and leave it open.");
        if waiting {
            println!("   {name} writes to you then.");
        }
        return;
    }
    let mut tries = 40;
    while tries > 0 && FirstDays::waiting(&ob.paths) {
        tokio::time::sleep(Duration::from_millis(500)).await;
        tries -= 1;
    }
    let welcomed = FirstDays::load(&ob.paths).and_then(|f| f.welcomed);
    if welcomed.is_some_and(|w| w >= start) {
        println!("🎉 {name} has written to you{link}");
    } else if FirstDays::waiting(&ob.paths) {
        ui::warn(&format!("{name} hasn't written to you yet{link}"));
        println!("   If nothing comes in the next minutes, see `journalctl -u karta -e`.");
    } else {
        println!("{name} is running{link}");
    }
}

async fn username(ob: &Onboard, lead: &karta_core::config::AgentDef) -> Option<String> {
    let name = lead.file.telegram_bot.as_deref().and_then(parse_handle)?;
    let token = ob.vault().ok()?.resolve(name, "telegram").await.ok()?;
    let bot = make_bot(token.expose_secret(), &ob.cfg.telegram);
    let me = teloxide::prelude::Requester::get_me(&bot);
    Some(
        tokio::time::timeout(Duration::from_secs(15), async { me.await }).await.ok()?.ok()?.username().into(),
    )
}

/// The items as they are now.
#[derive(Debug, Default)]
pub struct Rows {
    pub open: Vec<Item>,
    /// Open too, but the owner said no.
    pub not_wanted: Vec<Item>,
}

pub async fn rows(ob: &Onboard) -> Rows {
    let no = NotWanted::load(&ob.paths);
    let mut rows = Rows::default();
    for i in Item::ALL {
        if i.is_open(ob).await {
            if no.has(i.name()) { rows.not_wanted.push(i) } else { rows.open.push(i) }
        }
    }
    rows
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Choice {
    Later,
    AllOpen,
    One(Item),
    Change,
}

/// Leaving comes first, so that Enter alone starts nothing.
fn choices(rows: &Rows) -> Vec<(String, Choice)> {
    let line = |title: &str, why: &str| format!("{title:<26} {why}");
    let mut all = vec![("Later".to_string(), Choice::Later)];
    if rows.open.len() > 1 {
        all.push((format!("All open ones ({})", rows.open.len()), Choice::AllOpen));
    }
    all.extend(rows.open.iter().map(|i| (line(i.title(), i.why()), Choice::One(*i))));
    for i in &rows.not_wanted {
        all.push((line(&format!("{} (not wanted)", i.title()), i.why()), Choice::One(*i)));
    }
    all.push(("Change something that is done…".into(), Choice::Change));
    all
}

async fn rest(ob: &mut Onboard) -> anyhow::Result<()> {
    for i in Item::ALL {
        for s in i.steps() {
            // Agents and bots are named above, with part one.
            if let State::Done(what) = state(ob, *s).await
                && !matches!(i, Item::Team | Item::Bots)
            {
                ui::ok(&what);
            }
        }
    }
    loop {
        ob.reload();
        // A change may have taken away what the agents need, like the models
        // of another provider. Then the rest has to wait.
        if needs_part_one(ob).await {
            part_one(ob).await?;
        }
        let rows = rows(ob).await;
        println!();
        if rows.open.is_empty() && karta_vault::needs_sudo(&ob.paths.home) {
            println!("Everything that can be seen without sudo is set up.");
        } else if rows.open.is_empty() {
            println!("Everything is set up.");
        } else {
            println!("Your agents work already. What is still open makes them more useful:");
        }
        let all = choices(&rows);
        let labels: Vec<String> = all.iter().map(|c| c.0.clone()).collect();
        match all[ui::select("What next?", &labels, 0)?].1 {
            Choice::Later => break,
            Choice::AllOpen => all_open(ob).await?,
            Choice::One(item) => set_up(ob, item).await,
            Choice::Change => change(ob).await?,
        }
    }
    println!("\n`karta onboard` goes on here, and `karta doctor` checks the setup.");
    Ok(())
}

/// Not the checks of the machine and the service: Karta works without them.
async fn needs_part_one(ob: &Onboard) -> bool {
    for s in PART_ONE {
        if !matches!(s, Step::System | Step::Service) && state(ob, s).await.is_open() {
            return true;
        }
    }
    false
}

/// A step that Karta led through is over. Is it done, too?
pub(crate) async fn finished(ob: &Onboard, step: Step) -> anyhow::Result<()> {
    // The next one would only wait for a phone that can't come.
    if matches!(step, Step::Tailscale | Step::Link) && !ob.dry_run && state(ob, step).await.is_open() {
        anyhow::bail!("the step “{}” is still open", step.title());
    }
    // Who does it wants it.
    for i in Item::ALL.into_iter().filter(|i| i.steps().contains(&step)) {
        NotWanted::load(&ob.paths).set(&ob.paths, i.name(), false)?;
    }
    Ok(())
}

async fn all_open(ob: &mut Onboard) -> anyhow::Result<()> {
    for item in Item::ALL {
        // Looked up again: a second agent makes a group possible.
        if !rows(ob).await.open.contains(&item) {
            continue;
        }
        println!("\n━━ {} ━━", item.title());
        ui::info(item.why());
        let ways = ["Set it up", "Not now", "I don't want this"].map(String::from);
        match ui::select("Set this up now?", &ways, 0)? {
            0 => set_up(ob, item).await,
            1 => {}
            _ => NotWanted::load(&ob.paths).set(&ob.paths, item.name(), true)?,
        }
    }
    Ok(())
}

/// Any step, with all its questions.
async fn change(ob: &mut Onboard) -> anyhow::Result<()> {
    let mut labels = vec!["Back".to_string()];
    labels.extend(Step::ALL.iter().map(|s| s.title().to_string()));
    let Some(i) = ui::select("What do you want to change?", &labels, 0)?.checked_sub(1) else {
        return Ok(());
    };
    let step = Step::ALL[i];
    ob.guided = false;
    let result = async {
        with_keys(ob, &[step]).await?;
        crate::walk(ob, vec![step]).await
    };
    let result = result.await;
    ob.guided = true;
    if let Err(e) = result {
        ui::warn(&format!("{e:#}"));
    }
    Ok(())
}

/// Asked before each step, not once: the key may have been sealed a moment ago.
async fn with_keys(ob: &Onboard, steps: &[Step]) -> anyhow::Result<()> {
    if steps.iter().any(|s| s.needs_vault()) && karta_vault::needs_sudo(&ob.paths.home) {
        // The run with sudo doesn't know what Karta has read before.
        ob.restart_if_needed().await?;
        rerun_with_sudo(steps, ob.dry_run, ob.guided)?;
    }
    Ok(())
}

/// A failure is only told: the list comes next.
async fn set_up(ob: &mut Onboard, item: Item) {
    if let Err(e) = try_to_set_up(ob, item).await {
        ui::warn(&format!("{} isn't finished: {e:#}", item.title()));
        ob.reload();
    }
}

async fn try_to_set_up(ob: &mut Onboard, item: Item) -> anyhow::Result<()> {
    let mut steps = Vec::new();
    for s in item.steps() {
        if item != Item::Phone || *s == Step::Verify || state(ob, *s).await.is_open() {
            steps.push(*s);
        }
    }
    with_keys(ob, &steps).await?;
    for s in steps {
        if item == Item::Phone {
            println!("\n━━ {} ━━", s.title());
        }
        let r = do_step(ob, s).await;
        // This one isn't in the list, as it leaves no trace.
        if s == Step::Verify {
            r.context("`karta onboard verify` repeats the test")?;
        } else {
            r?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enter_leaves_and_what_is_not_wanted_comes_last() {
        let rows = Rows { open: vec![Item::Phone, Item::Seal], not_wanted: vec![Item::Browser] };
        let all: Vec<Choice> = choices(&rows).into_iter().map(|c| c.1).collect();
        let one = Choice::One;
        let want = [
            Choice::Later,
            Choice::AllOpen,
            one(Item::Phone),
            one(Item::Seal),
            one(Item::Browser),
            Choice::Change,
        ];
        assert_eq!(all, want);
        assert!(choices(&rows)[4].0.contains("Chrome (not wanted)"));
        let none: Vec<Choice> = choices(&Rows::default()).into_iter().map(|c| c.1).collect();
        assert_eq!(none, [Choice::Later, Choice::Change]);
    }

    #[test]
    fn only_steps_with_keys_need_sudo() {
        let needs = |i: &Item| i.steps().iter().any(|s| s.needs_vault());
        let with: Vec<Item> = Item::ALL.into_iter().filter(needs).collect();
        assert_eq!(with, [Item::Phone, Item::Team, Item::Bots, Item::Group]);
        assert_eq!(Item::ALL.last(), Some(&Item::Seal));
    }

    #[tokio::test]
    async fn a_group_needs_two_agents() {
        let dir = tempfile::tempdir().unwrap();
        let ob = Onboard::new(karta_core::config::KartaPaths::at(dir.path()), true).unwrap();
        let add = |name: &str| {
            crate::team::write_member(&crate::team::only_member(name, "helps"), dir.path()).unwrap()
        };
        add("milo");
        let open = rows(&ob).await.open;
        assert!(open.contains(&Item::Team) && !open.contains(&Item::Group), "{open:?}");
        add("scout");
        NotWanted::default().set(&ob.paths, "profile", true).unwrap();
        let now = rows(&ob).await;
        assert!(!now.open.contains(&Item::Team) && now.open.contains(&Item::Group), "{now:?}");
        assert_eq!(now.not_wanted, [Item::Profile]);
    }
}
