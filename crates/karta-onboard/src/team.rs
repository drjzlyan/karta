//! Team generation: turn "what will this team do for you?" into named members.
//!
//! The model is forced to call a `propose_team` function (structured output).
//! The result is validated in Rust; if it fails, the model gets one retry with
//! the list of errors.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, bail};
use karta_core::llm::{ChatRequest, Message, Provider, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TeamSpec {
    pub team_name: String,
    pub members: Vec<MemberSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MemberSpec {
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub lead: bool,
    pub model_role: String,
    pub tools: Vec<String>,
    #[serde(default)]
    pub skills: Vec<String>,
    pub soul: String,
    #[serde(default)]
    pub delegates_to: Vec<String>,
}

pub const MAX_MEMBERS: usize = 8;

pub fn valid_member_name(n: &str) -> bool {
    let mut c = n.chars();
    matches!(c.next(), Some(f) if f.is_ascii_lowercase())
        && n.len() <= 20
        && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Check a spec against what this installation actually has.
pub fn validate(spec: &TeamSpec, model_roles: &[String], tool_names: &[String]) -> Result<(), Vec<String>> {
    let mut errs = Vec::new();
    if spec.members.is_empty() || spec.members.len() > MAX_MEMBERS {
        errs.push(format!("team must have 1 to {MAX_MEMBERS} members, got {}", spec.members.len()));
    }
    let names: Vec<&str> = spec.members.iter().map(|m| m.name.as_str()).collect();
    let unique: BTreeSet<&str> = names.iter().copied().collect();
    if unique.len() != names.len() {
        errs.push("member names must be unique".into());
    }
    let leads = spec.members.iter().filter(|m| m.lead).count();
    if leads != 1 {
        errs.push(format!("exactly one member must be the lead, got {leads}"));
    }
    for m in &spec.members {
        if !valid_member_name(&m.name) {
            errs.push(format!(
                "`{}`: names must be lowercase letters/digits/-, start with a letter, max 20 chars",
                m.name
            ));
        }
        if m.role.trim().is_empty() || m.soul.trim().is_empty() {
            errs.push(format!("`{}`: role and soul are required", m.name));
        }
        if !model_roles.contains(&m.model_role) {
            errs.push(format!(
                "`{}`: model_role `{}` is not one of {}",
                m.name,
                m.model_role,
                model_roles.join(", ")
            ));
        }
        for t in &m.tools {
            if t != "*" && !tool_names.contains(t) {
                errs.push(format!("`{}`: unknown tool `{t}`", m.name));
            }
        }
        for d in &m.delegates_to {
            if d == &m.name {
                errs.push(format!("`{}` can't delegate to itself", m.name));
            } else if !unique.contains(d.as_str()) {
                errs.push(format!("`{}` delegates to unknown member `{d}`", m.name));
            }
        }
    }
    if errs.is_empty() { Ok(()) } else { Err(errs) }
}

fn propose_team_tool(model_roles: &[String], tool_names: &[String]) -> ToolSpec {
    ToolSpec {
        name: "propose_team".into(),
        description: "Propose the agent team.".into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "team_name": {"type": "string"},
                "members": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": MAX_MEMBERS,
                    "items": {
                        "type": "object",
                        "properties": {
                            "name": {"type": "string", "description": "Short, memorable, lowercase single word (e.g. vega, forge, scout)"},
                            "role": {"type": "string", "description": "One line, e.g. 'lead / planner'"},
                            "lead": {"type": "boolean"},
                            "model_role": {"type": "string", "enum": model_roles},
                            "tools": {"type": "array", "items": {"type": "string", "enum": tool_names}},
                            "soul": {"type": "string", "description": "SOUL.md, 4-8 lines, second person: what this agent is responsible for, what good work looks like in this job, and its limits"},
                            "delegates_to": {"type": "array", "items": {"type": "string"}}
                        },
                        "required": ["name", "role", "lead", "model_role", "tools", "soul", "delegates_to"]
                    }
                }
            },
            "required": ["team_name", "members"]
        }),
    }
}

