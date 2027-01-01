//! `karta onboard` without step names: first what is needed to chat, then the
//! rest. What is done already is only mentioned.

use std::time::Duration;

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

async fn open_items(ob: &Onboard) -> Vec<Item> {
    let no = NotWanted::load(&ob.paths);
    let mut open = Vec::new();
    for i in Item::ALL {
        if !no.has(i.name()) && i.is_open(ob).await {
            open.push(i);
        }
    }
    open
}

async fn rest(ob: &mut Onboard) -> anyhow::Result<()> {
    let open = open_items(ob).await;
    if open.is_empty() {
        println!("\nEverything is set up. `karta doctor` checks it.");
        let steps: Vec<_> = Step::ALL.iter().map(|s| s.name()).collect();
        println!("To change something: `karta onboard <step>`, with one of: {}.", steps.join(", "));
        return Ok(());
    }
    println!("\nStill open. Your agents work without these:");
    for i in &open {
        println!("   {:<26} {}", i.title(), i.why());
    }
    println!();
    if ui::select("Go on now, or later with `karta onboard`?", &["Later".into(), "Now".into()], 0)? == 0 {
        return Ok(());
    }
    for item in Item::ALL {
        // Looked up again: a second agent makes a group possible.
        if !open_items(ob).await.contains(&item) {
            continue;
        }
        println!("\n━━ {} ━━", item.title());
        ui::info(item.why());
        if !ui::confirm("Set this up now?", true)? {
            continue;
        }
        if let Err(e) = set_up(ob, item).await {
            ui::warn(&format!("{}: {e:#}", item.title()));
            ui::info("`karta onboard` offers it again.");
        }
    }
    println!("\nThat's all for now. `karta onboard` shows what is open, `karta doctor` checks the setup.");
    Ok(())
}

async fn set_up(ob: &mut Onboard, item: Item) -> anyhow::Result<()> {
    let mut steps = Vec::new();
    for s in item.steps() {
        if item != Item::Phone || *s == Step::Verify || state(ob, *s).await.is_open() {
            steps.push(*s);
        }
    }
    if steps.iter().any(|s| s.needs_vault()) && karta_vault::needs_sudo(&ob.paths.home) {
        rerun_with_sudo(&steps, ob.dry_run, true)?;
    }
    for s in steps {
        if item == Item::Phone {
            println!("\n  {}", s.title());
        }
        do_step(ob, s).await?;
    }
    Ok(())
}
