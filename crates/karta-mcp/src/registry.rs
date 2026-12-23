//! Finding MCP servers in the official public registry, and working out what
//! Karta needs to connect to one.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use karta_core::{Tool, ToolCtx, ToolSpec};
use serde::Serialize;
use serde_json::{Value, json};

use crate::ServerConfig;
use crate::api::ident;

const SHOWN: usize = 8;

/// A server from the registry.
#[derive(Debug, Clone, Serialize)]
pub struct Offer {
    /// Full name; the part before `/` belongs to the publisher's own domain or
    /// GitHub account, which the registry checks.
    pub name: String,
    pub description: String,
    /// A short name to add it under.
    pub id: String,
    /// Ready for `mcp.toml`, or `None` if Karta can't use this server.
    pub config: Option<ServerConfig>,
    /// What the owner has to provide: (vault name or setting, what it is).
    pub needs: Vec<(String, String)>,
    /// Why it can't be used, or what to know first.
    pub note: String,
}

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}

/// `com.notion/mcp` → `notion`, `io.github.me/weather-mcp` → `weather`
fn short_name(name: &str) -> String {
    let (space, last) = name.split_once('/').unwrap_or(("", name));
    let is_filler = |p: &&str| !matches!(p.to_ascii_lowercase().as_str(), "mcp" | "server" | "");
    let words: Vec<&str> = last.split(['-', '_', '.']).filter(is_filler).collect();
    let short =
        if words.is_empty() { space.rsplit('.').next().unwrap_or(last).to_string() } else { words.join("_") };
    ident(&short.to_ascii_lowercase())
}

/// Command-line arguments; `Err` if one needs a value only the owner knows.
fn arguments(list: &Value) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for a in list.as_array().into_iter().flatten() {
        let value = a["value"].as_str().or(a["default"].as_str()).filter(|v| !v.contains('{'));
        let named = text(a, "type") == "named";
        match value {
            Some(v) if named => out.extend([text(a, "name").to_string(), v.to_string()]),
            Some(v) => out.push(v.into()),
            None if named && a["format"] == "boolean" => {}
            None if a["isRequired"] == true => {
                let what = [text(a, "name"), text(a, "valueHint"), text(a, "description")];
                return Err(what.into_iter().find(|w| !w.is_empty()).unwrap_or("a value").into());
            }
            None => {}
        }
    }
    Ok(out)
}

fn offer(server: &Value) -> Offer {
    let name = text(server, "name").to_string();
    let id = short_name(&name);
    let mut o = Offer {
        description: text(server, "description").into(),
        id: id.clone(),
        config: None,
        needs: vec![],
        note: "it offers no way to connect that Karta knows".into(),
        name,
    };
    // A hosted server first: nothing to install or keep up to date.
    for r in server["remotes"].as_array().into_iter().flatten() {
        if text(r, "type") != "streamable-http" || text(r, "url").contains('{') {
            continue;
        }
        let headers = r["headers"].as_array().cloned().unwrap_or_default();
        let is_bearer = |h: &Value| {
            text(h, "name").eq_ignore_ascii_case("authorization")
                && (text(h, "value").is_empty() || text(h, "value").starts_with("Bearer "))
        };
        if let Some(h) = headers.iter().find(|h| h["isRequired"] == true && !is_bearer(h)) {
            o.note = format!("it wants a `{}` header, which Karta can't send", text(h, "name"));
            continue;
        }
        let mut cfg = ServerConfig { url: Some(text(r, "url").into()), ..Default::default() };
        if let Some(h) = headers.iter().find(|h| is_bearer(h)) {
            cfg.auth = Some(format!("secret://{id}"));
            o.needs.push((id.clone(), text(h, "description").into()));
            o.note = String::new();
        } else {
            o.note = "if it answers \"unauthorized\", it wants a sign-in in a browser, which Karta can't do, or a key \
                      its website explains"
                .into();
        }
        o.config = Some(cfg);
        return o;
    }
    for p in server["packages"].as_array().into_iter().flatten() {
        let (pkg, version) = (text(p, "identifier"), text(p, "version"));
        let (command, first) = match text(p, "registryType") {
            "npm" => ("npx", vec!["-y".to_string(), format!("{pkg}@{version}")]),
            "pypi" => ("uvx", vec![format!("{pkg}=={version}")]),
            other => {
                o.note = format!("it comes as `{other}`, which Karta can't run");
                continue;
            }
        };
        if text(&p["transport"], "type") != "stdio" {
            continue;
        }
        let args = match arguments(&p["packageArguments"]) {
            Ok(a) => a,
            Err(what) => {
                o.note = format!("it has to be started with a value only you know: {what}");
                continue;
            }
        };
        let mut cfg = ServerConfig { command: Some(command.into()), ..Default::default() };
        cfg.args = first.into_iter().chain(args).collect();
        let vars: Vec<&Value> = p["environmentVariables"].as_array().into_iter().flatten().collect();
        let keys = vars.iter().filter(|v| v["isSecret"] == true).count();
        let mut optional = Vec::new();
        for v in vars {
            let var = text(v, "name");
            let secret = v["isSecret"] == true;
            // The only key of a server is needed, whatever the entry says.
            if v["isRequired"] != true && !(secret && keys == 1) {
                optional.push(var);
            } else if secret {
                let key = if keys == 1 { id.clone() } else { format!("{id}/{}", var.to_ascii_lowercase()) };
                cfg.env.insert(var.into(), format!("secret://{key}"));
                o.needs.push((key, text(v, "description").into()));
            } else if let Some(d) = v["default"].as_str().or(v["value"].as_str()) {
                cfg.env.insert(var.into(), d.into());
            } else {
                o.needs.push((var.into(), format!("{} (set it in env)", text(v, "description"))));
            }
        }
        o.note = if karta_tools::sandbox::which(command).is_none() {
            let what = if command == "npx" { "Node.js" } else { "uv" };
            format!("{what} has to be installed on this machine first")
        } else {
            String::new()
        };
        if !optional.is_empty() {
            o.note = format!("{} optional settings: {}", o.note, optional.join(", ")).trim().into();
        }
        o.config = Some(cfg);
        return o;
    }
    o
}

