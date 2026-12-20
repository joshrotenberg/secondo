//! Host hook events and what the Session and Inbox hooks say.
//!
//! Pure functions: the `secondo hook` command reads the event, does one
//! database transaction and prints what these functions return.

use secondo_core::{Envelope, JobInfo, JobState};
use serde::Deserialize;
use serde_json::{Value, json};

/// Hook output is cut at this many bytes.
pub const MAX_OUTPUT_BYTES: usize = 8 * 1024;

/// At most this many finished jobs are announced per event.
pub const MAX_LINES: usize = 5;

/// The host that ran the hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    /// Claude Code.
    Claude,
    /// Codex.
    Codex,
}

impl Host {
    /// Parse `claude` or `codex`.
    pub fn parse(s: &str) -> Option<Host> {
        match s {
            "claude" => Some(Host::Claude),
            "codex" => Some(Host::Codex),
            _ => None,
        }
    }

    /// The name stored in the database.
    pub fn as_str(self) -> &'static str {
        match self {
            Host::Claude => "claude",
            Host::Codex => "codex",
        }
    }
}

/// The fields of a hook event that secondo reads. Both hosts send these
/// names; unknown fields are ignored.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Event {
    /// `SessionStart`, `UserPromptSubmit` and so on.
    #[serde(default)]
    pub hook_event_name: String,
    /// The host's session ID.
    #[serde(default)]
    pub session_id: Option<String>,
    /// The host's transcript file.
    #[serde(default)]
    pub transcript_path: Option<String>,
    /// The session's working directory.
    #[serde(default)]
    pub cwd: Option<String>,
    /// `SessionStart`: `startup`, `resume`, `clear` or `compact`.
    #[serde(default)]
    pub source: Option<String>,
    /// `Stop`: set when the agent is already continuing because a Stop hook
    /// blocked the last stop.
    #[serde(default)]
    pub stop_hook_active: Option<bool>,
    /// `PostToolUse`: the tool that ran.
    #[serde(default)]
    pub tool_name: Option<String>,
    /// `PostToolUse`: the tool's input.
    #[serde(default)]
    pub tool_input: Option<Value>,
    /// `PostToolUse`: what the tool returned.
    #[serde(default)]
    pub tool_response: Option<Value>,
    /// `PostToolUseFailure`: the failed call's error text, which holds its
    /// output.
    #[serde(default)]
    pub error: Option<String>,
    /// `PreToolUse` and `PostToolUse`: the call, the same in both.
    #[serde(default)]
    pub tool_use_id: Option<String>,
}

/// What a hook event is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Session hook, start.
    SessionStart,
    /// Session hook, end.
    SessionEnd,
    /// Inbox hook.
    Inbox,
    /// The stop review gate.
    Stop,
    /// Before a tool call: the commit trigger records HEAD.
    BeforeTool,
    /// Not an event secondo handles.
    Other,
}

impl Event {
    /// Parse event JSON. Anything unreadable is `None`.
    pub fn parse(text: &str) -> Option<Event> {
        serde_json::from_str(text).ok()
    }

    /// Which hook handles this event.
    pub fn kind(&self) -> Kind {
        match self.hook_event_name.as_str() {
            "SessionStart" => Kind::SessionStart,
            "SessionEnd" => Kind::SessionEnd,
            "UserPromptSubmit" | "PostToolUse" | "PostToolUseFailure" => Kind::Inbox,
            "Stop" => Kind::Stop,
            "PreToolUse" => Kind::BeforeTool,
            _ => Kind::Other,
        }
    }

    /// A start after compaction or a resume, when the agent has lost track
    /// of running jobs.
    pub fn reannounces(&self) -> bool {
        matches!(self.source.as_deref(), Some("compact" | "resume"))
    }
}

fn state_word(state: JobState) -> &'static str {
    match state {
        JobState::Running => "running",
        JobState::Completed => "completed",
        JobState::Failed => "failed",
        JobState::TimedOut => "timed out",
        JobState::Cancelled => "cancelled",
    }
}

