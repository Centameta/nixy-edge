//! The run log: who ran which step of a slice run, and how it ended.

use std::{error::Error, fs, path::Path};

use serde::{Deserialize, Serialize};

/// One line of `run.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// Run that the step belongs to.
    pub run_id: String,
    /// Position in the run, counted from 1.
    pub step: u32,
    /// When the step started, in Unix milliseconds.
    pub started_at_ms: u64,
    /// How long it took, in milliseconds.
    pub duration_ms: u64,
    /// Who ran it.
    pub actor: Actor,
    /// What ran, as it would be typed at the repository root.
    pub command: String,
    /// How it ended.
    pub result: Outcome,
}

/// The agent behind a step.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Actor {
    /// Agent profile.
    pub agent: String,
    /// Task that the agent was working on.
    pub task: String,
}

/// Result of a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// The step succeeded.
    Pass,
    /// The step failed.
    Fail,
}

/// Check the run log at `path` and return its steps.
///
/// # Errors
///
/// Returns an error naming the first invalid line. Every line must be a
/// complete [`Step`] with a named agent and task, all lines must belong to one
/// run, and steps must be numbered from 1 without gaps.
pub fn check(path: &Path) -> Result<Vec<Step>, Box<dyn Error>> {
    let text = fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
    parse(&text).map_err(|error| format!("{}: {error}", path.display()).into())
}

fn parse(text: &str) -> Result<Vec<Step>, String> {
    let mut steps: Vec<Step> = Vec::new();
    for (line, number) in text.lines().zip(1_u32..) {
        let step: Step =
            serde_json::from_str(line).map_err(|error| format!("line {number}: {error}"))?;
        for (field, value) in [
            ("run_id", &step.run_id),
            ("actor.agent", &step.actor.agent),
            ("actor.task", &step.actor.task),
            ("command", &step.command),
        ] {
            if value.trim().is_empty() {
                return Err(format!("line {number}: {field} is empty"));
            }
        }
        if step.step != number {
            return Err(format!(
                "line {number}: step is {}, expected {number}",
                step.step
            ));
        }
        if let Some(first) = steps.first()
            && first.run_id != step.run_id
        {
            return Err(format!(
                "line {number}: run_id is {:?}, expected {:?}",
                step.run_id, first.run_id
            ));
        }
        steps.push(step);
    }
    if steps.is_empty() {
        return Err("the run log has no steps".into());
    }
    Ok(steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = include_str!("../tests/fixtures/run-log/valid.jsonl");

    #[test]
    fn sample_is_valid() {
        let steps = parse(VALID).expect("sample is valid");
        assert_eq!(steps.len(), 3);
        assert_eq!(steps[2].result, Outcome::Fail);
    }

    #[test]
    fn missing_actor_is_named() {
        let text = include_str!("../tests/fixtures/run-log/missing-actor.jsonl");
        let error = parse(text).expect_err("line without an actor");
        assert!(error.contains("line 2"), "{error}");
        assert!(error.contains("missing field `actor`"), "{error}");
    }

    #[test]
    fn incomplete_or_inconsistent_logs_are_rejected() {
        for (from, to, needle) in [
            (r#""agent":"hermes-dev""#, r#""agent":" ""#, "actor.agent"),
            (r#""task":"S1-10""#, r#""task":"""#, "actor.task"),
            (r#""step":2"#, r#""step":3"#, "line 2: step is 3"),
            (r#""result":"fail""#, r#""result":"skip""#, "line 3"),
            (r#""result":"fail""#, r#""result":"fail","who":1"#, "who"),
        ] {
            let text = VALID.replace(from, to);
            assert_ne!(text, VALID, "{from}");
            let error = parse(&text).expect_err(to);
            assert!(error.contains(needle), "{to}: {error}");
        }
        let other_run = VALID.replacen("sample", "other", 1);
        assert!(parse(&other_run).expect_err("two runs").contains("run_id"));
        assert!(parse("").is_err());
    }
}