/// Ask the model for a team. `previous` + `feedback` refine an earlier proposal.
pub async fn generate(
    provider: &dyn Provider,
    model: &str,
    description: &str,
    previous: Option<&TeamSpec>,
    feedback: Option<&str>,
    model_roles: &[String],
    tool_names: &[String],
) -> anyhow::Result<TeamSpec> {
    let system = format!(
        "You design small teams of AI agents for one person. Each member is a separate Telegram bot the owner can message directly. \
         Rules: as few agents as the work needs, unless the owner asks for a number: one is fine, and one more only if its job \
         really differs; exactly one lead, who receives general requests and hands over what others do better; \
         give each a distinct, short, memorable lowercase name (not generic like 'agent1'); pick model_role 'main' for builders/planners, \
         'small' for watchers/summarizers, 'vision' only for members that inspect screenshots or images; everyone already has \
         web search, files, the command line, skills and MCP servers, so in `tools` list what a member needs besides those \
         (browser_* to click through websites, look_at_image for pictures); the soul says what the agent is responsible for, what \
         good work looks like in that job, and its limits. Every agent is already told how to handle approvals, keys, previews \
         and text from outside, and to keep replies short: don't repeat that in a soul. \
         Available tools: {}. Model roles: {}. Respond by calling propose_team.",
        tool_names.join(", "),
        model_roles.join(", ")
    );
    let mut user = format!("What the owner said the team should do:\n{description}");
    if let (Some(prev), Some(fb)) = (previous, feedback) {
        user.push_str(&format!(
            "\n\nPrevious proposal:\n{}\n\nOwner's changes: {fb}",
            serde_json::to_string_pretty(prev)?
        ));
    }
    let mut messages = vec![Message::system(system), Message::user(user)];
    let tool = propose_team_tool(model_roles, tool_names);

    for attempt in 0..2 {
        let resp = provider
            .chat(ChatRequest {
                model: model.into(),
                messages: messages.clone(),
                tools: vec![tool.clone()],
                max_tokens: Some(16_000),
                tool_choice: Some("propose_team".into()),
                background: false,
                ..Default::default()
            })
            .await?;
        let call = resp.message.tool_calls.first().context("the model did not call propose_team")?.clone();
        let mut spec: TeamSpec = match serde_json::from_str(&call.arguments) {
            Ok(s) => s,
            Err(e) if attempt == 0 => {
                messages.push(resp.message.clone());
                messages.push(Message::tool_result(
                    call.id,
                    format!("invalid JSON for propose_team: {e}. Call it again with valid arguments."),
                ));
                continue;
            }
            Err(e) => bail!("model returned an invalid team: {e}"),
        };
        match validate(&spec, model_roles, tool_names) {
            Ok(()) => {
                // Models forget this. A team the owner already has may be meant that way.
                if previous.is_none_or(|p| p.members.len() == 1) {
                    let_lead_delegate(&mut spec);
                }
                return Ok(spec);
            }
            Err(errs) if attempt == 0 => {
                messages.push(resp.message.clone());
                messages.push(Message::tool_result(
                    call.id,
                    format!("Fix these problems and call propose_team again:\n- {}", errs.join("\n- ")),
                ));
            }
            Err(errs) => bail!("team proposal still invalid: {}", errs.join("; ")),
        }
    }
    unreachable!()
}

/// A lead who can't hand work to anyone would have to do it all alone.
fn let_lead_delegate(spec: &mut TeamSpec) {
    let names: Vec<String> = spec.members.iter().map(|m| m.name.clone()).collect();
    if let Some(lead) = spec.members.iter_mut().find(|m| m.lead)
        && lead.delegates_to.is_empty()
    {
        lead.delegates_to = names.into_iter().filter(|n| *n != lead.name).collect();
    }
}

/// A short card for the terminal.
pub fn card(spec: &TeamSpec) -> String {
    let mut s = format!("  Team: {}\n", spec.team_name);
    for m in &spec.members {
        s.push_str(&format!(
            "  {} {:<10} {} [{}]{}\n",
            if m.lead { "★" } else { "•" },
            m.name,
            m.role,
            m.model_role,
            if m.delegates_to.is_empty() {
                String::new()
            } else {
                format!(" → {}", m.delegates_to.join(", "))
            }
        ));
    }
    s
}

/// Write `team.toml` and one folder per member (`agent.toml` + `SOUL.md`).
/// Members no longer in the team are retired: their folder moves to
/// `retired-agents/`, so their bot stops but nothing is lost.
pub fn write(spec: &TeamSpec, workspace: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(workspace)?;
    std::fs::write(workspace.join("team.toml"), toml::to_string_pretty(spec)?)?;
    let agents = workspace.join("agents");
    for old in karta_core::config::load_agents(&agents)? {
        if !spec.members.iter().any(|m| m.name == old.file.name) {
            let retired = workspace.join("retired-agents");
            std::fs::create_dir_all(&retired)?;
            let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
            std::fs::rename(&old.dir, retired.join(format!("{}-{stamp}", old.file.name)))?;
        }
    }
    for m in &spec.members {
        write_member(m, workspace)?;
    }
    Ok(())
}

