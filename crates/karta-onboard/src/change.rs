//! Changes to a team that already works: `/team redesign`, and the `team` step.
//!
//! The model proposes, the owner approves, and only what differs is written, so
//! what the owner changed by hand (characters, skills, step limits) stays.

use std::path::Path;

use anyhow::ensure;
use karta_core::config::{AgentDef, load_agents};
use karta_core::llm::Provider;
use karta_scheduler::Scheduler;

use crate::bots;
use crate::steps::TOOL_NAMES;
use crate::team::{self, MemberSpec, TeamSpec};

const ROLES: [&str; 3] = ["main", "small", "vision"];
/// What the model writes for a character it leaves alone.
const SAME: &str = "UNCHANGED";

/// The team as it is now, in the form the designer works with.
pub fn describe(agents: &[AgentDef]) -> TeamSpec {
    let member = |a: &AgentDef| MemberSpec {
        name: a.file.name.clone(),
        role: a.file.role.clone(),
        lead: a.file.lead,
        // One that uses a model of its own keeps it, unless the role changes.
        model_role: if ROLES.contains(&a.file.model.as_str()) { a.file.model.clone() } else { "main".into() },
        tools: a.file.tools.clone(),
        skills: a.file.skills.clone(),
        soul: a.soul.trim().into(),
        delegates_to: a.file.delegates_to.clone(),
    };
    TeamSpec { team_name: "team".into(), members: agents.iter().map(member).collect() }
}

/// What is different about a member, in words for the owner.
fn changes(old: &MemberSpec, new: &MemberSpec) -> Vec<String> {
    let mut c = Vec::new();
    if old.role != new.role {
        c.push(format!("role: {}", new.role));
    }
    if old.lead != new.lead {
        c.push(if new.lead { "becomes the lead".into() } else { "is no longer the lead".into() });
    }
    if old.model_role != new.model_role {
        c.push(format!("model: {}", new.model_role));
    }
    if old.tools != new.tools {
        c.push(format!(
            "extra tools: {}",
            if new.tools.is_empty() { "none".into() } else { new.tools.join(", ") }
        ));
    }
    if old.delegates_to != new.delegates_to {
        let to = if new.delegates_to.is_empty() { "nobody".into() } else { new.delegates_to.join(", ") };
        c.push(format!("hands work to: {to}"));
    }
    if old.soul != new.soul {
        c.push("new character".into());
    }
    c
}

