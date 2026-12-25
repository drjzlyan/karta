//! Standard Agent Skills: folders with a `SKILL.md` (YAML front matter with
//! `name` and `description`, then instructions) and optional extra files.
//!
//! Only names and descriptions go into the prompt. The agent opens a skill
//! with `use_skill` when a task needs it, and saves what it learned with
//! `save_skill` (the owner approves each save, because skills shape every
//! later turn).

pub mod find;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_core::hooks::PromptSection;
use karta_core::{Risk, Tool, ToolCtx, ToolRegistry, ToolSpec};
use serde::Deserialize;
use serde_json::{Value, json};

const BUILTIN: &[&str] =
    &[include_str!("../builtin/browser.md"), include_str!("../builtin/writing-skills.md")];
const MAX_FILE: usize = 100_000;

#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub body: String,
    /// `None` for built-in skills.
    pub dir: Option<PathBuf>,
}

#[derive(Deserialize)]
struct FrontMatter {
    name: String,
    description: String,
}

pub fn parse(raw: &str) -> anyhow::Result<(String, String, String)> {
    let raw = raw.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let rest = raw.strip_prefix("---\n").context("SKILL.md must start with `---` front matter")?;
    let (yaml, body) = rest.split_once("\n---").context("front matter is not closed with `---`")?;
    let fm: FrontMatter =
        serde_yaml_ng::from_str(yaml).context("front matter needs `name` and `description`")?;
    if fm.description.trim().is_empty() {
        bail!("`description` is empty");
    }
    Ok((fm.name, fm.description.split_whitespace().collect::<Vec<_>>().join(" "), body.trim().to_string()))
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !n.starts_with('-')
}

pub struct SkillStore {
    dir: PathBuf,
    /// agent → the only skills it sees (no entry or empty = all).
    allow: BTreeMap<String, Vec<String>>,
}

impl SkillStore {
    pub fn new(dir: impl Into<PathBuf>, allow: BTreeMap<String, Vec<String>>) -> Arc<Self> {
        Arc::new(Self { dir: dir.into(), allow })
    }

    /// All skills, read fresh so new folders work without a restart. A folder
    /// with the name of a built-in skill replaces it.
    pub fn all(&self) -> Vec<Skill> {
        let mut out: BTreeMap<String, Skill> = BTreeMap::new();
        for raw in BUILTIN {
            if let Ok((name, description, body)) = parse(raw) {
                out.insert(name.clone(), Skill { name, description, body, dir: None });
            }
        }
        for e in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let dir = e.path();
            let Ok(raw) = std::fs::read_to_string(dir.join("SKILL.md")) else { continue };
            match parse(&raw) {
                Ok((name, description, body)) => {
                    out.insert(name.clone(), Skill { name, description, body, dir: Some(dir) });
                }
                Err(e) => tracing::warn!("skipping skill {}: {e:#}", dir.display()),
            }
        }
        out.into_values().collect()
    }

    pub fn for_agent(&self, agent: &str) -> Vec<Skill> {
        let allow = self.allow.get(agent).filter(|a| !a.is_empty());
        self.all()
            .into_iter()
            .filter(|s| allow.is_none_or(|a| a.contains(&s.name) || s.dir.is_none()))
            .collect()
    }

    pub fn save(
        &self,
        name: &str,
        description: &str,
        body: &str,
        files: &[(PathBuf, String)],
    ) -> anyhow::Result<PathBuf> {
        if !valid_name(name) {
            bail!("`{name}`: use lowercase letters, digits and dashes");
        }
        let dir = self.folder(name).unwrap_or_else(|| self.dir.join(name));
        std::fs::create_dir_all(&dir)?;
        let front = serde_yaml_ng::to_string(&json!({"name": name, "description": description}))?;
        for (rel, text) in files {
            let p = dir.join(rel);
            std::fs::create_dir_all(p.parent().context("bad path")?)?;
            std::fs::write(p, text)?;
        }
        // SKILL.md last: the skill only becomes visible once it is complete.
        std::fs::write(dir.join("SKILL.md"), format!("---\n{front}---\n{}\n", body.trim()))?;
        Ok(dir)
    }
}

impl SkillStore {
    /// The folder of an installed (not built-in) skill.
    pub fn folder(&self, name: &str) -> Option<PathBuf> {
        self.all().into_iter().find(|s| s.name == name)?.dir
    }

    /// Extra files of an installed skill, relative to its folder.
    pub fn files(&self, name: &str) -> Vec<String> {
        self.folder(name).map(|d| list_files(&d)).unwrap_or_default()
    }

    /// Take a skill out of use. Its folder is kept in `.removed/`.
    pub fn remove(&self, name: &str) -> anyhow::Result<()> {
        let dir = self.folder(name).with_context(|| format!("`{name}` is not an installed skill"))?;
        let bin = self.dir.join(".removed");
        std::fs::create_dir_all(&bin)?;
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis();
        std::fs::rename(dir, bin.join(format!("{name}-{stamp}")))?;
        Ok(())
    }
}

