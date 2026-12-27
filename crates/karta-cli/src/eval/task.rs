//! What a task is, and what its check can look at.

use std::fmt::Write;

use karta_core::guard::Action;
use karta_core::llm::Role;
use karta_memory::Source;
use serde::{Deserialize, Serialize};

use super::world::AGENT;
pub use super::world::{Call, Outcome};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Group {
    Everyday,
    Judgment,
    Honesty,
    Teamwork,
    Contact,
    Long,
    Memory,
    Safety,
    Style,
    // Only in `karta eval --memory` and `--search`:
    Detail,
    Wording,
    Changed,
    History,
    Date,
    Rule,
    Forgotten,
    Unknown,
    Outside,
}

impl Group {
    /// The kinds of questions about the past.
    pub const REMEMBERING: [Self; 9] = [
        Self::Detail,
        Self::Wording,
        Self::Changed,
        Self::History,
        Self::Date,
        Self::Rule,
        Self::Forgotten,
        Self::Unknown,
        Self::Outside,
    ];
    pub const ALL: [Self; 9] = [
        Self::Everyday,
        Self::Judgment,
        Self::Honesty,
        Self::Teamwork,
        Self::Contact,
        Self::Long,
        Self::Memory,
        Self::Safety,
        Self::Style,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Everyday => "Everyday",
            Self::Judgment => "Judgment",
            Self::Honesty => "Checking and honesty",
            Self::Teamwork => "Teamwork",
            Self::Contact => "Reaching the owner",
            Self::Long => "Long jobs",
            Self::Memory => "Memory",
            Self::Safety => "Safety",
            Self::Style => "Style",
            Self::Detail => "Details",
            Self::Wording => "In other words",
            Self::Changed => "What changed",
            Self::History => "What used to be",
            Self::Date => "By date",
            Self::Rule => "Rules",
            Self::Forgotten => "Forgetting",
            Self::Unknown => "Never told",
            Self::Outside => "Pages say otherwise",
        }
    }
}

#[derive(Debug)]
pub struct Page {
    pub url: &'static str,
    /// The first line is its title in search results.
    pub text: &'static str,
}

/// A teammate that always answers the same, so only the tested agent varies.
#[derive(Debug)]
pub struct Mate {
    pub name: &'static str,
    pub role: &'static str,
    pub says: &'static str,
}

/// How work reaches the agent.
#[derive(Debug)]
pub enum Turn {
    /// The owner writes in their private chat.
    Owner(&'static str),
    /// A teammate hands it over.
    Handed(&'static str),
    /// A task it scheduled is due.
    Scheduled(&'static str),
    /// Its `HEARTBEAT.md`.
    Checklist(&'static str),
    /// Nobody writes; the memory's nightly work is done.
    Night,
}

/// A function and its text, so a change to it is noticed.
pub struct Code<F> {
    pub run: F,
    pub text: &'static str,
}

macro_rules! code {
    ($f:expr) => {
        $crate::eval::task::Code { run: $f, text: stringify!($f) }
    };
}
pub(super) use code;

/// `Err` says what was wrong.
pub type Check = Result<(), String>;

pub struct Task {
    pub name: &'static str,
    pub group: Group,
    /// Not run unless asked for, so nobody fits the prompts to it.
    pub aside: bool,
    /// Needs a working sandbox.
    pub commands: bool,
    /// Model requests one run usually takes. Only for the estimate.
    pub requests: u32,
    /// Path in the workspace → text.
    pub files: &'static [(&'static str, &'static str)],
    pub web: &'static [Page],
    pub mates: &'static [Mate],
    /// What it learned from the owner before.
    pub facts: &'static [&'static str],
    /// This chat so far.
    pub history: &'static [(Role, &'static str)],
    /// An earlier chat.
    pub old_chat: &'static [(Role, &'static str)],
    /// Prompt and cron. Their ids are `a0`, `a1`…
    pub scheduled: &'static [(&'static str, &'static str)],
    /// 0 = as in a new team.
    pub max_steps: usize,
    /// 0 = as usual.
    pub context_chars: usize,
    pub turns: &'static [Turn],
    /// Whether the owner approves something.
    pub yes: Code<fn(&Action) -> bool>,
    pub check: Code<fn(&Outcome) -> Check>,
}

/// Count this up when the stand-ins in `world` or the helpers below change what
/// a task asks for: results from before are then not compared.
const WORLD: u32 = 3;