/// One line for a finished job.
pub fn finished_line(info: &JobInfo, envelope: Option<&Envelope>) -> String {
    let mut detail = String::new();
    if let Some(n) = envelope
        .and_then(|e| e.result.as_ref())
        .and_then(|r| r.get("findings"))
        .and_then(Value::as_array)
        .map(Vec::len)
    {
        detail = format!(": {n} finding{}", if n == 1 { "" } else { "s" });
    } else if let Some(err) = envelope.and_then(|e| e.error.as_ref()) {
        let mut m: String = err.message.lines().next().unwrap_or("").to_string();
        if m.len() > 120 {
            let mut cut = 117;
            while !m.is_char_boundary(cut) {
                cut -= 1;
            }
            m.truncate(cut);
            m.push_str("...");
        }
        detail = format!(": {m}");
    }
    format!(
        "[secondo] {} {} on {} {}{} (secondo_job_result {})",
        info.id,
        info.kind,
        info.backend,
        state_word(info.state),
        detail,
        info.id
    )
}

/// The short line shown to the user for a finished review or challenge,
/// such as `secondo: review j-7k2q on codex (cross) completed: 1 finding`.
pub fn user_line(info: &JobInfo, envelope: Option<&Envelope>) -> String {
    let line = finished_line(info, envelope);
    let line = line
        .strip_prefix("[secondo] ")
        .unwrap_or(&line)
        .rsplit_once(" (secondo_job_result")
        .map_or(line.as_str(), |(head, _)| head)
        .to_string();
    let mode = info
        .resolved
        .mode
        .as_deref()
        .map(|m| format!(" ({m})"))
        .unwrap_or_default();
    // Put the mode after the backend: "review j-1 on codex (cross) ...".
    let on = format!(" on {}", info.backend);
    format!("secondo: {}", line.replacen(&on, &format!("{on}{mode}"), 1))
}

/// The envelope in a `PostToolUse` response of a secondo tool: the
/// envelope itself, its `structuredContent`, or a text block holding it.
/// Claude Code sends an MCP tool's result as a JSON string (#399), which
/// is parsed first.
pub fn envelope_in(response: &Value) -> Option<Envelope> {
    if let Some(text) = response.as_str() {
        let parsed = serde_json::from_str::<Value>(text).ok()?;
        // Once: a string inside the string is not a response.
        return (!parsed.is_string())
            .then(|| envelope_in(&parsed))
            .flatten();
    }
    let try_value = |v: &Value| serde_json::from_value::<Envelope>(v.clone()).ok();
    if let Some(e) = try_value(response).filter(|e| e.job.is_some() || e.error.is_some()) {
        return Some(e);
    }
    if let Some(sc) = response.get("structuredContent").and_then(try_value) {
        return Some(sc);
    }
    let blocks = response
        .as_array()
        .or_else(|| response.get("content").and_then(Value::as_array))?;
    blocks.iter().find_map(|b| {
        let text = b.get("text").and_then(Value::as_str)?;
        serde_json::from_str::<Envelope>(text).ok()
    })
}

/// One line for a job still running.
pub fn running_line(info: &JobInfo) -> String {
    format!(
        "[secondo] {} {} on {} is running (secondo_job_result {})",
        info.id, info.kind, info.backend, info.id
    )
}

/// The line that says more jobs are waiting.
pub fn more_line(n: usize) -> String {
    format!(
        "[secondo] {n} more finished job{} (secondo_job_status)",
        if n == 1 { "" } else { "s" }
    )
}

/// Why the stop gate blocks; the request that follows depends on the
/// report level.
pub const STOP_REVIEW_REASON: &str = "secondo stop review: this turn left uncommitted changes.";

/// The line note mode adds to the next prompt's context.
pub const STOP_REVIEW_NOTE: &str = "secondo: the last turn left uncommitted changes that were not \
reviewed. Consider calling secondo_review (target working_tree) before going on.";

/// What a shell command shipped, for the commit and PR trigger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shipped {
    /// `git commit`.
    Commit,
    /// `gh pr create`, with its `--base` when given.
    PullRequest {
        /// The base branch named on the command line.
        base: Option<String>,
    },
}

