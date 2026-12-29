//! What a slice run directory says about the run: as data for agents, and as
//! Markdown for a pull request.

use std::{
    error::Error,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Value, json};

use crate::{
    compare,
    run_log::{Outcome, Step},
    slice,
};

/// Output of the slice command itself, next to the logs of its steps.
pub const SLICE_LOG: &str = "slice.log";
/// Lines of output that explain a failure.
const FAILURE_LINES: usize = 40;

/// The state of a run, its checks and its run log.
pub fn describe(run_id: &str, dir: &Path, running: bool) -> Result<Value, Box<dyn Error>> {
    let log = fs::read_to_string(dir.join("run.jsonl")).unwrap_or_default();
    // The last line of a run in progress may still be incomplete.
    let steps: Vec<Step> = log
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    let report: Value = match fs::read_to_string(dir.join("result.json")) {
        Ok(text) if !running => serde_json::from_str(&text)?,
        _ => Value::Null,
    };
    let status = match report["passed"].as_bool() {
        Some(true) => "pass",
        Some(false) => "fail",
        None if running => "running",
        None => "stopped",
    };
    let mut run = json!({
        "run_id": run_id,
        "status": status,
        "directory": dir,
        "run_log": steps,
    });
    if let Some(checks) = report["checks"].as_array() {
        let count = |status| checks.iter().filter(|c| c["status"] == status).count();
        run["summary"] = json!(format!(
            "{} of {} checks passed, {} failed, {} not run",
            count("pass"),
            checks.len(),
            count("fail"),
            count("not_run")
        ));
        run["device"] = report["device"].clone();
        run["commit"] = report["commit"].clone();
        run["checks"] = report["checks"].clone();
    }
    if matches!(status, "fail" | "stopped") {
        run["output_tail"] = json!(failure_tail(dir, &steps).unwrap_or_default());
    }
    Ok(run)
}

/// End of the failed step's output, or of the command's when no step failed.
fn failure_tail(dir: &Path, steps: &[Step]) -> Option<String> {
    let failed = steps.iter().find(|step| step.result == Outcome::Fail);
    let path = match failed {
        Some(step) => step_log(dir, step.step).ok()??,
        None => dir.join(SLICE_LOG),
    };
    tail(&path, FAILURE_LINES).ok()
}

/// Log file of step `number`, named `<number>-<name>.log`.
pub fn step_log(dir: &Path, number: u32) -> Result<Option<PathBuf>, Box<dyn Error>> {
    let prefix = format!("{number}-");
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

/// Last `lines` lines of the file at `path`.
pub fn tail(path: &Path, lines: usize) -> Result<String, Box<dyn Error>> {
    let text = fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let text = String::from_utf8_lossy(&text);
    let all: Vec<_> = text.lines().collect();
    Ok(all[all.len().saturating_sub(lines)..].join("\n"))
}

/// Print a run as Markdown, compared with the one in `baseline` if given.
pub fn print(root: &Path, run_id: &str, baseline: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let dir = slice::existing_run(root, run_id)?;
    print!("{}", markdown(run_id, &dir, baseline)?);
    Ok(())
}

/// Render the run in `dir` as Markdown.
fn markdown(run_id: &str, dir: &Path, baseline: Option<&Path>) -> Result<String, Box<dyn Error>> {
    let run = describe(run_id, dir, false)?;
    let mut text = String::new();
    let summary = run["summary"].as_str().unwrap_or("no result");
    writeln!(text, "## S1 simulated slice: {summary}\n")?;
    if let Some(device) = run["device"].as_str() {
        writeln!(text, "Device: `{device}`\n")?;
    }
    if let Some(checks) = run["checks"].as_array() {
        writeln!(text, "| # | Check | Result |\n| --- | --- | --- |")?;
        for check in checks {
            let result = match check["status"].as_str() {
                Some("pass") => "✅ pass",
                Some("fail") => "❌ fail",
                _ => "➖ not run",
            };
            let name = check["name"].as_str().unwrap_or_default();
            writeln!(text, "| {} | {} | {result} |", check["check"], cell(name))?;
        }
        writeln!(text)?;
    }
    if let Some(baseline) = baseline {
        compare::write(&mut text, dir, baseline)?;
    }
    if let Some(output) = run["output_tail"].as_str().filter(|text| !text.is_empty()) {
        writeln!(
            text,
            "**End of the failed output**\n\n{}\n",
            fenced(output, "text")
        )?;
    }
    let steps: Vec<Step> = serde_json::from_value(run["run_log"].clone())?;
    if !steps.is_empty() {
        writeln!(
            text,
            "<details><summary>Run log: {} steps</summary>\n",
            steps.len()
        )?;
        writeln!(
            text,
            "| Step | Command | Result | Time | Agent | Task |\n| --- | --- | --- | --- | --- | --- |"
        )?;
        // Paths inside the run directory only add noise here.
        let dir = format!("{}/", dir.display());
        for step in steps {
            let result = match step.result {
                Outcome::Pass => "pass",
                Outcome::Fail => "**fail**",
            };
            writeln!(
                text,
                "| {} | `{}` | {result} | {:.1} s | {} | {} |",
                step.step,
                cell(&step.command.replace(&dir, "")),
                Duration::from_millis(step.duration_ms).as_secs_f64(),
                cell(&step.actor.agent),
                cell(&step.actor.task),
            )?;
        }
        writeln!(text, "\n</details>\n")?;
    }
    writeln!(
        text,
        "This is a simulation. It does not show that physical hardware works."
    )?;
    Ok(text)
}

/// `text` as it may stand in a table cell.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\n', '\r'], " ")
}