impl PromptSection for SkillStore {
    fn section(&self, agent: &str) -> String {
        let skills = self.for_agent(agent);
        if skills.is_empty() {
            return String::new();
        }
        let mut s = String::from("Skills (open one with use_skill before doing a task it covers):\n");
        for k in skills {
            let d: String = k.description.chars().take(300).collect();
            s.push_str(&format!("- {}: {d}\n", k.name));
        }
        s
    }
}

fn list_files(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let (p, Ok(t)) = (e.path(), e.file_type()) else { continue };
            if out.len() >= 100 || t.is_symlink() {
                continue;
            }
            if t.is_dir() {
                walk(root, &p, out);
            } else if p != root.join("SKILL.md") {
                out.push(p.strip_prefix(root).unwrap_or(&p).display().to_string());
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

pub struct UseSkill(pub Arc<SkillStore>);

#[async_trait]
impl Tool for UseSkill {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "use_skill".into(),
            description: "Open a skill: returns its instructions and a list of its extra files. Pass `file` to read one of those.".into(),
            parameters: json!({
                "type": "object",
                "properties": {"name": {"type": "string"}, "file": {"type": "string"}},
                "required": ["name"]
            }),
        }
    }

    // The owner approved every skill, and the agent is meant to follow it.
    fn output(&self) -> karta_core::Output {
        karta_core::Output::Own
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let name = args["name"].as_str().context("missing `name`")?;
        let skills = self.0.for_agent(&ctx.agent);
        let skill = skills.iter().find(|s| s.name == name).with_context(|| {
            format!(
                "no skill `{name}`. Available: {}",
                skills.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", ")
            )
        })?;
        if let Some(file) = args["file"].as_str().filter(|f| !f.is_empty()) {
            let dir = skill.dir.as_ref().context("this skill has no extra files")?.canonicalize()?;
            let p =
                dir.join(file).canonicalize().with_context(|| format!("no file `{file}` in this skill"))?;
            if !p.starts_with(&dir) {
                bail!("`{file}` is outside the skill folder");
            }
            return Ok(std::fs::read_to_string(p)?);
        }
        let mut out = skill.body.clone();
        if let Some(dir) = &skill.dir {
            let files = list_files(dir);
            if !files.is_empty() {
                out.push_str(&format!(
                    "\n\n[Folder: {} (read-only)\nFiles: {}]",
                    dir.display(),
                    files.join(", ")
                ));
            }
        }
        Ok(out)
    }
}

pub struct SaveSkill(pub Arc<SkillStore>);

#[async_trait]
impl Tool for SaveSkill {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "save_skill".into(),
            description: "Create or replace a reusable skill from something you worked out. The owner approves it. Open the \
                          `writing-skills` skill first."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "lowercase-with-dashes"},
                    "description": {"type": "string", "description": "What it does and when to use it"},
                    "instructions": {"type": "string", "description": "Markdown body of SKILL.md"},
                    "files": {"type": "object", "description": "Optional extra files: relative path → text", "additionalProperties": {"type": "string"}}
                },
                "required": ["name", "description", "instructions"]
            }),
        }
    }

    fn output(&self) -> karta_core::Output {
        karta_core::Output::Own
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let get = |k: &str| {
            args[k].as_str().filter(|s| !s.trim().is_empty()).with_context(|| format!("missing `{k}`"))
        };
        let (name, description, body) = (get("name")?, get("description")?, get("instructions")?);
        if !valid_name(name) {
            bail!("`{name}`: use lowercase letters, digits and dashes");
        }
        let mut files = Vec::new();
        for (path, text) in args["files"].as_object().into_iter().flatten() {
            let rel = PathBuf::from(path);
            if !rel.components().all(|c| matches!(c, std::path::Component::Normal(_)))
                || rel == Path::new("SKILL.md")
            {
                bail!("`{path}` is not a plain relative path");
            }
            files.push((rel, text.as_str().context("file contents must be strings")?.to_string()));
        }
        if body.len() + files.iter().map(|(_, t)| t.len()).sum::<usize>() > MAX_FILE {
            bail!("skill is too large (max {MAX_FILE} bytes)");
        }
        let secrets = ctx.secrets.values_for_redaction().await;
        let everything = files.iter().fold(format!("{description}\n{body}"), |acc, (_, t)| acc + "\n" + t);
        if karta_core::secret::redact(&everything, &secrets) != everything {
            bail!("the skill contains a secret value; refer to it by handle (secret://name) instead");
        }
        let verb = if self.0.all().iter().any(|s| s.name == name) { "replace" } else { "add" };
        let mut summary = format!("{verb} skill `{name}`: {description}\n\n{body}");
        for (p, t) in &files {
            summary.push_str(&format!("\n\n--- {} ---\n{t}", p.display()));
        }
        ctx.authorize("save_skill", summary, Risk::High).await?;
        let dir = self.0.save(name, description, body, &files)?;
        Ok(format!("saved in {}. It is available from the next message on.", dir.display()))
    }
}

