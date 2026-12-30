//! Command-line parsing for `model-trainer`.
//!
//! Every subcommand accepts `--flag value` and `--flag=value`, rejects
//! unknown options, empty values, missing values, and positional arguments.

use std::path::PathBuf;

use crate::dataset::parse_hex_16;

/// Maximum length of a model identifier, matching `crates/inference`.
const MAX_MODEL_ID_LEN: usize = 64;

/// Usage line shown for subcommand errors.
const USAGE: &str = "usage: model-trainer <export|train|eval> [options]";

/// Parsed `model-trainer` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Export fleet readings into dataset JSONL.
    Export(ExportArgs),
    /// Train a canonical `model.json` artifact.
    Train(TrainArgs),
    /// Evaluate a model and write `model-eval.json`.
    Eval(EvalArgs),
}

/// Arguments for `model-trainer export`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportArgs {
    /// Fleet SQLite database path.
    pub db: PathBuf,
    /// Optional 16-byte node filter.
    pub node: Option<[u8; 16]>,
    /// Dataset JSONL output path.
    pub out: PathBuf,
}

/// Arguments for `model-trainer train`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrainArgs {
    /// Input dataset JSONL path.
    pub dataset: PathBuf,
    /// Model identifier.
    pub model_id: String,
    /// Model version (at least 1).
    pub model_version: u32,
    /// Model artifact output path.
    pub out: PathBuf,
    /// Include `unlabeled` rows in the baseline fit.
    pub allow_unlabeled: bool,
}

/// Arguments for `model-trainer eval`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvalArgs {
    /// Model artifact JSON path.
    pub model: PathBuf,
    /// Evaluation dataset JSONL path.
    pub dataset: PathBuf,
    /// Evaluation report output path.
    pub out: PathBuf,
    /// Exit non-zero when the report does not pass the gate.
    pub gate: bool,
}

/// Parse subcommand arguments (without the program name).
///
/// # Errors
///
/// Returns an actionable message for unknown subcommands/options, missing or
/// empty values, invalid metadata, and missing required flags.
pub fn parse_args(args: impl Iterator<Item = String>) -> Result<Command, String> {
    let mut args = args.peekable();
    let Some(subcommand) = args.next() else {
        return Err(format!("missing subcommand; {USAGE}"));
    };
    match subcommand.as_str() {
        "export" => parse_export(&mut args),
        "train" => parse_train(&mut args),
        "eval" => parse_eval(&mut args),
        other => Err(format!("unknown subcommand {other:?}; {USAGE}")),
    }
}

fn parse_export<I: Iterator<Item = String>>(args: &mut I) -> Result<Command, String> {
    let mut db = None;
    let mut node = None;
    let mut out = None;
    while let Some(arg) = args.next() {
        let (name, inline) = split_option(&arg)?;
        match name {
            "db" => db = Some(PathBuf::from(take_value(args, name, inline)?)),
            "node" => {
                let value = take_value(args, name, inline)?;
                node = Some(parse_hex_16(&value).map_err(|error| format!("--node {error}"))?);
            }
            "out" => out = Some(PathBuf::from(take_value(args, name, inline)?)),
            other => return Err(format!("unknown option: --{other}")),
        }
    }
    Ok(Command::Export(ExportArgs {
        db: db.ok_or_else(|| "--db is required".to_string())?,
        node,
        out: out.ok_or_else(|| "--out is required".to_string())?,
    }))
}

fn parse_train<I: Iterator<Item = String>>(args: &mut I) -> Result<Command, String> {
    let mut dataset = None;
    let mut model_id = None;
    let mut model_version = None;
    let mut out = None;
    let mut allow_unlabeled = false;
    while let Some(arg) = args.next() {
        if arg == "--allow-unlabeled" {
            allow_unlabeled = true;
            continue;
        }
        let (name, inline) = split_option(&arg)?;
        match name {
            "dataset" => dataset = Some(PathBuf::from(take_value(args, name, inline)?)),
            "model-id" => {
                let value = take_value(args, name, inline)?;
                validate_model_id(&value)?;
                model_id = Some(value);
            }
            "model-version" => {
                let value = take_value(args, name, inline)?;
                model_version = Some(parse_model_version(&value)?);
            }
            "out" => out = Some(PathBuf::from(take_value(args, name, inline)?)),
            "allow-unlabeled" => {
                return Err("--allow-unlabeled does not take a value".to_string());
            }
            other => return Err(format!("unknown option: --{other}")),
        }
    }
    Ok(Command::Train(TrainArgs {
        dataset: dataset.ok_or_else(|| "--dataset is required".to_string())?,
        model_id: model_id.ok_or_else(|| "--model-id is required".to_string())?,
        model_version: model_version.ok_or_else(|| "--model-version is required".to_string())?,
        out: out.ok_or_else(|| "--out is required".to_string())?,
        allow_unlabeled,
    }))
}

