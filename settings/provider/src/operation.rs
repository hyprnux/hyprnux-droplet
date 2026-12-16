//! What root wrote in `operation.json` (schema 1 of
//! `docs/SETTINGS-CONTRACT.md`, section 4): the operation in progress, or
//! the last one since the boot.
//!
//! The outcome is read on `result`, never on `state`: `result` is `null`
//! while the operation runs, then one word of a closed list whose unknown
//! words read as `failed`. A step or a verb this program does not know
//! gives the page's generic "operation in progress" with no step sentence.
//!
//! Whether the process that wrote `running` is still alive cannot be asked
//! here: the sandbox has its own process namespace and shows no process of
//! the computer. The engine closes the file of a process that died
//! (`op finish`, as `interrupted`), and the file is gone at the next boot.

use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use crate::read::{read_file, OPERATION_FILE, OPERATION_MAX};

/// `verb`. Unknown reads as no step text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verb {
    Install,
    Remove,
    Undo,
    Sync,
    #[serde(other)]
    Unknown,
}

/// `step`. Unknown reads as no text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Queued,
    Planning,
    Applying,
    Removing,
    Fetching,
    Finishing,
    #[serde(other)]
    Unknown,
}

impl Step {
    /// The code the page's `progress` control maps to a sentence, `None`
    /// for a step with no sentence.
    pub fn code(self) -> Option<&'static str> {
        match self {
            Self::Queued => Some("queued"),
            Self::Planning => Some("planning"),
            Self::Applying => Some("applying"),
            Self::Removing => Some("removing"),
            Self::Finishing => Some("finishing"),
            Self::Fetching | Self::Unknown => None,
        }
    }
}

/// `result`. Unknown reads as `failed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpResult {
    Ok,
    Partial,
    Busy,
    NotApplicable,
    Refused,
    Interrupted,
    #[serde(other)]
    Failed,
}

/// `progress`: the droplets handled so far, out of all of them.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub struct Progress {
    #[serde(default)]
    pub done: u64,
    #[serde(default)]
    pub total: u64,
}

/// The operation file.
#[derive(Debug, Clone, Deserialize)]
pub struct Operation {
    pub verb: Verb,
    #[serde(default)]
    pub step: Option<Step>,
    #[serde(default)]
    pub progress: Option<Progress>,
    #[serde(default)]
    pub droplets: Vec<String>,
    #[serde(default)]
    pub result: Option<OpResult>,
}

impl Operation {
    /// The operation runs: its file holds no result yet.
    pub fn running(&self) -> bool {
        self.result.is_none()
    }

    /// The result worth showing once the operation ended: every one but
    /// `ok`, whose outcome the rows of the page show.
    pub fn failure(&self) -> Option<OpResult> {
        self.result.filter(|result| *result != OpResult::Ok)
    }
}

/// The operation `bytes` hold, or `None` when they are not schema 1 of
/// this shape.
pub fn parse(bytes: &[u8]) -> Option<Operation> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    if value.get("schema").and_then(Value::as_u64) != Some(1) {
        return None;
    }
    serde_json::from_value(value).ok()
}

/// The operation in `dir`, or `None` when there is none to show: no file,
/// or one that cannot be read.
pub fn read(dir: &Path) -> Option<Operation> {
    let bytes = read_file(dir, OPERATION_FILE, OPERATION_MAX).ok()?;
    parse(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse_json(value: &Value) -> Option<Operation> {
        parse(value.to_string().as_bytes())
    }

    #[test]
    fn a_running_operation_has_no_result() {
        let op = parse_json(&json!({
            "schema": 1, "verb": "install", "name": "camera-ipu6", "state": "running",
            "step": "applying", "progress": {"done": 1, "total": 2},
            "droplets": ["camera-ipu6", "camera-hm1092-ir"], "pid": 4242,
            "finished_at": null, "result": null
        }))
        .unwrap();
        assert!(op.running());
        assert_eq!(op.failure(), None);
        assert_eq!(op.step, Some(Step::Applying));
        assert_eq!(op.progress.unwrap().total, 2);
    }

    #[test]
    fn the_outcome_is_read_on_result_and_never_on_state() {
        // `state` says `failed` for a partial result and `done` for ok: a
        // page that read it would draw them the wrong way round.
        let partial = parse_json(&json!({
            "schema": 1, "verb": "install", "state": "failed", "step": null,
            "result": "partial"
        }))
        .unwrap();
        assert!(!partial.running());
        assert_eq!(partial.failure(), Some(OpResult::Partial));
        let ok = parse_json(&json!({
            "schema": 1, "verb": "remove", "state": "done", "result": "ok"
        }))
        .unwrap();
        assert!(!ok.running());
        assert_eq!(ok.failure(), None);
        // A `running` state beside a result is still an ended operation.
        let odd = parse_json(&json!({
            "schema": 1, "verb": "undo", "state": "running", "result": "failed"
        }))
        .unwrap();
        assert!(!odd.running());
    }

    #[test]
    fn a_process_that_died_is_closed_by_the_engine_as_interrupted() {
        let op = parse_json(&json!({
            "schema": 1, "verb": "install", "state": "failed", "step": null,
            "finished_at": "2026-12-07T09:31:00Z", "result": "interrupted"
        }))
        .unwrap();
        assert_eq!(op.failure(), Some(OpResult::Interrupted));
    }

    #[test]
    fn every_closed_list_has_its_fallback() {
        let op = parse_json(&json!({
            "schema": 1, "verb": "teleport", "step": "dancing", "result": "exploded"
        }))
        .unwrap();
        assert_eq!(op.verb, Verb::Unknown);
        assert_eq!(op.step, Some(Step::Unknown));
        assert_eq!(op.step.and_then(Step::code), None);
        assert_eq!(op.result, Some(OpResult::Failed));
        assert_eq!(Step::Fetching.code(), None);
    }

    #[test]
    fn another_schema_or_shape_is_not_read() {
        assert!(parse_json(&json!({"schema": 2, "verb": "install"})).is_none());
        assert!(parse_json(&json!({"schema": 1})).is_none());
        assert!(parse_json(&json!({
            "schema": 1, "verb": "install", "progress": {"done": -1}
        }))
        .is_none());
        assert!(parse(b"{").is_none());
    }
}
