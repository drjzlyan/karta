//! Finding skills other people published, and installing one.
//!
//! The search is skills.sh, a public directory. The files come from the
//! skill's GitHub repository, at one fixed commit, so what the owner approves
//! is what gets installed.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_core::{Risk, Tool, ToolCtx, ToolSpec};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{SkillStore, parse, valid_name};

const MAX_BYTES: u64 = 8_000_000;
const MAX_FILES: usize = 200;
/// How many skills of one repository to open while looking for a name.
const MAX_OPENED: usize = 60;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Found {
    /// `owner/repository/skill`
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub installs: u64,
}

/// A skill as published, not installed yet.
#[derive(Debug)]
pub struct Published {
    pub name: String,
    pub description: String,
    pub body: String,
    pub files: Vec<(PathBuf, String)>,
    /// Files that aren't text, such as fonts and pictures.
    pub binary: Vec<(PathBuf, Vec<u8>)>,
    /// Where to read it before installing.
    pub link: String,
}

pub struct Directory {
    http: reqwest::Client,
    search: String,
    api: String,
    raw: String,
}

impl Default for Directory {
    fn default() -> Self {
        Self::at("https://skills.sh", "https://api.github.com", "https://raw.githubusercontent.com")
    }
}

impl Directory {
    pub fn at(search: &str, api: &str, raw: &str) -> Self {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .user_agent("karta")
            .build()
            .expect("http client");
        Self { http, search: search.into(), api: api.into(), raw: raw.into() }
    }

    async fn json(&self, url: Url) -> anyhow::Result<Value> {
        let r = self.http.get(url.clone()).send().await.with_context(|| format!("asking {url}"))?;
        if matches!(r.status().as_u16(), 403 | 429) {
            bail!("{} allows no more requests for now; try again in an hour", url.host_str().unwrap_or("it"));
        }
        Ok(r.error_for_status()?.json().await?)
    }

    pub async fn find(&self, query: &str) -> anyhow::Result<Vec<Found>> {
        let url =
            Url::parse_with_params(&format!("{}/api/search", self.search), [("q", query), ("limit", "8")])?;
        let v = self.json(url).await.context("searching for skills")?;
        serde_json::from_value(v["skills"].clone()).context("unexpected answer from the skills directory")
    }

    async fn file(&self, repo: &str, commit: &str, path: &str) -> anyhow::Result<Vec<u8>> {
        let mut url = Url::parse(&format!("{}/{repo}/{commit}", self.raw))?;
        url.path_segments_mut().ok().context("bad address")?.extend(path.split('/'));
        Ok(self.http.get(url).send().await?.error_for_status()?.bytes().await?.to_vec())
    }