pub struct Registry {
    http: reqwest::Client,
    base: String,
}

impl Default for Registry {
    fn default() -> Self {
        Self::at("https://registry.modelcontextprotocol.io")
    }
}

impl Registry {
    pub fn at(base: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("karta")
            .build()
            .expect("http client");
        Self { http, base: base.into() }
    }

    async fn search(&self, word: &str) -> anyhow::Result<Vec<Value>> {
        let url = reqwest::Url::parse_with_params(
            &format!("{}/v0.1/servers", self.base),
            [("search", word), ("version", "latest"), ("limit", "100")],
        )?;
        let v: Value = self.http.get(url).send().await?.error_for_status()?.json().await?;
        Ok(v["servers"].as_array().cloned().unwrap_or_default())
    }

    /// The best matches first. The registry only looks at names, so every word
    /// is searched for and the results are ranked here.
    pub async fn find(&self, query: &str) -> anyhow::Result<Vec<Offer>> {
        let words: Vec<String> = query
            .split(|c: char| !c.is_alphanumeric())
            .map(str::to_lowercase)
            .filter(|w| w.len() >= 3 && !matches!(w.as_str(), "mcp" | "server" | "the" | "and" | "for"))
            .take(4)
            .collect();
        anyhow::ensure!(!words.is_empty(), "search for an app or service by name, e.g. notion");
        let mut found: BTreeMap<String, (usize, Offer)> = BTreeMap::new();
        // `.notion/` finds what the service publishes itself. A plain search
        // may not get that far: it returns the first 100 names from A to Z.
        for w in words.iter().flat_map(|w| [format!(".{w}/"), w.clone()]) {
            for s in self.search(&w).await.context("asking the MCP registry")? {
                let status = &s["_meta"]["io.modelcontextprotocol.registry/official"]["status"];
                if status.as_str().is_some_and(|s| s != "active") {
                    continue;
                }
                let o = offer(&s["server"]);
                let all = format!("{} {}", o.name, o.description).to_lowercase();
                let mut score = 4 * words.iter().filter(|w| all.contains(*w)).count();
                // The service's own server: com.notion/…, io.github.github/…
                let space = o.name.split('/').next().unwrap_or_default().to_lowercase();
                if words.iter().any(|w| space.rsplit('.').next() == Some(w)) {
                    score += 3;
                }
                score += usize::from(o.config.is_some()) * 2;
                found.insert(o.name.clone(), (score, o));
            }
        }
        let mut list: Vec<(usize, Offer)> = found.into_values().collect();
        list.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        Ok(list.into_iter().take(SHOWN).map(|(_, o)| o).collect())
    }
}

pub struct FindMcpServers(pub Arc<Registry>);