/// `text` as a code block that nothing in it can close.
pub fn fenced(text: &str, language: &str) -> String {
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}{language}\n{text}\n{fence}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A run directory whose second step failed.
    fn failed_run(name: &str) -> Result<PathBuf, Box<dyn Error>> {
        let dir = std::env::temp_dir().join(format!("nixy-report-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir)?;
        let step = |number, result| {
            json!({
                "run_id": "1-1", "step": number, "started_at_ms": 1, "duration_ms": 1500,
                "actor": {"agent": "hermes-dev", "task": "S1-15"},
                "command": format!("a | b --out {}/{number}", dir.display()), "result": result,
            })
        };
        let log = format!(
            "{}\n{}\n{{\"run_id\": \"1-",
            step(1, "pass"),
            step(2, "fail")
        );
        fs::write(dir.join("run.jsonl"), log)?;
        fs::write(
            dir.join("2-check-faults.log"),
            "noise\n".repeat(100) + "```\nTimed out",
        )?;
        let check = |number, status| json!({"check": number, "name": "n", "status": status, "evidence": ""});
        let result = json!({
            "device": "devices/d/device.yaml", "commit": "c", "passed": false,
            "checks": [check(1, "pass"), check(2, "fail"), check(3, "not_run")],
        });
        fs::write(dir.join("result.json"), result.to_string())?;
        Ok(dir)
    }

    #[test]
    fn a_failed_run_shows_its_checks_log_and_output() -> Result<(), Box<dyn Error>> {
        let dir = failed_run("failed")?;
        let text = markdown("1-1", &dir, Some(&dir))?;
        fs::remove_dir_all(dir)?;
        for wanted in [
            "1 of 3 checks passed, 1 failed, 1 not run",
            "| 2 | n | ❌ fail |",
            "| 3 | n | ➖ not run |",
            "````text\nnoise\n",
            "Timed out\n````",
            "Run log: 2 steps",
            "at c\n\n- Checks and steps: no change\n- Bus trace: this run has none",
            "| 2 | `a \\| b --out 2` | **fail** | 1.5 s | hermes-dev | S1-15 |",
        ] {
            assert!(text.contains(wanted), "{wanted} is missing from:\n{text}");
        }
        assert_eq!(text.matches("noise").count(), FAILURE_LINES - 2);
        Ok(())
    }

    #[test]
    fn a_run_without_a_result_is_running_or_stopped() -> Result<(), Box<dyn Error>> {
        let dir = failed_run("stopped")?;
        fs::remove_file(dir.join("result.json"))?;
        assert_eq!(describe("1-1", &dir, true)?["status"], "running");
        assert_eq!(describe("1-1", &dir, false)?["status"], "stopped");
        assert!(markdown("1-1", &dir, None)?.contains("slice: no result"));
        fs::remove_dir_all(dir)?;
        Ok(())
    }
}