    /// Download a skill without installing it. `id` is `owner/repository/skill`.
    pub async fn get(&self, id: &str) -> anyhow::Result<Published> {
        let parts: Vec<&str> = id.split('/').collect();
        let plain = |p: &&str| {
            !p.is_empty()
                && !p.starts_with('.')
                && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        };
        let [owner, name, skill] = parts[..] else { bail!("`{id}`: use an id from find_skills") };
        if !parts.iter().all(plain) {
            bail!("`{id}`: use an id from find_skills");
        }
        let repo = format!("{owner}/{name}");
        let commits = self.json(format!("{}/repos/{repo}/commits?per_page=1", self.api).parse()?).await?;
        let commit = commits[0]["sha"].as_str().with_context(|| format!("{repo} is empty"))?.to_string();
        let tree =
            self.json(format!("{}/repos/{repo}/git/trees/{commit}?recursive=1", self.api).parse()?).await?;
        // Plain files only: no links and no submodules.
        let files: Vec<(&str, u64)> = tree["tree"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|t| t["type"] == "blob" && t["mode"] != "120000")
            .filter_map(|t| Some((t["path"].as_str()?, t["size"].as_u64().unwrap_or(0))))
            .collect();

        // The folder usually has the skill's name, but only SKILL.md decides.
        let mut folders: Vec<&str> = files
            .iter()
            .filter_map(|(p, _)| p.strip_suffix("SKILL.md"))
            .filter(|d| d.is_empty() || d.ends_with('/'))
            .collect();
        folders.sort_by_key(|d| {
            let last = d.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
            if last == skill { 0 } else { 1 + usize::from(last.is_empty() || !skill.contains(last)) }
        });
        for dir in folders.into_iter().take(MAX_OPENED) {
            let raw = self.file(&repo, &commit, &format!("{dir}SKILL.md")).await?;
            let Ok((name, description, body)) = parse(&String::from_utf8_lossy(&raw)) else { continue };
            let last = dir.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
            if name != skill && last != skill {
                continue;
            }
            if !valid_name(&name) {
                bail!("the skill has a name Karta can't use: `{name}`");
            }
            let mut p = Published {
                name,
                description,
                body,
                files: vec![],
                binary: vec![],
                link: format!("https://github.com/{repo}/tree/{commit}/{}", dir.trim_end_matches('/')),
            };
            // A skill at the top of a repository owns only its own folders,
            // not everything that happens to be there.
            let mine: Vec<(&str, u64)> = files
                .iter()
                .filter_map(|(p, n)| Some((p.strip_prefix(dir)?, *n)))
                .filter(|(p, _)| *p != "SKILL.md")
                .filter(|(p, _)| {
                    !dir.is_empty() || ["scripts/", "references/", "assets/"].iter().any(|d| p.starts_with(d))
                })
                .collect();
            if mine.len() > MAX_FILES || mine.iter().map(|(_, n)| n).sum::<u64>() > MAX_BYTES {
                bail!("this skill is too large to install ({} files): {}", mine.len(), p.link);
            }
            for (rel, _) in mine {
                let path = Path::new(rel);
                if !path.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
                    bail!("the skill has a file with a strange name: {rel}");
                }
                match String::from_utf8(self.file(&repo, &commit, &format!("{dir}{rel}")).await?) {
                    Ok(text) => p.files.push((path.into(), text)),
                    Err(e) => p.binary.push((path.into(), e.into_bytes())),
                }
            }
            return Ok(p);
        }
        bail!("{repo} has no skill called `{skill}`")
    }
}

impl SkillStore {
    /// Install a published skill. Never replaces one that is already there.
    pub fn install(&self, p: &Published) -> anyhow::Result<PathBuf> {
        if self.all().iter().any(|s| s.name == p.name) {
            bail!("there is already a skill called `{}`; remove it first to install this one", p.name);
        }
        for (path, bytes) in &p.binary {
            let to = self.dir.join(&p.name).join(path);
            std::fs::create_dir_all(to.parent().context("bad path")?)?;
            std::fs::write(to, bytes)?;
        }
        self.save(&p.name, &p.description, &p.body, &p.files)
    }
}

pub struct FindSkills(pub Arc<Directory>);

#[async_trait]
impl Tool for FindSkills {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "find_skills".into(),
            description: "Search a public directory for skills (instructions other people wrote for a kind of task, such as \
                          \"seo audit\" or \"pdf forms\"). Use it when none of your skills covers a task. Install one with \
                          install_skill."
                .into(),
            parameters: json!({"type": "object", "properties": {"query": {"type": "string"}}, "required": ["query"]}),
        }
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let q = args["query"].as_str().filter(|q| !q.trim().is_empty()).context("missing `query`")?;
        let found = self.0.find(q).await?;
        if found.is_empty() {
            return Ok("no skills found; try other words".into());
        }
        let lines: Vec<String> = found
            .iter()
            .map(|f| format!("- {} — id {}, installed {} times", f.name, f.id, f.installs))
            .collect();
        Ok(karta_tools::web::untrusted("the skills directory", &lines.join("\n")))
    }
}

pub struct InstallSkill {
    pub store: Arc<SkillStore>,
    pub dir: Arc<Directory>,
}