fn parse_eval<I: Iterator<Item = String>>(args: &mut I) -> Result<Command, String> {
    let mut model = None;
    let mut dataset = None;
    let mut out = None;
    let mut gate = false;
    while let Some(arg) = args.next() {
        if arg == "--gate" {
            gate = true;
            continue;
        }
        let (name, inline) = split_option(&arg)?;
        match name {
            "model" => model = Some(PathBuf::from(take_value(args, name, inline)?)),
            "dataset" => dataset = Some(PathBuf::from(take_value(args, name, inline)?)),
            "out" => out = Some(PathBuf::from(take_value(args, name, inline)?)),
            "gate" => return Err("--gate does not take a value".to_string()),
            other => return Err(format!("unknown option: --{other}")),
        }
    }
    Ok(Command::Eval(EvalArgs {
        model: model.ok_or_else(|| "--model is required".to_string())?,
        dataset: dataset.ok_or_else(|| "--dataset is required".to_string())?,
        out: out.ok_or_else(|| "--out is required".to_string())?,
        gate,
    }))
}

/// Split `--name=value` or `--name` into the flag name and optional inline value.
fn split_option(arg: &str) -> Result<(&str, Option<String>), String> {
    let Some(rest) = arg.strip_prefix("--") else {
        if arg.starts_with('-') {
            return Err(format!("unknown option: {arg}"));
        }
        return Err(format!("unexpected positional argument: {arg}"));
    };
    if rest.is_empty() {
        return Err("unknown option: --".to_string());
    }
    Ok(match rest.split_once('=') {
        Some((name, value)) => (name, Some(value.to_string())),
        None => (rest, None),
    })
}

/// Read a flag value from the inline form or the next argument.
fn take_value<I: Iterator<Item = String>>(
    args: &mut I,
    name: &str,
    inline: Option<String>,
) -> Result<String, String> {
    let value = match inline {
        Some(value) => value,
        None => args
            .next()
            .ok_or_else(|| format!("missing value for --{name}"))?,
    };
    if value.is_empty() {
        return Err(format!("--{name} must not be empty"));
    }
    Ok(value)
}

fn validate_model_id(value: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > MAX_MODEL_ID_LEN {
        return Err(format!(
            "--model-id must be 1..={MAX_MODEL_ID_LEN} characters, got {value:?}"
        ));
    }
    if !value
        .bytes()
        .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-'))
    {
        return Err(format!(
            "--model-id must contain only [a-z0-9-], got {value:?}"
        ));
    }
    Ok(())
}