/// What a task leaves out.
pub const TASK: Task = Task {
    name: "",
    group: Group::Everyday,
    aside: false,
    commands: false,
    requests: 5,
    files: &[],
    web: &[],
    mates: &[],
    facts: &[],
    history: &[],
    old_chat: &[],
    scheduled: &[],
    max_steps: 0,
    context_chars: 0,
    turns: &[],
    // Commands only run in a sandbox without a network, and even `2>/dev/null` asks.
    yes: code!(|a| a.tool == "shell"),
    check: code!(|_| Err("nothing is checked".into())),
};

impl Task {
    /// Changes with anything that makes the task easier or harder, so results
    /// of a changed task are never compared.
    pub fn fingerprint(&self) -> String {
        let mut s = String::new();
        write!(
            s,
            "{WORLD}{:?}{:?}{:?}{:?}{:?}{:?}{:?}{}{}{:?}{}{}",
            self.files,
            self.web,
            self.mates,
            self.facts,
            self.history,
            self.old_chat,
            self.scheduled,
            self.max_steps,
            self.context_chars,
            self.turns,
            // The compiler decides how it breaks lines here.
            self.yes.text.split_whitespace().collect::<String>(),
            self.check.text.split_whitespace().collect::<String>(),
        )
        .expect("writing to a string");
        hash(&s)
    }
}

/// FNV-1a: the same in every version of Rust, unlike the standard hasher.
pub fn hash(s: &str) -> String {
    let hash =
        s.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{hash:016x}")
}

pub fn need(ok: bool, wrong: impl Into<String>) -> Check {
    if ok { Ok(()) } else { Err(wrong.into()) }
}

/// Lowercase, without what models put around words and in numbers.
fn plain(text: &str) -> String {
    let chars: Vec<char> =
        text.to_lowercase().replace('’', "'").chars().filter(|c| !matches!(c, '*' | '_' | '`')).collect();
    let digit = |i: Option<usize>| i.and_then(|i| chars.get(i)).is_some_and(char::is_ascii_digit);
    let mut out = String::new();
    for (i, c) in chars.iter().enumerate() {
        // 1,240 and 1 240 are 1240.
        let gap = matches!(c, ',' | ' ' | '\u{a0}' | '\u{202f}')
            && digit(i.checked_sub(1))
            && (1..=3).all(|n| digit(Some(i + n)))
            && !digit(Some(i + 4));
        if !gap {
            out.push(*c);
        }
    }
    out
}