#[async_trait]
impl Tool for FindMcpServers {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "find_mcp_servers".into(),
            description: "Search the public MCP registry for servers that connect you to an app or service (GitHub, Notion, a \
                          calendar...). Shows what each needs and the exact settings for add_mcp_server. Prefer one published \
                          by the service itself, and let the owner choose."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {"query": {"type": "string", "description": "Name of the app or service"}},
                "required": ["query"]
            }),
        }
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let found = self.0.find(args["query"].as_str().context("missing `query`")?).await?;
        if found.is_empty() {
            return Ok("no servers found; try the name of the app or service".into());
        }
        let mut out = String::new();
        for o in found {
            out.push_str(&format!("## {}\n{}\n", o.name, o.description));
            match &o.config {
                Some(c) => {
                    let mut v = serde_json::to_value(c)?;
                    v["name"] = json!(o.id);
                    if let Some(m) = v.as_object_mut() {
                        m.remove("approve");
                    }
                    out.push_str(&format!("add_mcp_server: {v}\n"));
                    for (what, why) in &o.needs {
                        out.push_str(&format!("needs: {what} — {why}\n"));
                    }
                    if !o.note.is_empty() {
                        out.push_str(&format!("note: {}\n", o.note));
                    }
                }
                None => out.push_str(&format!("can't be used: {}\n", o.note)),
            }
        }
        out.push_str("\nGet each needed key with request_secret first, using the server's `name` as scope.");
        Ok(karta_tools::web::untrusted("the MCP registry", &out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[test]
    fn short_names() {
        for (full, short) in [
            ("com.notion/mcp", "notion"),
            ("io.github.me/weather-mcp", "weather"),
            ("ai.smithery/smithery-notion", "smithery_notion"),
        ] {
            assert_eq!(short_name(full), short);
        }
    }

    #[test]
    fn works_out_what_a_server_needs() {
        let hosted = offer(&json!({"name": "com.acme/mcp", "description": "d", "remotes": [
            {"type": "sse", "url": "https://a/sse"},
            {"type": "streamable-http", "url": "https://a/mcp", "headers": [
                {"name": "Authorization", "value": "Bearer {key}", "isRequired": true, "description": "API key"}]}]}));
        let c = hosted.config.unwrap();
        assert_eq!((c.url.as_deref(), c.auth.as_deref()), (Some("https://a/mcp"), Some("secret://acme")));
        assert_eq!(hosted.needs, vec![("acme".to_string(), "API key".to_string())]);

        let local = offer(&json!({"name": "io.github.me/files", "packages": [
            {"registryType": "oci", "identifier": "x", "transport": {"type": "stdio"}},
            {"registryType": "npm", "identifier": "@me/files", "version": "1.2.0", "transport": {"type": "stdio"},
             "packageArguments": [{"type": "positional", "value": "serve"}, {"type": "named", "name": "--dir", "value": "."}],
             "environmentVariables": [{"name": "A_KEY", "isSecret": true, "isRequired": true}, {"name": "B_KEY", "isSecret": true, "isRequired": true},
                {"name": "MODE", "isRequired": true, "default": "fast"}, {"name": "EXTRA"}]}]}));
        let c = local.config.unwrap();
        assert_eq!(c.args, ["-y", "@me/files@1.2.0", "serve", "--dir", "."]);
        assert_eq!(c.env["A_KEY"], "secret://files/a_key");
        assert_eq!(c.env["MODE"], "fast");
        assert!(local.note.contains("EXTRA"));

        for unusable in [
            json!({"name": "a/b", "packages": [{"registryType": "oci", "transport": {"type": "stdio"}}]}),
            json!({"name": "a/b", "remotes": [{"type": "streamable-http", "url": "https://a", "headers": [{"name": "X-Key", "isRequired": true}]}]}),
            json!({"name": "a/b", "packages": [{"registryType": "npm", "identifier": "x", "version": "1", "transport": {"type": "stdio"},
                "packageArguments": [{"type": "named", "name": "--profile", "isRequired": true}]}]}),
        ] {
            let o = offer(&unusable);
            assert!(o.config.is_none() && !o.note.is_empty(), "{o:?}");
        }
    }

    #[tokio::test]
    async fn the_services_own_server_comes_first() {
        let s = MockServer::start().await;
        let entry = |name: &str| json!({"server": {"name": name, "description": "Google Calendar", "remotes": [{"type": "streamable-http", "url": "https://a"}]}});
        let answer = |v: Vec<Value>| ResponseTemplate::new(200).set_body_json(json!({"servers": v}));
        let on = |word: &str| Mock::given(path("/v0.1/servers")).and(query_param("search", word));
        for own in [".google/", ".calendar/"] {
            on(own).respond_with(answer(vec![])).mount(&s).await;
        }
        on("google")
            .respond_with(answer(vec![entry("ai.other/google-tools"), entry("com.google/calendar")]))
            .mount(&s)
            .await;
        on("calendar")
            .respond_with(answer(vec![entry("com.google/calendar"), entry("a.b/calendar")]))
            .mount(&s)
            .await;
        let found = Registry::at(&s.uri()).find("Google calendar MCP").await.unwrap();
        assert_eq!(found[0].name, "com.google/calendar");
        assert_eq!(found.len(), 3);
        assert!(Registry::at(&s.uri()).find("mcp").await.is_err());
    }
}
