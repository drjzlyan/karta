//! File tools confined to the workspace.

use std::path::{Component, Path, PathBuf};

use anyhow::{Context, bail};
use async_trait::async_trait;
use karta_core::{Risk, Tool, ToolCtx, ToolSpec};
use serde_json::{Value, json};

use crate::arg_str;

const MAX_READ: usize = 200_000;

/// Resolve `p` (relative to the workspace, or absolute inside it) and make
/// sure neither `..` nor symlinks lead outside the workspace.
pub fn confine(workspace: &Path, p: &str) -> anyhow::Result<PathBuf> {
    let ws =
        workspace.canonicalize().with_context(|| format!("workspace {} missing", workspace.display()))?;
    let candidate = if Path::new(p).is_absolute() { PathBuf::from(p) } else { ws.join(p) };

    // Lexical normalization first (handles paths that don't exist yet).
    let mut norm = PathBuf::new();
    for c in candidate.components() {
        match c {
            Component::ParentDir => {
                if !norm.pop() {
                    bail!("path escapes the workspace: {p}");
                }
            }
            Component::CurDir => {}
            other => norm.push(other),
        }
    }

    // Then resolve symlinks on the longest existing prefix. `symlink_metadata`
    // (not `exists`) so a dangling symlink counts as existing: writing through
    // one would create its target outside the workspace.
    let mut existing = norm.as_path();
    let mut rest = Vec::new();
    while existing.symlink_metadata().is_err() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_os_string());
                existing = parent;
            }
            _ => break,
        }
    }
    let mut real = existing.canonicalize().with_context(|| format!("{p} is a broken symlink"))?;
    for name in rest.into_iter().rev() {
        real.push(name);
    }
    if !real.starts_with(&ws) {
        bail!("path is outside the workspace ({}): {p}", ws.display());
    }
    Ok(real)
}

/// A file in `folder`, unless it or a folder on the way is hidden (`.env`,
/// `.git`), also when a link with a harmless name leads there.
pub fn visible(folder: &Path, name: &str) -> Option<PathBuf> {
    let file = confine(folder, name).ok().filter(|f| f.is_file())?;
    let real = file.strip_prefix(folder.canonicalize().ok()?).ok()?;
    let hidden = |p: &Path| p.components().any(|c| c.as_os_str().as_encoded_bytes().starts_with(b"."));
    (!hidden(Path::new(name)) && !hidden(real)).then_some(file)
}

fn rel(ws: &Path, p: &Path) -> String {
    let ws = ws.canonicalize().unwrap_or_else(|_| ws.to_path_buf());
    p.strip_prefix(&ws).map(|r| r.display().to_string()).unwrap_or_else(|_| p.display().to_string())
}

pub struct ReadFile;

#[async_trait]
impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "Read a text file from the workspace. Optional 1-based line range.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace"},
                    "start_line": {"type": "integer"},
                    "end_line": {"type": "integer"}
                },
                "required": ["path"]
            }),
        }
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let path = confine(&ctx.workspace, arg_str(&args, "path")?)?;
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("reading {}", rel(&ctx.workspace, &path)))?;
        let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
        let end = args["end_line"].as_u64().map(|e| e as usize);
        let mut out = String::new();
        for (i, line) in text.lines().enumerate().skip(start - 1) {
            if end.is_some_and(|e| i + 1 > e) || out.len() > MAX_READ {
                break;
            }
            out.push_str(&format!("{:>5}\t{line}\n", i + 1));
        }
        if out.is_empty() {
            out = "(empty)".into();
        }
        Ok(out)
    }
}

pub struct WriteFile;

#[async_trait]
impl Tool for WriteFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_file".into(),
            description: "Create or overwrite a file in the workspace (parent dirs are created).".into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}, "content": {"type": "string"}},
                "required": ["path", "content"]
            }),
        }
    }

    fn output(&self) -> karta_core::Output {
        karta_core::Output::Own
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let path = confine(&ctx.workspace, arg_str(&args, "path")?)?;
        let content = arg_str(&args, "content")?;
        ctx.authorize("write_file", format!("write {}", rel(&ctx.workspace, &path)), Risk::Low).await?;
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        tokio::fs::write(&path, content).await?;
        Ok(format!("wrote {} ({} bytes)", rel(&ctx.workspace, &path), content.len()))
    }
}

pub struct EditFile;

#[async_trait]
impl Tool for EditFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit_file".into(),
            description: "Replace exactly one occurrence of old_text with new_text in a workspace file. \
                          Include enough context in old_text to make it unique."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "old_text": {"type": "string"},
                    "new_text": {"type": "string"}
                },
                "required": ["path", "old_text", "new_text"]
            }),
        }
    }

    fn output(&self) -> karta_core::Output {
        karta_core::Output::Own
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let path = confine(&ctx.workspace, arg_str(&args, "path")?)?;
        let old = arg_str(&args, "old_text")?;
        let new = arg_str(&args, "new_text")?;
        if old.is_empty() {
            bail!("old_text must not be empty");
        }
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("reading {}", rel(&ctx.workspace, &path)))?;
        match text.matches(old).count() {
            0 => bail!("old_text not found in {}", rel(&ctx.workspace, &path)),
            1 => {}
            n => bail!("old_text occurs {n} times in {}; add more context", rel(&ctx.workspace, &path)),
        }
        ctx.authorize("edit_file", format!("edit {}", rel(&ctx.workspace, &path)), Risk::Low).await?;
        tokio::fs::write(&path, text.replacen(old, new, 1)).await?;
        Ok(format!("edited {}", rel(&ctx.workspace, &path)))
    }
}

pub struct ListDir;

#[async_trait]
impl Tool for ListDir {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_dir".into(),
            description: "List a workspace directory (dirs end with /).".into(),
            parameters: json!({"type": "object", "properties": {"path": {"type": "string", "default": "."}}}),
        }
    }

    async fn call(&self, ctx: &ToolCtx, args: Value) -> anyhow::Result<String> {
        let path = confine(&ctx.workspace, args["path"].as_str().unwrap_or("."))?;
        let mut rd = tokio::fs::read_dir(&path).await?;
        let mut names = Vec::new();
        while let Some(e) = rd.next_entry().await? {
            let mut n = e.file_name().to_string_lossy().to_string();
            if e.file_type().await?.is_dir() {
                n.push('/');
            }
            names.push(n);
        }
        names.sort();
        Ok(if names.is_empty() { "(empty)".into() } else { names.join("\n") })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confine_blocks_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        assert!(confine(ws, "a/b.txt").is_ok());
        assert!(confine(ws, "a/../b.txt").is_ok());
        assert!(confine(ws, "../x").is_err());
        assert!(confine(ws, "/etc/passwd").is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc", ws.join("link")).unwrap();
            assert!(confine(ws, "link/passwd").is_err());
            std::os::unix::fs::symlink("/tmp/karta-does-not-exist-yet", ws.join("dangling")).unwrap();
            assert!(confine(ws, "dangling").is_err());
            assert!(confine(ws, "dangling/x").is_err());
        }
    }
}
