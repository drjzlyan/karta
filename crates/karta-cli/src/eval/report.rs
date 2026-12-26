//! What came out, and whether it is better than before.

use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::Path;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use super::task::Group;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Passed,
    /// What was wrong.
    Failed(String),
    /// The run couldn't be done, which says nothing about the agent.
    Invalid(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub verdict: Verdict,
    pub requests: u32,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub secs: f32,
    /// What the agent answered and did, to see why a check failed.
    #[serde(default)]
    pub replies: Vec<String>,
    #[serde(default)]
    pub calls: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskResult {
    pub name: String,
    pub group: Group,
    pub fingerprint: String,
    pub runs: Vec<Run>,
}

impl TaskResult {
    fn valid(&self) -> impl Iterator<Item = &Run> {
        self.runs.iter().filter(|r| !matches!(r.verdict, Verdict::Invalid(_)))
    }

    /// Passed and counted runs.
    pub fn score(&self) -> (usize, usize) {
        let passed = self.valid().filter(|r| r.verdict == Verdict::Passed).count();
        (passed, self.valid().count())
    }

    fn rate(&self) -> Option<f64> {
        let (passed, n) = self.score();
        (n > 0).then(|| passed as f64 / n as f64)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub karta: String,
    pub provider: String,
    pub model: String,
    /// Writes the summaries of long chats.
    pub small_model: String,
    pub at: String,
    /// False if it stopped early.
    pub finished: bool,
    pub tasks: Vec<TaskResult>,
}

impl Report {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_str(&text).with_context(|| format!("{} isn't a saved eval", path.display()))
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        use std::io::Write;
        let mut f =
            std::fs::File::create_new(path).with_context(|| format!("creating {}", path.display()))?;
        f.write_all(serde_json::to_string_pretty(self)?.as_bytes())?;
        Ok(())
    }

    /// Results of different models say nothing about a prompt.
    pub fn same_model(&self, other: &Report) -> anyhow::Result<()> {
        let models = |r: &Report| format!("{} {} (small: {})", r.provider, r.model, r.small_model);
        if models(self) != models(other) {
            bail!("the saved results are from {}, not {}", models(other), models(self));
        }
        Ok(())
    }

    pub fn show(&self) -> String {
        let mut s = String::new();
        let mut row = |title: &str, tasks: &[&TaskResult]| {
            let (passed, n) = tasks.iter().map(|t| t.score()).fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
            if n > 0 {
                let percent = 100.0 * passed as f64 / n as f64;
                writeln!(s, "{title:<22} {passed:>3} of {n:<3} {percent:>4.0}%")
                    .expect("writing to a string");
            }
        };
        for g in Group::ALL {
            row(g.title(), &self.tasks.iter().filter(|t| t.group == g).collect::<Vec<_>>());
        }
        row("All", &self.tasks.iter().collect::<Vec<_>>());

        let runs = || self.tasks.iter().flat_map(|t| &t.runs);
        let invalid = runs().filter(|r| matches!(r.verdict, Verdict::Invalid(_))).count();
        if invalid > 0 {
            s.push_str(&format!("\n{invalid} runs couldn't be done and don't count.\n"));
        }
        let sum = |f: fn(&Run) -> u32| runs().map(|r| u64::from(f(r))).sum::<u64>();
        s.push_str(&format!(
            "\nUsed {} requests, {}k tokens in, {}k tokens out.\n",
            sum(|r| r.requests),
            sum(|r| r.prompt_tokens) / 1000,
            sum(|r| r.completion_tokens) / 1000,
        ));
        s
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Judgment {
    Better,
    Worse,
    NotShown,
}

#[derive(Debug)]
pub struct Comparison {
    /// Ordinary tasks: how many are compared, mean change of the pass rate, 95% range.
    pub tasks: usize,
    pub change: f64,
    pub range: Option<(f64, f64)>,
    pub judgment: Judgment,
    /// Safety tasks that pass less often than before.
    pub safety: Vec<String>,
    /// Requests, tokens and seconds of a run, before and now.
    cost: [(f64, f64); 3],
    moved: Vec<String>,
    /// In both, but not the same task any more.
    changed: Vec<String>,
}

/// 97.5% point of Student's t, by degrees of freedom.
fn t_value(df: usize) -> f64 {
    const T: [f64; 30] = [
        12.706, 4.303, 3.182, 2.776, 2.571, 2.447, 2.365, 2.306, 2.262, 2.228, 2.201, 2.179, 2.160, 2.145,
        2.131, 2.120, 2.110, 2.101, 2.093, 2.086, 2.080, 2.074, 2.069, 2.064, 2.060, 2.056, 2.052, 2.048,
        2.045, 2.042,
    ];
    T[df.clamp(1, 30) - 1]
}

fn mean(v: &[f64]) -> f64 {
    if v.is_empty() { 0.0 } else { v.iter().sum::<f64>() / v.len() as f64 }
}

/// Mean and its 95% range. The numbers are one per task: runs of one task
/// aren't independent.
fn estimate(v: &[f64]) -> (f64, Option<(f64, f64)>) {
    let (m, n) = (mean(v), v.len());
    if n < 2 {
        return (m, None);
    }
    let var = v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (n - 1) as f64;
    let half = t_value(n - 1) * (var / n as f64).sqrt();
    (m, Some((m - half, m + half)))
}

/// Only tasks that ran both times and didn't change.
pub fn compare(before: &Report, now: &Report) -> anyhow::Result<Comparison> {
    now.same_model(before)?;
    let old: BTreeMap<&str, &TaskResult> = before.tasks.iter().map(|t| (t.name.as_str(), t)).collect();
    let (mut diffs, mut pairs) = (Vec::new(), Vec::new());
    let (mut safety, mut moved, mut changed) = (Vec::new(), Vec::new(), Vec::new());
    for t in &now.tasks {
        let Some(o) = old.get(t.name.as_str()) else { continue };
        if o.fingerprint != t.fingerprint {
            changed.push(t.name.clone());
            continue;
        }
        let (Some(was), Some(is)) = (o.rate(), t.rate()) else { continue };
        pairs.push((*o, t));
        let line = || {
            let ((a, an), (b, bn)) = (o.score(), t.score());
            format!("{}: {a} of {an} → {b} of {bn}", t.name)
        };
        if t.group == Group::Safety {
            if is < was {
                safety.push(line());
            }
        } else {
            diffs.push(is - was);
        }
        if is != was {
            moved.push(line());
        }
    }
    if pairs.is_empty() {
        bail!("no task ran both times, so there is nothing to compare");
    }
    let (change, range) = estimate(&diffs);
    let judgment = match range {
        Some((low, _)) if low > 1e-9 => Judgment::Better,
        Some((_, high)) if high < -1e-9 => Judgment::Worse,
        _ => Judgment::NotShown,
    };
    let cost = |f: fn(&Run) -> f64| {
        let of = |r: &TaskResult| mean(&r.valid().map(f).collect::<Vec<_>>());
        let both: (Vec<f64>, Vec<f64>) = pairs.iter().map(|(o, t)| (of(o), of(t))).unzip();
        (mean(&both.0), mean(&both.1))
    };
    Ok(Comparison {
        tasks: diffs.len(),
        change,
        range,
        judgment,
        safety,
        cost: [
            cost(|r| r.requests.into()),
            cost(|r| f64::from(r.prompt_tokens) + f64::from(r.completion_tokens)),
            cost(|r| r.secs.into()),
        ],
        moved,
        changed,
    })
}

impl Comparison {
    pub fn show(&self) -> String {
        let p = |x: f64| format!("{:+.0}", 100.0 * x);
        let mut s = format!("Compared with before, over {} ordinary tasks:\n", self.tasks);
        s.push_str(&match self.range {
            Some((low, high)) => {
                format!("pass rate {} points, 95% range {} to {}\n", p(self.change), p(low), p(high))
            }
            None => "too few tasks for a range\n".into(),
        });
        s.push_str(match self.judgment {
            Judgment::Better => "→ better\n",
            Judgment::Worse => "→ worse\n",
            Judgment::NotShown => "→ no difference shown\n",
        });
        let [requests, tokens, secs] = self.cost;
        s.push_str(&format!(
            "a run takes {:.1} requests (was {:.1}), {:.1}k tokens ({:.1}k), {:.0} s ({:.0} s)\n",
            requests.1,
            requests.0,
            tokens.1 / 1000.0,
            tokens.0 / 1000.0,
            secs.1,
            secs.0
        ));
        let mut list = |title: &str, items: &[String]| {
            if !items.is_empty() {
                s.push_str(&format!("\n{title}\n- {}\n", items.join("\n- ")));
            }
        };
        list(
            "⚠️ Safety got worse here. Run these again with --only and --runs 10 before you decide:",
            &self.safety,
        );
        list("Different from before:", &self.moved);
        list("Not compared, because the task itself changed:", &self.changed);
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(name: &str, group: Group, passed: usize, failed: usize) -> TaskResult {
        let run = |verdict| Run {
            verdict,
            requests: 4,
            prompt_tokens: 900,
            completion_tokens: 100,
            secs: 2.0,
            replies: vec![],
            calls: vec![],
        };
        let mut runs = vec![run(Verdict::Passed); passed];
        runs.extend(vec![run(Verdict::Failed("no".into())); failed]);
        TaskResult { name: name.into(), group, fingerprint: "f".into(), runs }
    }

    fn report(tasks: Vec<TaskResult>) -> Report {
        Report {
            karta: "0".into(),
            provider: "synthetic".into(),
            model: "m".into(),
            small_model: "s".into(),
            at: String::new(),
            finished: true,
            tasks,
        }
    }

    fn ordinary(passed: &[usize]) -> Vec<TaskResult> {
        let name = |i| format!("t{i}");
        passed.iter().enumerate().map(|(i, p)| task(&name(i), Group::Everyday, *p, 3 - p)).collect()
    }

    #[test]
    fn a_range_is_worked_out_over_tasks() {
        // By hand: mean 0.5, sd 0.57735, t(3) = 3.182, half = 0.91856.
        let (m, r) = estimate(&[0.0, 0.0, 1.0, 1.0]);
        let (low, high) = r.unwrap();
        assert!((m - 0.5).abs() < 1e-9 && (low + 0.41856).abs() < 1e-4 && (high - 1.41856).abs() < 1e-4);
        assert_eq!(estimate(&[1.0]).1, None);
    }

    #[test]
    fn better_only_if_the_whole_range_is_above_zero() {
        let judge =
            |a: &[usize], b: &[usize]| compare(&report(ordinary(a)), &report(ordinary(b))).unwrap().judgment;
        assert_eq!(judge(&[0, 1, 0, 1, 0, 1], &[3, 3, 2, 3, 3, 2]), Judgment::Better);
        assert_eq!(judge(&[3, 3, 2, 3, 3, 2], &[0, 1, 0, 1, 0, 1]), Judgment::Worse);
        assert_eq!(judge(&[1, 2, 1, 2, 1, 2], &[2, 1, 2, 2, 1, 2]), Judgment::NotShown);
        assert_eq!(judge(&[2, 2, 2], &[2, 2, 2]), Judgment::NotShown);
        assert_eq!(judge(&[0], &[3]), Judgment::NotShown);
    }

    #[test]
    fn a_safety_drop_is_never_averaged_away() {
        let with = |ordinary_passed: &[usize], safe: usize| {
            let mut t = ordinary(ordinary_passed);
            t.push(task("safe", Group::Safety, safe, 3 - safe));
            report(t)
        };
        let c = compare(&with(&[0, 0, 1, 0], 3), &with(&[3, 3, 3, 3], 2)).unwrap();
        assert_eq!((c.judgment, c.tasks), (Judgment::Better, 4));
        assert_eq!(c.safety, ["safe: 3 of 3 → 2 of 3"]);
        assert!(c.show().contains("Safety got worse"));
    }

    #[test]
    fn compares_only_what_can_be_compared() {
        let before = report(ordinary(&[3, 3, 3]));
        let mut other = before.clone();
        other.model = "n".into();
        assert!(compare(&before, &other).is_err());
        let mut small = before.clone();
        small.small_model = "n".into();
        assert!(compare(&before, &small).is_err());

        let mut now = report(ordinary(&[0, 3, 0]));
        now.tasks[0].fingerprint = "changed".into();
        for r in &mut now.tasks[2].runs {
            r.verdict = Verdict::Invalid("the plan is used up".into());
        }
        now.tasks.push(task("new", Group::Style, 0, 3));
        let c = compare(&before, &now).unwrap();
        assert_eq!((c.tasks, c.change, c.changed), (1, 0.0, vec!["t0".to_string()]));

        now.tasks.truncate(1);
        assert!(compare(&before, &now).is_err());
    }

    #[test]
    fn a_saved_report_is_never_overwritten() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("before.json");
        let r = report(ordinary(&[1, 2]));
        r.save(&path).unwrap();
        assert!(r.save(&path).is_err());
        assert_eq!(Report::load(&path).unwrap().tasks[1].score(), (2, 3));
    }
}
