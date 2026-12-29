//! What differs between two slice runs, for a pull request: its checks, its
//! steps, and what the firmware did on its buses.

use std::{collections::BTreeMap, error::Error, fmt::Write as _, fs, path::Path};

use serde::Deserialize;
use serde_json::Value;

use crate::{report, run_log::Outcome, run_log::Step, slice::BUS_TRACE};

/// Most lines of the bus difference to show.
const MAX_LINES: usize = 60;
/// Unchanged transactions to show around a change.
const CONTEXT: usize = 2;
/// Longest traces to compare line by line.
const MAX_TRANSACTIONS: usize = 2000;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct Transaction {
    at_us: u64,
    bus: String,
    what: String,
}

impl Transaction {
    fn same(&self, other: &Self) -> bool {
        self.bus == other.bus && self.what == other.what
    }
}

/// Write how the run in `dir` differs from the one in `baseline`.
pub fn write(text: &mut String, dir: &Path, baseline: &Path) -> Result<(), Box<dyn Error>> {
    let old = report::describe("", baseline, false)?;
    let new = report::describe("", dir, false)?;
    let commit = old["commit"].as_str().unwrap_or("unknown");
    writeln!(text, "### Compared with `main` at {commit}\n")?;
    if old["device"] != new["device"] {
        let device = |run: &Value| run["device"].as_str().unwrap_or("unknown").to_owned();
        writeln!(
            text,
            "Not compared: `main` ran `{}`, this run `{}`.\n",
            device(&old),
            device(&new)
        )?;
        return Ok(());
    }
    let mut changes = checks(&old, &new);
    changes.extend(steps(&steps_of(&old)?, &steps_of(&new)?));
    if changes.is_empty() {
        writeln!(text, "- Checks and steps: no change")?;
    }
    for change in changes {
        writeln!(text, "- {change}")?;
    }
    match (trace(baseline), trace(dir)) {
        (Ok(old), Ok(new)) => traces(text, &old, &new)?,
        (Err(_), Ok(_)) => writeln!(text, "- Bus trace: `main` has none yet\n")?,
        (_, Err(error)) => writeln!(text, "- Bus trace: this run has none ({error})\n")?,
    }
    Ok(())
}