/// Write one member's folder (also used by `karta agent new`).
pub fn write_member(m: &MemberSpec, workspace: &Path) -> anyhow::Result<()> {
    let dir = workspace.join("agents").join(&m.name);
    std::fs::create_dir_all(&dir)?;
    let file = karta_core::config::AgentFile {
        name: m.name.clone(),
        role: m.role.clone(),
        lead: m.lead,
        model: m.model_role.clone(),
        tools: m.tools.clone(),
        basic_tools: true,
        telegram_bot: Some(format!("secret://telegram/{}", m.name)),
        max_steps: 40,
        delegates_to: m.delegates_to.clone(),
        skills: m.skills.clone(),
    };
    std::fs::write(dir.join("agent.toml"), toml::to_string_pretty(&file)?)?;
    std::fs::write(dir.join("SOUL.md"), format!("{}\n", m.soul.trim()))?;
    Ok(())
}

pub fn plain_soul(name: &str, role: &str) -> String {
    format!(
        "You are {name}, {role}. You answer for this work: you do it, make sure it is right, and report briefly."
    )
}

/// The agent of an owner who chose one agent instead of a team.
pub fn only_member(name: &str, role: &str) -> MemberSpec {
    MemberSpec {
        soul: "You are a calm, capable personal agent. You take work off your owner's hands: you do it, make sure it \
               is right, and say so in a few words."
            .into(),
        ..plain_member(name, role, true)
    }
}

/// A member nobody designed: a name and what it does.
pub fn plain_member(name: &str, role: &str, lead: bool) -> MemberSpec {
    MemberSpec {
        name: name.into(),
        role: role.into(),
        lead,
        model_role: "main".into(),
        tools: vec!["*".into()],
        skills: vec![],
        soul: plain_soul(name, role),
        delegates_to: vec![],
    }
}

/// Suggest a free-looking Telegram username: `karta_<name>_<4 chars>_bot`
/// (usernames are global, 5-32 chars, must end in `bot`).
pub fn suggest_username(member: &str) -> String {
    let suffix: String = uuid::Uuid::new_v4().simple().to_string()[..4].to_string();
    format!("{}{suffix}_bot", username_start(member))
}