/// The simple commands in a shell line, as words: quotes group words and
/// hide separators, and `&`, `;`, `|` and newlines split commands. A
/// heredoc's body, from the line after its start through its terminator
/// line, is not commands and is skipped; without a terminator, the rest of
/// the line is body.
fn simple_commands(line: &str) -> Vec<Vec<String>> {
    let mut commands = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    // Heredocs started on the current line: each delimiter, and whether
    // `<<-` lets its terminator line start with tabs.
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let mut chars = line.chars().peekable();
    let end_word = |words: &mut Vec<String>, word: &mut String, in_word: &mut bool| {
        if *in_word {
            words.push(std::mem::take(word));
            *in_word = false;
        }
    };
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (None, '\\') => {
                if let Some(n) = chars.next() {
                    word.push(n);
                    in_word = true;
                }
            }
            (None, '&' | ';' | '|' | '\n') => {
                end_word(&mut words, &mut word, &mut in_word);
                if !words.is_empty() {
                    heredocs.extend(heredoc_delimiters(&words));
                    commands.push(std::mem::take(&mut words));
                }
                // The bodies follow the line, in order: skip each through
                // its terminator, then read commands again (#409).
                if c == '\n' {
                    for (delimiter, tabs) in std::mem::take(&mut heredocs) {
                        loop {
                            let mut body_line = String::new();
                            let mut ended = true;
                            for b in chars.by_ref() {
                                if b == '\n' {
                                    ended = false;
                                    break;
                                }
                                body_line.push(b);
                            }
                            let body_line = if tabs {
                                body_line.trim_start_matches('\t')
                            } else {
                                body_line.as_str()
                            };
                            if body_line == delimiter {
                                break;
                            }
                            if ended {
                                // No terminator: the rest is all body.
                                return commands;
                            }
                        }
                    }
                }
            }
            (None, c) if c.is_whitespace() => end_word(&mut words, &mut word, &mut in_word),
            (None, c) => {
                word.push(c);
                in_word = true;
            }
        }
    }
    end_word(&mut words, &mut word, &mut in_word);
    if !words.is_empty() {
        commands.push(words);
    }
    commands
}

/// The heredocs a simple command starts: `<<WORD`, `<<-WORD` or `<< WORD`,
/// with quotes already removed from the word. A here-string (`<<<`) is not
/// one.
fn heredoc_delimiters(words: &[String]) -> Vec<(String, bool)> {
    let mut found = Vec::new();
    let mut i = 0;
    while let Some(w) = words.get(i) {
        i += 1;
        let Some(rest) = w.strip_prefix("<<").filter(|r| !r.starts_with('<')) else {
            continue;
        };
        let (rest, tabs) = match rest.strip_prefix('-') {
            Some(r) => (r, true),
            None => (rest, false),
        };
        let delimiter = if rest.is_empty() {
            let Some(next) = words.get(i) else { continue };
            i += 1;
            next.as_str()
        } else {
            rest
        };
        // A redirection right after it is not part of it: `<<EOF>out`.
        let delimiter = delimiter
            .split(['<', '>'])
            .next()
            .unwrap_or_default()
            .to_string();
        found.push((delimiter, tabs));
    }
    found
}