#[async_trait]
impl Tool for InstallSkill {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "install_skill".into(),
            description:
                "Install a skill found with find_skills. The owner sees what is in it and approves it first."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {"id": {"type": "string", "description": "owner/repository/skill, from find_skills"}},
                "required": ["id"]
            }),
        }
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let id = args["id"].as_str().context("missing `id`")?;
        let p = self.dir.get(id).await?;
        let mut what = format!(
            "install skill `{}`, written by someone else: {}\nRead it here: {}\n\n{}",
            p.name, p.description, p.link, p.body
        );
        for (path, text) in &p.files {
            what.push_str(&format!("\n\n--- {} ---\n{text}", path.display()));
        }
        for (path, bytes) in &p.binary {
            what.push_str(&format!("\n\n--- {} (not text, {} bytes) ---", path.display(), bytes.len()));
        }
        ctx.authorize("install_skill", what, Risk::High).await?;
        self.store.install(&p)?;
        Ok(format!("installed `{}`. Open it with use_skill.", p.name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn serve(s: &MockServer, at: &str, r: ResponseTemplate) {
        Mock::given(method("GET")).and(path(at)).respond_with(r).mount(s).await;
    }

    #[tokio::test]
    async fn finds_and_installs_a_skill_at_one_commit() {
        let s = MockServer::start().await;
        let ok = |v: Value| ResponseTemplate::new(200).set_body_json(v);
        let text = |t: &str| ResponseTemplate::new(200).set_body_string(t);
        serve(
            &s,
            "/api/search",
            ok(json!({"skills": [{"id": "o/r/seo-audit", "name": "seo-audit", "installs": 5}]})),
        )
        .await;
        serve(&s, "/repos/o/r/commits", ok(json!([{"sha": "abc"}]))).await;
        let blob = |p: &str, mode: &str| json!({"path": p, "type": "blob", "mode": mode, "size": 10});
        // The folder is called differently from the skill.
        serve(
            &s,
            "/repos/o/r/git/trees/abc",
            ok(json!({"tree": [blob("README.md", "100644"), blob("skills/other/SKILL.md", "100644"),
                blob("skills/audit/SKILL.md", "100644"), blob("skills/audit/scripts/a b.py", "100755"),
                blob("skills/audit/logo.png", "100644"), blob("skills/audit/passwd", "120000")]})),
        )
        .await;
        serve(&s, "/o/r/abc/skills/other/SKILL.md", text("---\nname: other\ndescription: d\n---\nno")).await;
        serve(
            &s,
            "/o/r/abc/skills/audit/SKILL.md",
            text("---\nname: seo-audit\ndescription: Checks pages\n---\nDO IT"),
        )
        .await;
        serve(&s, "/o/r/abc/skills/audit/scripts/a%20b.py", text("print(1)")).await;
        serve(
            &s,
            "/o/r/abc/skills/audit/logo.png",
            ResponseTemplate::new(200).set_body_bytes([0xff, 0xfe, 0x00]),
        )
        .await;

        let d = Directory::at(&s.uri(), &s.uri(), &s.uri());
        let id = d.find("seo").await.unwrap()[0].id.clone();
        let p = d.get(&id).await.unwrap();
        assert_eq!((p.name.as_str(), p.body.as_str()), ("seo-audit", "DO IT"));
        assert_eq!(p.files, vec![(PathBuf::from("scripts/a b.py"), "print(1)".to_string())]);
        assert_eq!(p.binary[0].0, PathBuf::from("logo.png"));
        assert!(p.link.contains("/abc/"));

        let dir = tempfile::tempdir().unwrap();
        let store = SkillStore::new(dir.path(), BTreeMap::new());
        store.install(&p).unwrap();
        assert!(dir.path().join("seo-audit/scripts/a b.py").is_file());
        assert_eq!(std::fs::read(dir.path().join("seo-audit/logo.png")).unwrap(), [0xff, 0xfe, 0x00]);
        assert!(store.install(&p).is_err(), "never replaces a skill");
        for bad in ["o/r", "o/r/..", "../r/x", "o/r/nope"] {
            assert!(d.get(bad).await.is_err(), "{bad}");
        }
    }
}