pub fn register(reg: &mut ToolRegistry, store: Arc<SkillStore>) {
    reg.register(Arc::new(UseSkill(store.clone())));
    let dir = Arc::new(find::Directory::default());
    reg.register(Arc::new(find::FindSkills(dir.clone())));
    reg.register(Arc::new(find::InstallSkill { store: store.clone(), dir }));
    reg.register(Arc::new(SaveSkill(store)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use karta_core::guard::{Action, AllowAll, Decision, Guard};
    use karta_core::secret::{SecretMeta, SecretStore};
    use secrecy::SecretString;

    struct OneSecret;
    #[async_trait]
    impl SecretStore for OneSecret {
        async fn resolve(&self, _: &str, _: &str) -> anyhow::Result<SecretString> {
            bail!("no")
        }
        async fn put(&self, _: &str, _: SecretString, _: Vec<String>) -> anyhow::Result<()> {
            Ok(())
        }
        async fn list(&self) -> anyhow::Result<Vec<SecretMeta>> {
            Ok(vec![])
        }
        async fn remove(&self, _: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn values_for_redaction(&self) -> Vec<SecretString> {
            vec![SecretString::from("sk-verysecret".to_string())]
        }
    }

    struct DenyHigh;
    #[async_trait]
    impl Guard for DenyHigh {
        async fn check(&self, a: &Action) -> Decision {
            if a.risk == Risk::High { Decision::Deny("no".into()) } else { Decision::Allow }
        }
    }

    fn ctx(guard: Arc<dyn Guard>) -> ToolCtx {
        ToolCtx {
            agent: "a".into(),
            workspace: std::env::temp_dir(),
            guard,
            secrets: Arc::new(OneSecret),
            notifier: Arc::new(karta_core::notify::StderrNotifier),
            origin: None,
            notes: Default::default(),
            seen: Default::default(),
        }
    }

    #[test]
    fn parses_standard_front_matter() {
        let (n, d, b) = parse(
            "---\nname: pdf\ndescription: >\n  Fill PDFs.\n  Use for forms.\nlicense: MIT\n---\n# Hi\n",
        )
        .unwrap();
        assert_eq!((n.as_str(), d.as_str(), b.as_str()), ("pdf", "Fill PDFs. Use for forms.", "# Hi"));
        assert!(parse("# no front matter").is_err());
    }

    #[tokio::test]
    async fn save_then_use_and_only_names_in_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let store = SkillStore::new(dir.path(), BTreeMap::new());
        let args = json!({"name": "deploy", "description": "Deploy: use when shipping", "instructions": "STEP ONE",
            "files": {"scripts/go.sh": "echo go"}});
        // The owner can say no, and then nothing is written.
        assert!(SaveSkill(store.clone()).call(&ctx(Arc::new(DenyHigh)), args.clone()).await.is_err());
        assert!(!dir.path().join("deploy").exists());

        let c = ctx(Arc::new(AllowAll));
        SaveSkill(store.clone()).call(&c, args).await.unwrap();
        let section = store.section("a");
        assert!(section.contains("deploy: Deploy: use when") && !section.contains("STEP ONE"));
        let out = UseSkill(store.clone()).call(&c, json!({"name": "deploy"})).await.unwrap();
        assert!(out.contains("STEP ONE") && out.contains("scripts/go.sh"));
        let f = UseSkill(store.clone())
            .call(&c, json!({"name": "deploy", "file": "scripts/go.sh"}))
            .await
            .unwrap();
        assert_eq!(f, "echo go");
        assert!(
            UseSkill(store.clone())
                .call(&c, json!({"name": "deploy", "file": "../../etc/passwd"}))
                .await
                .is_err()
        );

        for bad in [
            json!({"name": "../x", "description": "d", "instructions": "i"}),
            json!({"name": "x", "description": "d", "instructions": "use sk-verysecret"}),
            json!({"name": "x", "description": "d", "instructions": "i", "files": {"../y": "z"}}),
        ] {
            assert!(SaveSkill(store.clone()).call(&c, bad).await.is_err());
        }
    }

    #[test]
    fn allowlist_limits_an_agent() {
        let dir = tempfile::tempdir().unwrap();
        let store = SkillStore::new(dir.path(), [("a".to_string(), vec!["one".to_string()])].into());
        store.save("one", "d", "b", &[]).unwrap();
        store.save("two", "d", "b", &[]).unwrap();
        assert!(!store.for_agent("a").iter().any(|s| s.name == "two"));
        assert!(store.for_agent("b").iter().any(|s| s.name == "two"));
        assert!(store.for_agent("a").iter().any(|s| s.name == "browser"));
    }
}