fn trace(dir: &Path) -> Result<Vec<Transaction>, Box<dyn Error>> {
    fs::read_to_string(dir.join(BUS_TRACE).join("trace.jsonl"))?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

fn steps_of(run: &Value) -> Result<Vec<Step>, Box<dyn Error>> {
    Ok(serde_json::from_value(run["run_log"].clone())?)
}

/// Checks whose result is not the same.
fn checks(old: &Value, new: &Value) -> Vec<String> {
    let statuses = |run: &Value| -> BTreeMap<u64, String> {
        run["checks"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|check| Some((check["check"].as_u64()?, check["status"].as_str()?.into())))
            .collect()
    };
    let (old, new) = (statuses(old), statuses(new));
    let none = String::from("no result");
    let mut numbers: Vec<_> = old.keys().chain(new.keys()).collect();
    numbers.sort();
    numbers.dedup();
    numbers
        .into_iter()
        .map(|number| (number, old.get(number), new.get(number)))
        .filter(|(_, old, new)| old != new)
        .map(|(number, old, new)| {
            let (old, new) = (old.unwrap_or(&none), new.unwrap_or(&none));
            format!("Check {number}: {old} → **{new}**").replace('_', " ")
        })
        .collect()
}

/// Steps that only one run has, or that ended differently.
fn steps(old: &[Step], new: &[Step]) -> Vec<String> {
    // Each run has its own directory, which its commands name.
    let name = |step: &Step| step.command.replace(&step.run_id, "<run>");
    let find = |steps: &[Step], wanted: &str| {
        let found = steps.iter().find(|step| name(step) == wanted);
        found.map(|step| step.result)
    };
    let shown = |command: &str| {
        let words = command.split(' ');
        let words = words.map(|word| word.rsplit_once("<run>/").map_or(word, |(_, file)| file));
        words.collect::<Vec<_>>().join(" ")
    };
    let mut changes = Vec::new();
    for step in new {
        let command = name(step);
        match find(old, &command) {
            None => changes.push(format!("New step: `{}`", shown(&command))),
            Some(Outcome::Pass) if step.result == Outcome::Fail => {
                changes.push(format!("Step now fails: `{}`", shown(&command)));
            }
            Some(Outcome::Fail) if step.result == Outcome::Pass => {
                changes.push(format!("Step now passes: `{}`", shown(&command)));
            }
            Some(_) => {}
        }
    }
    for step in old {
        let command = name(step);
        if find(new, &command).is_none() {
            changes.push(format!("Step no longer runs: `{}`", shown(&command)));
        }
    }
    changes
}

/// A line of a difference: in both runs, only the old, or only the new one.
#[derive(Debug, PartialEq, Eq)]
enum Line<'a> {
    Both(&'a Transaction, &'a Transaction),
    Old(&'a Transaction),
    New(&'a Transaction),
}

/// Align two traces so that as many transactions as possible match.
fn align<'a>(old: &'a [Transaction], new: &'a [Transaction]) -> Vec<Line<'a>> {
    // longest[i][j] is how many transactions old[i..] and new[j..] share.
    let mut longest = vec![vec![0_u32; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            longest[i][j] = if old[i].same(&new[j]) {
                longest[i + 1][j + 1] + 1
            } else {
                longest[i + 1][j].max(longest[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut lines = Vec::new();
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i].same(&new[j]) {
            lines.push(Line::Both(&old[i], &new[j]));
            i += 1;
            j += 1;
        } else if j == new.len() || (i < old.len() && longest[i + 1][j] >= longest[i][j + 1]) {
            lines.push(Line::Old(&old[i]));
            i += 1;
        } else {
            lines.push(Line::New(&new[j]));
            j += 1;
        }
    }
    lines
}

/// Write how two bus traces differ.
fn traces(
    text: &mut String,
    old: &[Transaction],
    new: &[Transaction],
) -> Result<(), Box<dyn Error>> {
    if old.len().max(new.len()) > MAX_TRANSACTIONS {
        writeln!(text, "- Bus trace: too long to compare\n")?;
        return Ok(());
    }
    let lines = align(old, new);
    let removed = lines.iter().filter(|l| matches!(l, Line::Old(_))).count();
    let added = lines.iter().filter(|l| matches!(l, Line::New(_))).count();
    // Timing moves with nearly every firmware change, so one number is enough.
    let shift = lines.iter().filter_map(|line| match line {
        Line::Both(old, new) => Some(old.at_us.abs_diff(new.at_us)),
        _ => None,
    });
    let timing = match shift.max().unwrap_or(0) {
        0 => "same timing".into(),
        shift => format!("timing moved by up to {shift} µs"),
    };
    if removed + added == 0 {
        writeln!(
            text,
            "- Bus trace: same {} transactions, {timing}\n",
            new.len()
        )?;
        return Ok(());
    }
    writeln!(
        text,
        "- Bus trace: **{added} transactions added, {removed} removed**; for the others, {timing}\n"
    )?;

    let changed = |line: &Line<'_>| !matches!(line, Line::Both(..));
    let mut shown = String::new();
    let mut count = 0;
    let mut skipped = false;
    for (index, line) in lines.iter().enumerate() {
        let near = &lines[index.saturating_sub(CONTEXT)..(index + CONTEXT + 1).min(lines.len())];
        if !near.iter().any(changed) {
            skipped = true;
            continue;
        }
        if count == MAX_LINES {
            writeln!(shown, "... more differences not shown")?;
            break;
        }
        if std::mem::take(&mut skipped) {
            writeln!(shown, "@@")?;
        }
        let (sign, transaction) = match line {
            Line::Both(_, new) => (' ', new),
            Line::Old(old) => ('-', old),
            Line::New(new) => ('+', new),
        };
        writeln!(
            shown,
            "{sign}{:>10} us  {}  {}",
            transaction.at_us, transaction.bus, transaction.what
        )?;
        count += 1;
    }
    writeln!(text, "{}\n", report::fenced(shown.trim_end(), "diff"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run_log::Actor;

    fn trace_of(items: &[(u64, &str)]) -> Vec<Transaction> {
        let transaction = |&(at_us, what): &(u64, &str)| Transaction {
            at_us,
            bus: "i2c1".into(),
            what: what.into(),
        };
        items.iter().map(transaction).collect()
    }

    fn compared(old: &[(u64, &str)], new: &[(u64, &str)]) -> String {
        let mut text = String::new();
        traces(&mut text, &trace_of(old), &trace_of(new)).expect("a string takes any text");
        text
    }

    #[test]
    fn equal_traces_say_so_and_give_the_timing() {
        let old = [(1, "a"), (2, "b")];
        assert!(compared(&old, &old).contains("same 2 transactions, same timing"));
        let later = compared(&old, &[(1, "a"), (9, "b")]);
        assert!(later.contains("timing moved by up to 7 µs"), "{later}");
    }

    #[test]
    fn a_changed_transaction_is_shown_with_its_neighbours() {
        let old: Vec<_> = (0..9).map(|n| (n, "same")).collect();
        let mut new = old.clone();
        new[6].1 = "other";
        let text = compared(&old, &new);
        assert!(text.contains("1 transactions added, 1 removed"), "{text}");
        assert!(text.contains("+         6 us  i2c1  other"), "{text}");
        assert!(text.contains("```diff\n@@\n"), "{text}");
        assert!(!text.contains(" 1 us"), "{text}");
    }

    #[test]
    fn a_long_difference_is_cut() {
        let text = compared(&[], &vec![(1, "new"); 500]);
        assert_eq!(text.matches("i2c1").count(), MAX_LINES);
        assert!(text.contains("more differences not shown"));
    }

    #[test]
    fn steps_compare_across_run_directories() {
        let step = |run: &str, command: &str, result| Step {
            run_id: run.into(),
            step: 1,
            started_at_ms: 0,
            duration_ms: 0,
            actor: Actor {
                agent: "a".into(),
                task: "t".into(),
            },
            command: command.replace('@', run),
            result,
        };
        let old = [
            step("1-1", "build --out /x/@/device", Outcome::Pass),
            step("1-1", "check", Outcome::Pass),
            step("1-1", "gone", Outcome::Pass),
        ];
        let new = [
            step("2-2", "build --out /x/@/device", Outcome::Pass),
            step("2-2", "check", Outcome::Fail),
            step("2-2", "trace /x/@/bus", Outcome::Pass),
        ];
        assert_eq!(
            steps(&old, &new),
            [
                "Step now fails: `check`",
                "New step: `trace bus`",
                "Step no longer runs: `gone`",
            ]
        );
    }
}
