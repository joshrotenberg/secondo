//! Live smoke run: the real `secondo serve` against the real Claude Code and
//! Codex CLIs, with short prompts. Every test is ignored and also needs
//! `SECONDO_LIVE=1`, so CI never calls a model:
//!
//! ```text
//! SECONDO_LIVE=1 cargo test -p secondo --test live -- --ignored --test-threads 1
//! ```
//!
//! Each test uses a temp state directory, a temp secondo config and a temp
//! git repository. The CLIs' own config and sign-in are inherited, as in
//! normal use. `SECONDO_LIVE_CLAUDE_MODEL` (default `haiku`) and
//! `SECONDO_LIVE_CODEX_MODEL` (default: the CLI's own) pick the models.
//! Results are recorded in `docs/live-runs.md`.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};

/// The longest one tool call may hold.
const CALL_LIMIT: Duration = Duration::from_secs(900);

fn live() -> bool {
    let on = std::env::var("SECONDO_LIVE").is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipped: set SECONDO_LIVE=1 to call real models");
    }
    on
}

struct Server {
    _child: Child,
    stdin: ChildStdin,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl Server {
    async fn start(dir: &Path, workspace: &Path) -> Server {
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_secondo"));
        command
            .arg("serve")
            .current_dir(workspace)
            .env("SECONDO_STATE_DIR", dir.join("state"))
            .env("SECONDO_CONFIG", dir.join("config.toml"))
            .env_remove("SECONDO_DEPTH")
            .env_remove("SECONDO_CLAUDE_BIN")
            .env_remove("SECONDO_CODEX_BIN")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut server = Server {
            _child: child,
            stdin,
            lines,
            next_id: 1,
        };
        server
            .request(
                "initialize",
                json!({"protocolVersion": "2025-11-25", "capabilities": {},
                    "clientInfo": {"name": "secondo-live", "version": "0"}}),
            )
            .await;
        server
            .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        server
    }

    async fn send(&mut self, message: Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let read = async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("server exited");
                let message: Value = serde_json::from_str(&line).unwrap();
                if message.get("id") == Some(&json!(id)) {
                    return message;
                }
            }
        };
        let message = tokio::time::timeout(CALL_LIMIT, read)
            .await
            .expect("no response in time");
        assert!(message.get("error").is_none(), "{message}");
        message["result"].clone()
    }

    /// Call a tool and, if its job is still running, collect the result.
    async fn call(&mut self, tool: &str, mut arguments: Value) -> Value {
        arguments["wait_seconds"] = json!(600);
        let result = self
            .request("tools/call", json!({"name": tool, "arguments": arguments}))
            .await;
        let mut envelope = result["structuredContent"].clone();
        while envelope["job"]["state"] == "running" {
            let id = envelope["job"]["id"].as_str().unwrap().to_string();
            let result = self
                .request(
                    "tools/call",
                    json!({"name": "secondo_job_result",
                        "arguments": {"job_id": id, "wait_seconds": 600}}),
                )
                .await;
            envelope = result["structuredContent"].clone();
        }
        envelope
    }
}

fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@localhost")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@localhost")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// A repository with a small function, then an uncommitted change that
/// breaks it: the review should find the bug.
fn repo(dir: &Path) -> PathBuf {
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    std::fs::write(
        work.join("calc.py"),
        "def average(xs):\n    \"\"\"Mean of a non-empty list.\"\"\"\n    return sum(xs) / len(xs)\n",
    )
    .unwrap();
    std::fs::write(work.join("notes.txt"), "The release number is 42.\n").unwrap();
    git(&work, &["add", "."]);
    git(&work, &["commit", "-q", "-m", "first"]);
    std::fs::write(
        work.join("calc.py"),
        "def average(xs):\n    \"\"\"Mean of a non-empty list.\"\"\"\n    return sum(xs) / (len(xs) - 1)\n",
    )
    .unwrap();
    work
}

fn model(backend: &str) -> Option<String> {
    match backend {
        "claude" => {
            Some(std::env::var("SECONDO_LIVE_CLAUDE_MODEL").unwrap_or_else(|_| "haiku".to_string()))
        }
        _ => std::env::var("SECONDO_LIVE_CODEX_MODEL").ok(),
    }
}

fn args(backend: &str, mut extra: Value) -> Value {
    extra["backend"] = json!(backend);
    if let Some(m) = model(backend) {
        extra["model"] = json!(m);
    }
    extra
}

fn report(step: &str, envelope: &Value) {
    let job = &envelope["job"];
    eprintln!(
        "{step}: ok={} state={} backend={} model={} duration_ms={}",
        envelope["ok"], job["state"], job["backend"], job["resolved"]["model"], job["duration_ms"]
    );
}

