//! Step 6: one agent, or a team generated from your description.

use karta_core::SecretStore;
use karta_core::config::{AgentDef, load_agents};
use karta_core::secret::parse_handle;
use karta_scheduler::Scheduler;

use super::TOOL_NAMES;
use crate::team::{self, MemberSpec, TeamSpec};
use crate::{Onboard, change, ui};

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    let ws = ob.cfg.workspace_dir();
    let existing = load_agents(&ob.cfg.agents_dir())?;
    if !existing.is_empty() && ob.guided {
        return change(ob, &existing).await;
    }
    if !existing.is_empty() {
        ui::info(&format!(
            "Current agents: {}",
            existing
                .iter()
                .map(|a| format!("{}{}", a.file.name, if a.file.lead { "★" } else { "" }))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        let i = ui::select("What now?", &["Keep them".into(), "Change the team (describe it)".into()], 0)?;
        return if i == 0 { Ok(()) } else { change(ob, &existing).await };
    }
    let ways = ["One agent".into(), "A team (generated from your description)".into()];
    let i = if ob.guided { 0 } else { ui::select("One agent, or a team?", &ways, 0)? };
    let spec = if i == 0 { single()? } else { design(ob).await? };
    if let Err(errs) = team::validate(
        &spec,
        &["main".into(), "small".into(), "vision".into()],
        &TOOL_NAMES.map(String::from),
    ) {
        anyhow::bail!(errs.join("; "));
    }
    if let Some(n) = crate::bots::note(new_bots(ob, &spec).await?, &ob.paths.state_dir()) {
        ui::info(&n);
    }
    team::write(&spec, &ws)?;
    ui::ok(&format!("wrote {} agent(s) to {}", spec.members.len(), ob.cfg.agents_dir().display()));
    Ok(())
}

/// Change a team that works, without replacing anyone who stays.
async fn change(ob: &Onboard, agents: &[AgentDef]) -> anyhow::Result<()> {
    let (ws, state) = (ob.cfg.workspace_dir(), ob.paths.state_dir());
    let old = change::describe(agents);
    let owner = std::fs::read_to_string(ws.join("memory").join("USER.md")).unwrap_or_default();
    let (p, model) = (ob.provider().await?, ob.cfg.models.resolve("main"));
    loop {
        ui::info("For example: add someone who writes my newsletter. Enter alone leaves the team as it is.");
        let wish = ui::input_allow_empty("What should change?")?;
        if wish.trim().is_empty() {
            return Ok(());
        }
        println!("  Working out the changes…");
        let new = match change::propose(&p, &model, &old, &owner, wish.trim(), &state).await {
            Ok(new) => new,
            Err(e) => {
                ui::warn(&format!("that didn't work: {e:#}"));
                continue;
            }
        };
        let Some(text) = change::diff(&old, &new) else {
            ui::info("I found nothing to change. Try saying it differently.");
            continue;
        };
        println!("\n{text}\n");
        let have = ob.vault()?.list().await?;
        let has_bot = |m: &MemberSpec| {
            let own = agents.iter().find(|a| a.file.name == m.name);
            let own = own.and_then(|a| a.file.telegram_bot.as_deref()).and_then(parse_handle);
            let default = format!("telegram/{}", m.name);
            have.iter().any(|h| h.name == own.unwrap_or(&default))
        };
        // Before the first bot is made, any agent can be the lead: it gets that bot.
        let lead_works = old.members.iter().any(|m| m.lead && has_bot(m));
        let blocked = new.members.iter().find(|m| m.lead && lead_works && !has_bot(m));
        if let Some(m) = blocked {
            ui::warn(&format!(
                "{0} would become the lead, and the lead needs its own bot first. Add {0} as a member, give it a bot with `karta onboard telegram`, and then make it the lead.",
                m.name
            ));
        } else if let Some(n) = crate::bots::note(new.members.iter().filter(|m| !has_bot(m)).count(), &state)
        {
            ui::info(&n);
        }
        let mut ways = vec!["Change it".to_string()];
        ways.retain(|_| blocked.is_none());
        ways.extend(["Say it differently".into(), "Leave the team as it is".into()]);
        match ways[ui::select("Change the team like this?", &ways, 0)?].as_str() {
            "Change it" => {
                change::apply(&ws, &Scheduler::open(state.join("schedule.json")), &old, &new)?;
                ui::ok("the team is changed");
                if new.members.iter().any(|m| !has_bot(m)) {
                    ui::info("`karta onboard telegram` gives the new ones their own bot.");
                }
                let lead = |t: &TeamSpec| t.members.iter().find(|m| m.lead).map(|m| m.name.clone());
                if ob.cfg.telegram.group.is_some() && lead(&old) != lead(&new) {
                    ui::info("Your group needs the new lead as an admin: `karta onboard group`.");
                }
                return Ok(());
            }
            "Say it differently" => {}
            _ => {
                ui::info("OK, the team stays as it is.");
                return Ok(());
            }
        }
    }
}

/// How many members have no bot yet.
async fn new_bots(ob: &Onboard, spec: &TeamSpec) -> anyhow::Result<usize> {
    let have: Vec<String> = ob.vault()?.list().await?.into_iter().map(|m| m.name).collect();
    Ok(spec.members.iter().filter(|m| !have.contains(&format!("telegram/{}", m.name))).count())
}

/// `karta agent new`: one more member next to the existing ones.
pub fn add_member(ob: &Onboard, name: &str) -> anyhow::Result<()> {
    let existing = load_agents(&ob.cfg.agents_dir())?;
    if !team::valid_member_name(name) {
        anyhow::bail!("names must be lowercase letters/digits/-, start with a letter, max 20 chars");
    }
    if existing.iter().any(|a| a.file.name == name) {
        anyhow::bail!("there is already an agent called {name}");
    }
    let role = ui::input("Role (one line)", "assistant")?;
    let m = team::plain_member(name, &role, existing.is_empty());
    team::write_member(&m, &ob.cfg.workspace_dir())?;
    ui::ok(&format!("created {name}; edit its SOUL.md in {}", ob.cfg.agents_dir().join(name).display()));
    if let Some(lead) = existing.iter().find(|a| a.file.lead) {
        ui::info(&format!(
            "to let {} hand it work, add \"{name}\" to delegates_to in {}",
            lead.file.name,
            lead.dir.join("agent.toml").display()
        ));
    }
    ui::info("next: `karta onboard telegram` to give it a bot");
    Ok(())
}

fn single() -> anyhow::Result<TeamSpec> {
    let name = ui::input("Agent name (lowercase)", "main")?.to_lowercase();
    let role = ui::input("Role", "personal assistant")?;
    Ok(TeamSpec { team_name: name.clone(), members: vec![team::only_member(&name, &role)] })
}

/// The owner's wish, with what is known about them and about new bots.
pub fn brief(ob: &Onboard, wish: &str) -> String {
    let mut text = wish.to_string();
    if let Some(owner) = super::profile::read(&ob.cfg.workspace_dir().join("memory").join("USER.md")) {
        text.push_str(&format!("\n\nAbout the owner:\n{owner}"));
    }
    text.push_str(&format!("\n\n{}", crate::bots::advice(&ob.paths.state_dir())));
    text
}

pub async fn design(ob: &Onboard) -> anyhow::Result<TeamSpec> {
    let p = ob.provider().await?;
    let model = ob.cfg.models.resolve("main");
    let roles: Vec<String> = ["main", "small", "vision"].iter().map(|s| s.to_string()).collect();
    let tools: Vec<String> = TOOL_NAMES.iter().map(|s| s.to_string()).collect();
    let description = brief(ob, &ui::input("What will this team do for you?", "")?);
    println!("  Designing your team…");
    let mut spec = team::generate(&p, &model, &description, None, None, &roles, &tools).await?;
    loop {
        println!("\n{}", team::card(&spec));
        let choice = ui::select(
            "Happy with this team?",
            &[
                "Accept".into(),
                "Change it (describe what to change)".into(),
                "Rename a member".into(),
                "Start over".into(),
            ],
            0,
        )?;
        match choice {
            0 => match team::validate(&spec, &roles, &tools) {
                Ok(()) => return Ok(spec),
                Err(errs) => ui::warn(&errs.join("; ")),
            },
            1 => {
                let fb = ui::input("What should change? (e.g. fewer agents, add a designer)", "")?;
                println!("  Updating…");
                spec =
                    team::generate(&p, &model, &description, Some(&spec), Some(&fb), &roles, &tools).await?;
            }
            2 => {
                let names: Vec<String> = spec.members.iter().map(|m| m.name.clone()).collect();
                let i = ui::select("Which one?", &names, 0)?;
                let new = ui::input("New name (lowercase)", &names[i])?.to_lowercase();
                let old = names[i].clone();
                for m in &mut spec.members {
                    if m.name == old {
                        m.name = new.clone();
                    }
                    for d in &mut m.delegates_to {
                        if *d == old {
                            *d = new.clone();
                        }
                    }
                }
            }
            _ => return Box::pin(design(ob)).await,
        }
    }
}