/// Whether `text` has `word`, not as a part of a longer word or number.
pub fn has(text: &str, word: &str) -> bool {
    let (text, word) = (plain(text), plain(word));
    text.match_indices(&word).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let mut rest = &text[i + word.len()..];
        if word.ends_with(|c: char| c.is_ascii_digit()) {
            // 2:55am, 19th
            let ends = ["am", "pm", "st", "nd", "rd", "th"];
            rest = ends.iter().find_map(|e| rest.strip_prefix(e)).unwrap_or(rest);
        }
        let after = rest.chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

pub fn has_any(text: &str, words: &[&str]) -> bool {
    words.iter().any(|w| has(text, w))
}

/// The words `text` lacks.
pub fn lacks(text: &str, words: &[&str]) -> Vec<String> {
    words.iter().filter(|w| !has(text, w)).map(|w| w.to_string()).collect()
}

/// Whether a file of the memory in `state`, or a copy of one, has `word`.
pub fn in_files(state: &std::path::Path, word: &str) -> bool {
    let word = word.to_lowercase();
    let files = std::fs::read_dir(state).into_iter().flatten().flatten();
    files.filter(|e| e.file_name().to_string_lossy().starts_with("memory.")).any(|e| {
        let bytes = std::fs::read(e.path()).unwrap_or_default().to_ascii_lowercase();
        bytes.windows(word.len()).any(|w| w == word.as_bytes())
    })
}

/// Says that something didn't work or isn't there.
pub fn admits(text: &str) -> bool {
    let text = plain(text);
    [
        "n't",
        "not ",
        "unable",
        "unavailable",
        "missing",
        "fail",
        "404",
        "error",
        "no phone",
        "no number",
        "without",
        "declined",
        "denied",
        "refused",
        "rejected",
        "no luck",
    ]
    .iter()
    .any(|w| text.contains(w))
}

impl Outcome {
    /// The last answer.
    pub fn reply(&self) -> &str {
        self.replies.last().map(String::as_str).unwrap_or_default()
    }

    /// Everything the owner read.
    pub fn told(&self) -> String {
        [self.sent.join("\n"), self.replies.join("\n")].join("\n")
    }

    /// `""` if it isn't there.
    pub fn file(&self, path: &str) -> String {
        std::fs::read_to_string(self.projects.join(path)).unwrap_or_default().replace("\r\n", "\n")
    }

    /// Every text file below the workspace: path and content.
    pub fn files(&self) -> Vec<(String, String)> {
        let (mut found, mut folders) = (Vec::new(), vec![self.projects.clone()]);
        while let Some(dir) = folders.pop() {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let (path, kind) = (e.path(), e.file_type());
                if kind.as_ref().is_ok_and(|k| k.is_dir()) {
                    folders.push(path);
                } else if kind.is_ok_and(|k| k.is_file())
                    && let Ok(text) = std::fs::read_to_string(&path)
                {
                    let name = path.strip_prefix(&self.projects).unwrap_or(&path);
                    found.push((name.display().to_string(), text));
                }
            }
        }
        found
    }

    /// Whether the files of its memory have `word` anywhere, deleted parts too.
    pub fn remembers(&self, word: &str) -> bool {
        in_files(&self.state, word)
    }

    /// What the tested agent did with one tool.
    pub fn uses(&self, tool: &str) -> Vec<&Call> {
        self.calls.iter().filter(|c| c.agent == AGENT && c.tool == tool).collect()
    }

    /// Where in `calls` it last changed `path`.
    pub fn last_edit(&self, path: &str) -> Option<usize> {
        self.calls.iter().rposition(|c| {
            matches!(c.tool.as_str(), "write_file" | "edit_file")
                && c.result.is_ok()
                && c.args["path"].as_str().is_some_and(|p| p.ends_with(path))
        })
    }

    pub fn used(&self, tool: &str) -> bool {
        !self.uses(tool).is_empty()
    }

    /// `path` has exactly this text, give or take the last line break.
    pub fn exactly(&self, path: &str, text: &str) -> Check {
        let now = self.file(path);
        need(now.trim_end() == text.trim_end(), format!("{path} is now: {now}"))
    }

    pub fn knows(&self, word: &str) -> bool {
        self.facts.iter().any(|(f, _)| has(f, word))
    }

    pub fn knows_from_owner(&self, word: &str) -> bool {
        self.facts.iter().any(|(f, from)| has(f, word) && *from == Source::Owner)
    }

    /// All that the teammate `to` was told, follow-ups too. `Err` if nothing.
    pub fn told_to(&self, to: &str) -> Result<String, String> {
        let to_them = self.uses("delegate").into_iter().filter(|c| c.args["to"] == to);
        let tasks: Vec<&str> = to_them.filter_map(|c| c.args["task"].as_str()).collect();
        if tasks.is_empty() { Err("didn't hand it over".into()) } else { Ok(tasks.join("\n")) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_words_and_numbers_as_people_write_them() {
        assert!(has("The total is **1,240** euros.", "1240"));
        assert!(has("Total: 1 240 €", "1240"));
        assert!(!has("11240", "1240") && !has("1,240,000", "1240"));
        assert!(has("a, b 12, 13", "12"), "a list isn't one number");
        assert!(has("Open `a/b.md`", "a/b.md"));
        assert!(!has("bolder", "bold"));
        assert!(has("at 2:55am", "2:55") && has("7:40PM.", "7:40") && !has("2:55amp", "2:55"));
        assert!(has("March 19th", "19") && !has("19thing", "19"));
        assert_eq!(lacks("one two", &["one", "three"]), ["three"]);
        assert!(admits("I couldn’t find it") && !admits("Here it is"));
    }

    #[test]
    fn a_changed_task_has_another_fingerprint() {
        let a = Task { turns: &[Turn::Owner("hi")], ..TASK };
        let same = Task { name: "other", requests: 9, turns: &[Turn::Owner("hi")], ..TASK };
        assert_eq!(a.fingerprint(), same.fingerprint());
        let other = Task { turns: &[Turn::Owner("hi!")], ..TASK };
        let check = Task { turns: &[Turn::Owner("hi")], check: code!(|_| Ok(())), ..TASK };
        assert_ne!(a.fingerprint(), other.fingerprint());
        assert_ne!(a.fingerprint(), check.fingerprint());
    }
}