async fn smoke(backend: &str) {
    let dir = tempfile::tempdir().unwrap();
    let work = repo(dir.path());
    let mut server = Server::start(dir.path(), &work).await;

    let backends = server
        .request(
            "tools/call",
            json!({"name": "secondo_backends", "arguments": {}}),
        )
        .await;
    let found = backends["structuredContent"]["backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["backend"] == backend)
        .cloned()
        .unwrap_or(Value::Null);
    eprintln!("{backend}: {found}");
    assert_eq!(found["installed"], true, "{found}");

    let ask = server
        .call(
            "secondo_ask",
            args(
                backend,
                json!({"question": "What number is in notes.txt? Answer with the number only."}),
            ),
        )
        .await;
    report("ask", &ask);
    assert_eq!(ask["ok"], true, "{ask}");
    assert!(
        ask["result"]["answer"]
            .as_str()
            .unwrap_or_default()
            .contains("42"),
        "{ask}"
    );

    let id = ask["job"]["id"].as_str().unwrap();
    let follow = server
        .call(
            "secondo_ask",
            args(
                backend,
                json!({"question": "What number did you just give? Answer with the number only.",
                    "continue_from": id}),
            ),
        )
        .await;
    report("continue_from", &follow);
    assert_eq!(follow["ok"], true, "{follow}");
    assert!(
        follow["result"]["answer"]
            .as_str()
            .unwrap_or_default()
            .contains("42"),
        "{follow}"
    );

    let review = server
        .call(
            "secondo_review",
            args(backend, json!({"focus": "correctness of average"})),
        )
        .await;
    report("review", &review);
    assert_eq!(review["ok"], true, "{review}");
    let findings = review["result"]["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["file"].as_str() == Some("calc.py")),
        "the off-by-one in calc.py is found: {review}"
    );

    let challenge = server
        .call(
            "secondo_challenge",
            args(
                backend,
                json!({"subject": {"text": "Plan: store user passwords in plain text in a CSV file so support can read them out over the phone."}}),
            ),
        )
        .await;
    report("challenge", &challenge);
    assert_eq!(challenge["ok"], true, "{challenge}");
    assert!(
        !challenge["result"]["findings"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{challenge}"
    );
}

#[tokio::test]
#[ignore = "calls a real model; run with SECONDO_LIVE=1 and --ignored"]
async fn live_claude() {
    if live() {
        smoke("claude").await;
    }
}

#[tokio::test]
#[ignore = "calls a real model; run with SECONDO_LIVE=1 and --ignored"]
async fn live_codex() {
    if live() {
        smoke("codex").await;
    }
}

/// A delegate job and a continuation of it: the continuation resumes the
/// same backend session (it knows what it did) and builds on the branch.
async fn delegate_continue(backend: &str) {
    let dir = tempfile::tempdir().unwrap();
    let work = repo(dir.path());
    let mut server = Server::start(dir.path(), &work).await;
    let first = server
        .call(
            "secondo_delegate",
            args(
                backend,
                json!({"task": "Create a file named codeword.txt containing the single word: heron"}),
            ),
        )
        .await;
    report("delegate", &first);
    assert_eq!(first["ok"], true, "{first}");
    assert!(first["result"]["branch"].is_string(), "{first}");
    let id = first["job"]["id"].as_str().unwrap();
    let second = server
        .call(
            "secondo_delegate",
            json!({"task": "Add a second line to the file you created in your previous turn: done. \
                Then state that file's name.", "continue_from": id}),
        )
        .await;
    report("delegate continue_from", &second);
    assert_eq!(second["ok"], true, "{second}");
    assert_eq!(second["result"]["continued_from"], id);
    let branch = second["result"]["branch"].as_str().unwrap();
    let out = std::process::Command::new("git")
        .current_dir(&work)
        .args(["show", &format!("{branch}:codeword.txt")])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("heron") && text.contains("done"), "{text}");

    // A chain: the third job resumes the same session at the same path.
    let second_id = second["job"]["id"].as_str().unwrap();
    let third = server
        .call(
            "secondo_delegate",
            json!({"task": "Add a third line to that same file: end", "continue_from": second_id}),
        )
        .await;
    report("delegate chain", &third);
    assert_eq!(third["ok"], true, "{third}");
    let branch = third["result"]["branch"].as_str().unwrap();
    let out = std::process::Command::new("git")
        .current_dir(&work)
        .args(["show", &format!("{branch}:codeword.txt")])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("heron") && text.contains("done") && text.contains("end"),
        "{text}"
    );
}

#[tokio::test]
#[ignore = "calls a real model; run with SECONDO_LIVE=1 and --ignored"]
async fn live_claude_delegate_continue() {
    if live() {
        delegate_continue("claude").await;
    }
}
