//! `secondo_dismiss`: remember findings the agent rejected as known or not
//! relevant, so later reviews and challenges of the same repository move
//! them to `dismissed` instead of raising them again (issue 68).

use std::path::Path;

use schemars::JsonSchema;
use secondo_core::db::Dismissal;
use secondo_core::{ErrorCode, ErrorInfo, git};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::serve::{App, Unknown, refuse_inside_job_to, refuse_unknown};

/// Why a finding is dismissed.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// A known issue, tracked or accepted.
    Known,
    /// Not a problem in this repository's code. Not for a correct finding
    /// that is merely outside the question asked.
    NotRelevant,
}

impl Reason {
    fn as_str(self) -> &'static str {
        match self {
            Reason::Known => "known",
            Reason::NotRelevant => "not_relevant",
        }
    }
}

/// Arguments of `secondo_dismiss`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub struct DismissInput {
    /// The finished review or challenge job that reported the findings.
    pub job_id: String,
    /// Finding IDs from that job's result, such as `f-2`. With `undo`, IDs
    /// from `findings` or `dismissed`.
    pub finding_ids: Vec<String>,
    /// `known` or `not_relevant`. Required unless `undo` is set.
    #[serde(default)]
    pub reason: Option<Reason>,
    /// Why, in a sentence; returned with the finding when it matches again.
    #[serde(default)]
    pub note: Option<String>,
    /// Remove these findings' dismissals instead.
    #[serde(default)]
    pub undo: bool,
    /// Arguments this tool does not have; refused before anything runs.
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: Unknown,
}

/// What `secondo_dismiss` returns.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct DismissOutput {
    /// False when the call was refused; `error` says why.
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
    /// The repository the dismissals belong to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    /// The finding IDs dismissed, or with `undo` restored.
    pub changed: Vec<String>,
    /// Every dismissal in the repository now, oldest first.
    pub dismissals: Vec<Dismissal>,
}

/// The repository a workspace's dismissals belong to: its canonical git
/// common directory (shared by every worktree), or the workspace itself
/// outside git.
/// `None` when the workspace no longer exists.
pub fn repo_key(workspace: &Path) -> Option<String> {
    if !workspace.is_dir() {
        return None;
    }
    git::repo_root(workspace)
        .ok()
        .and_then(|root| git::common_dir(&root))
        .or_else(|| std::fs::canonicalize(workspace).ok())
        .map(|p| p.display().to_string())
}

/// The dismissals for a job in `workspace`, as values for the findings
/// normalizer. Empty when there are none or the state cannot be read.
pub fn lookup(app: &App, workspace: &Path) -> Vec<Value> {
    let Ok(sup) = app.supervisor() else {
        return Vec::new();
    };
    let Some(repo) = repo_key(workspace) else {
        return Vec::new();
    };
    sup.dismissals(&repo)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|d| serde_json::to_value(d).ok())
        .collect()
}

pub fn run(app: &App, input: DismissInput) -> DismissOutput {
    match dismiss(app, input) {
        Ok(out) => out,
        Err(e) => DismissOutput {
            ok: false,
            error: Some(e),
            repository: None,
            changed: Vec::new(),
            dismissals: Vec::new(),
        },
    }
}

fn invalid(msg: impl Into<String>) -> ErrorInfo {
    ErrorInfo::new(ErrorCode::InvalidArgument, msg)
}

