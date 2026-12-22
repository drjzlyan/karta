//! Step 5: what the agents should know about their owner. It becomes
//! `memory/USER.md`, which every agent reads with each message, and which the
//! console shows as "About you".

use std::path::Path;

use crate::{Onboard, ui};

pub async fn run(ob: &mut Onboard) -> anyhow::Result<()> {
    let file = ob.cfg.workspace_dir().join("memory").join("USER.md");
    if let Some(now) = read(&file) {
        ui::info("Your agents already know this about you:");
        for line in now.lines() {
            println!("      {line}");
        }
        if !ui::confirm("Write it again?", false)? {
            return Ok(());
        }
    }
    ui::info("Every agent reads this, so you don't have to explain yourself to each one.");
    ui::info("Press Enter to skip a question. Don't put passwords or keys here.");
    let answers = [
        ui::input_allow_empty("What should your agents call you?")?,
        ui::input_allow_empty("What do you do? (work, projects, what fills your day)")?,
        ui::input_allow_empty("How should they talk to you? (language, short or detailed, formal or not)")?,
        ui::input_allow_empty("Anything else they should know? (time zone, tools you use, what to avoid)")?,
    ];
    if !save(&file, answers)? {
        ui::info("Skipped. `karta onboard profile` or the console (Memory → About you) does it later.");
        return Ok(());
    }
    ui::ok("saved; change it any time in the console under Memory → About you");
    Ok(())
}

/// Name, work, style and the rest. False if all are empty.
pub fn save(file: &Path, answers: [String; 4]) -> anyhow::Result<bool> {
    let labels = ["Name", "What I do", "How to talk to me", "Good to know"];
    let answers: Vec<_> = labels.into_iter().zip(answers).collect();
    let Some(text) = profile(&answers) else { return Ok(false) };
    std::fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))?;
    std::fs::write(file, text)?;
    Ok(true)
}

/// `USER.md`, unless there is nothing in it but its heading.
pub fn read(file: &Path) -> Option<String> {
    let text = std::fs::read_to_string(file).ok()?;
    text.lines().any(|l| !l.trim().is_empty() && !l.starts_with('#')).then(|| text.trim().to_string())
}

fn profile(answers: &[(&str, String)]) -> Option<String> {
    let lines: Vec<String> = answers
        .iter()
        .filter(|(_, a)| !a.trim().is_empty())
        .map(|(label, a)| format!("- {label}: {}\n", a.trim()))
        .collect();
    (!lines.is_empty()).then(|| format!("# About my owner\n\n{}", lines.concat()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skipped_answers_leave_no_trace() {
        assert_eq!(profile(&[("Name", " ".into()), ("Job", String::new())]), None);
        let text = profile(&[("Name", "Kim ".into()), ("Job", String::new())]).unwrap();
        assert_eq!(text, "# About my owner\n\n- Name: Kim\n");
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("USER.md");
        assert_eq!(read(&f), None);
        std::fs::write(&f, "# About my owner\n").unwrap();
        assert_eq!(read(&f), None);
        std::fs::write(&f, &text).unwrap();
        assert_eq!(read(&f).unwrap(), text.trim());
    }
}
