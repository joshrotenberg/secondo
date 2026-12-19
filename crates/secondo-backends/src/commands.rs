//! The shell commands a backend ran, read back from its JSON event log.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::Value;

use crate::BackendKind;

/// One shell command the backend ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandRecord {
    /// The command line as the CLI reported it.
    pub command: String,
    /// The exit code, where the CLI reports one.
    pub exit_code: Option<i32>,
    /// `completed`, `failed`, `declined` or `unknown` (no result seen, as
    /// when the job was stopped mid-command).
    pub status: String,
}

/// The commands in a job log, in the order they started. Claude Code: each
/// `Bash` tool call, paired with its tool result; a result marked as an
/// error is `failed`, with the code from its leading `Exit code N`.
/// Codex: each `command_execution` item, with its `exit_code` and
/// `status`. Lines that are not JSON are skipped.
pub fn commands<'a>(
    kind: BackendKind,
    lines: impl IntoIterator<Item = &'a str>,
) -> Vec<CommandRecord> {
    let mut out: Vec<CommandRecord> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    for line in lines {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match kind {
            BackendKind::Claude => claude_event(&event, &mut out, &mut by_id),
            BackendKind::Codex => codex_event(&event, &mut out, &mut by_id),
        }
    }
    out
}

fn claude_event(event: &Value, out: &mut Vec<CommandRecord>, by_id: &mut HashMap<String, usize>) {
    let Some(content) = event["message"]["content"].as_array() else {
        return;
    };
    for item in content {
        match item["type"].as_str() {
            Some("tool_use") if item["name"] == "Bash" => {
                let Some(command) = item["input"]["command"].as_str() else {
                    continue;
                };
                if let Some(id) = item["id"].as_str() {
                    by_id.insert(id.to_string(), out.len());
                }
                out.push(CommandRecord {
                    command: command.to_string(),
                    exit_code: None,
                    status: "unknown".to_string(),
                });
            }
            Some("tool_result") => {
                let Some(&i) = item["tool_use_id"].as_str().and_then(|id| by_id.get(id)) else {
                    continue;
                };
                let failed = item["is_error"].as_bool().unwrap_or(false);
                let text = match &item["content"] {
                    Value::String(s) => s.clone(),
                    Value::Array(parts) => parts
                        .iter()
                        .filter_map(|p| p["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                };
                let record = &mut out[i];
                if failed {
                    record.status = "failed".to_string();
                    record.exit_code = text
                        .trim_start()
                        .strip_prefix("Exit code ")
                        .and_then(|rest| rest.split_whitespace().next())
                        .and_then(|n| n.parse().ok());
                } else {
                    record.status = "completed".to_string();
                    record.exit_code = Some(0);
                }
            }
            _ => {}
        }
    }
}

fn codex_event(event: &Value, out: &mut Vec<CommandRecord>, by_id: &mut HashMap<String, usize>) {
    let item = &event["item"];
    if item["type"] != "command_execution" {
        return;
    }
    let Some(command) = item["command"].as_str() else {
        return;
    };
    let status = item["status"]
        .as_str()
        .filter(|s| matches!(*s, "completed" | "failed" | "declined"))
        .unwrap_or("unknown");
    let record = CommandRecord {
        command: command.to_string(),
        exit_code: item["exit_code"]
            .as_i64()
            .and_then(|c| i32::try_from(c).ok()),
        status: status.to_string(),
    };
    let id = item["id"].as_str().map(str::to_string);
    match id.as_ref().and_then(|id| by_id.get(id)) {
        Some(&i) => out[i] = record,
        None => {
            if let Some(id) = id {
                by_id.insert(id, out.len());
            }
            out.push(record);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_bash_calls_pair_with_their_results() {
        let log = include_str!("../fixtures/claude-2.1.353-commands.jsonl");
        let got = commands(BackendKind::Claude, log.lines());
        assert_eq!(
            got,
            vec![
                CommandRecord {
                    command: "echo hello".into(),
                    exit_code: Some(0),
                    status: "completed".into(),
                },
                CommandRecord {
                    command: "false".into(),
                    exit_code: Some(1),
                    status: "failed".into(),
                },
            ]
        );
        // Other tools are not commands.
        let review = include_str!("../fixtures/claude-2.1.353-review.jsonl");
        assert!(commands(BackendKind::Claude, review.lines()).is_empty());
    }

    #[test]
    fn codex_command_items_update_in_place() {
        let log = include_str!("../fixtures/codex-0.177.4-ask.jsonl");
        let got = commands(BackendKind::Codex, log.lines());
        assert_eq!(
            got,
            vec![CommandRecord {
                command: "/bin/zsh -lc 'cat notes.txt'".into(),
                exit_code: Some(0),
                status: "completed".into(),
            }]
        );
        // A command still running when the job stopped.
        let started = log.lines().filter(|l| l.contains("item.started"));
        let got = commands(BackendKind::Codex, started.chain(["not json"]));
        assert_eq!(got[0].status, "unknown");
        assert_eq!(got[0].exit_code, None);
    }
}