/// What a suggested username for this member starts with.
pub fn username_start(member: &str) -> String {
    let base: String = member.chars().filter(|c| c.is_ascii_alphanumeric()).take(14).collect();
    format!("karta_{}_", base.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use karta_core::llm::{ChatResponse, ToolCall, Usage};
    use std::sync::Mutex;

    fn roles() -> Vec<String> {
        vec!["main".into(), "small".into(), "vision".into()]
    }
    fn tools() -> Vec<String> {
        vec!["shell".into(), "read_file".into(), "show_preview".into(), "delegate".into()]
    }
    fn member(name: &str, lead: bool, delegates: &[&str]) -> MemberSpec {
        MemberSpec {
            name: name.into(),
            role: "r".into(),
            lead,
            model_role: "main".into(),
            tools: vec!["shell".into()],
            skills: vec![],
            soul: "s".into(),
            delegates_to: delegates.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn rejects_bad_teams() {
        let good = TeamSpec {
            team_name: "t".into(),
            members: vec![member("vega", true, &["forge"]), member("forge", false, &[])],
        };
        assert!(validate(&good, &roles(), &tools()).is_ok());

        let mut two_leads = good.clone();
        two_leads.members[1].lead = true;
        assert!(validate(&two_leads, &roles(), &tools()).unwrap_err()[0].contains("exactly one"));

        let mut bad = good.clone();
        bad.members[0].delegates_to = vec!["ghost".into()];
        bad.members[1].model_role = "huge".into();
        bad.members[1].tools = vec!["rm_rf".into()];
        bad.members[1].name = "Forge Bot".into();
        let errs = validate(&bad, &roles(), &tools()).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("ghost")));
        assert!(errs.iter().any(|e| e.contains("huge")));
        assert!(errs.iter().any(|e| e.contains("rm_rf")));
        assert!(errs.iter().any(|e| e.contains("lowercase")));
    }

    struct Scripted(Mutex<Vec<String>>, Mutex<Vec<ChatRequest>>);
    #[async_trait]
    impl Provider for Scripted {
        fn name(&self) -> &str {
            "s"
        }
        async fn chat(&self, req: ChatRequest) -> anyhow::Result<ChatResponse> {
            self.1.lock().unwrap().push(req);
            let args = self.0.lock().unwrap().remove(0);
            Ok(ChatResponse {
                message: Message {
                    tool_calls: vec![ToolCall {
                        id: "c".into(),
                        name: "propose_team".into(),
                        arguments: args,
                    }],
                    ..Message::assistant("")
                },
                usage: Usage::default(),
            })
        }
    }

    #[tokio::test]
    async fn a_new_lead_can_hand_work_to_everyone() {
        let team = |lead: &[&str]| TeamSpec {
            team_name: "t".into(),
            members: vec![
                member("forge", false, &[]),
                member("vega", true, lead),
                member("quill", false, &[]),
            ],
        };
        let one = TeamSpec { team_name: "t".into(), members: vec![member("vega", true, &[])] };
        for (previous, proposed, expected) in [
            (None, team(&[]), team(&["forge", "quill"])),
            (None, team(&["quill"]), team(&["quill"])),
            (None, one.clone(), one.clone()),
            (Some(one.clone()), team(&[]), team(&["forge", "quill"])),
            // The owner has seen this team and may want it so.
            (Some(team(&[])), team(&[]), team(&[])),
        ] {
            let p = Scripted(Mutex::new(vec![serde_json::to_string(&proposed).unwrap()]), Mutex::new(vec![]));
            let wish = previous.as_ref().map(|_| "a change");
            let got = generate(&p, "m", "x", previous.as_ref(), wish, &roles(), &tools()).await.unwrap();
            assert_eq!(got, expected);
        }
    }

    #[tokio::test]
    async fn retries_once_with_validation_errors() {
        let bad = serde_json::to_string(&TeamSpec {
            team_name: "t".into(),
            members: vec![member("vega", false, &[])],
        })
        .unwrap();
        let good = serde_json::to_string(&TeamSpec {
            team_name: "t".into(),
            members: vec![member("vega", true, &[])],
        })
        .unwrap();
        let p = Scripted(Mutex::new(vec![bad, good]), Mutex::new(vec![]));
        let spec = generate(&p, "m", "build web apps", None, None, &roles(), &tools()).await.unwrap();
        assert!(spec.members[0].lead);
        let reqs = p.1.lock().unwrap();
        assert_eq!(reqs[0].tool_choice.as_deref(), Some("propose_team"));
        assert!(reqs[1].messages.last().unwrap().content.contains("exactly one member must be the lead"));
    }

    /// Not every agent has every tool, and the rules cover them.
    #[test]
    fn default_personalities_name_no_tool() {
        for soul in [only_member("ada", "helper").soul, plain_soul("ada", "helper")] {
            assert!(!soul.contains('_') && soul.split_whitespace().count() < 40, "{soul}");
        }
    }

    #[tokio::test]
    async fn asks_for_a_small_team_with_a_job_each() {
        let one = TeamSpec { team_name: "t".into(), members: vec![member("vega", true, &[])] };
        let p = Scripted(Mutex::new(vec![serde_json::to_string(&one).unwrap()]), Mutex::new(vec![]));
        let got =
            generate(&p, "m", "three agents for my shop", None, None, &roles(), &tools()).await.unwrap();
        assert_eq!(got, one, "one agent is a team");
        let reqs = p.1.lock().unwrap();
        for part in [
            "as few agents as the work needs, unless the owner asks for a number",
            "one more only if its job really differs",
            "what good work looks like in that job",
            "don't repeat that in a soul",
        ] {
            assert!(reqs[0].messages[0].content.contains(part), "{part}");
        }
        assert!(reqs[0].messages[1].content.contains("three agents for my shop"));
    }

    #[test]
    fn new_agents_get_40_steps() {
        let dir = tempfile::tempdir().unwrap();
        write_member(&only_member("ada", "helper"), dir.path()).unwrap();
        let file = std::fs::read_to_string(dir.path().join("agents/ada/agent.toml")).unwrap();
        assert!(file.contains("max_steps = 40"), "{file}");
    }

    #[test]
    fn writes_agent_folders_and_usernames_are_valid() {
        let dir = tempfile::tempdir().unwrap();
        let spec = TeamSpec {
            team_name: "t".into(),
            members: vec![member("vega", true, &["forge"]), member("forge", false, &[])],
        };
        write(&spec, dir.path()).unwrap();
        let agents = karta_core::config::load_agents(&dir.path().join("agents")).unwrap();
        assert_eq!(agents.len(), 2);
        let vega = agents.iter().find(|a| a.file.name == "vega").unwrap();
        assert!(vega.file.lead);
        assert_eq!(vega.file.delegates_to, vec!["forge"]);
        assert_eq!(vega.file.telegram_bot.as_deref(), Some("secret://telegram/vega"));

        // Redesigning the team retires members that are gone.
        let solo = TeamSpec { team_name: "t".into(), members: vec![member("vega", true, &[])] };
        write(&solo, dir.path()).unwrap();
        assert_eq!(karta_core::config::load_agents(&dir.path().join("agents")).unwrap().len(), 1);
        assert_eq!(std::fs::read_dir(dir.path().join("retired-agents")).unwrap().count(), 1);

        let u = suggest_username("forge");
        assert!(u.ends_with("_bot") && (5..=32).contains(&u.len()), "{u}");
    }
}
