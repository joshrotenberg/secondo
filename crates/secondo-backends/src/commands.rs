//! The shell commands a backend ran, read back from its JSON event log.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::Value;

use crate::BackendKind;

/// Longest command text kept, in characters.
pub const MAX_COMMAND_CHARS: usize = 2000;

/// Most commands kept from one log.
pub const MAX_COMMANDS: usize = 2000;

/// One shell command the backend ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandRecord {
    /// The command line as the CLI reported it.
    pub command: String,
    /// The exit code, where the CLI reports one.
    pub exit_code: Option<i32>,
    /// `completed`, `failed`, `declined` (refused before it ran),
    /// `background` (started in the background; its outcome is not in the
    /// log) or `unknown` (no result seen, as when the job was stopped
    /// mid-command).
    pub status: String,
    /// Set when `command` was cut short.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
}

impl CommandRecord {
    fn new(command: &str, exit_code: Option<i32>, status: &str) -> CommandRecord {
        let mut record = CommandRecord {
            command: command.to_string(),
            exit_code,
            status: status.to_string(),
            truncated: false,
        };
        record.shorten(MAX_COMMAND_CHARS);
        record
    }

    /// Cut `command` to `max` characters.
    pub fn shorten(&mut self, max: usize) {
        if let Some((cut, _)) = self.command.char_indices().nth(max) {
            self.command.truncate(cut);
            self.truncated = true;
        }
    }
}

/// The commands in a job log, in the order they started, at most
/// [`MAX_COMMANDS`]. Claude Code: each `Bash` tool call, paired with its
/// tool result. A result marked as an error is `failed`, with the code from
/// its leading `Exit code N`, or `declined` when the final result lists the
/// call in `permission_denials`; a success reports no exit code. Codex:
/// each `command_execution` item, with its `exit_code` and `status`. Lines
/// that are not JSON are skipped.
pub fn commands<S: AsRef<str>>(
    kind: BackendKind,
    lines: impl IntoIterator<Item = S>,
) -> Vec<CommandRecord> {
    let mut out: Vec<CommandRecord> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let wanted: &[&str] = match kind {
        BackendKind::Claude => &["\"tool_use\"", "\"tool_result\"", "\"permission_denials\""],
        BackendKind::Codex => &["\"command_execution\""],
    };
    for line in lines {
        let line = line.as_ref();
        // Most lines are not about commands: skip them before parsing.
        if !wanted.iter().any(|w| line.contains(w)) {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match kind {
            BackendKind::Claude => claude_event(&event, &mut out, &mut by_id),
            BackendKind::Codex => codex_event(&event, &mut out, &mut by_id),
        }
    }
    out.truncate(MAX_COMMANDS);
    out
}

fn claude_event(event: &Value, out: &mut Vec<CommandRecord>, by_id: &mut HashMap<String, usize>) {
    if let Some(denied) = event["permission_denials"].as_array() {
        for d in denied {
            if let Some(&i) = d["tool_use_id"].as_str().and_then(|id| by_id.get(id)) {
                out[i].status = "declined".to_string();
                out[i].exit_code = None;
            }
        }
    }
    let Some(content) = event["message"]["content"].as_array() else {
        return;
    };
    for item in content {
        match item["type"].as_str() {
            Some("tool_use") if item["name"] == "Bash" => {
                let Some(command) = item["input"]["command"].as_str() else {
                    continue;
                };
                let background = item["input"]["run_in_background"].as_bool() == Some(true);
                let record = CommandRecord::new(
                    command,
                    None,
                    if background { "background" } else { "unknown" },
                );
                if let Some(id) = item["id"].as_str() {
                    by_id.insert(id.to_string(), out.len());
                }
                out.push(record);
            }
            Some("tool_result") => {
                let Some(&i) = item["tool_use_id"].as_str().and_then(|id| by_id.get(id)) else {
                    continue;
                };
                let record = &mut out[i];
                if record.status != "unknown" {
                    // Background, or already declined.
                    continue;
                }
                if item["is_error"].as_bool() != Some(true) {
                    record.status = "completed".to_string();
                    continue;
                }
                let text = match &item["content"] {
                    Value::String(s) => s.clone(),
                    Value::Array(parts) => parts
                        .iter()
                        .filter_map(|p| p["text"].as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => String::new(),
                };
                record.status = "failed".to_string();
                record.exit_code = text
                    .trim_start()
                    .strip_prefix("Exit code ")
                    .and_then(|rest| rest.split_whitespace().next())
                    .and_then(|n| n.parse().ok());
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
    let exit_code = item["exit_code"]
        .as_i64()
        .and_then(|c| i32::try_from(c).ok());
    let record = CommandRecord::new(command, exit_code, status);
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
    use serde_json::json;

    #[test]
    fn claude_bash_calls_pair_with_their_results() {
        let log = include_str!("../fixtures/claude-2.1.353-commands.jsonl");
        let got = commands(BackendKind::Claude, log.lines());
        assert_eq!(
            got,
            vec![
                CommandRecord::new("echo hello", None, "completed"),
                CommandRecord::new("false", Some(1), "failed"),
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
            vec![CommandRecord::new(
                "/bin/zsh -lc 'cat notes.txt'",
                Some(0),
                "completed"
            )]
        );
        // A command still running when the job stopped.
        let started = log.lines().filter(|l| l.contains("item.started"));
        let got = commands(BackendKind::Codex, started.chain(["not json"]));
        assert_eq!(got[0].status, "unknown");
        assert_eq!(got[0].exit_code, None);
    }

    #[test]
    fn denied_background_and_long_claude_commands() {
        let tool_use = |id: &str, command: &str, background: bool| {
            json!({"type": "assistant", "message": {"content": [{
                "type": "tool_use", "id": id, "name": "Bash",
                "input": {"command": command, "run_in_background": background}
            }]}})
            .to_string()
        };
        let tool_result = |id: &str, error: bool, text: &str| {
            json!({"type": "user", "message": {"content": [{
                "type": "tool_result", "tool_use_id": id, "is_error": error, "content": text
            }]}})
            .to_string()
        };
        let long = "x".repeat(MAX_COMMAND_CHARS + 10);
        let log = [
            tool_use("a", "rm -rf build", false),
            tool_result("a", true, "Permission to use Bash has been denied."),
            tool_use("b", "npm run dev", true),
            tool_result("b", false, "Command running in background with ID: 1"),
            tool_use("c", &long, false),
            json!({"type": "result", "permission_denials": [
                {"tool_name": "Bash", "tool_use_id": "a", "tool_input": {}}
            ]})
            .to_string(),
        ];
        let got = commands(BackendKind::Claude, &log);
        assert_eq!(got[0].status, "declined");
        assert_eq!(got[0].exit_code, None);
        assert_eq!(got[1].status, "background");
        assert_eq!(got[2].status, "unknown");
        assert!(got[2].truncated);
        assert_eq!(got[2].command.chars().count(), MAX_COMMAND_CHARS);
    }
}
