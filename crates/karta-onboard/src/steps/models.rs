//! Step 4: pick a model per role from the live list, then test tool calling.

use std::time::Instant;

use karta_core::config::BUILT_IN_EMBEDDING;
use karta_core::llm::{ChatRequest, Message, Provider, ToolSpec};
use karta_providers::Backend;
use serde_json::json;

use crate::{Onboard, ui};

const ROLES: &[(&str, &str)] = &[
    ("main", "main agent (planning, coding)"),
    ("small", "cheap jobs (summaries, memory)"),
    ("vision", "screenshots and images"),
    ("background", "slow background work (nightly sleep)"),
    ("embedding", "memory search"),
];

const ALIASES: &[&str] =
    &["syn:large:text", "syn:small:text", "syn:large:vision", "syn:small:vision", "infinite:small:vision"];

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    let p = ob.provider().await?;
    let mut live = p.list_models().await.unwrap_or_default();
    live.sort();
    ui::info(&format!("{} models available", live.len()));

    for (role, what) in ROLES {
        let current = ob.cfg.models.resolve(role);
        if *role == "embedding" && current == BUILT_IN_EMBEDDING && !p.can_embed() {
            continue; // nothing else to choose
        }
        let mut choices: Vec<String> = vec![format!("keep {current}")];
        if *role == "embedding" {
            ui::info("Memory search: `built-in` runs on this machine, is free and knows English.");
            choices.extend((current != BUILT_IN_EMBEDDING).then(|| BUILT_IN_EMBEDDING.to_string()));
            choices.extend(live.iter().filter(|m| p.can_embed() && m.contains("embed")).cloned());
        } else {
            if ob.cfg.provider.kind == "synthetic" {
                choices.extend(ALIASES.iter().map(|s| s.to_string()));
            }
            choices.extend(live.iter().filter(|m| !m.contains("embed")).cloned());
        }
        choices.push("type a model id…".into());
        let i = ui::select(&format!("{role}: {what}"), &choices, 0)?;
        let chosen = if i == 0 {
            current
        } else if i == choices.len() - 1 {
            ui::input("Model id", &current)?
        } else {
            choices[i].clone()
        };
        ob.cfg.models.roles.insert(role.to_string(), chosen);
    }
    ob.save()?;
    test(ob, &p).await;
    Ok(())
}

pub async fn test(ob: &Onboard, p: &Backend) {
    ui::info("Testing tool calling (this is what agents rely on)…");
    for role in ["main", "small", "vision"] {
        let model = ob.cfg.models.resolve(role);
        let (ok, ms, note) = tool_call_test(p, &model).await;
        if ok {
            ui::ok(&format!("{role} = {model}: tool call ✓ ({ms} ms)"));
        } else {
            ui::warn(&format!(
                "{role} = {model}: tool call failed ({note}). Consider another model: `karta onboard models`"
            ));
        }
    }
    let [background, helper] = ob.cfg.models.background();
    if background.starts_with("infinite:") {
        let (ok, ms, note) = tool_call_test(p, &background).await;
        if ok {
            ui::ok(&format!("background = {background}: tool call ✓ ({ms} ms)"));
        } else {
            ui::warn(&format!(
                "background = {background}: tool call failed ({note}). {helper} will do the nightly work instead, \
                 which may count against your plan"
            ));
        }
    }
}

pub async fn tool_call_test(p: &dyn Provider, model: &str) -> (bool, u128, String) {
    let tool = ToolSpec {
        name: "get_weather".into(),
        description: "Get the weather for a city".into(),
        parameters: json!({"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]}),
    };
    let start = Instant::now();
    let r = p
        .chat(ChatRequest {
            model: model.into(),
            messages: vec![Message::user("What's the weather in Pune? Use the tool.")],
            tools: vec![tool],
            // Reasoning models think before they call; leave room for it.
            max_tokens: Some(2_000),
            ..Default::default()
        })
        .await;
    let ms = start.elapsed().as_millis();
    match r {
        Ok(resp) => match resp.message.tool_calls.first() {
            Some(c) if c.name == "get_weather" && c.arguments.contains("Pune") => (true, ms, String::new()),
            Some(c) => (false, ms, format!("called {} with {}", c.name, c.arguments)),
            None => (false, ms, "answered without calling the tool".into()),
        },
        Err(e) => (false, ms, format!("{e:#}")),
    }
}