/// What a `Bash` tool call may have shipped: each `git commit` and
/// `gh pr create` in it, from the command's words. Not counted: a dry run
/// or `--help`; `git -C` (another checkout); `gh pr create` with `--web`,
/// `--head` or `--repo`, since the branch may not be this one. The caller
/// still checks that a commit or a pull request was made.
pub fn shipped(tool_name: Option<&str>, tool_input: Option<&Value>) -> Vec<Shipped> {
    let Some(command) = tool_input
        .and_then(|i| i.get("command"))
        .and_then(Value::as_str)
        .filter(|_| tool_name == Some("Bash"))
    else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for words in simple_commands(command) {
        let Some(start) = command_start(&words) else {
            continue;
        };
        let other_repo = start.other_repo;
        let words = &words[start.at..];
        let at = |i: usize| words.get(i).map(String::as_str);
        let has = |flags: &[&str]| {
            words.iter().any(|w| {
                flags
                    .iter()
                    .any(|f| w == f || (f.starts_with("--") && w.starts_with(&format!("{f}="))))
            })
        };
        if has(&["--dry-run", "--help", "-h"]) {
            continue;
        }
        // The subcommand is the first word after `git` that is not an
        // option or an option's value.
        if at(0) == Some("git") {
            let mut i = 1;
            while let Some(w) = at(i) {
                if w == "-C" {
                    // Another checkout: its HEAD is not this one's.
                    i = usize::MAX;
                    break;
                } else if w == "-c" {
                    i += 2;
                } else if w.starts_with('-') {
                    i += 1;
                } else {
                    break;
                }
            }
            if at(i) == Some("commit") && !found.contains(&Shipped::Commit) {
                found.push(Shipped::Commit);
            }
        }
        if at(0) == Some("gh")
            && at(1) == Some("pr")
            && at(2) == Some("create")
            && !other_repo
            && !has(&["--web", "-w", "--head", "-H", "--repo", "-R"])
        {
            let base = words
                .iter()
                .position(|w| w == "--base" || w == "-B")
                .and_then(|i| at(i + 1).map(str::to_string))
                .or_else(|| {
                    words
                        .iter()
                        .find_map(|w| w.strip_prefix("--base=").map(str::to_string))
                });
            found.push(Shipped::PullRequest { base });
        }
    }
    found
}

/// Words that run the command after them, possibly with options: `env`,
/// `command`, `exec`, `time`, `nice`, and `rtk`, a tool whose Claude Code
/// hook rewrites `git ...` to `rtk git ...` before the call runs (#408).
/// With each, the options that take a separate argument.
const PREFIX_COMMANDS: &[(&str, &[&str])] = &[
    ("env", &["-u", "--unset"]),
    ("command", &[]),
    ("exec", &["-a"]),
    ("time", &["-f", "--format", "-o", "--output"]),
    ("nice", &["-n", "--adjustment"]),
    ("rtk", &[]),
];

/// Where the command itself starts in a simple command.
struct CommandStart {
    /// The index of its first word.
    at: usize,
    /// `GH_REPO` is set: `gh` works on another repository.
    other_repo: bool,
}

/// Where the command itself starts in `words`, past leading `NAME=value`
/// assignments and [`PREFIX_COMMANDS`] with their options. `None` when the
/// prefix sends the command elsewhere or does not run it: a `GIT_DIR` or
/// `GIT_WORK_TREE` assignment, `env -C` or `env -S`, `command -v`, or an
/// option missing its argument.
fn command_start(words: &[String]) -> Option<CommandStart> {
    let assignment = |w: &str| {
        w.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && !name.starts_with(|c: char| c.is_ascii_digit())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        })
    };
    let mut start = CommandStart {
        at: 0,
        other_repo: false,
    };
    let i = &mut start.at;
    while let Some(w) = words.get(*i) {
        if assignment(w) {
            if w.starts_with("GIT_DIR=") || w.starts_with("GIT_WORK_TREE=") {
                return None;
            }
            start.other_repo |= w.starts_with("GH_REPO=");
            *i += 1;
        } else if let Some((name, takes_value)) =
            PREFIX_COMMANDS.iter().find(|(name, _)| *name == w.as_str())
        {
            *i += 1;
            while let Some(o) = words.get(*i).filter(|o| o.starts_with('-') && o.len() > 1) {
                *i += 1;
                if o == "--" {
                    break;
                }
                let short = !o.starts_with("--");
                // `env -C dir` runs elsewhere; `env -S` splits a string
                // this parser does not read; `command -v` only looks up.
                match *name {
                    "env" if o.starts_with("--chdir") || o.starts_with("--split-string") => {
                        return None;
                    }
                    "env" if short && (o.contains('C') || o.contains('S')) => return None,
                    "command" if short && (o.contains('v') || o.contains('V')) => return None,
                    _ => {}
                }
                if takes_value.contains(&o.as_str()) {
                    words.get(*i)?;
                    *i += 1;
                }
            }
        } else {
            break;
        }
    }
    (start.at < words.len()).then_some(start)
}

