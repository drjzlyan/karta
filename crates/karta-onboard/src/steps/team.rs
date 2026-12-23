//! Step 6: one agent, or a team generated from your description.

use karta_core::config::load_agents;

use super::TOOL_NAMES;
use crate::team::{self, MemberSpec, TeamSpec};
use crate::{Onboard, ui};

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    let ws = ob.cfg.workspace_dir();
    let existing = load_agents(&ob.cfg.agents_dir())?;
    if !existing.is_empty() {
        ui::info(&format!(
            "Current agents: {}",
            existing
                .iter()
                .map(|a| format!("{}{}", a.file.name, if a.file.lead { "★" } else { "" }))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        let i = ui::select("What now?", &["Keep them".into(), "Design a new team".into()], 0)?;
        if i == 0 {
            return Ok(());
        }
    }
    let i = ui::select(
        "One agent, or a team?",
        &["One agent".into(), "A team (generated from your description)".into()],
        0,
    )?;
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

/// How many members have no bot yet.
async fn new_bots(ob: &Onboard, spec: &TeamSpec) -> anyhow::Result<usize> {
    use karta_core::SecretStore;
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
    let soul = format!(
        "You are {name}, {role}. You prefer doing over describing, verify your work, and report briefly."
    );
    let m = MemberSpec {
        name: name.into(),
        role,
        lead: existing.is_empty(),
        model_role: "main".into(),
        tools: vec!["*".into()],
        skills: vec![],
        soul,
        delegates_to: vec![],
    };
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
    Ok(TeamSpec {
        team_name: name.clone(),
        members: vec![MemberSpec {
            name,
            role,
            lead: true,
            model_role: "main".into(),
            tools: vec!["*".into()],
            skills: vec![],
            soul:
                "You are a calm, capable personal agent. You prefer doing over describing, verify your work, \
                   show results with show_preview, and keep your owner informed with short, concrete updates."
                    .into(),
            delegates_to: vec![],
        }],
    })
}

pub async fn design(ob: &Onboard) -> anyhow::Result<TeamSpec> {
    let p = ob.provider().await?;
    let model = ob.cfg.models.resolve("main");
    let roles: Vec<String> = ["main", "small", "vision"].iter().map(|s| s.to_string()).collect();
    let tools: Vec<String> = TOOL_NAMES.iter().map(|s| s.to_string()).collect();
    let mut description = ui::input("What will this team do for you?", "")?;
    if let Some(owner) = super::profile::read(&ob.cfg.workspace_dir().join("memory").join("USER.md")) {
        description.push_str(&format!("\n\nAbout the owner:\n{owner}"));
    }
    description.push_str(&format!("\n\n{}", crate::bots::advice(&ob.paths.state_dir())));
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
