//! Step 4: the owner chooses models from their provider's list, then tool calling
//! is tested. Nothing is chosen for them.

use std::time::Instant;

use anyhow::Context;
use karta_core::config::{BUILT_IN_EMBEDDING, CHAT_ROLES, ModelsConfig};
use karta_core::llm::{ChatRequest, Message, Provider, ToolSpec};
use karta_providers::{Backend, NO_EMBEDDING, Offer, choice};
use serde_json::json;

use crate::{Onboard, ui};

const TASKS: [&str; 4] = [
    "main agent (planning, coding)",
    "cheap jobs (summaries, web search)",
    "screenshots and images",
    "background work (learning from your chats)",
];

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    let p = ob.provider().await?;
    let live = match p.listed().await {
        // Some servers of the owner's own have no list.
        Err(e) if choice(&ob.cfg.provider.kind).is_none() => {
            ui::warn(&format!("your server gives no list of its models ({e:#}), so type their ids"));
            vec![]
        }
        r => {
            r.context("could not get the provider's list of models, so there is nothing to choose from yet")?
        }
    };
    ui::info(&format!("{} models available", live.len()));
    let offer = Offer::new(live, p.can_embed());
    ui::info("If a model doesn't answer, the next one in your list does. Karta tells you when that happens.");

    // Saved only when all is chosen.
    let mut models = ob.cfg.models.clone();
    let ways = ["One list of models for all tasks", "A list for each task"].map(String::from);
    if ui::select("How do you want to choose models?", &ways, usize::from(differ(&models)))? == 0 {
        let blind: Vec<&str> =
            offer.chat.iter().filter(|m| !offer.vision.contains(m)).map(String::as_str).collect();
        if !blind.is_empty() {
            ui::info(&format!("These can't look at pictures: {}", blind.join(", ")));
        }
        let list = ask("all tasks", &models.list("main"), &offer.chat, offer.chat.is_empty())?;
        CHAT_ROLES.iter().for_each(|r| models.choose(r, &list));
    } else {
        for (role, what) in CHAT_ROLES.iter().zip(TASKS) {
            let all = if *role == "vision" { &offer.vision } else { &offer.chat };
            let list = ask(&format!("{role}: {what}"), &models.list(role), all, all.is_empty())?;
            models.choose(role, &list);
        }
    }

    ui::info("Memory search needs another kind of model, so it has its own list.");
    ui::info(&format!(
        "`{BUILT_IN_EMBEDDING}` runs on this machine, is free and knows English. `{NO_EMBEDDING}` finds things by words only."
    ));
    if offer.type_search {
        ui::info("Your provider lists no models for this. If it has one, type its id.");
    }
    let list = ask("embedding: memory search", &models.list("embedding"), &offer.search, offer.type_search)?;
    models.choose("embedding", &list);

    ob.cfg.models = models;
    ob.save()?;
    test(ob, &p).await;
    Ok(())
}

/// Did the owner choose a list for each task?
fn differ(models: &ModelsConfig) -> bool {
    CHAT_ROLES.iter().any(|r| models.list(r) != models.list("main"))
}

/// Ask for a model, and who steps in for it. Enter keeps the list as it was; if
/// there is none, the owner has to choose.
fn ask(what: &str, before: &[String], all: &[String], typed: bool) -> anyhow::Result<Vec<String>> {
    let mut list: Vec<String> = Vec::new();
    let mut before = before.iter().cloned();
    let mut current = before.next();
    loop {
        let prompt = match list.last() {
            None => format!("Model for {what}"),
            Some(last) if !asks_for_next(last, current.is_some()) => return Ok(list),
            Some(last) => format!("If {last} doesn't answer, who steps in?"),
        };
        match choose_one(&prompt, current.clone().filter(|m| !list.contains(m)), all, &list, typed)? {
            Some(Some(m)) => {
                list.push(m);
                current = before.next();
            }
            Some(None) => return Ok(list),
            None => {}
        }
    }
}

/// `none` and the built-in one can't fail to answer. But one that is there
/// already isn't dropped without a word.
fn asks_for_next(last: &str, had_one: bool) -> bool {
    last != NO_EMBEDDING && (last != BUILT_IN_EMBEDDING || had_one)
}

/// Ask for one more model of a list. `Some(None)`: nobody. `None`: ask again.
fn choose_one(
    prompt: &str,
    current: Option<String>,
    all: &[String],
    list: &[String],
    typed: bool,
) -> anyhow::Result<Option<Option<String>>> {
    let mut choices: Vec<(String, Option<String>)> = Vec::new();
    choices.extend(current.iter().map(|m| (format!("keep {m}"), Some(m.clone()))));
    if !list.is_empty() {
        choices.push(("nobody".into(), None));
    }
    let others = all.iter().filter(|m| !list.contains(m) && Some(*m) != current.as_ref());
    choices.extend(others.map(|m| (m.clone(), Some(m.clone()))));
    let mut labels: Vec<String> = choices.iter().map(|c| c.0.clone()).collect();
    // Only for what the provider doesn't list.
    if typed {
        labels.push("type a model id…".into());
    }
    let i = match list.is_empty() && current.is_none() {
        true => ui::pick(&format!("{prompt} (choose with the arrow keys)"), &labels)?,
        false => ui::select(prompt, &labels, 0)?,
    };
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
    let one = !differ(&ob.cfg.models);
    for role in CHAT_ROLES.into_iter().take(if one { 1 } else { CHAT_ROLES.len() }) {
        let list = ob.cfg.models.list(role);
        let role = if one { "all tasks" } else { role };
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
    for model in ob.cfg.models.list("embedding") {
        if [BUILT_IN_EMBEDDING, NO_EMBEDDING].contains(&model.as_str()) {
            continue;
        }
        match p.embed_with(&model, &["test".into()]).await {
            Ok(_) => ui::ok(&format!("embedding = {model}: answers ✓")),
            Err(e) => {
                ui::warn(&format!("embedding = {model} doesn't answer ({e:#}); `karta onboard models`"))
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nobody_steps_in_for_what_cannot_fail() {
        assert!(asks_for_next("hf:a/b", false));
        assert!(!asks_for_next(BUILT_IN_EMBEDDING, false) && asks_for_next(BUILT_IN_EMBEDDING, true));
        assert!(!asks_for_next(NO_EMBEDDING, false) && !asks_for_next(NO_EMBEDDING, true));
    }
}