/// The differences, or `None` if there are none.
pub fn diff(old: &TeamSpec, new: &TeamSpec) -> Option<String> {
    let mut lines = Vec::new();
    for m in &new.members {
        match old.members.iter().find(|o| o.name == m.name) {
            None => lines.push(format!("➕ {} — {}", m.name, m.role)),
            Some(o) => {
                let c = changes(o, m);
                if !c.is_empty() {
                    lines.push(format!("✏️ {} — {}", m.name, c.join("; ")));
                }
            }
        }
    }
    for o in old.members.iter().filter(|o| !new.members.iter().any(|m| m.name == o.name)) {
        lines.push(format!("➖ {} leaves. Its files are kept in retired-agents.", o.name));
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// Ask the model for the team `old` with the owner's `wish`.
pub async fn propose(
    provider: &dyn Provider,
    model: &str,
    old: &TeamSpec,
    owner: &str,
    wish: &str,
    state: &Path,
) -> anyhow::Result<TeamSpec> {
    let about = format!(
        "This team already works for the owner.\n\nAbout the owner:\n{owner}\n\n{}",
        bots::advice(state)
    );
    let wish = format!(
        "{wish}\n\nReturn the whole team. Change only what the owner asks for and copy everything else exactly, names \
         above all: a new name means a new bot. For a member whose character stays the same, write {SAME} as its soul."
    );
    let mut new = team::generate(
        provider,
        model,
        &about,
        Some(old),
        Some(&wish),
        &ROLES.map(String::from),
        &TOOL_NAMES.map(String::from),
    )
    .await?;
    for m in &mut new.members {
        let before = old.members.iter().find(|o| o.name == m.name);
        if m.soul.trim() == SAME {
            m.soul = match before {
                Some(o) => o.soul.clone(),
                None => team::plain_soul(&m.name, &m.role),
            };
        }
        m.soul = m.soul.trim().into();
        if let Some(o) = before {
            m.skills = o.skills.clone();
            // The designer can't write `*`, and a list would miss later tools.
            if o.tools.iter().any(|t| t == "*") {
                m.tools = o.tools.clone();
            }
        }
    }
    Ok(new)
}

/// Write only what differs from `old`, which must still be the team as it is.
/// Who leaves is retired.
pub fn apply(ws: &Path, scheduler: &Scheduler, old: &TeamSpec, new: &TeamSpec) -> anyhow::Result<()> {
    let agents = load_agents(&ws.join("agents"))?;
    // The console may have been used while the owner was thinking.
    ensure!(describe(&agents) == *old, "it was changed somewhere else in the meantime; please ask again");
    for m in &new.members {
        let pair = agents.iter().zip(&old.members).find(|(a, _)| a.file.name == m.name);
        let Some((a, o)) = pair else {
            team::write_member(m, ws)?;
            continue;
        };
        let mut a = a.clone();
        if o.model_role != m.model_role {
            a.file.model = m.model_role.clone();
        }
        a.file.role = m.role.clone();
        a.file.lead = m.lead;
        a.file.tools = m.tools.clone();
        a.file.delegates_to = m.delegates_to.clone();
        if o != m {
            a.save()?;
        }
        if o.soul != m.soul {
            // The owner may have written the old one.
            std::fs::write(a.dir.join("SOUL.before-redesign.md"), &a.soul)?;
            std::fs::write(a.dir.join("SOUL.md"), format!("{}\n", m.soul.trim()))?;
        }
    }
    for o in old.members.iter().filter(|o| !new.members.iter().any(|m| m.name == o.name)) {
        retire_agent(ws, scheduler, &o.name)?;
    }
    Ok(())
}

/// Take an agent off the team. Its folder is kept in `retired-agents/`.
pub fn retire_agent(workspace: &Path, scheduler: &Scheduler, name: &str) -> anyhow::Result<()> {
    // First, or tasks could stay behind for an agent that is gone.
    for t in scheduler.list(name)? {
        scheduler.cancel(name, &t.id)?;
    }
    let agents = workspace.join("agents");
    let retired = workspace.join("retired-agents");
    std::fs::create_dir_all(&retired)?;
    std::fs::rename(agents.join(name), retired.join(format!("{name}-{}", chrono::Utc::now().timestamp())))?;
    for mut other in load_agents(&agents)? {
        if other.file.delegates_to.iter().any(|d| d == name) {
            other.file.delegates_to.retain(|d| d != name);
            other.save()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use karta_core::llm::{ChatRequest, ChatResponse, Message, ToolCall, Usage};

    use super::*;

    #[test]
    fn a_redesign_writes_only_what_differs() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        for (name, lead) in [("vega", true), ("scout", false), ("forge", false)] {
            team::write_member(&team::plain_member(name, "helps", lead), ws).unwrap();
        }
        // Things the designer knows nothing about.
        let edit = |name: &str, f: &dyn Fn(&mut AgentDef)| {
            let mut a =
                load_agents(&ws.join("agents")).unwrap().into_iter().find(|a| a.file.name == name).unwrap();
            f(&mut a);
            a.save().unwrap();
        };
        edit("vega", &|a| {
            a.file.max_steps = 99;
            a.file.model = "syn:special".into();
            a.file.basic_tools = false;
        });
        std::fs::write(ws.join("agents/scout/SOUL.md"), "Written by the owner.\n").unwrap();

        let agents = load_agents(&ws.join("agents")).unwrap();
        let old = describe(&agents);
        assert!(diff(&old, &old).is_none());
        let mut new = old.clone();
        new.members.retain(|m| m.name != "forge");
        new.members.push(team::plain_member("quill", "writes", false));
        let at = |t: &TeamSpec, n: &str| t.members.iter().position(|m| m.name == n).unwrap();
        let vega = at(&new, "vega");
        new.members[vega].delegates_to = vec!["quill".into()];
        let text = diff(&old, &new).unwrap();
        for want in ["➕ quill — writes", "✏️ vega — hands work to: quill", "➖ forge leaves"] {
            assert!(text.contains(want), "{text}");
        }
        assert!(!text.contains("scout"));

        let scheduler = Scheduler::open(ws.join("schedule.json"));
        let task = karta_scheduler::Task {
            id: String::new(),
            agent: "forge".into(),
            chat: "1".into(),
            prompt: "look".into(),
            cron: None,
            next: chrono::Local::now() + chrono::Duration::hours(1),
            outside: None,
        };
        scheduler.add(task).unwrap();
        apply(ws, &scheduler, &old, &new).unwrap();
        assert!(scheduler.all().unwrap().is_empty() && ws.join("retired-agents").is_dir());
        // The proposal was for the team from before.
        std::fs::write(ws.join("agents/quill/SOUL.md"), "Changed in the console.\n").unwrap();
        let again = apply(ws, &scheduler, &old, &new).unwrap_err().to_string();
        let quill = std::fs::read_to_string(ws.join("agents/quill/SOUL.md")).unwrap();
        assert_eq!(quill, "Changed in the console.\n", "nothing was written");
        assert!(again.contains("changed somewhere else"), "{again}");
        let now = load_agents(&ws.join("agents")).unwrap();
        let vega = now.iter().find(|a| a.file.name == "vega").unwrap();
        assert_eq!(
            (vega.file.max_steps, vega.file.model.as_str(), vega.file.basic_tools),
            (99, "syn:special", false)
        );
        assert_eq!(vega.file.delegates_to, ["quill"]);
        assert_eq!(now.iter().find(|a| a.file.name == "scout").unwrap().soul, "Written by the owner.\n");
        assert!(now.iter().any(|a| a.file.name == "quill"));
    }

    struct Asked(String, Mutex<Option<ChatRequest>>);

    #[async_trait]
    impl Provider for Asked {
        fn name(&self) -> &str {
            "asked"
        }
        async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
            *self.1.lock().unwrap() = Some(req);
            let call = ToolCall { id: "c".into(), name: "propose_team".into(), arguments: self.0.clone() };
            let message = Message { tool_calls: vec![call], ..Message::assistant("") };
            Ok(ChatResponse { message, usage: Usage::default() })
        }
    }

    /// Tried with real models: any other wording needs that again.
    #[tokio::test]
    async fn the_model_is_asked_in_the_same_words() {
        let dir = tempfile::tempdir().unwrap();
        let mut lead = team::plain_member("vega", "leads", true);
        lead.skills = vec!["tea".into()];
        lead.tools = vec!["*".into()];
        let old = TeamSpec { team_name: "team".into(), members: vec![lead.clone()] };
        let mut answer = old.clone();
        answer.members[0].soul = SAME.into();
        answer.members[0].skills = vec![];
        answer.members[0].tools = vec!["shell".into()];
        answer.members.push(MemberSpec { soul: SAME.into(), ..team::plain_member("quill", "writes", false) });
        let p = Asked(serde_json::to_string(&answer).unwrap(), Mutex::new(None));
        let new = propose(&p, "m", &old, "- Name: Kim\n", "add a writer", dir.path()).await.unwrap();
        assert_eq!((&new.members[0].soul, &new.members[0].skills), (&lead.soul, &lead.skills));
        assert_eq!(new.members[0].tools, ["*"], "every tool stays every tool");
        assert_eq!(new.members[1].soul, team::plain_soul("quill", "writes"));

        let asked = p.1.lock().unwrap().take().unwrap().messages[1].content.clone();
        let expected = format!(
            "What the owner said the team should do:\nThis team already works for the owner.\n\nAbout the owner:\n\
             - Name: Kim\n\n\n{}\n\nPrevious proposal:\n{}\n\nOwner's changes: add a writer\n\nReturn the whole team. \
             Change only what the owner asks for and copy everything else exactly, names above all: a new name means \
             a new bot. For a member whose character stays the same, write UNCHANGED as its soul.",
            bots::advice(dir.path()),
            serde_json::to_string_pretty(&old).unwrap()
        );
        assert_eq!(asked, expected);
    }
}