fn dismiss(app: &App, input: DismissInput) -> Result<DismissOutput, ErrorInfo> {
    refuse_unknown(&input.unknown, "", "")?;
    // A backend inside a job must not hide findings from the caller.
    refuse_inside_job_to(app, "dismiss findings")?;
    if input.finding_ids.is_empty() {
        return Err(invalid("`finding_ids` is empty"));
    }
    let reason = match (input.undo, input.reason) {
        (false, None) => {
            return Err(invalid("`reason` is required: `known` or `not_relevant`"));
        }
        (_, r) => r,
    };
    let sup = app.supervisor()?;
    let record = sup.record(&input.job_id)?;
    if record.info.kind != "review" && record.info.kind != "challenge" {
        return Err(invalid(format!(
            "job {} is a {} job; only review and challenge findings can be dismissed",
            input.job_id, record.info.kind
        )));
    }
    let Some(result) = record.envelope.as_ref().and_then(|e| e.result.as_ref()) else {
        return Err(invalid(format!(
            "job {} has no result yet; collect it with secondo_job_result first",
            input.job_id
        )));
    };
    let mut known: Vec<&Value> = Vec::new();
    for list in ["findings", "dismissed"] {
        if list == "dismissed" && !input.undo {
            continue;
        }
        if let Some(items) = result.get(list).and_then(Value::as_array) {
            known.extend(items);
        }
    }
    let find = |id: &str| {
        known
            .iter()
            .copied()
            .find(|f| f.get("id").and_then(Value::as_str) == Some(id))
    };
    let missing: Vec<&str> = input
        .finding_ids
        .iter()
        .map(String::as_str)
        .filter(|id| find(id).is_none())
        .collect();
    if !missing.is_empty() {
        return Err(invalid(format!(
            "job {} has no finding {}",
            input.job_id,
            missing.join(", ")
        )));
    }
    let repo = repo_key(Path::new(&record.info.workspace)).ok_or_else(|| {
        invalid(format!(
            "the workspace of job {}, {}, no longer exists",
            input.job_id, record.info.workspace
        ))
    })?;
    // Check every finding before writing any, so a refused call changes
    // nothing.
    if !input.undo {
        for id in &input.finding_ids {
            let f = find(id).expect("checked above");
            if f.get("file")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                return Err(invalid(format!(
                    "finding {id} names no file; only findings in a file can be dismissed"
                )));
            }
        }
    }
    let mut changed = Vec::new();
    for id in &input.finding_ids {
        let f = find(id).expect("checked above");
        let fingerprint = f
            .get("fingerprint")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if input.undo {
            // A `d-*` entry names the dismissal it matched; an `f-*` entry
            // its own fingerprint. Only that one dismissal is removed.
            let target = f
                .get("dismissal_fingerprint")
                .and_then(Value::as_str)
                .unwrap_or(&fingerprint);
            if sup.undismiss(&repo, target)? {
                changed.push(id.clone());
            }
            continue;
        }
        if f.get("file")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
        {
            return Err(invalid(format!(
                "finding {id} names no file; only findings in a file can be dismissed"
            )));
        }
        let text = |k: &str| f.get(k).and_then(Value::as_str).map(str::to_string);
        sup.dismiss(Dismissal {
            repo: repo.clone(),
            fingerprint,
            file: text("file").filter(|s| !s.is_empty()),
            line_start: f.get("line_start").and_then(Value::as_i64),
            line_end: f.get("line_end").and_then(Value::as_i64),
            title: text("title").unwrap_or_default(),
            reason: reason.expect("checked above").as_str().to_string(),
            note: input.note.clone().filter(|n| !n.trim().is_empty()),
            job_id: input.job_id.clone(),
            finding_id: id.clone(),
            at: 0,
        })?;
        changed.push(id.clone());
    }
    Ok(DismissOutput {
        ok: true,
        error: None,
        dismissals: sup.dismissals(&repo)?,
        repository: Some(repo),
        changed,
    })
}

#[cfg(test)]
mod tests {
    /// Every place that tells a host when to dismiss says a dismissal is
    /// repository-wide and that an off-topic but correct finding is not a
    /// reason (#375).
    #[test]
    fn the_guidance_says_not_to_dismiss_off_topic_findings() {
        for (name, text) in [
            (
                "claude skill",
                include_str!("../plugins/claude/skills/secondo/SKILL.md"),
            ),
            (
                "codex skill",
                include_str!("../plugins/codex/skills/secondo/SKILL.md"),
            ),
            (
                "review command",
                include_str!("../plugins/claude/commands/review.md"),
            ),
        ] {
            let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(flat.contains("every later review"), "{name}");
            assert!(
                flat.contains("never dismiss a correct finding because it is outside the question")
                    || flat.contains("never dismiss a correct finding because it is off-topic"),
                "{name}"
            );
        }
    }
}
