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

    let aliases = if ob.cfg.provider.kind == "synthetic" { ALIASES } else { &[] };
    let chat: Vec<String> = aliases.iter().map(|s| s.to_string()).collect();
    let chat: Vec<String> =
        chat.into_iter().chain(live.iter().filter(|m| !m.contains("embed")).cloned()).collect();

    ui::info("If a model doesn't answer, the next one in your list does. Karta tells you when that happens.");
    for (role, what) in ROLES {
        let current = ob.cfg.models.resolve(role);
        if *role == "embedding" && current == BUILT_IN_EMBEDDING && !p.can_embed() {
            continue; // nothing else to choose
        }
        let all: Vec<String> = if *role == "embedding" {
            ui::info("Memory search: `built-in` runs on this machine, is free and knows English.");
            let own = live.iter().filter(|m| p.can_embed() && m.contains("embed"));
            std::iter::once(BUILT_IN_EMBEDDING.to_string()).chain(own.cloned()).collect()
        } else {
            chat.clone()
        };
        let mut list: Vec<String> = Vec::new();
        let first = loop {
            if let Some(Some(m)) = choose(&format!("{role}: {what}"), Some(current.clone()), &all, &list)? {
                break m;
            }
        };
        ob.cfg.models.roles.insert(role.to_string(), first.clone());
        list.push(first);
        // Enter keeps the list as it is.
        let mut before = ob.cfg.models.list(role).into_iter().skip(1);
        let mut current = before.next();
        while let Some(last) = list.last() {
            let asks = format!("If {last} doesn't answer, who steps in?");
            match choose(&asks, current.clone().filter(|m| !list.contains(m)), &all, &list)? {
                Some(Some(m)) => {
                    list.push(m);
                    current = before.next();
                }
                Some(None) => break,
                None => {}
            }
        }
        ob.cfg.models.backup.insert(role.to_string(), list.split_off(1));
    }
    ob.save()?;
    test(ob, &p).await;
    Ok(())
}

/// Ask for one more model of a list. `Some(None)`: nobody. `None`: ask again.
fn choose(
    prompt: &str,
    current: Option<String>,
    all: &[String],
    list: &[String],
) -> anyhow::Result<Option<Option<String>>> {
    let mut choices: Vec<(String, Option<String>)> = Vec::new();
    choices.extend(current.iter().map(|m| (format!("keep {m}"), Some(m.clone()))));
    if !list.is_empty() {
        choices.push(("nobody".into(), None));
    }
    let others = all.iter().filter(|m| !list.contains(m) && Some(*m) != current.as_ref());
    choices.extend(others.map(|m| (m.clone(), Some(m.clone()))));
    let mut labels: Vec<String> = choices.iter().map(|c| c.0.clone()).collect();
    labels.push("type a model id…".into());
    let i = ui::select(prompt, &labels, 0)?;
    if let Some((_, chosen)) = choices.into_iter().nth(i) {
        return Ok(Some(chosen));
    }
    let typed = ui::input_allow_empty("Model id (Enter to go back)")?.trim().to_string();
    if list.contains(&typed) {
        ui::warn("that one is in the list already");
        return Ok(None);
    }
    Ok((!typed.is_empty()).then_some(Some(typed)))
}

pub async fn test(ob: &Onboard, p: &Backend) {
    ui::info("Testing tool calling (this is what agents rely on)…");
    for role in ["main", "small", "vision", "background"] {
        let list = ob.cfg.models.list(role);
        for (i, model) in list.iter().enumerate() {
            let (ok, ms, note) = tool_call_test(p, model).await;
            let what = if i == 0 { format!("{role} = {model}") } else { format!("{role}, then {model}") };
            if ok {
                ui::ok(&format!("{what}: tool call ✓ ({ms} ms)"));
                continue;
            }
            let advice = match list.get(i + 1) {
                Some(next) => format!("{next} steps in"),
                None => "consider another model: `karta onboard models`".into(),
            };
            ui::warn(&format!("{what}: tool call failed ({note}); {advice}"));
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