/// Claude Code's block-stop response, with a line shown to the user.
pub fn stop_block(reason: &str, system_message: &str) -> String {
    json!({"decision": "block", "reason": reason, "systemMessage": system_message}).to_string()
}

/// The JSON a hook prints to add `lines` to the agent's context, or `None`
/// when there is nothing to say. The text is cut to fit
/// [`MAX_OUTPUT_BYTES`].
pub fn output(event_name: &str, lines: &[String]) -> Option<String> {
    output_with(event_name, lines, &[])
}

/// [`output`], plus lines shown to the user as `systemMessage`.
pub fn output_with(event_name: &str, lines: &[String], user: &[String]) -> Option<String> {
    if lines.is_empty() && user.is_empty() {
        return None;
    }
    let mut text = String::new();
    for line in lines {
        // Leave room for the JSON around the text.
        if text.len() + line.len() + 1 > MAX_OUTPUT_BYTES - 512 {
            break;
        }
        text.push_str(line);
        text.push('\n');
    }
    let mut out = serde_json::Map::new();
    if !text.is_empty() {
        out.insert(
            "hookSpecificOutput".into(),
            json!({
                "hookEventName": event_name,
                "additionalContext": text.trim_end(),
            }),
        );
    }
    if !user.is_empty() {
        let mut shown = user.join("\n");
        if shown.len() > 1024 {
            let mut cut = 1021;
            while !shown.is_char_boundary(cut) {
                cut -= 1;
            }
            shown.truncate(cut);
            shown.push_str("...");
        }
        out.insert("systemMessage".into(), Value::String(shown));
    }
    Some(Value::Object(out).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_envelope_sent_as_a_json_string_is_read() {
        let envelope = json!({"ok": true, "job": {"id": "j-1", "kind": "review",
            "state": "completed", "backend": "codex", "workspace": "/w",
            "resolved": {"sandbox": "read_only", "mode": "cross"},
            "created_at": "2026-12-20T00:00:00Z"}});
        let text = envelope.to_string();
        let found = envelope_in(&Value::String(text.clone())).expect("string form");
        assert_eq!(found.job.unwrap().id, "j-1");
        // A string holding a string is not an envelope; nor is plain text.
        assert!(envelope_in(&Value::String(Value::String(text).to_string())).is_none());
        assert!(envelope_in(&json!("not json")).is_none());
    }
    use secondo_core::{ErrorCode, ErrorInfo, Resolved};

    fn info(state: JobState, kind: &str) -> JobInfo {
        JobInfo {
            id: "j-7k2q".into(),
            kind: kind.into(),
            state,
            backend: "codex".into(),
            workspace: "/w".into(),
            resolved: Resolved::default(),
            session: None,
            host_session: None,
            created_at: "2026-12-19T00:00:00Z".into(),
            duration_ms: None,
        }
    }

    fn envelope(result: Option<Value>, error: Option<ErrorInfo>) -> Envelope {
        Envelope {
            ok: error.is_none(),
            job: None,
            result,
            raw: None,
            usage: None,
            warnings: vec![],
            error,
            next_step: None,
        }
    }

    #[test]
    fn parses_a_recorded_claude_code_event() {
        let text = include_str!("../fixtures/claude-2.1.353-session-start.json");
        let e = Event::parse(text).unwrap();
        assert_eq!(e.kind(), Kind::SessionStart);
        assert_eq!(
            e.session_id.as_deref(),
            Some("f0020602-9252-4fb7-9c1c-ab44170e2191")
        );
        assert_eq!(e.cwd.as_deref(), Some("/home/user/project"));
        assert!(!e.reannounces());
        let text = include_str!("../fixtures/claude-2.1.353-user-prompt-submit.json");
        assert_eq!(Event::parse(text).unwrap().kind(), Kind::Inbox);
        assert!(Event::parse("not json").is_none());
    }

    #[test]
    fn parses_recorded_codex_events() {
        let start = include_str!("../fixtures/codex-0.179.0-session-start.json");
        let e = Event::parse(start).unwrap();
        assert_eq!(e.kind(), Kind::SessionStart);
        assert_eq!(
            e.session_id.as_deref(),
            Some("01a29095-0000-7000-8000-000000000000")
        );
        assert_eq!(e.cwd.as_deref(), Some("/home/user/project"));
        assert!(!e.reannounces());
        for (text, kind) in [
            (
                include_str!("../fixtures/codex-0.179.0-user-prompt-submit.json"),
                Kind::Inbox,
            ),
            (
                include_str!("../fixtures/codex-0.179.0-post-tool-use.json"),
                Kind::Inbox,
            ),
            (
                include_str!("../fixtures/codex-0.179.0-session-end.json"),
                Kind::SessionEnd,
            ),
        ] {
            let e = Event::parse(text).unwrap();
            assert_eq!(e.kind(), kind, "{text}");
            assert_eq!(
                e.session_id.as_deref(),
                Some("01a29095-0000-7000-8000-000000000000")
            );
        }
    }

    #[test]
    fn lines_name_the_job_and_the_call() {
        let e = envelope(Some(json!({"findings": [{}, {}]})), None);
        assert_eq!(
            finished_line(&info(JobState::Completed, "review"), Some(&e)),
            "[secondo] j-7k2q review on codex completed: 2 findings (secondo_job_result j-7k2q)"
        );
        let e = envelope(Some(json!({"answer": "x"})), None);
        assert_eq!(
            finished_line(&info(JobState::Completed, "ask"), Some(&e)),
            "[secondo] j-7k2q ask on codex completed (secondo_job_result j-7k2q)"
        );
        let e = envelope(
            None,
            Some(ErrorInfo::new(
                ErrorCode::JobTimeout,
                "no output for 300 s\nmore",
            )),
        );
        assert_eq!(
            finished_line(&info(JobState::TimedOut, "ask"), Some(&e)),
            "[secondo] j-7k2q ask on codex timed out: no output for 300 s (secondo_job_result j-7k2q)"
        );
        assert_eq!(
            more_line(1),
            "[secondo] 1 more finished job (secondo_job_status)"
        );
    }

    #[test]
    fn output_is_host_json_and_capped() {
        assert!(output("PostToolUse", &[]).is_none());
        let lines: Vec<String> = (0..500)
            .map(|i| format!("[secondo] line {i:040}"))
            .collect();
        let out = output("PostToolUse", &lines).unwrap();
        assert!(out.len() <= MAX_OUTPUT_BYTES, "{}", out.len());
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PostToolUse");
        assert!(
            v["hookSpecificOutput"]["additionalContext"]
                .as_str()
                .unwrap()
                .starts_with("[secondo] line")
        );
    }

    #[test]
    fn shipped_reads_commits_and_new_pull_requests() {
        let bash = |c: &str| shipped(Some("Bash"), Some(&json!({"command": c})));
        let commit = vec![Shipped::Commit];
        let pr = |base: Option<&str>| Shipped::PullRequest {
            base: base.map(str::to_string),
        };
        assert_eq!(bash("git commit -m x"), commit);
        assert_eq!(bash("git add -A && git commit -qm x"), commit);
        assert_eq!(bash("git -c user.name=a commit -m x"), commit);
        assert_eq!(bash("git -C ../repo commit -am x"), vec![]);
        assert_eq!(bash("git push && gh pr create --draft"), vec![pr(None)]);
        assert_eq!(
            bash("gh pr create --base release -t x"),
            vec![pr(Some("release"))]
        );
        assert_eq!(
            bash("gh pr create --base=release"),
            vec![pr(Some("release"))]
        );
        // Both, so each is weighed on its own.
        assert_eq!(
            bash("git commit -m x && git push && gh pr create -t y"),
            vec![Shipped::Commit, pr(None)]
        );
        // Flags inside a message or body are text, not options.
        assert_eq!(bash("git commit -m 'fix: document --help output'"), commit);
        assert_eq!(
            bash("gh pr create -t x --body \"see --head and --repo; ok\""),
            vec![pr(None)]
        );
        assert_eq!(bash("git commit --dry-run"), vec![]);
        assert_eq!(bash("gh pr create --help"), vec![]);
        assert_eq!(bash("gh pr create --web"), vec![]);
        assert_eq!(bash("gh pr create --head other"), vec![]);
        assert_eq!(bash("git log --grep commit"), vec![]);
        assert_eq!(bash("echo git commit"), vec![]);
        // A prefix or wrapper in front of git (#408).
        assert_eq!(bash("rtk git commit -q -am x"), commit);
        assert_eq!(bash("GIT_AUTHOR_DATE=now git commit -m x"), commit);
        assert_eq!(bash("env -u GIT_EDITOR GIT_X=1 git commit -m x"), commit);
        assert_eq!(bash("command git commit -m x"), commit);
        assert_eq!(bash("git add -A && rtk git commit -qm x"), commit);
        assert_eq!(bash("rtk gh pr create -t x"), vec![pr(None)]);
        assert_eq!(bash("GIT_DIR=../other/.git git commit -m x"), vec![]);
        assert_eq!(bash("GIT_WORK_TREE=/x git commit -m x"), vec![]);
        assert_eq!(bash("rtk echo git commit"), vec![]);
        assert_eq!(bash("env -C ../other git commit -m x"), vec![]);
        assert_eq!(bash("env -C../other gh pr create -t x"), vec![]);
        assert_eq!(bash("env -iC ../other git commit -m x"), vec![]);
        assert_eq!(bash("env -S 'git commit' -m x"), vec![]);
        assert_eq!(bash("GH_REPO=o/other gh pr create -t x"), vec![]);
        assert_eq!(bash("env --unset GIT_EDITOR git commit -qm x"), commit);
        assert_eq!(bash("exec -a review git commit -qm x"), commit);
        assert_eq!(bash("nice -n 5 git commit -qm x"), commit);
        assert_eq!(bash("command -v gh pr create"), vec![]);
        // An option missing its argument: no panic, and the next command
        // is still read.
        assert_eq!(bash("env -u"), vec![]);
        assert_eq!(bash("nice -n; git commit -qm x"), commit);
        assert_eq!(bash("gh pr view"), vec![]);
        // A heredoc body is not a command.
        assert_eq!(bash("cat <<'EOF' > notes\ngit commit -m x\nEOF"), vec![]);
        // Commands after the terminator are read (#409).
        assert_eq!(
            bash(
                "cat >> m.py <<'EOF'\n\ndef f():\n    pass\nEOF\ngit commit -q -am x && git log -1"
            ),
            commit
        );
        assert_eq!(
            bash("cat <<-EOF > n\n\tgit commit\n\tEOF\ngit commit -qm x"),
            commit
        );
        assert_eq!(bash("cat << END > n\nEOF\nEND\ngit commit -qm x"), commit);
        // Two heredocs on one line, read in order.
        assert_eq!(
            bash("cat <<A > a; cat <<B > b\ngit commit\nA\ngit commit\nB\ngit commit -qm x"),
            commit
        );
        assert_eq!(bash("cat <<A > a; cat <<B > b\nA\nB\necho done"), vec![]);
        assert_eq!(
            bash("cat <<EOF>/dev/null\nbody\nEOF\ngit commit -qm x"),
            commit
        );
        // A here-string is not a heredoc.
        assert_eq!(bash("grep x <<< \"$v\"\ngit commit -qm x"), commit);
        // No terminator: everything after is body.
        assert_eq!(bash("cat <<EOF\ngit commit -qm x"), vec![]);
        assert_eq!(
            shipped(Some("Edit"), Some(&json!({"command": "git commit"}))),
            vec![]
        );
    }

    #[test]
    fn output_with_shows_a_line_to_the_user() {
        let out: Value =
            serde_json::from_str(&output_with("PostToolUse", &[], &["secondo: x".into()]).unwrap())
                .unwrap();
        assert_eq!(out["systemMessage"], "secondo: x");
        assert!(out.get("hookSpecificOutput").is_none());
        assert_eq!(output_with("PostToolUse", &[], &[]), None);
    }
}