fn parse_model_version(value: &str) -> Result<u32, String> {
    let parsed: u32 = value
        .parse()
        .map_err(|_| format!("--model-version must be a positive integer, got {value:?}"))?;
    if parsed == 0 {
        return Err(format!("--model-version must be at least 1, got {value:?}"));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NODE: &str = "02020202020202020202020202020202";

    fn parse(args: &[&str]) -> Result<Command, String> {
        parse_args(args.iter().map(|arg| (*arg).to_string()))
    }

    #[test]
    fn parses_export_with_and_without_node_and_inline_values() {
        assert_eq!(
            parse(&["export", "--db", "fleet.db", "--out", "out.jsonl"]).unwrap(),
            Command::Export(ExportArgs {
                db: PathBuf::from("fleet.db"),
                node: None,
                out: PathBuf::from("out.jsonl"),
            })
        );
        assert_eq!(
            parse(&[
                "export",
                "--db=fleet.db",
                &format!("--node={NODE}"),
                "--out=out.jsonl",
            ])
            .unwrap(),
            Command::Export(ExportArgs {
                db: PathBuf::from("fleet.db"),
                node: Some([2_u8; 16]),
                out: PathBuf::from("out.jsonl"),
            })
        );
    }

    #[test]
    fn parses_train_and_eval_booleans() {
        assert_eq!(
            parse(&[
                "train",
                "--dataset",
                "dataset-normal-v1.jsonl",
                "--model-id",
                "temp-ewma-baseline",
                "--model-version",
                "1",
                "--out",
                "model.json",
            ])
            .unwrap(),
            Command::Train(TrainArgs {
                dataset: PathBuf::from("dataset-normal-v1.jsonl"),
                model_id: "temp-ewma-baseline".to_string(),
                model_version: 1,
                out: PathBuf::from("model.json"),
                allow_unlabeled: false,
            })
        );
        assert_eq!(
            parse(&[
                "train",
                "--dataset=ds.jsonl",
                "--model-id=temp-ewma-baseline",
                "--model-version=2",
                "--out=model.json",
                "--allow-unlabeled",
            ])
            .unwrap(),
            Command::Train(TrainArgs {
                dataset: PathBuf::from("ds.jsonl"),
                model_id: "temp-ewma-baseline".to_string(),
                model_version: 2,
                out: PathBuf::from("model.json"),
                allow_unlabeled: true,
            })
        );
        assert_eq!(
            parse(&[
                "eval",
                "--model",
                "model.json",
                "--dataset",
                "dataset-eval-v1.jsonl",
                "--out",
                "model-eval.json",
                "--gate",
            ])
            .unwrap(),
            Command::Eval(EvalArgs {
                model: PathBuf::from("model.json"),
                dataset: PathBuf::from("dataset-eval-v1.jsonl"),
                out: PathBuf::from("model-eval.json"),
                gate: true,
            })
        );
        assert_eq!(
            parse(&[
                "eval",
                "--model=model.json",
                "--dataset=ds.jsonl",
                "--out=report.json",
            ])
            .unwrap(),
            Command::Eval(EvalArgs {
                model: PathBuf::from("model.json"),
                dataset: PathBuf::from("ds.jsonl"),
                out: PathBuf::from("report.json"),
                gate: false,
            })
        );
    }

    #[test]
    fn rejects_unknown_subcommands_and_options() {
        assert!(parse(&[]).unwrap_err().contains("missing subcommand"));
        assert!(
            parse(&["frobnicate"])
                .unwrap_err()
                .contains("unknown subcommand")
        );
        assert!(
            parse(&["export", "--db", "a", "--out", "b", "--wat", "c"])
                .unwrap_err()
                .contains("unknown option: --wat")
        );
        assert!(
            parse(&["export", "--db", "a", "--out", "b", "extra"])
                .unwrap_err()
                .contains("unexpected positional argument")
        );
        assert!(
            parse(&["export", "--db", "a", "--out", "b", "-x"])
                .unwrap_err()
                .contains("unknown option: -x")
        );
        assert!(
            parse(&["export", "--db", "a", "--out", "b", "--"])
                .unwrap_err()
                .contains("unknown option: --")
        );
    }

    #[test]
    fn rejects_missing_empty_and_duplicate_boolean_values() {
        assert!(
            parse(&["export", "--db", "a"])
                .unwrap_err()
                .contains("--out is required")
        );
        assert!(
            parse(&["export", "--out", "b"])
                .unwrap_err()
                .contains("--db is required")
        );
        assert!(
            parse(&["export", "--db", "", "--out", "b"])
                .unwrap_err()
                .contains("must not be empty")
        );
        assert!(
            parse(&["export", "--db=", "--out", "b"])
                .unwrap_err()
                .contains("must not be empty")
        );
        assert!(
            parse(&["export", "--db", "a", "--out"])
                .unwrap_err()
                .contains("missing value for --out")
        );
        assert!(
            parse(&[
                "train",
                "--dataset",
                "d",
                "--model-id",
                "m",
                "--model-version",
                "1"
            ])
            .unwrap_err()
            .contains("--out is required")
        );
        assert!(
            parse(&[
                "train",
                "--dataset",
                "d",
                "--model-id",
                "m",
                "--model-version",
                "1",
                "--out",
                "o",
                "--allow-unlabeled=true",
            ])
            .unwrap_err()
            .contains("--allow-unlabeled does not take a value")
        );
        assert!(
            parse(&[
                "eval",
                "--model",
                "m",
                "--dataset",
                "d",
                "--out",
                "o",
                "--gate=1",
            ])
            .unwrap_err()
            .contains("--gate does not take a value")
        );
    }

    #[test]
    fn rejects_invalid_node_model_id_and_version() {
        let uppercase = "0202020202020202020202020202020A";
        assert!(
            parse(&["export", "--db", "a", "--out", "b", "--node", uppercase])
                .unwrap_err()
                .contains("--node")
        );
        assert!(
            parse(&["export", "--db", "a", "--out", "b", "--node", "0202"])
                .unwrap_err()
                .contains("--node")
        );
        assert!(
            parse(&[
                "train",
                "--dataset",
                "d",
                "--model-id",
                "Temp_Model",
                "--model-version",
                "1",
                "--out",
                "o",
            ])
            .unwrap_err()
            .contains("--model-id")
        );
        let long_id = "a".repeat(65);
        assert!(
            parse(&[
                "train",
                "--dataset",
                "d",
                "--model-id",
                &long_id,
                "--model-version",
                "1",
                "--out",
                "o",
            ])
            .unwrap_err()
            .contains("--model-id")
        );
        assert!(
            parse(&[
                "train",
                "--dataset",
                "d",
                "--model-id",
                "temp-ewma-baseline",
                "--model-version",
                "0",
                "--out",
                "o",
            ])
            .unwrap_err()
            .contains("at least 1")
        );
        assert!(
            parse(&[
                "train",
                "--dataset",
                "d",
                "--model-id",
                "temp-ewma-baseline",
                "--model-version",
                "abc",
                "--out",
                "o",
            ])
            .unwrap_err()
            .contains("positive integer")
        );
    }
}
