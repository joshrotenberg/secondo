//! End to end: the real `secondo serve` over stdio, driving a fake backend
//! (the secondo binary copied as `secondo-fake-*`, replaying a script).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};

const CLAUDE_FIXTURE: &str =
    include_str!("../../secondo-backends/fixtures/claude-2.1.353-ask.jsonl");
const CODEX_FIXTURE: &str = include_str!("../../secondo-backends/fixtures/codex-0.177.4-ask.jsonl");
const CLAUDE_REVIEW: &str =
    include_str!("../../secondo-backends/fixtures/claude-2.1.353-review.jsonl");
const CODEX_NATIVE: &str =
    include_str!("../../secondo-backends/fixtures/codex-0.177.4-native-review.jsonl");
const CODEX_REVIEW: &str =
    include_str!("../../secondo-backends/fixtures/codex-0.177.4-review.jsonl");

struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Lines<BufReader<ChildStdout>>,
    next_id: u64,
    dir: PathBuf,
}

fn exe_name(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// Copy the secondo binary as a fake backend with the given script.
fn fake(dir: &Path, name: &str, script: &str) -> PathBuf {
    let path = dir.join(exe_name(&format!("secondo-fake-{name}")));
    // A new file renamed into place, never a rewrite of the old one: on
    // macOS, a binary rewritten in place while an earlier server's process
    // still runs it is killed with SIGKILL when next run (#413).
    let fresh = dir.join(exe_name(&format!("secondo-fake-{name}.new")));
    std::fs::copy(env!("CARGO_BIN_EXE_secondo"), &fresh).unwrap();
    std::fs::rename(&fresh, &path).unwrap();
    std::fs::write(dir.join(format!("secondo-fake-{name}.script")), script).unwrap();
    path
}

impl Server {
    async fn start(dir: &Path, claude: &str, codex: &str, extra_env: &[(&str, &str)]) -> Server {
        let claude = fake(dir, "claude", claude);
        let codex = fake(dir, "codex", codex);
        let workspace = dir.join("work");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_secondo"));
        // A test can start the review git-read server instead.
        match extra_env.iter().find(|(k, _)| *k == "TEST_GIT_READS_ROOT") {
            Some((_, root)) => command.args(["git-reads", "--root", root]),
            None => command.arg("serve"),
        };
        if let Some((_, file)) = extra_env.iter().find(|(k, _)| *k == "TEST_GIT_READS_FILE") {
            command.args(["--file", file]);
        }
        command
            .current_dir(&workspace)
            .env("SECONDO_STATE_DIR", dir.join("state"))
            .env("SECONDO_CLAUDE_BIN", &claude)
            .env("SECONDO_CODEX_BIN", &codex)
            .env("CODEX_HOME", dir.join("codex-home"))
            // Sign-in comes from the fake, never the developer's keys.
            .env_remove("OPENAI_API_KEY")
            .env_remove("CODEX_API_KEY")
            .env_remove("CODEX_ACCESS_TOKEN")
            .env("SECONDO_CONFIG", dir.join("config.toml"))
            .env_remove("SECONDO_DEPTH")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
        for (k, v) in extra_env {
            command.env(k, v);
        }
        // A test can pose as a host by setting this (it reaches the child
        // too, which ignores it).
        let client = extra_env
            .iter()
            .find(|(k, _)| *k == "TEST_CLIENT_NAME")
            .map_or("test-client", |(_, v)| *v);
        let mut child = command.spawn().unwrap();
        let stdin = child.stdin.take();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut server = Server {
            child,
            stdin,
            lines,
            next_id: 1,
            dir: dir.to_path_buf(),
        };
        server
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": {"name": client, "version": "0"}
                }),
            )
            .await;
        server
            .send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        server
    }

    async fn send(&mut self, message: Value) {
        let stdin = self.stdin.as_mut().unwrap();
        let mut line = message.to_string();
        line.push('\n');
        stdin.write_all(line.as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
    }

    /// Send a request; return its result and the notifications seen first.
    async fn request(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        let mut notifications = Vec::new();
        let read = async {
            loop {
                let line = self
                    .lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("server closed stdout");
                let message: Value = serde_json::from_str(&line).unwrap();
                if message.get("id") == Some(&json!(id)) {
                    return message;
                }
                notifications.push(message);
            }
        };
        let message = tokio::time::timeout(Duration::from_secs(60), read)
            .await
            .expect("no response within 60 s");
        assert!(message.get("error").is_none(), "{message}");
        (message["result"].clone(), notifications)
    }

    /// A request whose response may be an error: the whole response.
    async fn raw_request(&mut self, method: &str, params: Value) -> Value {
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
                    .expect("server closed stdout");
                let message: Value = serde_json::from_str(&line).unwrap();
                if message.get("id") == Some(&json!(id)) {
                    return message;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(60), read)
            .await
            .expect("no response within 60 s")
    }

    /// Call a tool with a progress token; return its structured content,
    /// `isError`, and the progress messages.
    async fn call(&mut self, tool: &str, arguments: Value) -> (Value, bool, Vec<String>) {
        let (result, notifications) = self
            .request(
                "tools/call",
                json!({"name": tool, "arguments": arguments, "_meta": {"progressToken": "p"}}),
            )
            .await;
        let progress = notifications
            .iter()
            .filter(|n| n["method"] == "notifications/progress")
            .filter_map(|n| n["params"]["message"].as_str().map(str::to_string))
            .collect();
        (
            result["structuredContent"].clone(),
            result["isError"].as_bool().unwrap_or(false),
            progress,
        )
    }

    fn file(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join(name)).ok()
    }

    async fn wait_for_file(&self, name: &str) -> String {
        for _ in 0..100 {
            if let Some(text) = self.file(name).filter(|t| !t.is_empty()) {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{name} never appeared");
    }

    /// Close stdin and wait for the server to exit.
    async fn close(mut self) {
        self.stdin.take();
        let status = tokio::time::timeout(Duration::from_secs(20), self.child.wait())
            .await
            .expect("server did not exit after stdin closed")
            .unwrap();
        assert!(status.success(), "{status}");
    }
}

fn claude_script() -> String {
    format!("#version 2.1.353 (Claude Code)\n{CLAUDE_FIXTURE}")
}

fn codex_script() -> String {
    format!("#version codex-cli 0.177.4\n{CODEX_FIXTURE}")
}

/// An exited child that nothing has reaped does not count (#303).
#[cfg(unix)]
fn alive(pid: u32) -> bool {
    secondo_core::running(pid)
}

/// On Windows, `start_time` opens the process and checks it has not
/// exited.
#[cfg(windows)]
fn alive(pid: u32) -> bool {
    secondo_core::start_time(pid).is_some()
}

/// Wait up to five seconds for a process to exit.
async fn gone(pid: u32) -> bool {
    for _ in 0..50 {
        if !alive(pid) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn ask_claude_completes() {
    let dir = tempfile::tempdir().unwrap();
    // Progress keeps only the latest message, so pause after the tool call
    // long enough for the server to forward "using Read".
    let script: String = claude_script()
        .lines()
        .flat_map(|l| {
            let pause = l.contains("\"Read\"").then_some("#sleep 300");
            std::iter::once(l).chain(pause)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let mut server = Server::start(dir.path(), &script, &codex_script(), &[]).await;
    let (envelope, is_error, progress) = server
        .call(
            "secondo_ask",
            json!({"question": "What number is in notes.txt?", "backend": "claude", "context": "a hint"}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["job"]["state"], "completed");
    assert_eq!(envelope["job"]["backend"], "claude");
    assert_eq!(envelope["job"]["resolved"]["sandbox"], "read_only");
    assert_eq!(envelope["job"]["resolved"]["model"], "claude-opus-5-5");
    assert_eq!(
        envelope["result"]["answer"],
        "The number in notes.txt is 42."
    );
    assert!(
        envelope["job"]["session"]["resume"]
            .as_str()
            .unwrap()
            .starts_with("claude --resume ")
    );
    assert!(progress.iter().any(|m| m == "using Read"), "{progress:?}");

    let stdin = server.file("secondo-fake-claude.stdin").unwrap();
    assert!(stdin.contains("What number is in notes.txt?"));
    assert!(stdin.contains("a hint"));
    let args = server.file("secondo-fake-claude.args").unwrap();
    assert!(args.contains("dontAsk"));
    assert!(args.contains("--strict-mcp-config"));
    server.close().await;
}

#[tokio::test]
async fn ask_defaults_to_codex_for_a_non_codex_host() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_ask",
            json!({"question": "What number is in notes.txt?"}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["backend"], "codex");
    assert_eq!(
        envelope["result"]["answer"],
        "The number in `notes.txt` is 42."
    );
    assert_eq!(envelope["usage"]["output_tokens"], 142);
    let args = server.file("secondo-fake-codex.args").unwrap();
    assert!(args.contains("read-only"));
    server.close().await;
}

#[tokio::test]
async fn backend_failure_carries_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(
        dir.path(),
        "#stderr Error: something broke\n#exit 3\n",
        &codex_script(),
        &[],
    )
    .await;
    let (envelope, is_error, _) = server
        .call("secondo_ask", json!({"question": "q", "backend": "claude"}))
        .await;
    assert!(is_error);
    assert_eq!(envelope["job"]["state"], "failed");
    assert_eq!(envelope["error"]["code"], "backend_failed");
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(message.contains("code 3"), "{message}");
    assert!(message.contains("something broke"), "{message}");
    server.close().await;
}

#[tokio::test]
async fn held_call_returns_running_job_then_result_collects_it() {
    let dir = tempfile::tempdir().unwrap();
    let script = format!("#sleep 1500\n{}", claude_script());
    let mut server = Server::start(dir.path(), &script, &codex_script(), &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "wait_seconds": 0}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["state"], "running");
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    assert_eq!(envelope["next_step"]["tool"], "secondo_job_result");
    assert_eq!(envelope["next_step"]["arguments"]["job_id"], id.as_str());

    let (status, _, _) = server
        .call("secondo_job_status", json!({"job_id": id}))
        .await;
    assert_eq!(status["jobs"][0]["job"]["id"], id.as_str());

    let (envelope, is_error, _) = server
        .call(
            "secondo_job_result",
            json!({"job_id": id, "wait_seconds": 30}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["state"], "completed");
    assert_eq!(
        envelope["result"]["answer"],
        "The number in notes.txt is 42."
    );

    let (list, _, _) = server.call("secondo_job_status", json!({})).await;
    assert_eq!(list["jobs"].as_array().unwrap().len(), 1);
    server.close().await;
}

#[tokio::test]
async fn hard_timeout_stops_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), "#hang\n", &codex_script(), &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "timeout_seconds": 1, "wait_seconds": 30}),
        )
        .await;
    assert!(is_error);
    assert_eq!(envelope["job"]["state"], "timed_out");
    assert_eq!(envelope["error"]["code"], "job_timeout");
    server.close().await;
}

#[tokio::test]
async fn idle_watchdog_stops_a_silent_job() {
    let dir = tempfile::tempdir().unwrap();
    let script =
        "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"s\",\"model\":\"m\"}\n#hang\n";
    let mut server = Server::start(
        dir.path(),
        script,
        &codex_script(),
        // Long enough for a freshly copied fake to start under load.
        &[("SECONDO_IDLE_TIMEOUT_SECONDS", "3")],
    )
    .await;
    let (envelope, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "wait_seconds": 30}),
        )
        .await;
    assert_eq!(envelope["job"]["state"], "timed_out");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("printed nothing")
    );
    // It says how to give a quiet backend longer (#356).
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("idle_timeout_seconds")
    );
    // The session was known before the job was stopped.
    assert_eq!(envelope["job"]["session"]["provider_id"], "s");
    server.close().await;
}

#[tokio::test]
async fn cancel_kills_the_process_tree() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), "#child\n#hang\n", &codex_script(), &[]).await;
    let (envelope, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "wait_seconds": 0}),
        )
        .await;
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let child: u32 = server
        .wait_for_file("secondo-fake-claude.child")
        .await
        .trim()
        .parse()
        .unwrap();

    let (envelope, is_error, _) = server
        .call("secondo_job_cancel", json!({"job_id": id}))
        .await;
    assert!(
        !is_error,
        "a cancel that worked is not an error: {envelope}"
    );
    assert_eq!(envelope["ok"], true);
    assert_eq!(envelope["job"]["state"], "cancelled");
    assert!(envelope["error"].is_null(), "{envelope}");
    assert!(
        envelope["job"]["session"].is_null(),
        "Claude Code never reported a session: {envelope}"
    );
    assert!(gone(child).await, "grandchild {child} survived the cancel");
    server.close().await;
}

#[tokio::test]
async fn repeating_a_delegate_cancel_refreshes_its_saved_patch_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = "#version codex-cli 0.177.4\n#write made.txt=partial work\n#hang\n";
    let mut server = Server::start(dir.path(), &claude_script(), codex, &[]).await;
    let (running, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "write a note and wait", "backend": "codex", "wait_seconds": 0}),
        )
        .await;
    assert!(!is_error, "{running}");
    let id = running["job"]["id"].as_str().unwrap();
    let relative_worktree = format!("state/worktrees/{id}");
    assert_eq!(
        server
            .wait_for_file(&format!("{relative_worktree}/made.txt"))
            .await,
        "partial work\n"
    );
    let (cancelled, is_error, _) = server
        .call("secondo_job_cancel", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{cancelled}");
    assert_eq!(cancelled["job"]["state"], "cancelled");
    let branch = cancelled["result"]["ref"].as_str().unwrap();
    assert_eq!(
        git(&work, &["show", &format!("{branch}:made.txt")]),
        "partial work\n"
    );
    assert!(!dir.path().join(relative_worktree).exists());

    let state = dir.path().join("state");
    expire_result(&work, &cancelled["result"]);
    std::fs::remove_file(state.join("jobs").join(id).join("diff.patch")).unwrap();
    let (retrieved, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert_eq!(code_of(&retrieved, is_error), "job_cancelled");
    assert!(retrieved["result"]["take"].is_null(), "{retrieved}");
    assert!(retrieved["result"]["diff"].is_null(), "{retrieved}");

    let (repeated, is_error, _) = server
        .call("secondo_job_cancel", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{repeated}");
    assert_eq!(repeated["ok"], true);
    assert_eq!(repeated["job"]["state"], "cancelled");
    assert!(repeated["error"].is_null(), "{repeated}");
    assert_eq!(repeated["result"], retrieved["result"], "{repeated}");
    assert_eq!(repeated["warnings"], retrieved["warnings"], "{repeated}");
    server.close().await;
}

#[tokio::test]
async fn closing_stdin_cancels_running_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), "#child\n#hang\n", &codex_script(), &[]).await;
    let (envelope, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "wait_seconds": 0}),
        )
        .await;
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let child: u32 = server
        .wait_for_file("secondo-fake-claude.child")
        .await
        .trim()
        .parse()
        .unwrap();
    let state_dir = dir.path().join("state");
    server.close().await;
    assert!(gone(child).await, "grandchild {child} survived server exit");
    let result: Value = serde_json::from_str(
        &std::fs::read_to_string(state_dir.join("jobs").join(&id).join("result.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(result["job"]["state"], "cancelled");
}

/// Two backends that do not answer SIGTERM get their grace periods at the
/// same time, not one after the other (#430).
#[cfg(unix)]
#[tokio::test]
async fn server_exit_stops_slow_backends_together() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let slow = format!("#sleep 60000\n{}", codex_script());
    // Ignoring a signal is inherited through exec.
    let wrapper = dir.path().join("ignores-term");
    let fake = dir.path().join(exe_name("secondo-fake-codex"));
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\ntrap '' TERM\nexec '{}' \"$@\"\n",
            fake.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut server = Server::start(
        dir.path(),
        &claude_script(),
        &slow,
        &[("SECONDO_CODEX_BIN", wrapper.to_str().unwrap())],
    )
    .await;
    let (_, first) = slow_job(&mut server, dir.path()).await;
    let (_, second) = slow_job(&mut server, dir.path()).await;
    assert_ne!(first, second);
    // Past the shell, so the trap is set.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let start = std::time::Instant::now();
    server.close().await;
    let took = start.elapsed();
    assert!(gone(first).await && gone(second).await);
    // One grace period is 5 s; two in a row are 10 s.
    assert!(took >= Duration::from_secs(5), "exit took {took:?}");
    assert!(took < Duration::from_secs(9), "exit took {took:?}");
}

#[tokio::test]
async fn concurrency_limit_refuses_extra_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(
        dir.path(),
        "#hang\n",
        &codex_script(),
        &[("SECONDO_MAX_JOBS", "1")],
    )
    .await;
    let (first, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "wait_seconds": 0}),
        )
        .await;
    assert_eq!(first["job"]["state"], "running");
    let (second, is_error, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "codex", "wait_seconds": 0}),
        )
        .await;
    assert!(is_error);
    assert_eq!(second["error"]["code"], "concurrency_limit");
    assert_eq!(second["error"]["retryable"], true);
    server.close().await;
}

#[tokio::test]
async fn a_call_can_wait_for_a_free_job_slot() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let limit = [("SECONDO_MAX_JOBS", "1")];
    let mut busy = Server::start(dir.path(), "#hang\n", &codex_script(), &limit).await;
    let (first, _, _) = busy
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "wait_seconds": 0}),
        )
        .await;
    assert_eq!(first["job"]["state"], "running");
    let first_id = first["job"]["id"].as_str().unwrap().to_string();

    // Another server sharing the state directory.
    let other = dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let env = [
        ("SECONDO_MAX_JOBS", "1"),
        ("SECONDO_STATE_DIR", state.to_str().unwrap()),
    ];
    let mut waiting = Server::start(&other, &claude_script(), &codex_script(), &env).await;

    // A short wait still fails, and says it waited.
    let (refused, is_error, _) = waiting
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "codex", "wait_for_slot_seconds": 1}),
        )
        .await;
    assert!(is_error, "{refused}");
    assert_eq!(refused["error"]["code"], "concurrency_limit");
    assert!(
        refused["error"]["message"]
            .to_string()
            .contains("1 job was still running after waiting 1 s for it to end"),
        "{refused}"
    );

    // A longer wait starts once the running job ends.
    let ask = waiting.call(
        "secondo_ask",
        json!({"question": "q", "backend": "codex", "wait_for_slot_seconds": 30}),
    );
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(1500)).await;
        busy.call("secondo_job_cancel", json!({"job_id": first_id}))
            .await
    };
    let ((answer, is_error, _), (cancelled, _, _)) = tokio::join!(ask, cancel);
    assert_eq!(cancelled["job"]["state"], "cancelled", "{cancelled}");
    assert!(!is_error, "{answer}");
    assert_eq!(answer["job"]["state"], "completed", "{answer}");
    waiting.close().await;
    busy.close().await;
}

/// A continuation whose worktree is taken over while it waits for a slot
/// says so, at once, instead of reporting a full queue (#346).
#[tokio::test]
async fn a_waiting_continuation_that_loses_its_worktree_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let work = work_repo(dir.path());
    let shared = [("SECONDO_STATE_DIR", state.to_str().unwrap())];
    let quick = format!("#version codex-cli 0.177.4\n#write notes.txt=first\n{CODEX_FIXTURE}");
    let mut first = Server::start(dir.path(), &claude_script(), &quick, &shared).await;
    let (done, is_error, _) = first
        .call("secondo_delegate", json!({"task": "t", "workspace": work}))
        .await;
    assert!(!is_error, "{done}");
    let job = done["job"]["id"].as_str().unwrap().to_string();
    first.close().await;

    let limit = [
        ("SECONDO_MAX_JOBS", "1"),
        ("SECONDO_STATE_DIR", state.to_str().unwrap()),
    ];
    let mut busy = Server::start(dir.path(), "#hang\n", &codex_script(), &limit).await;
    let (held, _, _) = busy
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "wait_seconds": 0}),
        )
        .await;
    assert_eq!(held["job"]["state"], "running");

    // Its own fixtures: rewriting the busy server's would touch its
    // running backend.
    let other = dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let mut waiting = Server::start(&other, &claude_script(), &quick, &limit).await;
    // A plain full queue is still `concurrency_limit`.
    let (full, is_error, _) = waiting
        .call(
            "secondo_delegate",
            json!({"task": "again", "continue_from": job, "wait_seconds": 0}),
        )
        .await;
    assert!(is_error, "{full}");
    assert_eq!(full["error"]["code"], "concurrency_limit", "{full}");
    let claim = state.join("worktrees").join(format!("{job}.claim"));
    let call = waiting.call(
        "secondo_delegate",
        json!({"task": "again", "continue_from": job, "wait_seconds": 0,
               "wait_for_slot_seconds": 90}),
    );
    let take_over = async {
        for _ in 0..200 {
            let text = std::fs::read_to_string(&claim).unwrap_or_default();
            if text
                .lines()
                .next()
                .is_some_and(|l| l != job && !l.is_empty())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
        // The waiting call holds the claim lock, so cleanup cannot find
        // its claim expired meanwhile (#342).
        let lock =
            std::fs::File::open(state.join("claim-locks").join(format!("{job}.lock"))).unwrap();
        assert!(lock.try_lock().is_err(), "the claim lock is not held");
        drop(lock);
        // Replaced whole, as a takeover does.
        let aside = claim.with_extension("claim.new");
        std::fs::write(&aside, "j-other\n").unwrap();
        std::fs::rename(&aside, &claim).unwrap();
        std::time::Instant::now()
    };
    let ((refused, is_error, _), changed) = tokio::join!(call, take_over);
    assert!(changed.elapsed() < Duration::from_secs(10), "it waited on");
    assert!(is_error, "{refused}");
    assert_eq!(refused["error"]["code"], "invalid_argument", "{refused}");
    assert!(
        refused["error"]["message"]
            .to_string()
            .contains("was taken over by job j-other"),
        "{refused}"
    );
    let lock = std::fs::File::open(state.join("claim-locks").join(format!("{job}.lock"))).unwrap();
    assert!(lock.try_lock().is_ok(), "the claim lock was kept");
    waiting.close().await;
    busy.close().await;
}

#[tokio::test]
async fn closing_stdin_stops_a_slot_wait_and_removes_its_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let limit = [("SECONDO_MAX_JOBS", "1")];
    let mut busy = Server::start(dir.path(), "#hang\n", &codex_script(), &limit).await;
    let (first, _, _) = busy
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "wait_seconds": 0}),
        )
        .await;
    assert_eq!(first["job"]["state"], "running");

    let other = dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    let work = work_repo(&other);
    let env = [
        ("SECONDO_MAX_JOBS", "1"),
        ("SECONDO_STATE_DIR", state.to_str().unwrap()),
    ];
    let mut waiting = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    waiting
        .send(
            json!({"jsonrpc": "2.0", "id": 99, "method": "tools/call", "params": {
                "name": "secondo_delegate",
                "arguments": {"task": "t", "workspace": work, "backend": "codex",
                              "wait_for_slot_seconds": 120},
            }}),
        )
        .await;
    // The delegate prepares its worktree, then waits for the slot.
    for _ in 0..100 {
        if worktrees_left(dir.path()) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(worktrees_left(dir.path()), 1, "the delegate worktree");

    // The client goes away: the server stops the wait and exits.
    drop(waiting.stdin.take());
    let status = tokio::time::timeout(Duration::from_secs(10), waiting.child.wait())
        .await
        .expect("the server exits once stdin closes")
        .unwrap();
    assert!(status.success(), "{status:?}");
    assert_eq!(worktrees_left(dir.path()), 0, "the worktree is removed");
    busy.close().await;
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@localhost")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@localhost")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A repository in the server's workspace with one commit and an
/// uncommitted change.
fn work_repo(dir: &Path) -> PathBuf {
    let work = dir.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    git(&work, &["config", "core.autocrlf", "false"]);
    std::fs::write(work.join("notes.txt"), "draft\n").unwrap();
    git(&work, &["add", "notes.txt"]);
    git(&work, &["commit", "-q", "-m", "first"]);
    std::fs::write(work.join("notes.txt"), "The answer is 42.\n").unwrap();
    work
}

fn worktrees_left(dir: &Path) -> usize {
    std::fs::read_dir(dir.join("state").join("worktrees"))
        .map(|d| d.count())
        .unwrap_or(0)
}

#[tokio::test]
async fn review_returns_findings_and_removes_the_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n{CODEX_REVIEW}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call("secondo_review", json!({"focus": "the claim"}))
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["kind"], "review");
    assert_eq!(envelope["job"]["backend"], "codex");
    let result = &envelope["result"];
    assert_eq!(result["verdict"], "needs_attention");
    assert_eq!(result["findings"][0]["id"], "f-1");
    assert!(result["findings"][0]["fingerprint"].is_string());
    assert_eq!(result["coverage"]["files_reviewed"], json!(["notes.txt"]));
    assert_eq!(result["coverage"]["truncated"], false);

    let args = server.file("secondo-fake-codex.args").unwrap();
    assert!(args.contains("--output-schema"), "{args}");
    assert!(args.contains("--ephemeral"), "{args}");
    assert!(
        args.contains("worktrees"),
        "the backend runs in the snapshot: {args}"
    );
    let stdin = server.file("secondo-fake-codex.stdin").unwrap();
    assert!(stdin.contains("diff.patch"));
    assert!(stdin.contains("the claim"));
    assert!(
        stdin.contains("read the changed files listed below"),
        "{stdin}"
    );
    assert!(stdin.contains("`git blame`"), "a review may run git reads");

    // The job's worktree is gone and the caller's tree is untouched.
    assert_eq!(worktrees_left(dir.path()), 0);
    assert_eq!(git(&work, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(git(&work, &["status", "--porcelain"]).trim(), "M notes.txt");
    server.close().await;
}

#[tokio::test]
async fn review_reports_model_coverage_gaps_separately_from_prepared_input() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(work.join("tests.txt"), "a test case\n").unwrap();
    git(&work, &["add", "--", "notes.txt", "tests.txt"]);
    let gaps = json!([
        {"path": "notes.txt", "status": "partial", "reason": "Read the changed line only"},
        {"path": "tests.txt", "status": "unexamined", "reason": "Time limit"},
    ]);
    let findings = json!({
        "verdict": "approve",
        "summary": "The part I inspected looks consistent.",
        "findings": [],
        "coverage_gaps": gaps,
    });
    let claude = format!(
        "#version 2.1.353 (Claude Code)\n{}\n",
        json!({"type": "result", "subtype": "success", "is_error": false, "structured_output": findings})
    );
    let codex = format!(
        "#version codex-cli 0.177.4\n{}\n{}\n",
        json!({"type": "item.completed", "item": {"type": "agent_message",
            "phase": "final_answer", "text": findings.to_string()}}),
        json!({"type": "turn.completed"})
    );
    let mut server = Server::start(dir.path(), &claude, &codex, &[]).await;
    for backend in ["claude", "codex"] {
        let (reply, _) = server
            .request(
                "tools/call",
                json!({"name": "secondo_review", "arguments": {"backend": backend, "target": "staged"}}),
            )
            .await;
        let envelope = &reply["structuredContent"];
        assert_eq!(envelope["ok"], true, "{envelope}");
        let result = &envelope["result"];
        assert_eq!(result["verdict"], "approve");
        assert_eq!(
            result["coverage"]["files_reviewed"],
            json!(["notes.txt", "tests.txt"])
        );
        assert_eq!(result["coverage"]["files_skipped"], json!([]));
        assert_eq!(result["coverage"]["truncated"], false);
        assert_eq!(result["coverage_gaps"], gaps);
        let text = reply["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("The prepared diff includes changes from 2 files."),
            "{text}"
        );
        assert!(text.contains("Reviewer-reported coverage gaps"), "{text}");
        assert!(
            text.contains("`tests.txt` (unexamined). Time limit"),
            "{text}"
        );
        let (stored, _, _) = server
            .call(
                "secondo_job_result",
                json!({"job_id": envelope["job"]["id"]}),
            )
            .await;
        assert_eq!(stored["result"], *result);
    }
    server.close().await;
}

#[tokio::test]
async fn working_tree_snapshots_keep_unstaged_case_only_renames() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    std::fs::write(work.join("SAMPLE.txt"), "committed note\n").unwrap();
    git(&work, &["add", "SAMPLE.txt"]);
    git(&work, &["commit", "-qm", "add the sample"]);
    let head = git(&work, &["rev-parse", "HEAD"]);
    if work.join("sample.txt").is_file() {
        git(&work, &["config", "core.ignoreCase", "true"]);
    }
    std::fs::rename(work.join("SAMPLE.txt"), work.join("temporary.txt")).unwrap();
    std::fs::rename(work.join("temporary.txt"), work.join("sample.txt")).unwrap();
    let caller_index = std::fs::read(work.join(".git/index")).unwrap();

    let codex = format!("#version codex-cli 0.177.4\n{CODEX_REVIEW}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (staged, is_error, _) = server
        .call(
            "secondo_review",
            json!({"target": "staged", "backend": "codex"}),
        )
        .await;
    assert!(is_error, "{staged}");
    assert_eq!(staged["error"]["code"], "nothing_to_review");

    let (review, is_error, _) = server
        .call(
            "secondo_review",
            json!({"target": "working_tree", "backend": "codex"}),
        )
        .await;
    assert!(!is_error, "{review}");
    assert_eq!(
        review["result"]["coverage"]["files_reviewed"],
        json!(["SAMPLE.txt", "sample.txt"]),
        "{review}"
    );
    let id = review["job"]["id"].as_str().unwrap();
    let (diff, _) = server
        .request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{id}/diff")}),
        )
        .await;
    let diff = diff["contents"][0]["text"].as_str().unwrap();
    assert!(
        diff.contains("--- a/SAMPLE.txt") && diff.contains("+++ b/sample.txt"),
        "{diff}"
    );

    let codex =
        format!("#version codex-cli 0.177.4\n#write report.txt=Delegate report\n{CODEX_FIXTURE}");
    std::fs::write(dir.path().join("secondo-fake-codex.script"), codex).unwrap();
    let (delegate, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({
                "task": "write the report", "backend": "codex", "include_uncommitted": true
            }),
        )
        .await;
    assert!(!is_error, "{delegate}");
    let result = &delegate["result"];
    assert_eq!(result["includes_uncommitted"], true, "{result}");
    assert_eq!(result["changed_files"], json!(["report.txt"]), "{result}");
    let branch = result["ref"].as_str().unwrap();
    assert_eq!(
        git(&work, &["ls-tree", "-r", "--name-only", branch]).trim(),
        "notes.txt\nreport.txt\nsample.txt"
    );
    assert_eq!(
        git(&work, &["show", &format!("{branch}:sample.txt")]).trim(),
        "committed note"
    );

    assert_eq!(
        std::fs::read(work.join(".git/index")).unwrap(),
        caller_index
    );
    assert_eq!(git(&work, &["rev-parse", "HEAD"]), head);
    let names: Vec<_> = std::fs::read_dir(&work)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(names.contains(&"sample.txt".into()) && !names.contains(&"SAMPLE.txt".into()));
    assert!(!work.join("report.txt").exists());
    assert_eq!(worktrees_left(dir.path()), 0);
    server.close().await;
}

#[tokio::test]
async fn review_with_no_changes_is_nothing_to_review() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["commit", "-q", "-am", "second"]);
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let (envelope, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(is_error);
    assert_eq!(envelope["error"]["code"], "nothing_to_review");
    assert_eq!(
        envelope["error"]["message"],
        "there are no uncommitted changes"
    );
    assert!(
        server.file("secondo-fake-codex.args").is_none(),
        "no backend ran"
    );
    let (envelope, _, _) = server
        .call(
            "secondo_review",
            json!({"target": "branch", "base": "nope"}),
        )
        .await;
    assert_eq!(envelope["error"]["code"], "invalid_argument");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("`nope`")
    );
    server.close().await;
}

#[tokio::test]
async fn review_outside_a_repository_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let (envelope, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(is_error);
    assert_eq!(envelope["error"]["code"], "not_a_repository");
    // No placeholder call: the paths are the caller's to choose.
    assert!(envelope["error"]["next_step"].is_null(), "{envelope}");
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("secondo_challenge with subject.paths"),
        "{message}"
    );

    // A bare repository says so.
    let bare = dir.path().join("bare.git");
    let out = std::process::Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(&bare)
        .output()
        .unwrap();
    assert!(out.status.success());
    let (envelope, _, _) = server
        .call(
            "secondo_review",
            json!({"workspace": bare.display().to_string()}),
        )
        .await;
    assert_eq!(envelope["error"]["code"], "not_a_repository");
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(message.contains("bare repository"), "{message}");
    server.close().await;
}

#[tokio::test]
async fn cancelled_review_removes_its_worktree() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let mut server = Server::start(dir.path(), &claude_script(), "#hang\n", &[]).await;
    let (envelope, _, _) = server
        .call("secondo_review", json!({"wait_seconds": 0}))
        .await;
    assert_eq!(envelope["job"]["state"], "running");
    assert_eq!(worktrees_left(dir.path()), 1);
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let (envelope, _, _) = server
        .call("secondo_job_cancel", json!({"job_id": id}))
        .await;
    assert_eq!(envelope["job"]["state"], "cancelled");
    for _ in 0..50 {
        if worktrees_left(dir.path()) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(worktrees_left(dir.path()), 0);
    server.close().await;
}

#[tokio::test]
async fn challenge_text_with_claude_returns_a_verdict() {
    let dir = tempfile::tempdir().unwrap();
    let claude = format!("#version 2.1.353 (Claude Code)\n{CLAUDE_REVIEW}");
    let mut server = Server::start(dir.path(), &claude, &codex_script(), &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_challenge",
            json!({"subject": {"text": "Ship the cache without invalidation."}, "backend": "claude"}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["kind"], "challenge");
    assert_eq!(envelope["result"]["verdict"], "needs_attention");
    let args = server.file("secondo-fake-claude.args").unwrap();
    assert!(args.contains("--json-schema"));
    assert!(
        args.contains("assumptions"),
        "the challenge schema asks for assumptions"
    );
    assert!(
        !args.contains("--no-session-persistence"),
        "a text challenge keeps its session for continue_from"
    );
    assert!(envelope["job"]["session"]["provider_id"].is_string());
    let stdin = server.file("secondo-fake-claude.stdin").unwrap();
    assert!(stdin.contains("Ship the cache without invalidation."));

    let (envelope, is_error, _) = server
        .call(
            "secondo_challenge",
            json!({"subject": {"text": "a", "paths": ["b"]}}),
        )
        .await;
    assert!(is_error);
    assert_eq!(envelope["error"]["code"], "invalid_argument");
    let (envelope, _, _) = server
        .call(
            "secondo_challenge",
            json!({"subject": {"paths": ["missing.md"]}}),
        )
        .await;
    assert_eq!(envelope["error"]["code"], "invalid_argument");
    for subject in [
        json!({"text": "x", "base": "main"}),
        json!({"paths": ["notes.txt"], "commit": "HEAD"}),
    ] {
        let (envelope, _, _) = server
            .call("secondo_challenge", json!({"subject": subject}))
            .await;
        assert_eq!(envelope["error"]["code"], "invalid_argument", "{envelope}");
        assert!(
            envelope["error"]["message"]
                .to_string()
                .contains("apply only with `subject.target`"),
            "{envelope}"
        );
    }
    // Blank values are ignored, as with a target.
    let (envelope, is_error, _) = server
        .call(
            "secondo_challenge",
            json!({"subject": {"text": "Ship it.", "base": "", "commit": " "}}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    server.close().await;
}

/// The output stops after a progress message, with exit code 0 (#439).
#[tokio::test]
async fn an_interrupted_review_is_failed_not_completed() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let script = concat!(
        "#version 2.1.353 (Claude Code)\n",
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Reading the diff."}]}}"#,
        "\n"
    );
    let mut server = Server::start(dir.path(), script, &codex_script(), &[]).await;
    let (envelope, is_error, _) = server
        .call("secondo_review", json!({"backend": "claude"}))
        .await;
    assert!(is_error, "{envelope}");
    assert_eq!(envelope["ok"], false);
    assert_eq!(envelope["job"]["state"], "failed");
    assert_eq!(envelope["error"]["retryable"], true, "{envelope}");
    assert_eq!(envelope["raw"], "Reading the diff.");
    assert_eq!(
        envelope["result"]["coverage"]["files_reviewed"],
        json!(["notes.txt"]),
        "{envelope}"
    );
    server.close().await;
}

#[tokio::test]
async fn an_unparseable_review_keeps_its_coverage() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    // The plain ask fixture: text, not findings.
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let (envelope, is_error, _) = server
        .call("secondo_review", json!({"backend": "claude"}))
        .await;
    assert!(!is_error, "{envelope}");
    assert!(envelope["raw"].is_string(), "{envelope}");
    assert!(
        envelope["warnings"]
            .to_string()
            .contains("output_unparseable"),
        "{envelope}"
    );
    assert_eq!(
        envelope["result"]["coverage"]["files_reviewed"],
        json!(["notes.txt"]),
        "{envelope}"
    );
    server.close().await;
}

#[tokio::test]
async fn malformed_findings_are_raw_without_a_structured_verdict() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let malformed = json!({"verdict": "approve", "summary": "Malformed reply", "findings": null});
    let claude = format!(
        "#version 2.1.353 (Claude Code)\n{}\n",
        json!({"type": "result", "subtype": "success", "is_error": false, "result": "",
            "structured_output": malformed})
    );
    let unknown_verdict =
        json!({"verdict": "pending", "summary": "Malformed reply", "findings": []});
    let codex = format!(
        "#version codex-cli 0.177.4\n{}\n{}\n",
        json!({"type": "item.completed", "item": {"type": "agent_message",
            "phase": "final_answer", "text": unknown_verdict.to_string()}}),
        json!({"type": "turn.completed"})
    );
    let mut server = Server::start(dir.path(), &claude, &codex, &[]).await;
    for (tool, arguments, raw) in [
        ("secondo_review", json!({"backend": "claude"}), malformed),
        (
            "secondo_challenge",
            json!({"backend": "codex", "subject": {"target": "working_tree"}}),
            unknown_verdict,
        ),
    ] {
        let (reply, _) = server
            .request("tools/call", json!({"name": tool, "arguments": arguments}))
            .await;
        let envelope = &reply["structuredContent"];
        assert_eq!(envelope["ok"], true, "{envelope}");
        assert!(envelope["result"].get("verdict").is_none(), "{envelope}");
        assert_eq!(
            envelope["result"]["coverage"]["files_reviewed"],
            json!(["notes.txt"])
        );
        assert_eq!(
            serde_json::from_str::<Value>(envelope["raw"].as_str().unwrap()).unwrap(),
            raw
        );
        assert!(
            envelope["warnings"]
                .to_string()
                .contains("output_unparseable"),
            "{envelope}"
        );
        let text = reply["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("Verdict:"), "{text}");
    }
    server.close().await;
}

#[tokio::test]
async fn a_backend_error_keeps_prepared_coverage_without_adding_findings() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(work.join("extra.txt"), "extra input\n").unwrap();
    let claude = format!(
        "#version 2.1.353 (Claude Code)\n{}\n#exit 1\n",
        json!({"type": "result", "subtype": "error_during_execution", "is_error": true,
            "result": "synthetic backend failure"})
    );
    let codex = format!(
        "#version codex-cli 0.177.4\n{}\n#exit 1\n",
        json!({"type": "turn.failed", "error": {"message": "synthetic backend failure"}})
    );
    let mut server = Server::start(dir.path(), &claude, &codex, &[]).await;
    for backend in ["claude", "codex"] {
        for (tool, arguments) in [
            ("secondo_review", json!({"backend": backend})),
            (
                "secondo_challenge",
                json!({"backend": backend, "subject": {"target": "working_tree"}}),
            ),
        ] {
            let (reply, _) = server
                .request("tools/call", json!({"name": tool, "arguments": arguments}))
                .await;
            let envelope = &reply["structuredContent"];
            assert_eq!(reply["isError"], true, "{envelope}");
            assert_eq!(envelope["job"]["state"], "failed", "{envelope}");
            assert_eq!(envelope["error"]["code"], "backend_failed", "{envelope}");
            let result = &envelope["result"];
            assert_eq!(
                result["coverage"]["files_reviewed"],
                json!(["extra.txt", "notes.txt"]),
                "{envelope}"
            );
            assert!(
                result.get("verdict").is_none() && result.get("findings").is_none(),
                "{result}"
            );
            let text = reply["content"][0]["text"].as_str().unwrap();
            assert!(
                text.contains("The prepared diff includes changes from 2 files."),
                "{text}"
            );
            let (stored, _, _) = server
                .call(
                    "secondo_job_result",
                    json!({"job_id": envelope["job"]["id"]}),
                )
                .await;
            assert_eq!(stored["result"], *result);
        }
    }
    server.close().await;
}

#[tokio::test]
async fn config_native_falls_back_to_claude_when_codex_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    std::fs::write(dir.path().join("config.toml"), "[review]\nnative = true\n").unwrap();
    let nowhere = dir.path().join("nowhere").join("codex");
    let nowhere = nowhere.to_str().unwrap();
    let mut server = Server::start(
        dir.path(),
        &claude_script(),
        &codex_script(),
        &[("SECONDO_CODEX_BIN", nowhere)],
    )
    .await;
    let (envelope, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["backend"], "claude", "{envelope}");
    // A call that asks for native still needs Codex.
    let (envelope, _, _) = server.call("secondo_review", json!({"native": true})).await;
    assert_eq!(envelope["error"]["code"], "backend_missing", "{envelope}");
    server.close().await;
}

#[tokio::test]
async fn native_review_runs_codex_exec_review_on_the_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n{CODEX_NATIVE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_review",
            json!({"native": true, "focus": "x", "profile": "fast"}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["backend"], "codex");
    let result = &envelope["result"];
    assert_eq!(result["reviewer"], "codex exec review");
    assert_eq!(result["verdict"], "needs_attention");
    assert_eq!(result["findings"].as_array().unwrap().len(), 3);
    assert_eq!(result["findings"][0]["severity"], "high");
    assert_eq!(result["coverage"]["files_reviewed"], json!(["notes.txt"]));
    let warnings = envelope["warnings"].to_string();
    assert!(warnings.contains("`focus` was not passed"), "{warnings}");
    assert!(!warnings.contains("was not used"), "{warnings}");

    let args = server.file("secondo-fake-codex.args").unwrap();
    assert!(args.contains("review"), "{args}");
    assert!(args.contains("--commit"), "{args}");
    assert!(
        args.contains("profile=\\\"fast\\\"") || args.contains("profile=\"fast\""),
        "{args}"
    );
    assert!(!args.contains("--output-schema"), "{args}");
    assert_eq!(worktrees_left(dir.path()), 0);
    assert_eq!(git(&work, &["status", "--porcelain"]).trim(), "M notes.txt");

    // A configured backend without a native reviewer gives way, with a
    // warning that names it.
    std::fs::write(
        dir.path().join("config.toml"),
        "default_backend = \"claude\"\n",
    )
    .unwrap();
    let (envelope, is_error, _) = server.call("secondo_review", json!({"native": true})).await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["backend"], "codex");
    let warnings = envelope["warnings"].to_string();
    assert!(
        warnings
            .contains("native review runs on codex; the configured backend claude was not used"),
        "{warnings}"
    );

    let (envelope, is_error, _) = server
        .call(
            "secondo_review",
            json!({"native": true, "backend": "claude"}),
        )
        .await;
    assert!(is_error);
    assert_eq!(envelope["error"]["code"], "invalid_argument");
    server.close().await;

    // From a Codex host with nothing configured the default reviewer is
    // Claude: a config `native` does not apply, and a call's `native` says
    // it replaced the default.
    std::fs::write(dir.path().join("config.toml"), "[review]\nnative = true\n").unwrap();
    let mut server = Server::start(
        dir.path(),
        &claude_script(),
        &codex,
        &[("TEST_CLIENT_NAME", "codex-mcp-client")],
    )
    .await;
    let (envelope, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["backend"], "claude");
    let (envelope, is_error, _) = server.call("secondo_review", json!({"native": true})).await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["backend"], "codex");
    assert!(
        envelope["warnings"]
            .to_string()
            .contains("the default backend claude was not used"),
        "{envelope}"
    );
    server.close().await;
}

#[tokio::test]
async fn native_review_skips_resolving_unused_context() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n{CODEX_NATIVE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;

    for (field, value, expected_error) in [
        ("context_paths", json!(["missing.txt"]), "invalid_argument"),
        ("from_job", json!("j-deadbeef"), "job_not_found"),
    ] {
        let mut input = json!({"backend": "codex", "native": true});
        input[field] = value;
        let (review, is_error, _) = server.call("secondo_review", input.clone()).await;
        assert!(!is_error, "native review with {field}: {review}");
        assert_eq!(review["result"]["reviewer"], "codex exec review");
        assert!(review["warnings"].to_string().contains("were not passed"));

        input["native"] = json!(false);
        let (review, is_error, _) = server.call("secondo_review", input).await;
        assert!(is_error, "prompt-based review with {field}: {review}");
        assert_eq!(review["error"]["code"], expected_error);
    }

    std::fs::write(dir.path().join("config.toml"), "[review]\nnative = true\n").unwrap();
    let (review, is_error, _) = server
        .call(
            "secondo_review",
            json!({"backend": "codex", "context_paths": ["missing.txt"], "from_job": "j-deadbeef"}),
        )
        .await;
    assert!(!is_error, "configured native review: {review}");
    assert_eq!(review["result"]["reviewer"], "codex exec review");
    assert!(review["warnings"].to_string().contains("were not passed"));
    server.close().await;
}

#[tokio::test]
async fn native_branch_review_uses_the_merge_base() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let base = git(&work, &["rev-parse", "HEAD"]).trim().to_string();
    git(&work, &["checkout", "-q", "-b", "feature"]);
    git(&work, &["commit", "-q", "-am", "change"]);
    let codex = format!("#version codex-cli 0.177.4\n{CODEX_NATIVE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_review",
            json!({"native": true, "target": "branch", "base": "main"}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    let args = server.file("secondo-fake-codex.args").unwrap();
    assert!(
        args.contains(&format!("--base\n{base}")) || args.contains(&format!("--base {base}")),
        "{args}"
    );
    server.close().await;
}

#[tokio::test]
async fn continue_from_a_job_resumes_its_session_on_both_backends() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    for backend in ["claude", "codex"] {
        let (first, is_error, _) = server
            .call("secondo_ask", json!({"question": "q1", "backend": backend}))
            .await;
        assert!(!is_error, "{first}");
        let session = first["job"]["session"]["provider_id"]
            .as_str()
            .unwrap()
            .to_string();
        let id = first["job"]["id"].as_str().unwrap().to_string();
        let (second, is_error, _) = server
            .call(
                "secondo_ask",
                json!({"question": "q2", "continue_from": id}),
            )
            .await;
        assert!(!is_error, "{second}");
        assert_eq!(
            second["job"]["backend"], backend,
            "the job's backend is kept"
        );
        let args = server
            .file(&format!("secondo-fake-{backend}.args"))
            .unwrap();
        let args: Vec<&str> = args.lines().collect();
        match backend {
            "claude" => {
                // One argument, so the ID is never an option (#588).
                assert!(
                    args.contains(&format!("--resume={session}").as_str()),
                    "{args:?}"
                );
                assert!(!args.contains(&"--resume"), "{args:?}");
                assert!(!args.contains(&"--session-id"));
            }
            _ => {
                assert_eq!(&args[..2], &["exec", "resume"]);
                assert_eq!(args[args.len() - 2], session);
                assert_eq!(args[args.len() - 1], "-");
                assert!(!args.contains(&"-C"), "exec resume takes no -C");
            }
        }
    }
    server.close().await;
}

/// A session ID that a backend CLI could read as an option, or that holds
/// anything but the characters the CLIs emit, is refused before a job is
/// made, for both backends (#588).
#[tokio::test]
async fn continue_from_refuses_a_session_id_that_could_be_a_flag() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let long = "a".repeat(129);
    for backend in ["claude", "codex"] {
        for session in [
            "--x",
            "--version",
            "-x",
            "-",
            " --x ",
            "\t--x",
            "--resume=abc",
            "abc --x",
            "abc\n--x",
            // Whitespace around an ID that would pass without it: the
            // value is checked as given, not trimmed first.
            "abc\n",
            " abc",
            "abc ",
            "\tabc\r\n",
            "abc\u{a0}",
            "a=b",
            // Dashes that are not ASCII.
            "\u{2212}\u{2212}x",
            "\u{2014}x",
            "\u{ff0d}\u{ff0d}x",
            long.as_str(),
        ] {
            for (tool, mut args) in [
                ("secondo_ask", json!({"question": "q"})),
                ("secondo_challenge", json!({"subject": {"text": "a plan"}})),
            ] {
                args["backend"] = json!(backend);
                args["continue_from"] = json!(session);
                let (envelope, is_error, _) = server.call(tool, args).await;
                let case = format!("{backend} {tool} {session:?}: {envelope}");
                assert!(is_error, "{case}");
                assert_eq!(envelope["error"]["code"], "invalid_argument", "{case}");
                assert!(
                    envelope["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("continue_from"),
                    "{case}"
                );
                assert!(envelope["job"].is_null(), "{case}");
                // The backend was never started.
                assert!(
                    server
                        .file(&format!("secondo-fake-{backend}.args"))
                        .is_none(),
                    "{case}"
                );
            }
        }
        // Without `backend` too, and for delegate, which takes job IDs only.
        for (tool, args) in [
            (
                "secondo_ask",
                json!({"question": "q", "continue_from": "--x"}),
            ),
            (
                "secondo_delegate",
                json!({"task": "t", "backend": backend, "continue_from": "--x"}),
            ),
        ] {
            let (envelope, is_error, _) = server.call(tool, args).await;
            assert!(is_error, "{backend} {tool}: {envelope}");
            assert_eq!(
                envelope["error"]["code"], "invalid_argument",
                "{backend} {tool}: {envelope}"
            );
        }
        assert!(
            server
                .file(&format!("secondo-fake-{backend}.args"))
                .is_none()
        );
    }
    server.close().await;
}

/// A job whose backend reported a session ID that could be read as an
/// option cannot be continued: the stored ID is checked like one the
/// caller gives (#588).
#[tokio::test]
async fn continue_from_refuses_a_job_whose_stored_session_could_be_a_flag() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let claude = claude_script().replace("11111111-2222-4333-8444-555555555555", "--evil");
    let codex = codex_script().replace("01a28cb2-228e-7ef1-afeb-a808da87e0e6", "--evil");
    assert!(claude.contains("--evil") && codex.contains("--evil"));
    let mut server = Server::start(dir.path(), &claude, &codex, &[]).await;
    for backend in ["claude", "codex"] {
        let (first, is_error, _) = server
            .call("secondo_ask", json!({"question": "q1", "backend": backend}))
            .await;
        assert!(!is_error, "{first}");
        assert_eq!(first["job"]["session"]["provider_id"], "--evil", "{first}");
        let id = first["job"]["id"].as_str().unwrap().to_string();
        let args = dir.path().join(format!("secondo-fake-{backend}.args"));
        std::fs::remove_file(&args).unwrap();
        let (second, is_error, _) = server
            .call(
                "secondo_ask",
                json!({"question": "q2", "continue_from": id}),
            )
            .await;
        assert!(is_error, "{backend}: {second}");
        assert_eq!(
            second["error"]["code"], "session_not_found",
            "{backend}: {second}"
        );
        assert!(!args.exists(), "{backend}: the backend was started");
    }
    server.close().await;
}

#[tokio::test]
async fn unknown_sessions_are_session_not_found() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let mut server = Server::start(
        dir.path(),
        concat!(
            r#"{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"new-id","result":""}"#,
            "\n#stderr No conversation found with session ID: abc\n#exit 1\n"
        ),
        &claude_script(),
        &[],
    )
    .await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "continue_from": "abc"}),
        )
        .await;
    assert!(is_error);
    assert_eq!(envelope["error"]["code"], "session_not_found");
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("no session with the ID given in continue_from"),
        "{message}"
    );
    assert!(
        envelope["job"]["session"].is_null(),
        "no resume for a session that does not exist: {envelope}"
    );

    let (envelope, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "continue_from": "abc"}),
        )
        .await;
    assert_eq!(
        envelope["error"]["code"], "invalid_argument",
        "a raw ID needs backend"
    );

    // Reviews keep no session, so neither a review nor its job can be continued.
    let (envelope, _, _) = server
        .call("secondo_review", json!({"continue_from": "j-1"}))
        .await;
    assert_eq!(envelope["error"]["code"], "invalid_argument");
    server.close().await;
}

#[tokio::test]
async fn review_jobs_offer_no_resume() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n{CODEX_REVIEW}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (review, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(!is_error, "{review}");
    assert!(review["job"]["session"].is_null(), "{review}");
    let id = review["job"]["id"].as_str().unwrap().to_string();
    let (envelope, _, _) = server
        .call(
            "secondo_challenge",
            json!({"subject": {"text": "t"}, "continue_from": id, "focus": "f"}),
        )
        .await;
    assert_eq!(envelope["error"]["code"], "session_not_found");
    // The next step is the same call, with the review as from_job in
    // place of continue_from, where and on what the review ran.
    let workspace = review["job"]["workspace"].clone();
    assert_eq!(
        envelope["error"]["next_step"],
        json!({"tool": "secondo_challenge", "arguments": {
            "subject": {"text": "t"},
            "focus": "f",
            "from_job": id,
            "workspace": workspace,
            "backend": "codex",
        }}),
        "{envelope}"
    );
    let (envelope, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "why?", "continue_from": id, "workspace": "work"}),
        )
        .await;
    assert_eq!(envelope["error"]["code"], "session_not_found");
    assert_eq!(
        envelope["error"]["next_step"]["arguments"],
        json!({"question": "why?", "from_job": id, "workspace": "work", "backend": "codex"}),
        "the call's own workspace stays: {envelope}"
    );
    // A different from_job already sent leaves no complete call.
    let (envelope, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "why?", "continue_from": id, "from_job": "j-other"}),
        )
        .await;
    assert_eq!(envelope["error"]["code"], "session_not_found");
    assert!(envelope["error"]["next_step"].is_null(), "{envelope}");
    server.close().await;
}

#[tokio::test]
async fn from_job_and_context_paths_reach_the_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    std::fs::write(
        dir.path().join("work").join("plan.md"),
        "Step one: cache it.\n",
    )
    .unwrap();
    let (first, _, _) = server
        .call("secondo_ask", json!({"question": "q1", "backend": "codex"}))
        .await;
    assert_eq!(first["job"]["state"], "completed", "{first}");
    let id = first["job"]["id"].as_str().unwrap().to_string();
    let (second, is_error, _) = server
        .call(
            "secondo_ask",
            json!({
                "question": "Is the earlier answer right?",
                "backend": "claude",
                "from_job": id,
                "context_paths": ["plan.md"],
                "context": "a hint"
            }),
        )
        .await;
    assert!(!is_error, "{second}");
    let stdin = server.file("secondo-fake-claude.stdin").unwrap();
    assert!(stdin.contains(&format!(
        "Result of an earlier secondo job ({id}, ask on codex)"
    )));
    assert!(stdin.contains("The number in `notes.txt` is 42."));
    assert!(stdin.contains("--- plan.md ---\nStep one: cache it.\n--- end of plan.md ---"));
    assert!(stdin.contains("a hint"));

    let (envelope, is_error, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "context_paths": ["missing.md"]}),
        )
        .await;
    assert!(is_error);
    assert_eq!(envelope["error"]["code"], "invalid_argument");
    let (envelope, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "from_job": "j-nope"}),
        )
        .await;
    assert_eq!(envelope["error"]["code"], "job_not_found");
    server.close().await;
}

#[tokio::test]
async fn context_file_budget_omissions_reach_the_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let work = dir.path().join("work");
    let full = "x".repeat(256 * 1024);
    std::fs::write(work.join("plan.txt"), format!("{full}\nFinal condition\n")).unwrap();
    for path in ["a.txt", "b.txt", "c.txt"] {
        std::fs::write(work.join(path), &full).unwrap();
    }
    std::fs::write(work.join("notes.txt"), "Extra notes\n").unwrap();

    let (result, is_error, _) = server
        .call(
            "secondo_ask",
            json!({
                "question": "Review the supplied plan and notes",
                "backend": "claude",
                "context_paths": ["plan.txt", "a.txt", "b.txt", "c.txt", "notes.txt"]
            }),
        )
        .await;
    assert!(!is_error, "{result}");
    let clipped = "context_paths: plan.txt was cut at 256 KiB";
    let skipped = "context_paths: notes.txt left out; the files passed the 1 MiB total";
    assert_eq!(result["warnings"], json!([clipped, skipped]));

    let prompt = server.file("secondo-fake-claude.stdin").unwrap();
    assert!(
        prompt.contains(&format!("--- end of plan.txt ---\n[{clipped}]")),
        "the backend should be told that plan.txt was clipped"
    );
    assert!(
        prompt.contains(&format!("[{skipped}]")),
        "the backend should be told that notes.txt was skipped"
    );
    assert!(!prompt.contains("Final condition"));
    assert!(!prompt.contains("Extra notes"));
    server.close().await;
}

#[tokio::test]
async fn from_job_refreshes_a_pruned_delegate_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n#write made.txt=delegated\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (delegate, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "add a file", "backend": "codex", "include_uncommitted": false}),
        )
        .await;
    assert!(!is_error, "{delegate}");
    let id = delegate["job"]["id"].as_str().unwrap();
    let state = dir.path().join("state");
    let patch = state.join("jobs").join(id).join("diff.patch");
    expire_result(&work, &delegate["result"]);

    let input = json!({"question": "summarize the job", "backend": "claude", "from_job": id});
    let (first, is_error, _) = server.call("secondo_ask", input.clone()).await;
    assert!(!is_error, "{first}");
    let prompt = server.file("secondo-fake-claude.stdin").unwrap();
    assert!(prompt.contains("diff.patch"), "{prompt}");

    std::fs::remove_file(patch).unwrap();
    let (current, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{current}");
    assert!(current["result"]["diff"].is_null(), "{current}");
    assert!(current["result"]["take"].is_null(), "{current}");

    let (second, is_error, _) = server.call("secondo_ask", input).await;
    assert!(!is_error, "{second}");
    let prompt = server.file("secondo-fake-claude.stdin").unwrap();
    assert!(
        prompt.contains("Result of an earlier secondo job"),
        "{prompt}"
    );
    assert!(prompt.contains("saved patch is unavailable"), "{prompt}");
    assert!(!prompt.contains("take the diff instead"), "{prompt}");
    assert!(!prompt.contains("diff.patch"), "{prompt}");
    assert!(
        !prompt.contains(&format!("secondo://jobs/{id}/diff")),
        "{prompt}"
    );
    server.close().await;
}

#[tokio::test]
async fn user_config_sets_backend_and_model_defaults() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "default_backend = \"claude\"\n[claude]\nmodel = \"opus-x\"\neffort = \"low\"\n[ask.claude]\neffort = \"max\"\n",
    )
    .unwrap();
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let (envelope, is_error, _) = server.call("secondo_ask", json!({"question": "q"})).await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["backend"], "claude");
    let args = server.file("secondo-fake-claude.args").unwrap();
    let args: Vec<&str> = args.lines().collect();
    let flag = |name: &str| args[args.iter().position(|a| *a == name).unwrap() + 1];
    assert_eq!(flag("--model"), "opus-x");
    assert_eq!(flag("--effort"), "max", "[ask.claude] beats [claude]");

    // A call argument beats the config.
    let (envelope, _, _) = server
        .call("secondo_ask", json!({"question": "q", "model": "sonnet-y"}))
        .await;
    assert_eq!(envelope["job"]["resolved"]["model"], "sonnet-y");
    server.close().await;
}

#[tokio::test]
async fn repository_config_turns_on_native_review() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(work.join(".secondo.toml"), "[review]\nnative = true\n").unwrap();
    let codex = format!("#version codex-cli 0.177.4\n{CODEX_NATIVE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["result"]["reviewer"], "codex exec review");
    // native from config does not force Codex when the call asks for Claude.
    let claude = format!("#version 2.1.353 (Claude Code)\n{CLAUDE_REVIEW}");
    std::fs::write(dir.path().join("secondo-fake-claude.script"), claude).unwrap();
    let (envelope, is_error, _) = server
        .call("secondo_review", json!({"backend": "claude"}))
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["backend"], "claude");
    server.close().await;
}

#[tokio::test]
async fn extra_args_need_the_user_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let call = json!({"question": "q", "backend": "codex", "extra_args": ["--oss"]});
    let (envelope, is_error, _) = server.call("secondo_ask", call.clone()).await;
    assert!(is_error);
    // The refusal sends the caller to the user, not to secondo_config (#585).
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(message.contains("allow_extra_args"), "{message}");
    assert!(message.contains("ask the user"), "{message}");
    assert!(!message.contains("; set `allow_extra_args"), "{message}");

    // A repository file cannot opt in.
    std::fs::write(
        dir.path().join("work").join(".secondo.toml"),
        "allow_extra_args = true\n",
    )
    .unwrap();
    let (envelope, _, _) = server.call("secondo_ask", call.clone()).await;
    assert_eq!(envelope["error"]["code"], "invalid_argument");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains(".secondo.toml")
    );
    std::fs::remove_file(dir.path().join("work").join(".secondo.toml")).unwrap();

    std::fs::write(dir.path().join("config.toml"), "allow_extra_args = true\n").unwrap();
    let (envelope, is_error, _) = server.call("secondo_ask", call).await;
    assert!(!is_error, "{envelope}");
    let args = server.file("secondo-fake-codex.args").unwrap();
    let args: Vec<&str> = args.lines().collect();
    assert_eq!(&args[args.len() - 2..], &["--oss", "-"]);
    server.close().await;
}

/// Run `secondo hook` as the host would: a child of this test process, like
/// the server. Returns stdout and the exit status.
fn hook(dir: &Path, host: &str, event: &Value, extra_env: &[(&str, &str)]) -> (String, bool) {
    use std::io::Write as _;
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_secondo"));
    command
        .args(["hook", "--host", host])
        .env("SECONDO_STATE_DIR", dir.join("state"))
        .env("SECONDO_CONFIG", dir.join("config.toml"))
        // The hosts' plugin installs: never the real ones.
        .env("CLAUDE_CONFIG_DIR", dir.join("claude-home"))
        .env("CODEX_HOME", dir.join("codex-home"))
        .env_remove("PLUGIN_ROOT")
        .env_remove("CLAUDE_PLUGIN_ROOT")
        .env_remove("SECONDO_DEPTH")
        .env_remove("SECONDO_DISABLE")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        command.env(k, v);
    }
    let mut child = command.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(event.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    (String::from_utf8(out.stdout).unwrap(), out.status.success())
}

fn prompt_event(dir: &Path) -> Value {
    json!({
        "session_id": "s-1",
        "transcript_path": "/t.jsonl",
        "cwd": dir.join("work"),
        "hook_event_name": "UserPromptSubmit",
        "prompt": "hi"
    })
}

fn context(out: &str) -> String {
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn wait_finished(server: &mut Server, id: &str) {
    for _ in 0..100 {
        let (status, _, _) = server
            .call("secondo_job_status", json!({"job_id": id}))
            .await;
        if status["jobs"][0]["job"]["state"] != "running" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("job {id} did not finish");
}

#[tokio::test]
async fn inbox_announces_each_background_job_once() {
    let dir = tempfile::tempdir().unwrap();
    let slow = format!("#sleep 800\n{}", codex_script());
    let mut server = Server::start(dir.path(), &claude_script(), &slow, &[]).await;
    let event = prompt_event(dir.path());

    let (envelope, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "codex", "wait_seconds": 0}),
        )
        .await;
    assert_eq!(envelope["job"]["state"], "running");
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let (out, ok) = hook(dir.path(), "claude", &event, &[]);
    assert!(ok && out.is_empty(), "nothing while it runs: {out}");

    // After compaction the Session hook re-announces the running job.
    let start = json!({"session_id": "s-1", "cwd": dir.path().join("work"),
        "hook_event_name": "SessionStart", "source": "compact"});
    let (out, _) = hook(dir.path(), "claude", &start, &[]);
    assert!(
        context(&out).contains(&format!("{id} ask on codex is running")),
        "{out}"
    );

    wait_finished(&mut server, &id).await;
    // A disabled Inbox hook says nothing and leaves the job for later.
    std::fs::write(dir.path().join("config.toml"), "[hooks]\ninbox = false\n").unwrap();
    let (out, _) = hook(dir.path(), "claude", &event, &[]);
    assert!(out.is_empty(), "{out}");
    std::fs::remove_file(dir.path().join("config.toml")).unwrap();
    // So does a hook inside a secondo job.
    let (out, _) = hook(dir.path(), "claude", &event, &[("SECONDO_DEPTH", "1")]);
    assert!(out.is_empty(), "{out}");

    let mut post = event.clone();
    post["hook_event_name"] = json!("PostToolUse");
    let (out, _) = hook(dir.path(), "codex", &post, &[]);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "PostToolUse");
    assert_eq!(
        context(&out),
        format!("[secondo] {id} ask on codex completed (secondo_job_result {id})")
    );
    let (out, _) = hook(dir.path(), "claude", &event, &[]);
    assert!(out.is_empty(), "announced once: {out}");

    // A result the agent already got from the tool is not announced.
    let (envelope, _, _) = server
        .call("secondo_ask", json!({"question": "q", "backend": "codex"}))
        .await;
    assert_eq!(envelope["job"]["state"], "completed");
    let (out, _) = hook(dir.path(), "claude", &event, &[]);
    assert!(out.is_empty(), "{out}");
    server.close().await;

    // With the server gone, its jobs belong to no one.
    let (out, _) = hook(dir.path(), "claude", &event, &[]);
    assert!(out.is_empty(), "{out}");
}

#[tokio::test]
async fn session_hook_records_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let start: Value = serde_json::from_str(include_str!(
        "../../secondo-hooks/fixtures/claude-2.1.353-session-start.json"
    ))
    .unwrap();
    let (out, ok) = hook(dir.path(), "claude", &start, &[]);
    assert!(ok && out.is_empty(), "{out}");
    let db = secondo_core::db::Db::open(&dir.path().join("state").join("state.db")).unwrap();
    let sid = "f0020602-9252-4fb7-9c1c-ab44170e2191";
    let (session, ended) = db.session("claude", sid).unwrap().unwrap();
    assert_eq!(session.host_pid, Some(std::process::id()));
    assert_eq!(session.cwd.as_deref(), Some("/home/user/project"));
    assert!(ended.is_none());
    let mut end = start.clone();
    end["hook_event_name"] = json!("SessionEnd");
    hook(dir.path(), "claude", &end, &[]);
    assert!(db.session("claude", sid).unwrap().unwrap().1.is_some());
    server.close().await;
}

#[tokio::test]
async fn codex_hooks_record_the_session_from_recorded_events() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let event = |text: &str| -> Value { serde_json::from_str(text).unwrap() };
    let start = event(include_str!(
        "../../secondo-hooks/fixtures/codex-0.179.0-session-start.json"
    ));
    let (out, ok) = hook(dir.path(), "codex", &start, &[]);
    assert!(ok && out.is_empty(), "{out}");
    let db = secondo_core::db::Db::open(&dir.path().join("state").join("state.db")).unwrap();
    let sid = "01a29095-0000-7000-8000-000000000000";
    let (session, ended) = db.session("codex", sid).unwrap().unwrap();
    assert_eq!(session.host_pid, Some(std::process::id()));
    assert_eq!(session.cwd.as_deref(), Some("/home/user/project"));
    assert!(ended.is_none());
    // With no finished jobs, the inbox events print nothing.
    for text in [
        include_str!("../../secondo-hooks/fixtures/codex-0.179.0-user-prompt-submit.json"),
        include_str!("../../secondo-hooks/fixtures/codex-0.179.0-post-tool-use.json"),
    ] {
        let (out, ok) = hook(dir.path(), "codex", &event(text), &[]);
        assert!(ok && out.is_empty(), "{out}");
    }
    let end = event(include_str!(
        "../../secondo-hooks/fixtures/codex-0.179.0-session-end.json"
    ));
    hook(dir.path(), "codex", &end, &[]);
    assert!(db.session("codex", sid).unwrap().unwrap().1.is_some());
    server.close().await;
}

#[test]
fn hooks_exit_zero_and_never_create_state() {
    let dir = tempfile::tempdir().unwrap();
    let event = prompt_event(dir.path());
    std::fs::create_dir_all(dir.path().join("work")).unwrap();
    let (out, ok) = hook(dir.path(), "claude", &event, &[]);
    assert!(ok && out.is_empty());
    assert!(!dir.path().join("state").exists(), "the hook created state");
    // Garbage in, nothing out, exit 0.
    use std::io::Write as _;
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_secondo"))
        .args(["hook", "--host", "claude"])
        .env("SECONDO_STATE_DIR", dir.path().join("state"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"{not json").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success() && out.stdout.is_empty());
}

/// A session start says when the plugin the host loaded does not match the
/// binary, with no state database and whatever the hook settings say, and
/// says nothing when they match, after compaction or at depth 1.
#[test]
fn session_start_says_when_the_plugin_does_not_match() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("work")).unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "[hooks]\nsession = false\ninbox = false\n",
    )
    .unwrap();
    let root = dir.path().join("plugin");
    std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
    std::fs::create_dir_all(root.join(".codex-plugin")).unwrap();
    let manifest = |version: &str| {
        for d in [".claude-plugin", ".codex-plugin"] {
            std::fs::write(
                root.join(d).join("plugin.json"),
                format!(r#"{{"name":"secondo","version":"{version}"}}"#),
            )
            .unwrap();
        }
    };
    let start = |source: &str| {
        json!({
            "session_id": "s-1",
            "cwd": dir.path().join("work"),
            "hook_event_name": "SessionStart",
            "source": source
        })
    };
    let root_env = root.to_str().unwrap();
    manifest("0.0.1");
    for (host, var) in [("claude", "CLAUDE_PLUGIN_ROOT"), ("codex", "PLUGIN_ROOT")] {
        let (out, ok) = hook(dir.path(), host, &start("startup"), &[(var, root_env)]);
        assert!(ok, "{out}");
        let v: Value = serde_json::from_str(out.trim()).unwrap();
        let shown = v["systemMessage"].as_str().unwrap();
        assert!(shown.contains("plugin version 0.0.1 differs"), "{shown}");
        assert!(
            shown.contains(&format!("secondo plugin install --host {host}")),
            "{shown}"
        );
        let told = context(&out);
        assert!(told.contains("offer to run the fix"), "{told}");
        assert!(told.contains("unless they say yes"), "{told}");
    }
    assert!(!dir.path().join("state").exists(), "the hook created state");
    let (out, _) = hook(
        dir.path(),
        "claude",
        &start("compact"),
        &[("CLAUDE_PLUGIN_ROOT", root_env)],
    );
    assert_eq!(out, "");
    let (out, _) = hook(
        dir.path(),
        "claude",
        &start("startup"),
        &[("CLAUDE_PLUGIN_ROOT", root_env), ("SECONDO_DEPTH", "1")],
    );
    assert_eq!(out, "");
    // The release's own version, as the GitHub marketplace serves it.
    manifest(env!("CARGO_PKG_VERSION"));
    let (out, _) = hook(
        dir.path(),
        "claude",
        &start("resume"),
        &[("CLAUDE_PLUGIN_ROOT", root_env)],
    );
    assert_eq!(out, "");
}

#[tokio::test]
async fn hooks_are_fast() {
    let dir = tempfile::tempdir().unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let event = prompt_event(dir.path());
    let mut times: Vec<Duration> = (0..20)
        .map(|_| {
            let t = std::time::Instant::now();
            hook(dir.path(), "claude", &event, &[]);
            t.elapsed()
        })
        .collect();
    times.sort();
    let p95 = times[18];
    eprintln!("hook p95: {p95:?}");
    // The target is 50 ms in a release build; debug builds on CI runners
    // get room.
    assert!(p95 < Duration::from_millis(500), "hook p95 {p95:?}");
    server.close().await;
}

#[cfg(unix)]
fn signal(pid: u32, sig: &str) {
    let ok = std::process::Command::new("kill")
        .args([sig, &pid.to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok, "kill {sig} {pid}");
}

/// Start a Codex ask that sleeps, and return its job ID and backend PID.
#[cfg(unix)]
async fn slow_job(server: &mut Server, dir: &Path) -> (String, u32) {
    let (envelope, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "codex", "wait_seconds": 0}),
        )
        .await;
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let db = secondo_core::db::Db::open(&dir.join("state").join("state.db")).unwrap();
    for _ in 0..100 {
        if let Some(pid) = db.get(&id).unwrap().and_then(|r| r.pid) {
            return (id, pid);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no backend pid for {id}");
}

#[cfg(unix)]
#[tokio::test]
async fn sigterm_stops_the_server_and_its_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let slow = format!("#sleep 60000\n{}", codex_script());
    let mut server = Server::start(dir.path(), &claude_script(), &slow, &[]).await;
    let (id, pid) = slow_job(&mut server, dir.path()).await;
    signal(server.child.id().unwrap(), "-TERM");
    let status = tokio::time::timeout(Duration::from_secs(20), server.child.wait())
        .await
        .expect("server did not exit on SIGTERM")
        .unwrap();
    assert!(status.success(), "{status}");
    assert!(gone(pid).await, "backend {pid} outlived the server");
    let db = secondo_core::db::Db::open(&dir.path().join("state").join("state.db")).unwrap();
    let record = db.get(&id).unwrap().unwrap();
    assert_eq!(record.info.state.as_str(), "cancelled");
    // The result says the server stopped it, not that someone cancelled
    // it (#328).
    let error = record.envelope.unwrap().error.unwrap();
    assert!(error.message.contains("when it shut down"), "{error:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn a_killed_servers_jobs_stop_and_the_next_server_fails_them() {
    let dir = tempfile::tempdir().unwrap();
    let slow = format!("#sleep 60000\n{}", codex_script());
    let mut first = Server::start(dir.path(), &claude_script(), &slow, &[]).await;
    let (id, pid) = slow_job(&mut first, dir.path()).await;
    signal(first.child.id().unwrap(), "-KILL");
    first.child.wait().await.unwrap();
    // SIGKILL gives the server no chance to clean up, but the backend's
    // guard sees the server gone and stops it, with no server running
    // (#327).
    assert!(gone(pid).await, "backend {pid} outlived the killed server");

    // Its own fakes: on Linux the running fake binary cannot be overwritten.
    let other = dir.path().join("second");
    std::fs::create_dir_all(&other).unwrap();
    let state = dir.path().join("state");
    let second = Server::start(
        &other,
        &claude_script(),
        &codex_script(),
        &[("SECONDO_STATE_DIR", state.to_str().unwrap())],
    )
    .await;
    let db = secondo_core::db::Db::open(&dir.path().join("state").join("state.db")).unwrap();
    let record = db.get(&id).unwrap().unwrap();
    assert_eq!(record.info.state.as_str(), "failed");
    second.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_killed_servers_delegate_work_is_collected_before_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let slow = "#version codex-cli 0.177.4\n#write made.txt=partial work\n#sleep 60000\n";
    let mut first = Server::start(dir.path(), &claude_script(), slow, &[]).await;
    let (envelope, _, _) = first
        .call(
            "secondo_delegate",
            json!({"task": "t", "workspace": work, "wait_seconds": 0}),
        )
        .await;
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let worktree = dir.path().join("state/worktrees").join(&id);
    for _ in 0..100 {
        if worktree.join("made.txt").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(worktree.join("made.txt").exists());
    signal(first.child.id().unwrap(), "-KILL");
    first.child.wait().await.unwrap();

    // The next server fails the job; an hour later, cleanup collects its
    // worktree before removing it.
    let other = dir.path().join("second");
    std::fs::create_dir_all(&other).unwrap();
    let state = dir.path().join("state");
    let env = [("SECONDO_STATE_DIR", state.to_str().unwrap())];
    let second = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    second.close().await;
    let db = secondo_core::db::Db::open(&state.join("state.db")).unwrap();
    assert_eq!(db.get(&id).unwrap().unwrap().info.state.as_str(), "failed");
    assert!(worktree.exists(), "removed before the grace period");
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET finished_at = finished_at - 7200000 WHERE id = ?1",
            [&id],
        )
        .unwrap();
    let mut third = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    for _ in 0..100 {
        if !worktree.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!worktree.exists(), "cleanup left the worktree");
    let (envelope, _, _) = third
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert_eq!(envelope["job"]["state"], "failed", "{envelope}");
    let reference = result_ref(&envelope["result"], &id);
    assert_eq!(
        git(&work, &["show", &format!("{reference}:made.txt")]),
        "partial work\n"
    );
    // No branch is made.
    assert_eq!(secondo_branches(&work), "");
    assert!(
        envelope["warnings"]
            .to_string()
            .contains("what the run left in the worktree was collected later"),
        "{envelope}"
    );
    third.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn orphaned_work_from_a_removed_linked_checkout_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let main = work_repo(dir.path());
    // The caller works in a linked checkout, removed before collection.
    let work = dir.path().join("linked");
    git(&main, &["worktree", "add", "-q", work.to_str().unwrap()]);
    let slow = "#version codex-cli 0.177.4\n#write made.txt=partial work\n#sleep 60000\n";
    let mut first = Server::start(dir.path(), &claude_script(), slow, &[]).await;
    let (envelope, _, _) = first
        .call(
            "secondo_delegate",
            json!({"task": "t", "workspace": work, "wait_seconds": 0}),
        )
        .await;
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let worktree = dir.path().join("state/worktrees").join(&id);
    for _ in 0..100 {
        if worktree.join("made.txt").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(worktree.join("made.txt").exists());
    signal(first.child.id().unwrap(), "-KILL");
    first.child.wait().await.unwrap();
    git(
        &main,
        &["worktree", "remove", "--force", work.to_str().unwrap()],
    );

    // The next server fails the job; an hour later, cleanup collects its
    // worktree into a branch before removing it.
    let other = dir.path().join("second");
    std::fs::create_dir_all(&other).unwrap();
    let state = dir.path().join("state");
    let env = [("SECONDO_STATE_DIR", state.to_str().unwrap())];
    let second = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    second.close().await;
    let db = secondo_core::db::Db::open(&state.join("state.db")).unwrap();
    assert_eq!(db.get(&id).unwrap().unwrap().info.state.as_str(), "failed");
    assert!(worktree.exists(), "removed before the grace period");
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET finished_at = finished_at - 7200000 WHERE id = ?1",
            [&id],
        )
        .unwrap();
    let mut third = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    // Cleanup runs in the background at start: nothing is collected into
    // another checkout, and the worktree is kept for a person (#318).
    let mut envelope = json!({});
    for _ in 0..100 {
        envelope = third
            .call("secondo_job_result", json!({"job_id": id}))
            .await
            .0;
        if envelope["warnings"]
            .to_string()
            .contains("no longer a checkout")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        envelope["warnings"]
            .to_string()
            .contains("is no longer a checkout of the repository the job was made from"),
        "{envelope}"
    );
    assert!(worktree.exists(), "cleanup removed uncollected work");
    let branch = format!("secondo/{id}");
    assert!(git(&main, &["branch", "--list", &branch]).trim().is_empty());
    third.close().await;
}

/// A delegate job whose server was killed after its backend wrote
/// `made.txt`: its ID and its worktree, which is still there.
#[cfg(unix)]
async fn left_by_a_killed_server(dir: &Path, work: &Path) -> (String, std::path::PathBuf) {
    let slow = "#version codex-cli 0.177.4\n#write made.txt=partial work\n#sleep 60000\n";
    let mut first = Server::start(dir, &claude_script(), slow, &[]).await;
    let (envelope, _, _) = first
        .call(
            "secondo_delegate",
            json!({"task": "t", "workspace": work, "wait_seconds": 0}),
        )
        .await;
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let worktree = dir.join("state/worktrees").join(&id);
    for _ in 0..100 {
        if worktree.join("made.txt").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(worktree.join("made.txt").exists());
    signal(first.child.id().unwrap(), "-KILL");
    first.child.wait().await.unwrap();
    (id, worktree)
}

/// Have a server fail the job `id` that a killed server left, and make
/// the job old enough for the next server's cleanup to take its worktree.
#[cfg(unix)]
async fn fail_and_age(dir: &Path, id: &str) {
    let other = dir.join("second");
    std::fs::create_dir_all(&other).unwrap();
    let state = dir.join("state");
    let env = [("SECONDO_STATE_DIR", state.to_str().unwrap())];
    let second = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    second.close().await;
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET finished_at = finished_at - 7200000 WHERE id = ?1",
            [id],
        )
        .unwrap();
}

/// A server on the state directory of `dir`, started in `dir/<name>`: its
/// cleanup runs as it starts.
#[cfg(unix)]
async fn server_in(dir: &Path, name: &str) -> Server {
    let other = dir.join(name);
    std::fs::create_dir_all(&other).unwrap();
    let state = dir.join("state");
    let env = [("SECONDO_STATE_DIR", state.to_str().unwrap())];
    Server::start(&other, &claude_script(), &codex_script(), &env).await
}

#[cfg(unix)]
async fn wait_until_gone(path: &Path) {
    for _ in 0..200 {
        if !path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!path.exists(), "cleanup left {}", path.display());
}

/// Every ref of `repo` that is not a delegate job's own, with its commit.
#[cfg(unix)]
fn other_refs(repo: &Path) -> String {
    git(repo, &["for-each-ref"])
        .lines()
        .filter(|line| !line.contains("refs/secondo/jobs/"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Work that only the index has and work that only the files have are
/// both kept when a left worktree is collected, and no ref the user has is
/// made, moved or deleted for it (#583).
#[cfg(unix)]
#[tokio::test]
async fn staged_and_unstaged_work_in_a_left_worktree_are_both_kept() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let (id, worktree) = left_by_a_killed_server(dir.path(), &work).await;
    std::fs::write(worktree.join("made.txt"), "staged only\n").unwrap();
    git(&worktree, &["add", "made.txt"]);
    std::fs::write(worktree.join("made.txt"), "then changed\n").unwrap();
    std::fs::write(worktree.join("late.txt"), "untracked\n").unwrap();
    let refs = other_refs(&work);

    fail_and_age(dir.path(), &id).await;
    let mut third = server_in(dir.path(), "third").await;
    wait_until_gone(&worktree).await;
    assert_eq!(other_refs(&work), refs);
    let (envelope, _, _) = third
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    let result = &envelope["result"];
    let reference = result_ref(result, &id);
    assert_eq!(
        git(&work, &["show", &format!("{reference}:made.txt")]),
        "then changed\n"
    );
    assert_eq!(
        git(&work, &["show", &format!("{reference}:late.txt")]),
        "untracked\n"
    );
    // What was staged and then changed is in no file: it is kept in the
    // recovery copy, beside the result.
    let source = result["recovery"]["source"].as_str().unwrap();
    assert_eq!(
        git(&work, &["show", &format!("{source}^2:made.txt")]),
        "staged only\n"
    );
    assert!(
        Path::new(result["recovery"]["pack"].as_str().unwrap()).is_file(),
        "{result}"
    );
    third.close().await;
}

/// A branch checked out in a left worktree is the user's: collecting the
/// worktree commits nothing onto it (#583).
#[cfg(unix)]
#[tokio::test]
async fn a_branch_checked_out_in_a_left_worktree_is_never_moved() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let (id, worktree) = left_by_a_killed_server(dir.path(), &work).await;
    git(&worktree, &["checkout", "-q", "-b", "mine"]);
    let mine = git(&work, &["rev-parse", "mine"]);
    let refs = other_refs(&work);

    fail_and_age(dir.path(), &id).await;
    let mut third = server_in(dir.path(), "third").await;
    wait_until_gone(&worktree).await;
    assert_eq!(git(&work, &["rev-parse", "mine"]), mine);
    assert_eq!(other_refs(&work), refs);
    let (envelope, _, _) = third
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    let reference = result_ref(&envelope["result"], &id);
    assert_eq!(
        git(&work, &["show", &format!("{reference}:made.txt")]),
        "partial work\n"
    );
    third.close().await;
}

/// Two servers that come to the same left worktree at once collect it
/// once: one attempt, one ref, one stored result (#583).
#[cfg(unix)]
#[tokio::test]
async fn two_servers_cleaning_up_collect_a_worktree_once() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let (id, worktree) = left_by_a_killed_server(dir.path(), &work).await;
    fail_and_age(dir.path(), &id).await;
    let (mut third, fourth) = tokio::join!(
        server_in(dir.path(), "third"),
        server_in(dir.path(), "fourth")
    );
    wait_until_gone(&worktree).await;
    let job_refs = git(
        &work,
        &[
            "for-each-ref",
            "--format=%(refname)",
            &format!("refs/secondo/jobs/{id}"),
        ],
    );
    assert_eq!(job_refs.lines().count(), 1, "{job_refs}");
    let (envelope, _, _) = third
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    let reference = result_ref(&envelope["result"], &id);
    assert_eq!(job_refs.trim(), reference);
    assert_eq!(
        git(&work, &["show", &format!("{reference}:made.txt")]),
        "partial work\n"
    );
    let collections: Vec<(i64, i64)> = {
        let db = rusqlite::Connection::open(dir.path().join("state/state.db")).unwrap();
        let mut stmt = db
            .prepare("SELECT generation, done FROM delegate_collections WHERE job_id = ?1")
            .unwrap();
        stmt.query_map([&id], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(collections, [(1, 1)], "{envelope}");
    assert_eq!(envelope["result"]["collection"]["generation"], 1);
    third.close().await;
    fourth.close().await;
}

/// A left worktree that cannot be shown to be safe elsewhere is kept:
/// one whose job has no collection plan, and one with a plan and no job
/// record. The job's result names the kept worktree (#583).
#[cfg(unix)]
#[tokio::test]
async fn cleanup_keeps_a_worktree_it_cannot_collect() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let (id, worktree) = left_by_a_killed_server(dir.path(), &work).await;
    let state = dir.path().join("state");
    let plan = state.join("jobs").join(&id).join("collect.json");
    // A worktree and a plan under a name no job is recorded with.
    let unrecorded = state.join("worktrees/j-unrecorded");
    std::fs::create_dir_all(&unrecorded).unwrap();
    std::fs::write(unrecorded.join("work.txt"), "someone's work\n").unwrap();
    std::fs::create_dir_all(state.join("jobs/j-unrecorded")).unwrap();
    std::fs::copy(&plan, state.join("jobs/j-unrecorded/collect.json")).unwrap();
    std::fs::remove_file(&plan).unwrap();

    fail_and_age(dir.path(), &id).await;
    let mut third = server_in(dir.path(), "third").await;
    let mut envelope = Value::Null;
    for _ in 0..100 {
        (envelope, _, _) = third
            .call("secondo_job_result", json!({"job_id": id}))
            .await;
        if envelope["result"]["kept_worktree"].is_string() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    third.close().await;
    assert!(worktree.join("made.txt").exists(), "{envelope}");
    assert_eq!(
        std::fs::canonicalize(envelope["result"]["kept_worktree"].as_str().unwrap()).ok(),
        std::fs::canonicalize(&worktree).ok(),
        "{envelope}"
    );
    assert!(
        envelope["warnings"].to_string().contains("collect.json"),
        "{envelope}"
    );
    // However old it is, and with no grace period.
    let sup = secondo_core::Supervisor::open(secondo_core::SupervisorConfig::new(state)).unwrap();
    let report = sup.cleanup_with(Some(Duration::ZERO), Duration::ZERO);
    assert_eq!(report.worktrees_removed, 0, "{report:?}");
    assert!(unrecorded.join("work.txt").exists(), "{report:?}");
    assert!(worktree.join("made.txt").exists(), "{report:?}");
}

/// A result an earlier version left on a branch `secondo/<id>` is still
/// read, taken and continued, and its branch is never deleted or moved,
/// whatever its age (#583).
#[tokio::test]
async fn a_result_an_earlier_version_left_on_a_branch_still_works() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=delegated\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (mut delegate, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "edit the note", "include_uncommitted": false}),
        )
        .await;
    assert!(!is_error, "{delegate}");
    let id = delegate["job"]["id"].as_str().unwrap().to_string();
    let commit = delegate["result"]["commit"].as_str().unwrap().to_string();
    let base = delegate["result"]["base"].as_str().unwrap().to_string();
    // The result as an earlier version stored it: on a branch, with
    // steps that name the branch, and none of the newer fields.
    let branch = format!("secondo/{id}");
    git(&work, &["branch", "-f", &branch, &commit]);
    if let Some(reference) = delegate["result"]["ref"].as_str() {
        git(&work, &["update-ref", "-d", reference]);
    }
    let flags = secondo_core::git::PATCH_DIFF_ARGS.join(" ");
    delegate["result"]["branch"] = json!(branch);
    delegate["result"]["take"] = json!([
        format!("git cherry-pick {base}..{branch}"),
        format!(
            "git diff {flags} {base} {branch} | git -C \"$(git rev-parse --show-toplevel)\" apply"
        ),
    ]);
    for field in ["ref", "collection", "recovery"] {
        delegate["result"].as_object_mut().unwrap().remove(field);
    }
    let state = dir.path().join("state");
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET envelope = ?1, finished_at = 1 WHERE id = ?2",
            [delegate.to_string(), id.clone()],
        )
        .unwrap();

    // Read: the branch, the diff, and take steps pinned to the commit.
    let (read, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{read}");
    assert_eq!(read["result"]["branch"], branch.as_str(), "{read}");
    assert_eq!(
        read["result"]["take"][0],
        format!("git cherry-pick {base}..{commit}"),
        "{read}"
    );
    let (diff, _) = server
        .request("resources/read", json!({"uri": read["result"]["diff"]}))
        .await;
    assert!(
        diff["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("+delegated"),
        "{diff}"
    );
    // Continued: the new job starts from the commit, and its result is on
    // a ref of its own.
    std::fs::write(
        dir.path().join("secondo-fake-codex.script"),
        format!("#version codex-cli 0.177.4\n#write more.txt=second pass\n{CODEX_FIXTURE}"),
    )
    .unwrap();
    let (next, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "go on", "continue_from": id}),
        )
        .await;
    assert!(!is_error, "{next}");
    assert_eq!(next["result"]["base"], commit.as_str(), "{next}");
    assert_eq!(next["result"]["changed_files"], json!(["more.txt"]));
    server.close().await;

    // However old the result is, cleanup leaves the branch as it is.
    let sup = secondo_core::Supervisor::open(secondo_core::SupervisorConfig::new(state)).unwrap();
    let report = sup.cleanup_with(Some(Duration::ZERO), Duration::ZERO);
    assert_eq!(report.branches_deleted, 0, "{report:?}");
    assert_eq!(git(&work, &["rev-parse", &branch]).trim(), commit);
    let stored = sup.record(&id).unwrap().envelope.unwrap().result.unwrap();
    assert_eq!(stored["branch"], branch.as_str(), "{stored}");
    // The newer job's result is on a ref, and no branch was made for it.
    result_ref(&next["result"], next["job"]["id"].as_str().unwrap());
    assert_eq!(secondo_branches(&work), branch);
}

/// A branch at the worktree's last commit does not hold work that was
/// never committed: cleanup collects that work too, on a ref of the job's
/// own, before it removes the worktree, and leaves the branch alone (#583).
#[cfg(unix)]
#[tokio::test]
async fn cleanup_collects_work_a_branch_made_earlier_never_captured() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let slow = "#version codex-cli 0.177.4\n#write made.txt=partial work\n#sleep 60000\n";
    let mut first = Server::start(dir.path(), &claude_script(), slow, &[]).await;
    let (envelope, _, _) = first
        .call(
            "secondo_delegate",
            json!({"task": "t", "workspace": work, "wait_seconds": 0}),
        )
        .await;
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let worktree = dir.path().join("state/worktrees").join(&id);
    for _ in 0..100 {
        if worktree.join("made.txt").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(worktree.join("made.txt").exists());
    signal(first.child.id().unwrap(), "-KILL");
    first.child.wait().await.unwrap();
    // A branch with the job's name at a commit of the worktree, and then
    // work in the worktree that no commit has: an untracked file and an
    // edit that is not staged.
    let branch = format!("secondo/{id}");
    git(&worktree, &["add", "-A"]);
    git(&worktree, &["commit", "-q", "-m", "an earlier commit"]);
    git(&worktree, &["branch", &branch, "HEAD"]);
    let earlier = git(&work, &["rev-parse", &branch]);
    std::fs::write(worktree.join("late.txt"), "not committed\n").unwrap();
    std::fs::write(worktree.join("made.txt"), "edited later\n").unwrap();

    let other = dir.path().join("second");
    std::fs::create_dir_all(&other).unwrap();
    let state = dir.path().join("state");
    let env = [("SECONDO_STATE_DIR", state.to_str().unwrap())];
    let second = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    second.close().await;
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET finished_at = finished_at - 7200000 WHERE id = ?1",
            [&id],
        )
        .unwrap();
    let mut third = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    for _ in 0..100 {
        if !worktree.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!worktree.exists(), "cleanup left the worktree");
    assert_eq!(git(&work, &["rev-parse", &branch]), earlier);
    let (envelope, _, _) = third
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    let reference = result_ref(&envelope["result"], &id);
    assert_eq!(
        git(&work, &["show", &format!("{reference}:late.txt")]),
        "not committed\n"
    );
    assert_eq!(
        git(&work, &["show", &format!("{reference}:made.txt")]),
        "edited later\n"
    );
    // The commit made in the worktree is kept under the new work.
    assert_eq!(
        git(&work, &["rev-parse", &format!("{reference}^")]),
        earlier
    );
    assert_eq!(secondo_branches(&work), branch);
    third.close().await;
}

/// A branch named like the job's and holding what its worktree holds is
/// someone else's: the worktree is collected on a ref of the job's own,
/// and that branch is neither named as the result, moved nor deleted
/// (#583).
#[cfg(unix)]
#[tokio::test]
async fn a_branch_the_job_did_not_record_making_is_not_its_result() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let slow = "#version codex-cli 0.177.4\n#write made.txt=partial work\n#sleep 60000\n";
    let mut first = Server::start(dir.path(), &claude_script(), slow, &[]).await;
    let (envelope, _, _) = first
        .call(
            "secondo_delegate",
            json!({"task": "t", "workspace": work, "wait_seconds": 0}),
        )
        .await;
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let worktree = dir.path().join("state/worktrees").join(&id);
    for _ in 0..100 {
        if worktree.join("made.txt").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(worktree.join("made.txt").exists());
    signal(first.child.id().unwrap(), "-KILL");
    first.child.wait().await.unwrap();
    // As if the server made the branch, then died before writing the
    // patch and result (#318).
    let branch = format!("secondo/{id}");
    git(&worktree, &["add", "-A"]);
    git(&worktree, &["commit", "-q", "-m", "collected"]);
    git(&worktree, &["branch", &branch, "HEAD"]);
    let made_by_someone = git(&work, &["rev-parse", &branch]);

    // The next server fails the job; an hour later, cleanup collects its
    // worktree before removing it.
    let other = dir.path().join("second");
    std::fs::create_dir_all(&other).unwrap();
    let state = dir.path().join("state");
    let env = [("SECONDO_STATE_DIR", state.to_str().unwrap())];
    let second = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    second.close().await;
    let db = secondo_core::db::Db::open(&state.join("state.db")).unwrap();
    assert_eq!(db.get(&id).unwrap().unwrap().info.state.as_str(), "failed");
    assert!(worktree.exists(), "removed before the grace period");
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET finished_at = finished_at - 7200000 WHERE id = ?1",
            [&id],
        )
        .unwrap();
    let mut third = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    for _ in 0..100 {
        if !worktree.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!worktree.exists(), "cleanup left the worktree");
    let (envelope, _, _) = third
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    let reference = result_ref(&envelope["result"], &id);
    assert_eq!(git(&work, &["rev-parse", &branch]), made_by_someone);
    assert_eq!(secondo_branches(&work), branch);
    assert_eq!(
        git(&work, &["show", &format!("{reference}:made.txt")]),
        "partial work\n"
    );
    third.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_branch_made_before_the_server_died_gets_its_patch_and_result() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let slow = "#version codex-cli 0.177.4\n#write made.txt=partial work\n#sleep 60000\n";
    let mut first = Server::start(dir.path(), &claude_script(), slow, &[]).await;
    let (envelope, _, _) = first
        .call(
            "secondo_delegate",
            json!({"task": "t", "workspace": work, "wait_seconds": 0}),
        )
        .await;
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let worktree = dir.path().join("state/worktrees").join(&id);
    for _ in 0..100 {
        if worktree.join("made.txt").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(worktree.join("made.txt").exists());
    signal(first.child.id().unwrap(), "-KILL");
    first.child.wait().await.unwrap();
    // As if the server made the branch, then died before writing the
    // patch and result (#318).
    let branch = format!("secondo/{id}");
    git(&worktree, &["add", "-A"]);
    git(&worktree, &["commit", "-q", "-m", "collected"]);
    git(&worktree, &["branch", &branch, "HEAD"]);
    let head = git(&worktree, &["rev-parse", "HEAD"]);

    // The next server fails the job; an hour later, cleanup collects its
    // worktree before removing it. The branch an earlier version made is
    // not taken for the result: the commit in the worktree is collected
    // on a ref of the job's own.
    let other = dir.path().join("second");
    std::fs::create_dir_all(&other).unwrap();
    let state = dir.path().join("state");
    let env = [("SECONDO_STATE_DIR", state.to_str().unwrap())];
    let second = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    second.close().await;
    let db = secondo_core::db::Db::open(&state.join("state.db")).unwrap();
    assert_eq!(db.get(&id).unwrap().unwrap().info.state.as_str(), "failed");
    assert!(worktree.exists(), "removed before the grace period");
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET finished_at = finished_at - 7200000 WHERE id = ?1",
            [&id],
        )
        .unwrap();
    let mut third = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    for _ in 0..100 {
        if !worktree.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!worktree.exists(), "cleanup left the worktree");
    assert_eq!(
        git(&work, &["show", &format!("{branch}:made.txt")]),
        "partial work\n"
    );
    let (mut envelope, _, _) = third
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert_eq!(envelope["job"]["state"], "failed", "{envelope}");
    let reference = result_ref(&envelope["result"], &id);
    assert_eq!(git(&work, &["rev-parse", &reference]), head);
    assert_eq!(envelope["result"]["commit"], head.trim(), "{envelope}");
    assert_eq!(git(&work, &["rev-parse", &branch]), head);
    assert_eq!(
        envelope["result"]["changed_files"],
        json!(["made.txt"]),
        "{envelope}"
    );
    // A result an earlier version recovered from such a branch is still
    // read: only the tree diff, the branch, and no `commit`, since the
    // branch may have moved.
    let collected = git(&work, &["rev-parse", &branch]);
    let take = envelope["result"]["take"].as_array().unwrap().clone();
    let take = vec![take.last().unwrap().clone()];
    assert!(
        take[0].as_str().unwrap().starts_with("git diff --binary")
            && take[0]
                .as_str()
                .unwrap()
                .contains(&format!(" {} |", collected.trim())),
        "{envelope}"
    );
    git(&work, &["update-ref", "-d", &reference]);
    envelope["result"]["take"] = json!(take);
    envelope["result"]["branch"] = json!(branch);
    envelope["result"]["commit"] = Value::Null;
    for field in ["ref", "collection", "recovery"] {
        envelope["result"].as_object_mut().unwrap().remove(field);
    }
    let patch = std::fs::read_to_string(state.join("jobs").join(&id).join("diff.patch")).unwrap();
    assert!(patch.contains("+partial work"), "{patch}");

    // An older recovered result has no recorded commit to pin its take to.
    let pinned_take = take[0].clone();
    let legacy_take = take[0]
        .as_str()
        .unwrap()
        .replace(&format!(" {} |", collected.trim()), &format!(" {branch} |"));
    envelope["result"]["take"][0] = legacy_take.clone().into();
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET envelope = ?1 WHERE id = ?2",
            [envelope.to_string(), id.clone()],
        )
        .unwrap();
    let (legacy, _, _) = third
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert_eq!(legacy["result"]["take"][0], legacy_take);
    assert!(
        legacy["warnings"]
            .to_string()
            .contains("take commands follow the current branch tip"),
        "{legacy}"
    );

    // Restore the pinned take in the saved result, then expire its commit
    // while leaving a branch with the same name at a different tip.
    envelope["result"]["take"][0] = pinned_take;
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET envelope = ?1 WHERE id = ?2",
            [envelope.to_string(), id.clone()],
        )
        .unwrap();
    git(&work, &["branch", "-f", &branch, "HEAD"]);
    // The path goes first and git's record of the worktree, which names
    // the commit as its HEAD, a moment later.
    let record = work.join(".git/worktrees").join(&id);
    for _ in 0..200 {
        if !record.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!record.exists(), "the worktree's record is still there");
    git(
        &work,
        &[
            "reflog",
            "expire",
            "--expire=now",
            "--expire-unreachable=now",
            "--all",
        ],
    );
    git(&work, &["gc", "-q", "--prune=now"]);
    let (expired, _, _) = third
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert_eq!(
        expired["result"]["take_uses_saved_patch"], true,
        "{expired}"
    );
    assert_eq!(expired["result"]["branch"], Value::Null, "{expired}");
    assert_eq!(expired["result"]["diff"], envelope["result"]["diff"]);
    assert_eq!(
        git(&work, &["rev-parse", &branch]),
        git(&work, &["rev-parse", "HEAD"])
    );
    let patch_path = state.join("jobs").join(&id).join("diff.patch");
    git(&work, &["apply", "--check", patch_path.to_str().unwrap()]);

    std::fs::write(&patch_path, "").unwrap();
    let (incomplete, _, _) = third
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert_eq!(incomplete["result"]["take"], Value::Null, "{incomplete}");
    assert_eq!(incomplete["result"]["diff"], Value::Null, "{incomplete}");
    assert!(
        incomplete["warnings"]
            .to_string()
            .contains("unavailable or incomplete"),
        "{incomplete}"
    );
    third.close().await;
}

#[tokio::test]
async fn a_recovered_delegate_offers_its_patch_after_the_starting_snapshot_expires() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex =
        format!("#version codex-cli 0.177.4\n#write made.txt=recovered edit\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (mut envelope, is_error, _) = server
        .call("secondo_delegate", json!({"task": "add a file"}))
        .await;
    assert!(!is_error, "{envelope}");
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    // A result as an earlier version recovered it: on a branch.
    let reference = result_ref(&envelope["result"], &id);
    let branch = format!("secondo/{id}");
    let base = envelope["result"]["base"].as_str().unwrap().to_string();
    assert_eq!(envelope["result"]["includes_uncommitted"], true);

    // Recreate the same result tree on a different parent, as if the
    // branch moved before collection and recovery recorded that tip.
    let other = dir.path().join("other");
    git(
        &work,
        &[
            "worktree",
            "add",
            "--detach",
            other.to_str().unwrap(),
            "HEAD",
        ],
    );
    std::fs::copy(work.join("notes.txt"), other.join("notes.txt")).unwrap();
    std::fs::write(other.join("made.txt"), "recovered edit\n").unwrap();
    git(&other, &["add", "-A"]);
    git(&other, &["commit", "-qm", "replacement result"]);
    let head = git(&other, &["rev-parse", "HEAD"]).trim().to_string();
    git(&work, &["branch", "-f", &branch, &head]);
    git(&work, &["worktree", "remove", other.to_str().unwrap()]);

    let take = envelope["result"]["take"][0]
        .as_str()
        .unwrap()
        .replace(envelope["result"]["commit"].as_str().unwrap(), &head);
    envelope["result"]["commit"] = Value::Null;
    envelope["result"]["take"] = json!([take]);
    envelope["result"]["branch"] = json!(branch);
    for field in ["ref", "collection", "recovery"] {
        envelope["result"].as_object_mut().unwrap().remove(field);
    }
    git(&work, &["update-ref", "-d", &reference]);
    let state = dir.path().join("state");
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET envelope = ?1 WHERE id = ?2",
            [envelope.to_string(), id.clone()],
        )
        .unwrap();

    git(
        &work,
        &[
            "reflog",
            "expire",
            "--expire=now",
            "--expire-unreachable=now",
            "--all",
        ],
    );
    git(&work, &["gc", "-q", "--prune=now"]);
    assert_eq!(git(&work, &["rev-parse", &branch]).trim(), head);
    assert!(
        !std::process::Command::new("git")
            .args(["cat-file", "-e", &base])
            .current_dir(&work)
            .output()
            .unwrap()
            .status
            .success()
    );

    let (result, _, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert_eq!(result["result"]["take_uses_saved_patch"], true, "{result}");
    assert_eq!(result["result"]["branch"], branch, "{result}");
    assert!(
        result["warnings"].to_string().contains("starting commit"),
        "{result}"
    );
    assert!(
        result["result"]["take_note"]
            .as_str()
            .unwrap()
            .contains("uncommitted changes")
    );
    let patch = state.join("jobs").join(&id).join("diff.patch");
    git(&work, &["apply", "--check", patch.to_str().unwrap()]);
    server.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn continuing_again_collects_an_orphaned_continuation_first() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let quick = format!("#version codex-cli 0.177.4\n#write one.txt=first\n{CODEX_FIXTURE}");
    let mut first = Server::start(dir.path(), &claude_script(), &quick, &[]).await;
    let (envelope, is_error, _) = first
        .call("secondo_delegate", json!({"task": "t", "workspace": work}))
        .await;
    assert!(!is_error, "{envelope}");
    let root = envelope["job"]["id"].as_str().unwrap().to_string();
    std::fs::write(
        dir.path().join("secondo-fake-codex.script"),
        "#version codex-cli 0.177.4\n#write two.txt=orphaned work\n#sleep 60000\n",
    )
    .unwrap();
    let (envelope, _, _) = first
        .call(
            "secondo_delegate",
            json!({"task": "more", "continue_from": root, "wait_seconds": 0}),
        )
        .await;
    let orphan = envelope["job"]["id"].as_str().unwrap().to_string();
    let worktree = dir.path().join("state/worktrees").join(&root);
    for _ in 0..100 {
        if worktree.join("two.txt").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(worktree.join("two.txt").exists());
    signal(first.child.id().unwrap(), "-KILL");
    first.child.wait().await.unwrap();

    // A claimant that goes away before it is recorded does not hide the
    // job that worked there before it.
    let state = dir.path().join("state");
    {
        let sup =
            secondo_core::Supervisor::open(secondo_core::SupervisorConfig::new(state.clone()))
                .unwrap();
        // The orphan's backend keeps the worktree claimed until it has
        // stopped (#344), which its guard does within a few seconds.
        let mut claimed = sup.claim_worktree(&worktree, "j-crashed");
        for _ in 0..300 {
            if claimed.is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            claimed = sup.claim_worktree(&worktree, "j-crashed");
        }
        claimed.unwrap();
        assert_eq!(
            sup.worktree_owner(&worktree).as_deref(),
            Some(orphan.as_str())
        );
        std::fs::write(worktree.with_file_name(format!("{root}.claim")), &orphan).unwrap();
    }

    // Retrying from the first job takes the worktree back; the orphaned
    // continuation's work goes to its own ref first.
    let other = dir.path().join("second");
    std::fs::create_dir_all(&other).unwrap();
    let state = dir.path().join("state");
    let env = [("SECONDO_STATE_DIR", state.to_str().unwrap())];
    let mut second = Server::start(&other, &claude_script(), &quick, &env).await;
    let (envelope, is_error, _) = second
        .call(
            "secondo_delegate",
            json!({"task": "retry", "continue_from": root}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    let (envelope, _, _) = second
        .call("secondo_job_result", json!({"job_id": orphan}))
        .await;
    let reference = result_ref(&envelope["result"], &orphan);
    assert_eq!(
        git(&work, &["show", &format!("{reference}:two.txt")]),
        "orphaned work\n"
    );
    second.close().await;
}

#[tokio::test]
async fn findings_citing_lines_past_the_file_lose_their_lines() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    // notes.txt has one line; cite diff.patch-style lines 7 to 12 instead.
    let review = CODEX_REVIEW.replace(
        r#"line_start\": 1,\n      \"line_end\": 1"#,
        r#"line_start\": 7,\n      \"line_end\": 12"#,
    );
    assert_ne!(review, CODEX_REVIEW, "fixture shape changed");
    let codex = format!("#version codex-cli 0.177.4\n{review}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(!is_error, "{envelope}");
    let f = &envelope["result"]["findings"][0];
    assert_eq!(f["file"], "notes.txt");
    assert!(f["line_start"].is_null() && f["line_end"].is_null(), "{f}");
    let warnings = envelope["warnings"].to_string();
    assert!(
        warnings.contains("finding f-1 cited lines 7-12 of notes.txt, which has 1 lines"),
        "{warnings}"
    );
    let stdin = server.file("secondo-fake-codex.stdin").unwrap();
    assert!(stdin.contains("never lines of the diff file"));
    server.close().await;
}

#[tokio::test]
async fn sandbox_inherit_only_in_a_snapshot_and_no_write_sandboxes() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n{CODEX_REVIEW}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;

    let (envelope, is_error, _) = server
        .call("secondo_review", json!({"sandbox": "inherit"}))
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["resolved"]["sandbox"], "inherit");
    let args = server.file("secondo-fake-codex.args").unwrap();
    assert!(!args.contains("read-only"), "{args}");

    let (envelope, is_error, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "sandbox": "inherit"}),
        )
        .await;
    assert!(is_error);
    assert_eq!(envelope["error"]["code"], "invalid_argument");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("temporary snapshot")
    );

    let (envelope, _, _) = server
        .call(
            "secondo_challenge",
            json!({"subject": {"text": "t"}, "sandbox": "inherit"}),
        )
        .await;
    assert_eq!(envelope["error"]["code"], "invalid_argument");

    for (sandbox, words) in [
        ("workspace_write", "secondo_delegate"),
        ("full", "allow_full_access"),
    ] {
        let (envelope, _, _) = server
            .call("secondo_review", json!({"sandbox": sandbox}))
            .await;
        assert_eq!(envelope["error"]["code"], "invalid_argument", "{sandbox}");
        let message = envelope["error"]["message"].as_str().unwrap();
        assert!(message.contains(words), "{message}");
        // A read-only tool does not ask for an opt-in it cannot use.
        assert!(!message.contains("ask the user"), "{message}");
        if sandbox == "full" {
            assert!(
                message.contains("only for secondo_delegate") && message.contains("read-only"),
                "{message}"
            );
        }
    }
    assert_eq!(
        worktrees_left(dir.path()),
        0,
        "refused reviews leave no worktree"
    );
    let job_dirs = std::fs::read_dir(dir.path().join("state").join("jobs"))
        .unwrap()
        .count();
    assert_eq!(job_dirs, 1, "only the review that ran has a job directory");

    let (envelope, _, _) = server
        .call("secondo_ask", json!({"question": "q", "backend": "claude"}))
        .await;
    assert_eq!(envelope["job"]["resolved"]["sandbox"], "read_only");
    server.close().await;
}

#[tokio::test]
async fn non_utf8_backend_stdout_keeps_later_events_and_the_log() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let events = CODEX_FIXTURE.lines().collect::<Vec<_>>().join("\r\n");
    let (before_finish, finish) = events.rsplit_once("\r\n").unwrap();
    let mut stdout = b"R\xe9sum\xe9 du lanceur\r\n".to_vec();
    stdout.extend_from_slice(before_finish.as_bytes());
    // Both malformed events would be valid JSON if decoded with replacements.
    stdout.extend_from_slice(
        b"\r\n{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\
          \"text\":\"bad \xe9 answer\",\"phase\":\"final_answer\"}}\r\n\
          {\"type\":\"item.completed\",\"item\":{\"type\":\"command_execution\",\
          \"id\":\"bad-command\",\"command\":\"bad \xe9 command\",\"exit_code\":0,\"status\":\"completed\"}}\r\n",
    );
    stdout.extend_from_slice(finish.as_bytes());
    std::fs::write(dir.path().join("stdout.bin"), &stdout).unwrap();

    let codex =
        "#version codex-cli 0.177.4\n#write notes.txt=Collected edit\n#stdout-file stdout.bin\n";
    let mut server = Server::start(dir.path(), &claude_script(), codex, &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "edit the note", "backend": "codex"}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["state"], "completed");
    assert_eq!(envelope["usage"]["output_tokens"], 142, "{envelope}");
    let id = envelope["job"]["id"].as_str().unwrap();
    let result = &envelope["result"];
    assert_eq!(
        result["answer"], "The number in `notes.txt` is 42.",
        "{result}"
    );
    assert_eq!(result["commands_total"], 1, "{result}");
    assert!(
        result["commands"][0]["command"]
            .as_str()
            .unwrap()
            .contains("cat notes.txt")
    );
    assert_eq!(result["changed_files"], json!(["notes.txt"]));
    let warnings = envelope["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|warning| warning
            .as_str()
            .unwrap()
            .contains("3 lines of backend stdout with invalid UTF-8")),
        "{envelope}"
    );

    let saved = std::fs::read(dir.path().join("state/jobs").join(id).join("log.jsonl")).unwrap();
    let mut expected: Vec<_> = stdout.into_iter().filter(|&byte| byte != b'\r').collect();
    expected.push(b'\n');
    assert_eq!(saved, expected);
    let (log, _) = server
        .request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{id}/log")}),
        )
        .await;
    let log = log["contents"][0]["text"].as_str().unwrap();
    assert!(
        log.contains("R�sum� du lanceur") && log.contains("turn.completed"),
        "{log}"
    );
    server.close().await;
}

#[tokio::test]
async fn job_log_keeps_complete_lines_and_reports_when_none_fit() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("stdout.bin");
    let codex = "#version codex-cli 0.177.4\n#stdout-file stdout.bin\n";
    let mut server = Server::start(dir.path(), &claude_script(), codex, &[]).await;
    let event = |text: &str| {
        format!(
            "{}\n",
            json!({
                "type": "item.completed",
                "item": {"type": "agent_message", "phase": "final_answer", "text": text}
            })
        )
    };
    let small = event("small");
    let limit = 1024 * 1024;
    let payload = limit - event("").len();
    let exact = event(&"x".repeat(payload));
    let large = event(&"x".repeat(payload + 1));
    assert_eq!(exact.len(), limit);
    assert_eq!(large.len(), limit + 1);

    for (name, stdout, expected) in [
        ("small", small.clone(), Some(small.as_str())),
        ("oversized", large.clone(), None),
        (
            "on a line boundary",
            format!("{small}{exact}"),
            Some(&exact),
        ),
        ("inside a line", format!("{large}{small}"), Some(&small)),
    ] {
        std::fs::write(&fixture, &stdout).unwrap();
        let (envelope, is_error, _) = server
            .call("secondo_ask", json!({"question": "q", "backend": "codex"}))
            .await;
        assert!(!is_error, "{name}: {envelope}");
        assert_eq!(envelope["job"]["state"], "completed");
        let id = envelope["job"]["id"].as_str().unwrap();
        let path = dir
            .path()
            .join("state")
            .join("jobs")
            .join(id)
            .join("log.jsonl");
        assert!(
            std::fs::read(&path).unwrap() == stdout.as_bytes(),
            "{name}: saved log differs from stdout"
        );
        let response = server
            .raw_request(
                "resources/read",
                json!({"uri": format!("secondo://jobs/{id}/log")}),
            )
            .await;
        if let Some(expected) = expected {
            let text = response["result"]["contents"][0]["text"].as_str();
            assert!(
                text == Some(expected),
                "{name}: served {:?} bytes, expected {} bytes",
                text.map(str::len),
                expected.len()
            );
        } else {
            assert!(response.get("result").is_none(), "{response}");
            assert_eq!(response["error"]["code"], -32602, "{response}");
            let message = response["error"]["message"].as_str().unwrap();
            assert!(
                message.contains("no complete line") && message.contains("1 MiB"),
                "{message}"
            );
            let (_, reported) = message.split_once("running secondo at ").unwrap();
            assert_eq!(
                std::fs::canonicalize(reported).unwrap(),
                std::fs::canonicalize(&path).unwrap(),
                "{message}"
            );
        }
    }
    server.close().await;
}

#[tokio::test]
async fn job_files_are_resources_and_verbs_are_prompts() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n{CODEX_REVIEW}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (review, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(!is_error, "{review}");
    let id = review["job"]["id"].as_str().unwrap().to_string();

    let (templates, _) = server.request("resources/templates/list", json!({})).await;
    let uris: Vec<_> = templates["resourceTemplates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["uriTemplate"].as_str().unwrap().to_string())
        .collect();
    for name in ["result", "log", "diff", "commands"] {
        assert!(
            uris.contains(&format!("secondo://jobs/{{id}}/{name}")),
            "{uris:?}"
        );
    }

    let read = |name: &str| json!({"uri": format!("secondo://jobs/{id}/{name}")});
    let (result, _) = server.request("resources/read", read("result")).await;
    let envelope: Value =
        serde_json::from_str(result["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(envelope["job"]["id"], id.as_str());
    assert_eq!(envelope["job"]["state"], "completed");
    let (diff, _) = server.request("resources/read", read("diff")).await;
    assert!(
        diff["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("notes.txt"),
        "{diff}"
    );
    let (log, _) = server.request("resources/read", read("log")).await;
    assert!(!log["contents"][0]["text"].as_str().unwrap().is_empty());

    for uri in [
        "secondo://jobs/j-nope/result",
        "secondo://jobs/..%2F..%2Fstate.db/log",
    ] {
        let response = server
            .raw_request("resources/read", json!({"uri": uri}))
            .await;
        assert!(response.get("error").is_some(), "{uri}: {response}");
    }

    let (prompts, _) = server.request("prompts/list", json!({})).await;
    let names: Vec<_> = prompts["prompts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names.len(), 4, "{names:?}");
    for name in [
        "secondo_ask",
        "secondo_review",
        "secondo_challenge",
        "secondo_delegate",
    ] {
        assert!(names.contains(&name.to_string()), "{names:?}");
    }
    let (prompt, _) = server
        .request(
            "prompts/get",
            json!({"name": "secondo_review", "arguments": {"target": "staged", "focus": "errors"}}),
        )
        .await;
    let text = prompt["messages"][0]["content"]["text"].as_str().unwrap();
    assert!(
        text.contains("secondo_review")
            && text.contains("target: staged")
            && text.contains("focus: errors"),
        "{text}"
    );
    let (prompt, _) = server
        .request(
            "prompts/get",
            json!({"name": "secondo_delegate", "arguments": {"task": "add a test", "from_job": "j-1", "continue_from": "j-2"}}),
        )
        .await;
    let text = prompt["messages"][0]["content"]["text"].as_str().unwrap();
    assert!(
        text.contains("secondo_delegate")
            && text.contains("task: add a test")
            && text.contains("from_job: j-1")
            && text.contains("continue_from: j-2"),
        "{text}"
    );
    server.close().await;
}

#[tokio::test]
async fn stop_gate_sees_edits_in_new_directories_and_from_subdirectories() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 0\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\n",
    )
    .unwrap();
    let stop = |cwd: &Path| {
        json!({"session_id": "s-1", "cwd": cwd, "hook_event_name": "Stop",
            "stop_hook_active": false})
    };
    let gates = |cwd: &Path| {
        hook(dir.path(), "claude", &stop(cwd), &[])
            .0
            .contains("block")
    };

    assert!(gates(&work), "first stop with changes");
    assert!(!gates(&work), "same changes again");
    std::fs::create_dir_all(work.join("ud")).unwrap();
    std::fs::write(work.join("ud/f.txt"), "one\n").unwrap();
    assert!(gates(&work), "new untracked directory");
    std::fs::write(work.join("ud/f.txt"), "two\n").unwrap();
    assert!(gates(&work), "edit inside the untracked directory");
    std::fs::write(work.join("notes.txt"), "edited once more\n").unwrap();
    assert!(gates(&work), "edit to a tracked file next to it");

    // A rename from a short path must not hide the next changed file.
    std::fs::write(work.join("ab"), "1\n").unwrap();
    git(&work, &["add", "ab"]);
    git(&work, &["commit", "-q", "-m", "ab"]);
    git(&work, &["mv", "ab", "renamed.txt"]);
    assert!(gates(&work), "rename");
    // Untracked files follow the rename in status: ud/f.txt comes right
    // after the old path `ab`.
    std::fs::write(work.join("ud/f.txt"), "after the rename\n").unwrap();
    assert!(gates(&work), "edit to the file listed after a short rename");

    let sub = work.join("ud");
    assert!(!gates(&sub), "same changes, seen from a subdirectory");
    std::fs::write(work.join("notes.txt"), "and again\n").unwrap();
    assert!(gates(&sub), "edit at the root, seen from a subdirectory");
    server.close().await;
}

#[tokio::test]
async fn stop_gate_uses_git_binary_settings_for_untracked_files() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    std::fs::write(
        work.join(".gitattributes"),
        "forced*.bin diff\nhidden*.txt -diff\ndriver*.txt diff=fixture\n",
    )
    .unwrap();
    git(&work, &["config", "diff.fixture.binary", "true"]);
    git(&work, &["add", ".gitattributes"]);
    git(&work, &["commit", "-qm", "set diff attributes"]);
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 2\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\ninbox = false\n",
    )
    .unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let event = |name: &str, session: &str| {
        json!({"session_id": session, "cwd": work, "hook_event_name": name,
            "source": "startup", "stop_hook_active": false})
    };
    let binary = &b"\0\none\ntwo\n"[..];
    let text = &b"one\ntwo\nthree\n"[..];
    let mut large_binary = vec![0; 1024 * 1024];
    large_binary.extend_from_slice(b"\nsecond line\n");
    let mut large_text = vec![b'a'; 1024 * 1024];
    large_text[8_000] = 0; // Outside Git's binary sample.
    large_text.extend_from_slice(b"\nsecond line\n");
    for (name, contents, untracked_lines, staged_lines) in [
        ("default.bin", binary, 0, 0),
        ("default-large.bin", large_binary.as_slice(), 0, 0),
        ("forced.bin", binary, 3, 3),
        ("forced-large.bin", &large_binary, 1000, 2),
        ("late-nul.txt", &large_text, 1000, 2),
        ("hidden.txt", text, 0, 0),
        ("hidden-large.txt", &large_text, 0, 0),
        ("driver.txt", text, 0, 0),
        ("driver-large.txt", &large_text, 0, 0),
    ] {
        let untracked = format!("{name}-untracked");
        let staged = format!("{name}-staged");
        for session in [&untracked, &staged] {
            assert!(hook(dir.path(), "claude", &event("SessionStart", session), &[]).1);
        }
        let assert_stop = |session: &str, lines: u64| {
            let (out, ok) = hook(dir.path(), "claude", &event("Stop", session), &[]);
            assert!(ok, "{session}: {out}");
            if lines > 0 {
                assert!(
                    out.contains("block") && out.contains(&format!("of {lines} changed lines")),
                    "{session}: {out:?}"
                );
            } else {
                assert!(out.is_empty(), "{session}: {out:?}");
            }
        };
        std::fs::write(work.join(name), contents).unwrap();
        assert_stop(&untracked, untracked_lines);
        git(&work, &["add", "--", name]);
        assert_stop(&staged, staged_lines);
        git(&work, &["restore", "--staged", "--", name]);
        std::fs::remove_file(work.join(name)).unwrap();
    }
    server.close().await;
}

#[tokio::test]
async fn stop_gate_skips_fingerprinting_below_the_line_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 2\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\ninbox = false\n",
    )
    .unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let event = |name: &str| {
        json!({"session_id": "s-threshold", "cwd": work, "hook_event_name": name,
            "source": "startup", "stop_hook_active": false})
    };
    assert!(hook(dir.path(), "claude", &event("SessionStart"), &[]).1);
    let stop = |phase: &str| {
        let trace = resolved(dir.path()).join(format!("git-{phase}.log"));
        let (out, ok) = hook(
            dir.path(),
            "claude",
            &event("Stop"),
            &[("GIT_TRACE", trace.to_str().unwrap())],
        );
        assert!(ok, "{out}");
        (out, std::fs::read_to_string(trace).unwrap())
    };

    let (clean, trace) = stop("clean");
    assert!(clean.is_empty(), "{clean}");
    assert!(!trace.contains("diff --numstat"), "{trace}");

    std::fs::File::create(work.join("large.bin"))
        .unwrap()
        .set_len(2 * 1024 * 1024)
        .unwrap();
    let (below, trace) = stop("below");
    assert!(below.is_empty(), "{below}");
    assert!(trace.contains("diff --numstat"), "{trace}");
    // The fingerprint checks the index's case-sensitivity setting first.
    assert!(!trace.contains("core.ignoreCase"), "{trace}");

    std::fs::write(work.join("new.txt"), "first\nsecond\n").unwrap();
    let (eligible, trace) = stop("eligible");
    assert!(
        eligible.contains("block") && eligible.contains("2 changed lines"),
        "{eligible}"
    );
    assert!(trace.contains("core.ignoreCase"), "{trace}");
    assert!(stop("unchanged").0.is_empty());
    server.close().await;
}

#[tokio::test]
async fn stop_gate_ignores_binary_content_edits_only_with_a_positive_threshold() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let binary = work.join("sample image.bin");
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;

    for (session, threshold, staged) in [
        ("untracked", 2, false),
        ("staged", 2, true),
        ("zero-threshold", 0, false),
    ] {
        std::fs::write(
            dir.path().join("config.toml"),
            format!("[review]\nauto_min_lines = {threshold}\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\ninbox = false\n"),
        )
        .unwrap();
        let event = |name: &str| {
            json!({"session_id": session, "cwd": work, "hook_event_name": name,
                "source": "startup", "stop_hook_active": false})
        };
        let change_binary = |contents: &[u8]| {
            std::fs::write(&binary, contents).unwrap();
            if staged {
                git(&work, &["add", "--", "sample image.bin"]);
            }
        };
        let stop = || {
            let (out, ok) = hook(dir.path(), "claude", &event("Stop"), &[]);
            assert!(ok, "{session}: {out}");
            out
        };
        let note = work.join("notes.txt");
        std::fs::write(&note, "edited before the session\n").unwrap();
        change_binary(b"\0binary 1");
        assert!(hook(dir.path(), "claude", &event("SessionStart"), &[]).1);
        assert!(stop().is_empty(), "{session}: unchanged baseline");
        std::fs::write(&note, "edited during the session\n").unwrap();
        assert!(
            stop().contains("2 changed lines"),
            "{session}: first text edit"
        );

        change_binary(b"\0binary 2");
        let repeated = stop();
        assert_eq!(
            repeated.contains("block"),
            threshold == 0,
            "{session}: {repeated:?}"
        );
        #[cfg(unix)]
        if threshold > 0 {
            use std::os::unix::fs::PermissionsExt as _;
            git(&work, &["config", "core.filemode", "true"]);
            std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
            if staged {
                git(&work, &["add", "--", "sample image.bin"]);
            }
            assert!(
                stop().contains("2 changed lines"),
                "{session}: binary mode changed"
            );
        }
        change_binary(b"now a text file\n");
        assert!(
            stop().contains("3 changed lines"),
            "{session}: binary became text"
        );
        std::fs::write(&note, "another text edit\n").unwrap();
        assert!(
            stop().contains("3 changed lines"),
            "{session}: second text edit"
        );
        if staged {
            git(&work, &["restore", "--staged", "--", "sample image.bin"]);
        }
        std::fs::remove_file(&binary).unwrap();
    }
    server.close().await;
}

/// A tracked binary is skipped by what the file in the tree is now: a
/// renamed binary stays skipped when edited and restaged, and a binary in
/// HEAD rewritten as text is fingerprinted like any text file (#503).
#[tokio::test]
async fn stop_gate_classifies_renamed_and_converted_binaries_by_the_file_in_the_tree() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    // Large enough that an edit of a few bytes is still a rename.
    let binary = |marker: u8| {
        let mut bytes: Vec<u8> = (0..4096u32).map(|n| (n % 251) as u8).collect();
        bytes[100] = marker;
        bytes
    };
    std::fs::write(work.join("old.bin"), binary(1)).unwrap();
    std::fs::write(work.join("head.bin"), binary(1)).unwrap();
    git(&work, &["add", "old.bin", "head.bin"]);
    git(&work, &["commit", "-q", "-m", "binaries"]);
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 2\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\ninbox = false\n",
    )
    .unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let event = |name: &str, session: &str| {
        json!({"session_id": session, "cwd": work, "hook_event_name": name,
            "source": "startup", "stop_hook_active": false})
    };
    let stop = |session: &str| {
        let (out, ok) = hook(dir.path(), "claude", &event("Stop", session), &[]);
        assert!(ok, "{session}: {out}");
        out
    };

    // A staged rename, then edits to the renamed binary, restaged.
    git(&work, &["mv", "old.bin", "new.bin"]);
    assert!(hook(dir.path(), "claude", &event("SessionStart", "renamed"), &[]).1);
    std::fs::write(work.join("notes.txt"), "edited in the rename session\n").unwrap();
    assert!(stop("renamed").contains("2 changed lines"), "text edit");
    for marker in [2, 3] {
        std::fs::write(work.join("new.bin"), binary(marker)).unwrap();
        git(&work, &["add", "new.bin"]);
        let status = git(&work, &["status", "--porcelain"]);
        assert!(status.contains("old.bin -> new.bin"), "{status}");
        let out = stop("renamed");
        assert!(out.is_empty(), "renamed binary edit {marker}: {out:?}");
    }

    // A binary in HEAD rewritten as text: git still shows no line counts
    // for it, but each edit to the text is a new tree.
    std::fs::write(work.join("head.bin"), binary(2)).unwrap();
    assert!(
        hook(
            dir.path(),
            "claude",
            &event("SessionStart", "converted"),
            &[]
        )
        .1
    );
    std::fs::write(work.join("notes.txt"), "edited in the convert session\n").unwrap();
    assert!(stop("converted").contains("2 changed lines"), "text edit");
    std::fs::write(work.join("head.bin"), binary(3)).unwrap();
    assert!(stop("converted").is_empty(), "binary edit");
    for text in ["now a text file\n", "the text was edited\n"] {
        std::fs::write(work.join("head.bin"), text).unwrap();
        let out = stop("converted");
        assert!(out.contains("block"), "{text:?}: {out:?}");
    }
    assert!(stop("converted").is_empty(), "unchanged");
    server.close().await;
}

/// A tracked symlink replaced by a regular binary is a type change to git,
/// and a skipped binary like any other: edits to it ask for nothing (#503).
#[cfg(unix)]
#[tokio::test]
async fn stop_gate_skips_a_binary_that_replaced_a_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    std::os::unix::fs::symlink("notes.txt", work.join("link.bin")).unwrap();
    git(&work, &["add", "link.bin"]);
    git(&work, &["commit", "-q", "-m", "a link"]);
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 2\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\ninbox = false\n",
    )
    .unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    for (session, staged) in [("type-unstaged", false), ("type-staged", true)] {
        let event = |name: &str| {
            json!({"session_id": session, "cwd": work, "hook_event_name": name,
                "source": "startup", "stop_hook_active": false})
        };
        let stop = || {
            let (out, ok) = hook(dir.path(), "claude", &event("Stop"), &[]);
            assert!(ok, "{session}: {out}");
            out
        };
        let change_binary = |contents: &[u8]| {
            let _ = std::fs::remove_file(work.join("link.bin"));
            std::fs::write(work.join("link.bin"), contents).unwrap();
            if staged {
                git(&work, &["add", "link.bin"]);
            }
        };
        change_binary(b"\0binary 1");
        let status = git(&work, &["status", "--porcelain"]);
        assert!(status.contains("T"), "{status}");
        assert!(hook(dir.path(), "claude", &event("SessionStart"), &[]).1);
        std::fs::write(work.join("notes.txt"), format!("edited in {session}\n")).unwrap();
        assert!(stop().contains("2 changed lines"), "{session}: text edit");
        for contents in [&b"\0binary 2"[..], b"\0binary 3"] {
            change_binary(contents);
            let out = stop();
            assert!(out.is_empty(), "{session}: binary edit: {out:?}");
        }
        std::fs::write(
            work.join("notes.txt"),
            format!("edited again in {session}\n"),
        )
        .unwrap();
        assert!(
            stop().contains("2 changed lines"),
            "{session}: later text edit"
        );
        git(
            &work,
            &["checkout", "-q", "HEAD", "--", "link.bin", "notes.txt"],
        );
    }
    server.close().await;
}

/// Changing the line threshold between zero and a positive number changes
/// how a tree with a skipped binary is fingerprinted. An unchanged tree
/// asks for no review either way (#503).
#[tokio::test]
async fn stop_gate_asks_nothing_for_an_unchanged_tree_when_the_threshold_changes() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(work.join("image.bin"), b"\0binary").unwrap();
    let configure = |threshold: u64| {
        std::fs::write(
            dir.path().join("config.toml"),
            format!("[review]\nauto_min_lines = {threshold}\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\ninbox = false\n"),
        )
        .unwrap();
    };
    configure(2);
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    for (session, first, second) in [("from-positive", 2, 0), ("from-zero", 0, 2)] {
        let event = |name: &str| {
            json!({"session_id": session, "cwd": work, "hook_event_name": name,
                "source": "startup", "stop_hook_active": false})
        };
        let stop = || {
            let (out, ok) = hook(dir.path(), "claude", &event("Stop"), &[]);
            assert!(ok, "{session}: {out}");
            out
        };
        configure(first);
        assert!(hook(dir.path(), "claude", &event("SessionStart"), &[]).1);
        // The baseline taken under one threshold, read under the other.
        configure(second);
        assert!(stop().is_empty(), "{session}: baseline, other threshold");
        configure(first);
        std::fs::write(work.join("notes.txt"), format!("edited in {session}\n")).unwrap();
        assert!(stop().contains("2 changed lines"), "{session}: text edit");
        configure(second);
        assert!(stop().is_empty(), "{session}: gated tree, other threshold");
        configure(first);
        assert!(stop().is_empty(), "{session}: gated tree, first threshold");
        // A real edit still asks, whichever threshold is set.
        configure(second);
        std::fs::write(
            work.join("notes.txt"),
            format!("edited again in {session}\n"),
        )
        .unwrap();
        assert!(stop().contains("2 changed lines"), "{session}: later edit");
        // After the change, the new threshold's own rule holds, each time:
        // zero asks for every edit to the binary's contents, a positive
        // one for none.
        for (threshold, edits) in [(0, [1, 2]), (2, [3, 4]), (0, [5, 6])] {
            configure(threshold);
            assert!(
                stop().is_empty(),
                "{session}: threshold {threshold}, no edit"
            );
            for edit in edits {
                std::fs::write(work.join("image.bin"), format!("\0binary {session} {edit}"))
                    .unwrap();
                let out = stop();
                assert_eq!(
                    out.contains("block"),
                    threshold == 0,
                    "{session}: threshold {threshold}, binary edit {edit}: {out:?}"
                );
            }
        }
    }
    server.close().await;
}

/// A session start writes its output before it takes the stop gate's
/// baseline, so a git command slower than the hook's time limit does not
/// cost the plugin notice (#503).
#[cfg(unix)]
#[tokio::test]
async fn session_start_output_survives_a_slow_stop_baseline() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(work.join("image.bin"), b"\0binary").unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 2\n[hooks]\nsession = false\ninbox = false\nstop_review = true\nstop_review_interval_seconds = 0\n",
    )
    .unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let root = dir.path().join("plugin");
    std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
    std::fs::write(
        root.join(".claude-plugin/plugin.json"),
        r#"{"name":"secondo","version":"0.0.1"}"#,
    )
    .unwrap();
    // A git whose line count outlasts the hook's two seconds.
    let real = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let real = String::from_utf8(real.stdout).unwrap();
    let bin = dir.path().join("slow-git");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(
        bin.join("git"),
        format!(
            "#!/bin/sh\ncase \"$*\" in *--numstat*) sleep 4;; esac\nexec '{}' \"$@\"\n",
            real.trim()
        ),
    )
    .unwrap();
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let start = json!({"session_id": "s-slow", "cwd": work, "hook_event_name": "SessionStart",
        "source": "startup"});
    let (out, ok) = hook(
        dir.path(),
        "claude",
        &start,
        &[
            ("CLAUDE_PLUGIN_ROOT", root.to_str().unwrap()),
            ("PATH", &path),
        ],
    );
    assert!(ok, "{out}");
    assert!(out.contains("plugin version 0.0.1 differs"), "{out:?}");
    // The baseline was saved all the same, without the part the slow
    // command was to give.
    let baseline: String = rusqlite::Connection::open(dir.path().join("state/state.db"))
        .unwrap()
        .query_row(
            "SELECT tree FROM stop_gates WHERE session_id = 's-slow'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !baseline.is_empty() && !baseline.contains('+'),
        "{baseline:?}"
    );
    // So the changes made before the session, enough lines for a review,
    // ask for none.
    let stop = || {
        let event = json!({"session_id": "s-slow", "cwd": work, "hook_event_name": "Stop",
            "stop_hook_active": false});
        let (out, ok) = hook(dir.path(), "claude", &event, &[]);
        assert!(ok, "{out}");
        out
    };
    assert!(stop().is_empty(), "changes from before the session");
    // That Stop completed the record: an edit to the binary alone asks
    // for nothing, and a text edit does.
    std::fs::write(work.join("image.bin"), b"\0binary 2").unwrap();
    assert!(stop().is_empty(), "binary edit");
    std::fs::write(work.join("notes.txt"), "edited in the session\n").unwrap();
    assert!(stop().contains("2 changed lines"), "text edit");
    server.close().await;
}

/// The stop gate's baseline is saved before the changes are read for the
/// part that tells binaries apart. A git that hangs there and ignores the
/// signal that stops it takes longer to stop than the hook has, and the
/// baseline is in the database all the same: the changes made before the
/// session ask for no review (#503).
#[cfg(unix)]
#[tokio::test]
async fn the_stop_baseline_is_saved_before_a_diff_that_hangs() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(work.join("image.bin"), b"\0binary").unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 2\n[hooks]\nsession = false\ninbox = false\nstop_review = true\nstop_review_interval_seconds = 0\n",
    )
    .unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    // A git whose line count hangs, and is not ended by SIGTERM.
    let real = std::process::Command::new("sh")
        .args(["-c", "command -v git"])
        .output()
        .unwrap();
    let real = String::from_utf8(real.stdout).unwrap();
    let bin = dir.path().join("hung-git");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(
        bin.join("git"),
        format!(
            "#!/bin/sh\ncase \"$*\" in *--numstat*) trap '' TERM; sleep 6;; esac\nexec '{}' \"$@\"\n",
            real.trim()
        ),
    )
    .unwrap();
    std::fs::set_permissions(bin.join("git"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let start = json!({"session_id": "s-hung", "cwd": work, "hook_event_name": "SessionStart",
        "source": "startup"});
    let (out, ok) = hook(dir.path(), "claude", &start, &[("PATH", &path)]);
    assert!(ok, "{out}");
    let baseline: Option<String> = rusqlite::Connection::open(dir.path().join("state/state.db"))
        .unwrap()
        .query_row(
            "SELECT tree FROM stop_gates WHERE session_id = 's-hung'",
            [],
            |row| row.get(0),
        )
        .ok();
    assert!(
        baseline.as_deref().is_some_and(|tree| !tree.is_empty()),
        "no baseline was saved: {baseline:?}"
    );
    let event = json!({"session_id": "s-hung", "cwd": work, "hook_event_name": "Stop",
        "stop_hook_active": false});
    let (out, ok) = hook(dir.path(), "claude", &event, &[]);
    assert!(ok, "{out}");
    assert!(out.is_empty(), "changes from before the session: {out}");
    server.close().await;
}

#[tokio::test]
async fn stop_gate_counts_root_untracked_files_from_subdirectories() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    let nested = work.join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 3\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\ninbox = false\n",
    )
    .unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let event = |name: &str, session: &str, cwd: &Path| {
        json!({"session_id": session, "cwd": cwd, "hook_event_name": name,
            "source": "startup", "stop_hook_active": false})
    };
    let stop = |session: &str, cwd: &Path| {
        let (out, ok) = hook(dir.path(), "claude", &event("Stop", session, cwd), &[]);
        assert!(ok, "{out}");
        out
    };
    let sessions = [
        ("nested-session", nested.as_path()),
        ("root-session", work.as_path()),
    ];
    for (session, cwd) in sessions {
        assert!(
            hook(
                dir.path(),
                "claude",
                &event("SessionStart", session, cwd),
                &[]
            )
            .1
        );
    }

    std::fs::write(work.join("new.txt"), "one\ntwo\n").unwrap();
    for (session, cwd) in sessions {
        assert!(stop(session, cwd).is_empty());
    }
    std::fs::write(nested.join("new.txt"), "three\n").unwrap();
    for (session, cwd) in sessions {
        let out = stop(session, cwd);
        assert!(
            out.contains("block") && out.contains("3 changed lines"),
            "{session}: {out:?}"
        );
    }
    server.close().await;
}

#[tokio::test]
async fn stop_gate_counts_the_unterminated_final_line_of_an_untracked_file() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 2\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\ninbox = false\n",
    )
    .unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let event = |name: &str| {
        json!({"session_id": "s-1", "cwd": work, "hook_event_name": name,
            "source": "startup", "stop_hook_active": false})
    };
    let stop = || {
        let (out, ok) = hook(dir.path(), "claude", &event("Stop"), &[]);
        assert!(ok, "{out}");
        out
    };
    assert!(hook(dir.path(), "claude", &event("SessionStart"), &[]).1);

    let untracked = work.join("untracked.txt");
    std::fs::write(work.join("empty.txt"), "").unwrap();
    std::fs::write(&untracked, "one").unwrap();
    assert!(stop().is_empty());
    for contents in ["one\ntwo", "one\ntwo\n"] {
        std::fs::write(&untracked, contents).unwrap();
        let out = stop();
        assert!(
            out.contains("block") && out.contains("2 changed lines"),
            "{contents:?}: {out:?}"
        );
    }
    server.close().await;
}

#[tokio::test]
async fn stop_gate_sees_unstaged_case_only_renames() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    std::fs::write(work.join("SAMPLE.txt"), "original\n").unwrap();
    if !work.join("sample.txt").is_file() {
        return;
    }
    git(&work, &["config", "core.ignoreCase", "true"]);
    std::fs::write(work.join(".gitignore"), "*.txt\nignored/\n").unwrap();
    git(&work, &["add", ".gitignore"]);
    git(&work, &["add", "-f", "SAMPLE.txt"]);
    git(&work, &["commit", "-qm", "add tracked sample"]);
    let before = git(&work, &["ls-files", "--stage", "-z"]);
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 0\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\ninbox = false\n",
    )
    .unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let event = |name: &str, session: &str| {
        json!({"session_id": session, "cwd": work, "hook_event_name": name,
            "source": "startup", "stop_hook_active": false})
    };
    let stop = |session: &str| {
        let (out, ok) = hook(dir.path(), "claude", &event("Stop", session), &[]);
        assert!(ok, "{out}");
        out
    };
    assert!(
        hook(
            dir.path(),
            "claude",
            &event("SessionStart", "original"),
            &[]
        )
        .1
    );
    std::fs::create_dir(work.join("IGNORED")).unwrap();
    std::fs::write(work.join("IGNORED").join("output.log"), "ignored\n").unwrap();
    assert!(stop("original").is_empty());

    std::fs::rename(work.join("SAMPLE.txt"), work.join("temporary")).unwrap();
    std::fs::rename(work.join("temporary"), work.join("sample.txt")).unwrap();
    assert!(git(&work, &["--no-optional-locks", "status", "--porcelain"]).is_empty());
    let output = stop("original");
    assert!(
        output.contains("block") && output.contains("0 changed lines"),
        "{output:?}"
    );
    assert!(stop("original").is_empty());
    assert!(hook(dir.path(), "claude", &event("SessionStart", "later"), &[]).1);
    assert!(stop("later").is_empty());
    // Git can refresh the stat cache without changing any staged entries.
    assert_eq!(git(&work, &["ls-files", "--stage", "-z"]), before);
    server.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn stop_gate_preserves_a_trailing_space_in_the_repository_path() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    let spaced = dir.path().join("work ");
    std::fs::rename(work, &spaced).unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 2\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\ninbox = false\n",
    )
    .unwrap();
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let event = |name: &str| {
        json!({"session_id": "s-1", "cwd": spaced, "hook_event_name": name,
            "source": "startup", "stop_hook_active": false})
    };
    let stop_output = || {
        let (out, ok) = hook(dir.path(), "claude", &event("Stop"), &[]);
        assert!(ok, "{out}");
        out
    };
    assert!(hook(dir.path(), "claude", &event("SessionStart"), &[]).1);

    std::fs::write(spaced.join("notes.txt"), "edited\n").unwrap();
    let tracked = stop_output();
    assert!(
        tracked.contains("block") && tracked.contains("2 changed lines"),
        "{tracked:?}"
    );
    git(&spaced, &["restore", "--", "notes.txt"]);

    let untracked = spaced.join("untracked.txt");
    std::fs::write(&untracked, "one\n").unwrap();
    assert!(stop_output().is_empty());
    std::fs::write(&untracked, "one\ntwo\n").unwrap();
    let output = stop_output();
    assert!(
        output.contains("block") && output.contains("2 changed lines"),
        "{output:?}"
    );
    assert!(stop_output().is_empty());
    server.close().await;
}

#[tokio::test]
async fn stop_gate_ignores_changes_made_before_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 0\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\n",
    )
    .unwrap();
    let event = |name: &str| {
        json!({"session_id": "s-1", "cwd": work, "hook_event_name": name,
            "source": "startup", "stop_hook_active": false})
    };
    let gates = || {
        hook(dir.path(), "claude", &event("Stop"), &[])
            .0
            .contains("block")
    };
    // work_repo leaves uncommitted changes: the user's, from before.
    hook(dir.path(), "claude", &event("SessionStart"), &[]);
    assert!(!gates(), "a turn that changed nothing");
    // A resume or compaction does not move the baseline.
    std::fs::write(work.join("notes.txt"), "the session's edit\n").unwrap();
    let mut resume = event("SessionStart");
    resume["source"] = json!("compact");
    hook(dir.path(), "claude", &resume, &[]);
    assert!(gates(), "the session changed the tree");
    assert!(!gates(), "same changes again");

    // A huge interval still lets the first change after the baseline gate.
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 0\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 18446744073709551615\n",
    )
    .unwrap();
    let start = json!({"session_id": "s-3", "cwd": work, "hook_event_name": "SessionStart",
        "source": "startup"});
    hook(dir.path(), "claude", &start, &[]);
    std::fs::write(work.join("notes.txt"), "huge interval\n").unwrap();
    let stop = json!({"session_id": "s-3", "cwd": work, "hook_event_name": "Stop",
        "stop_hook_active": false});
    assert!(
        hook(dir.path(), "claude", &stop, &[]).0.contains("block"),
        "huge interval"
    );
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 0\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\n",
    )
    .unwrap();

    // A session that starts clean gates its first change.
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "clean"]);
    let start = json!({"session_id": "s-2", "cwd": work, "hook_event_name": "SessionStart",
        "source": "startup"});
    hook(dir.path(), "claude", &start, &[]);
    std::fs::write(work.join("notes.txt"), "new\n").unwrap();
    let stop = json!({"session_id": "s-2", "cwd": work, "hook_event_name": "Stop",
        "stop_hook_active": false});
    assert!(hook(dir.path(), "claude", &stop, &[]).0.contains("block"));
    server.close().await;
}

#[tokio::test]
async fn stop_gate_asks_for_a_review_once_and_only_when_on() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    // The server creates the state database; the hook never does.
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let stop = |session: &str, active: bool| {
        json!({"session_id": session, "cwd": work, "hook_event_name": "Stop",
            "stop_hook_active": active})
    };

    let (out, ok) = hook(dir.path(), "claude", &stop("s-1", false), &[]);
    assert!(ok && out.is_empty(), "off by default: {out}");

    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 0\n[hooks]\nstop_review = true\n",
    )
    .unwrap();
    let (out, ok) = hook(dir.path(), "claude", &stop("s-1", false), &[]);
    assert!(ok);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["decision"], "block");
    assert!(
        v["reason"].as_str().unwrap().contains("secondo_review"),
        "{v}"
    );

    let (out, _) = hook(dir.path(), "claude", &stop("s-1", false), &[]);
    assert!(out.is_empty(), "once per interval: {out}");
    let (out, _) = hook(dir.path(), "claude", &stop("s-2", true), &[]);
    assert!(out.is_empty(), "never while stop_hook_active: {out}");
    let (out, _) = hook(dir.path(), "codex", &stop("s-3", false), &[]);
    assert!(out.is_empty(), "Claude Code only: {out}");

    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 0\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\n",
    )
    .unwrap();
    let (out, _) = hook(dir.path(), "claude", &stop("s-1", false), &[]);
    assert!(
        out.is_empty(),
        "the same changes are not gated twice: {out}"
    );
    std::fs::write(work.join("notes.txt"), "edited again\n").unwrap();
    let (out, _) = hook(dir.path(), "claude", &stop("s-1", false), &[]);
    assert!(
        out.contains("block"),
        "new edits gate again after the interval: {out}"
    );

    // A repository file with an error does not turn the user's gate off.
    std::fs::write(work.join(".secondo.toml"), "[hooks]\nstop_review = false\n").unwrap();
    std::fs::write(work.join("notes.txt"), "edited a third time\n").unwrap();
    let (out, _) = hook(dir.path(), "claude", &stop("s-1", false), &[]);
    assert!(
        out.contains("block"),
        "user gate holds over a bad repository file: {out}"
    );
    std::fs::remove_file(work.join(".secondo.toml")).unwrap();

    git(&work, &["commit", "-q", "-am", "second"]);
    let (out, _) = hook(dir.path(), "claude", &stop("s-4", false), &[]);
    assert!(out.is_empty(), "nothing to review: {out}");
    server.close().await;
}

#[tokio::test]
async fn trigger_auto_asks_for_reviews_past_the_size_threshold_and_tells_the_user() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\ntrigger = \"auto\"\nauto_min_lines = 5\nreport = \"discuss\"\n\
         [hooks]\nstop_review_interval_seconds = 0\n",
    )
    .unwrap();
    let event = |name: &str, extra: Value| {
        let mut e = json!({"session_id": "s-1", "cwd": work, "hook_event_name": name});
        e.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        e
    };
    // A fresh session records the tree it started with.
    hook(
        dir.path(),
        "claude",
        &event("SessionStart", json!({"source": "startup"})),
        &[],
    );

    std::fs::write(work.join("notes.txt"), "one line\n").unwrap();
    let (out, ok) = hook(dir.path(), "claude", &event("Stop", json!({})), &[]);
    assert!(ok && out.is_empty(), "under the threshold: {out}");

    std::fs::write(work.join("notes.txt"), "a\nb\nc\nd\ne\nf\ng\nh\n").unwrap();
    let (out, _) = hook(dir.path(), "claude", &event("Stop", json!({})), &[]);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    assert_eq!(v["decision"], "block", "{v}");
    let reason = v["reason"].as_str().unwrap();
    assert!(reason.contains("discuss"), "{v}");
    // Discuss asks before acting, and does not ask for fixes first (#401).
    assert!(
        reason.contains("ask which to act on") && !reason.contains("fix the findings"),
        "{v}"
    );
    assert!(
        v["systemMessage"]
            .as_str()
            .unwrap()
            .starts_with("secondo: asking for a review"),
        "{v}"
    );

    // A commit past the threshold asks for a review of that commit, once.
    git(&work, &["commit", "-q", "-am", "eight lines"]);
    let short = String::from_utf8(
        std::process::Command::new("git")
            .args(["rev-parse", "--short", "HEAD"])
            .current_dir(&work)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    let commit_with = |stdout: &str| {
        event(
            "PostToolUse",
            json!({"tool_name": "Bash",
                "tool_input": {"command": "git add -A && git commit -m x"},
                "tool_response": {"stdout": stdout, "stderr": ""}}),
        )
    };
    let (out, _) = hook(dir.path(), "claude", &commit_with("nothing to commit"), &[]);
    assert!(out.is_empty(), "no commit made: {out}");
    let commit = commit_with(&format!("[main {}] x\n 1 file changed", short.trim()));
    let (out, _) = hook(dir.path(), "claude", &commit, &[]);
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    let context = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(context.contains("target commit"), "{v}");
    assert!(
        v["systemMessage"].as_str().unwrap().contains("commit"),
        "{v}"
    );
    let (out, _) = hook(dir.path(), "claude", &commit, &[]);
    assert!(out.is_empty(), "the same commit asks once: {out}");
    let (out, _) = hook(dir.path(), "codex", &commit, &[]);
    assert!(out.is_empty(), "Claude Code only: {out}");

    // A quiet commit prints no ID: HEAD recorded before the call, and its
    // reflog entry after, show the call made it (#400). The output can say
    // anything, even `git status`'s "nothing to commit".
    let call = |id: &str, name: &str, stdout: &str| {
        event(
            name,
            json!({"tool_name": "Bash", "tool_use_id": id,
                "tool_input": {"command": "git add -A && git commit -q -m quiet && git status"},
                "tool_response": {"stdout": stdout, "stderr": ""}}),
        )
    };
    let quiet_out = "nothing to commit, working tree clean\n";
    let (out, _) = hook(dir.path(), "claude", &call("t-1", "PreToolUse", ""), &[]);
    assert!(out.is_empty(), "PreToolUse prints nothing: {out}");
    std::fs::write(work.join("notes.txt"), "1\n2\n3\n4\n5\n6\n7\n8\n9\n").unwrap();
    git(&work, &["commit", "-q", "-am", "quiet"]);
    let (out, _) = hook(
        dir.path(),
        "claude",
        &call("t-1", "PostToolUse", quiet_out),
        &[],
    );
    let v: Value = serde_json::from_str(out.trim()).expect(&out);
    assert!(
        v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("target commit"),
        "{v}"
    );
    // A commit made before the call, which then commits nothing (`git diff
    // --cached --quiet || git commit -q`), is not this call's.
    std::fs::write(work.join("notes.txt"), "x\n".repeat(20)).unwrap();
    git(&work, &["commit", "-q", "-am", "earlier"]);
    let (out, _) = hook(dir.path(), "claude", &call("t-2", "PreToolUse", ""), &[]);
    assert!(out.is_empty(), "{out}");
    let (out, _) = hook(dir.path(), "claude", &call("t-2", "PostToolUse", ""), &[]);
    assert!(out.is_empty(), "HEAD did not move: {out}");
    // Without the record (an older plugin), a quiet commit is not counted.
    std::fs::write(work.join("notes.txt"), "y\n".repeat(20)).unwrap();
    git(&work, &["commit", "-q", "-am", "unrecorded"]);
    let (out, _) = hook(dir.path(), "claude", &call("t-3", "PostToolUse", ""), &[]);
    assert!(out.is_empty(), "no record: {out}");
    // A call that commits and then fails (`git commit -q && git push` with
    // the push refused) ends in PostToolUseFailure: still asks (#402).
    let (out, _) = hook(dir.path(), "claude", &call("t-4", "PreToolUse", ""), &[]);
    assert!(out.is_empty(), "{out}");
    std::fs::write(work.join("notes.txt"), "z\n".repeat(20)).unwrap();
    git(&work, &["commit", "-q", "-am", "then the push failed"]);
    let mut failed = call("t-4", "PostToolUseFailure", "");
    failed.as_object_mut().unwrap().remove("tool_response");
    failed["error"] = json!("Exit code 1\nerror: failed to push some refs");
    let (out, _) = hook(dir.path(), "claude", &failed, &[]);
    let v: Value = serde_json::from_str(out.trim()).expect(&out);
    assert_eq!(
        v["hookSpecificOutput"]["hookEventName"], "PostToolUseFailure",
        "{v}"
    );
    assert!(
        v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("target commit"),
        "{v}"
    );

    // A pull request is reviewed apart from the commit, against its base,
    // only when the output shows it was made.
    git(&work, &["update-ref", "refs/remotes/origin/main", "HEAD~1"]);
    let pr = |out: &str| {
        event(
            "PostToolUse",
            json!({"tool_name": "Bash", "tool_input": {"command": "gh pr create --base main -t x"},
                "tool_response": {"stdout": out}}),
        )
    };
    let (out, _) = hook(dir.path(), "claude", &pr("could not create"), &[]);
    assert!(out.is_empty(), "no pull request made: {out}");
    let (out, _) = hook(
        dir.path(),
        "claude",
        &pr("https://github.com/o/r/pull/7\n"),
        &[],
    );
    let v: Value = serde_json::from_str(out.trim()).unwrap();
    let context = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(context.contains("base origin/main"), "{v}");
    // Opened, then a later command in the call failed: the URL is in the
    // error text (#402).
    std::fs::write(work.join("notes.txt"), "w\n".repeat(20)).unwrap();
    git(&work, &["commit", "-q", "-am", "more"]);
    let failed = event(
        "PostToolUseFailure",
        json!({"tool_name": "Bash",
            "tool_input": {"command": "gh pr create --base main -t x && false"},
            "error": "https://github.com/o/r/pull/8\nExit code 1"}),
    );
    let (out, _) = hook(dir.path(), "claude", &failed, &[]);
    let v: Value = serde_json::from_str(out.trim()).expect(&out);
    assert!(
        v["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap()
            .contains("base origin/main"),
        "{v}"
    );

    // Manual: no automatic review.
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 0\n",
    )
    .unwrap();
    std::fs::write(work.join("notes.txt"), "manual\n").unwrap();
    let (out, _) = hook(dir.path(), "claude", &event("Stop", json!({})), &[]);
    assert!(out.is_empty(), "manual by default: {out}");
    server.close().await;
}

#[tokio::test]
async fn a_quiet_first_commit_asks_for_a_review() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("fresh");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\ntrigger = \"auto\"\nauto_min_lines = 1\n",
    )
    .unwrap();
    let call = |name: &str| {
        json!({"session_id": "s-1", "cwd": work, "hook_event_name": name,
            "tool_name": "Bash", "tool_use_id": "t-1",
            "tool_input": {"command": "git add -A && git commit -q -m first"},
            "tool_response": {"stdout": "", "stderr": ""}})
    };
    let (out, _) = hook(dir.path(), "claude", &call("PreToolUse"), &[]);
    assert!(out.is_empty(), "{out}");
    std::fs::write(work.join("a.txt"), "1\n2\n").unwrap();
    git(&work, &["add", "a.txt"]);
    git(&work, &["commit", "-q", "-m", "first"]);
    let (out, _) = hook(dir.path(), "claude", &call("PostToolUse"), &[]);
    assert!(
        out.contains("target commit"),
        "the unborn branch's first commit: {out}"
    );
    server.close().await;
}

#[tokio::test]
async fn a_finished_review_from_a_tool_call_is_shown_to_the_user() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let (envelope, is_error, _) = server
        .call("secondo_review", json!({"workspace": work}))
        .await;
    assert!(!is_error, "{envelope}");
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let event = json!({"session_id": "s-1", "cwd": work, "hook_event_name": "PostToolUse",
        "tool_name": "mcp__plugin_secondo_secondo__secondo_review",
        "tool_response": [{"type": "text", "text": envelope.to_string()}]});
    let (out, ok) = hook(dir.path(), "claude", &event, &[]);
    assert!(ok);
    let v: Value = serde_json::from_str(out.trim()).expect(&out);
    let line = v["systemMessage"].as_str().unwrap();
    assert!(
        line.starts_with(&format!("secondo: {id} review on ")) && line.contains("completed"),
        "{v}"
    );
    // Collected later with secondo_job_result: shown the same way.
    let mut later = event.clone();
    later["tool_name"] = json!("mcp__secondo__secondo_job_result");
    let (out, _) = hook(dir.path(), "claude", &later, &[]);
    assert!(out.contains(&format!("{id} review on")), "{out}");
    // Claude Code sends the result as a JSON string (#399).
    let mut string_form = event.clone();
    string_form["tool_response"] = json!(envelope.to_string());
    let (out, _) = hook(dir.path(), "claude", &string_form, &[]);
    assert!(out.contains(&format!("{id} review on")), "{out}");

    // A job secondo never ran, from another server's tool with the same
    // name, shows nothing (#404); nor does a recorded job under another kind.
    let mut forged = envelope.clone();
    forged["job"]["id"] = json!("j-forged");
    let mut spoof = event.clone();
    spoof["tool_response"] = json!(forged.to_string());
    let (out, _) = hook(dir.path(), "claude", &spoof, &[]);
    assert!(out.is_empty(), "unrecorded job: {out}");
    let mut relabelled = envelope.clone();
    relabelled["job"]["kind"] = json!("challenge");
    let mut spoof = event.clone();
    spoof["tool_response"] = json!(relabelled.to_string());
    let (out, _) = hook(dir.path(), "claude", &spoof, &[]);
    assert!(out.is_empty(), "kind does not match the record: {out}");
    // A response that says running is not a completion, even if the job
    // has finished since: the inbox announces that one.
    let mut running = envelope.clone();
    running["job"]["state"] = json!("running");
    let mut early = event.clone();
    early["tool_response"] = json!(running.to_string());
    let (out, _) = hook(dir.path(), "claude", &early, &[]);
    assert!(!out.contains("completed"), "running response: {out}");
    server.close().await;
}

#[tokio::test]
async fn jobs_record_the_host_session_codex_sends() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    // The shape Codex 0.179 sends on tools/call.
    let reply = server
        .raw_request(
            "tools/call",
            json!({"name": "secondo_ask", "arguments": {"question": "q", "backend": "codex"},
                "_meta": {"callId": "exec-1", "sessionId": "01a28fa4-session",
                    "threadId": "01a28fa4-session",
                    "x-codex-turn-metadata": {"session_id": "01a28fa4-session"}}}),
        )
        .await;
    let envelope = &reply["result"]["structuredContent"];
    assert_eq!(
        envelope["job"]["host_session"], "01a28fa4-session",
        "{reply}"
    );
    let id = envelope["job"]["id"].as_str().unwrap();
    let (status, _, _) = server
        .call("secondo_job_status", json!({"job_id": id}))
        .await;
    assert_eq!(status["jobs"][0]["job"]["host_session"], "01a28fa4-session");

    // Claude Code sends no session; the field is left out.
    let (envelope, _, _) = server
        .call("secondo_ask", json!({"question": "q", "backend": "codex"}))
        .await;
    assert!(envelope["job"].get("host_session").is_none(), "{envelope}");
    server.close().await;
}

#[tokio::test]
async fn secondo_config_changes_apply_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), "#hang\n", &codex_script(), &[]).await;
    let (first, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "wait_seconds": 0}),
        )
        .await;
    assert_eq!(first["job"]["state"], "running");

    // The agent lowers max_jobs through the tool; the running server obeys.
    let (out, is_error, _) = server
        .call(
            "secondo_config",
            json!({"set": {"key": "max_jobs", "value": 1}}),
        )
        .await;
    assert!(!is_error, "{out}");
    assert_eq!(out["changed"]["after"], 1);
    assert_eq!(out["settings"][0]["key"], "max_jobs");
    assert_eq!(out["settings"][0]["source"], "user");
    let (second, is_error, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "codex", "wait_seconds": 0}),
        )
        .await;
    assert!(is_error);
    assert_eq!(second["error"]["code"], "concurrency_limit", "{second}");

    // A change that would break the file is refused and reported.
    let (out, is_error, _) = server
        .call(
            "secondo_config",
            json!({"set": {"key": "max_jobs", "value": 1, "file": "repository"}}),
        )
        .await;
    assert!(is_error);
    assert!(
        out["error"]["message"]
            .as_str()
            .unwrap()
            .contains("user config file"),
        "{out}"
    );
    server.close().await;
}

#[tokio::test]
async fn delegate_commits_to_a_branch_and_leaves_the_caller_alone() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!(
        "#version codex-cli 0.177.4\n#write notes.txt=The answer is 43.\n#write added.txt=new\n{CODEX_FIXTURE}"
    );
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call("secondo_delegate", json!({"task": "bump the answer"}))
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["kind"], "delegate");
    assert_eq!(envelope["job"]["resolved"]["sandbox"], "workspace_write");
    let id = envelope["job"]["id"].as_str().unwrap();
    let result = &envelope["result"];
    // The result is a commit on a ref of the job's own, and no branch.
    let branch = result_ref(result, id);
    assert_eq!(result["commit"], git(&work, &["rev-parse", &branch]).trim());
    assert_eq!(secondo_branches(&work), "");
    assert_eq!(result["collection"]["generation"], 1, "{result}");
    assert_eq!(result["includes_uncommitted"], true);
    // `take` holds only commands; the note is beside it (#309).
    let take = result["take"].as_array().unwrap();
    assert!(
        !take.is_empty() && take.iter().all(|t| t.as_str().unwrap().starts_with("git ")),
        "{result}"
    );
    assert!(
        result["take_note"]
            .as_str()
            .is_some_and(|n| n.contains("uncommitted changes")),
        "{result}"
    );
    assert_eq!(result["changed_files"], json!(["added.txt", "notes.txt"]));
    assert_eq!(result["diff"], format!("secondo://jobs/{id}/diff"));
    assert!(result["answer"].is_string(), "{result}");

    let args = server.file("secondo-fake-codex.args").unwrap();
    assert!(
        args.contains("workspace-write") && !args.contains("read-only"),
        "{args}"
    );
    let stdin = server.file("secondo-fake-codex.stdin").unwrap();
    assert!(stdin.contains("bump the answer"));

    // The diff is from the snapshot of the caller's changes, so it holds
    // only the delegate's work.
    let diff = git(&work, &["diff", result["base"].as_str().unwrap(), &branch]);
    assert!(
        diff.contains("+The answer is 43.") && diff.contains("-The answer is 42."),
        "{diff}"
    );
    let (resource, _) = server
        .request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{id}/diff")}),
        )
        .await;
    let text = resource["contents"][0]["text"].as_str().unwrap();
    assert!(text.contains("+The answer is 43."), "{text}");

    // The commands the backend ran, from its event log.
    let cat =
        json!([{"command": "/bin/zsh -lc 'cat notes.txt'", "exit_code": 0, "status": "completed"}]);
    assert_eq!(result["commands"], cat, "{result}");
    assert_eq!(result["commands_total"], 1);
    assert_eq!(
        result["commands_resource"],
        format!("secondo://jobs/{id}/commands")
    );
    let (resource, _) = server
        .request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{id}/commands")}),
        )
        .await;
    let text = resource["contents"][0]["text"].as_str().unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(text).unwrap(),
        cat
    );

    // The worktree is gone; the caller's tree, index and branch are not
    // changed, and the result branch stays.
    assert_eq!(worktrees_left(dir.path()), 0);
    assert_eq!(git(&work, &["worktree", "list"]).lines().count(), 1);
    assert_eq!(git(&work, &["status", "--porcelain"]).trim(), "M notes.txt");
    assert_eq!(git(&work, &["branch", "--show-current"]).trim(), "main");
    assert_eq!(
        std::fs::read_to_string(work.join("notes.txt")).unwrap(),
        "The answer is 42.\n"
    );
    git(&work, &["rev-parse", "--verify", &branch]);
    server.close().await;
}

#[tokio::test]
async fn stop_review_note_mode_suggests_a_review_on_the_next_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    // The inbox is off: note mode still delivers on the next prompt.
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 0\n[hooks]\nstop_review = \"note\"\ninbox = false\n",
    )
    .unwrap();
    let stop = json!({"session_id": "s-1", "cwd": work, "hook_event_name": "Stop",
        "stop_hook_active": false});
    let prompt = |session: &str| {
        json!({"session_id": session, "cwd": work, "hook_event_name": "UserPromptSubmit",
            "prompt": "next"})
    };

    let (out, ok) = hook(dir.path(), "claude", &prompt("s-1"), &[]);
    assert!(ok && out.is_empty(), "nothing noted yet: {out}");
    let (out, ok) = hook(dir.path(), "claude", &stop, &[]);
    assert!(ok && out.is_empty(), "note mode never blocks: {out}");

    let (out, _) = hook(dir.path(), "claude", &prompt("s-2"), &[]);
    assert!(out.is_empty(), "another session gets nothing: {out}");
    let (out, _) = hook(dir.path(), "claude", &prompt("s-1"), &[]);
    assert!(out.contains("secondo_review"), "{out}");
    let (out, _) = hook(dir.path(), "claude", &prompt("s-1"), &[]);
    assert!(out.is_empty(), "once per note: {out}");

    // The same tree is not noted again.
    let (_, _) = hook(dir.path(), "claude", &stop, &[]);
    let (out, _) = hook(dir.path(), "claude", &prompt("s-1"), &[]);
    assert!(out.is_empty(), "same changes: {out}");
    server.close().await;
}

#[tokio::test]
async fn delegate_take_keeps_the_collected_commit_when_the_branch_moves() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=delegated\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (mut delegate, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "edit the note", "include_uncommitted": false}),
        )
        .await;
    assert!(!is_error, "{delegate}");
    let id = delegate["job"]["id"].as_str().unwrap().to_string();
    let result = &delegate["result"];
    let commit = result["commit"].as_str().unwrap().to_string();
    result_ref(result, &id);
    // A branch at the result, as an earlier version made one.
    let branch = format!("secondo/{id}");
    git(&work, &["branch", &branch, &commit]);
    let base = result["base"].as_str().unwrap().to_string();
    let take = result["take"].clone();
    let (diff, _) = server
        .request("resources/read", json!({"uri": result["diff"]}))
        .await;
    let saved_patch = diff["contents"][0]["text"].as_str().unwrap();
    assert!(saved_patch.contains("+delegated"), "{saved_patch}");

    let later = dir.path().join("later");
    git(
        &work,
        &["worktree", "add", "-q", later.to_str().unwrap(), &branch],
    );
    std::fs::write(later.join("later.txt"), "unrelated edit\n").unwrap();
    git(&later, &["add", "later.txt"]);
    git(&later, &["commit", "-qm", "later edit"]);
    git(&work, &["worktree", "remove", later.to_str().unwrap()]);
    assert_ne!(git(&work, &["rev-parse", &branch]).trim(), commit);

    let assert_pinned = |take: &Value| {
        let diff_command = take[1].as_str().unwrap().split_once(" | ").unwrap().0;
        let mut args = diff_command.split_ascii_whitespace();
        assert_eq!(args.next(), Some("git"));
        assert_eq!(git(&work, &args.collect::<Vec<_>>()), saved_patch);
        let range = take[0]
            .as_str()
            .unwrap()
            .strip_prefix("git cherry-pick ")
            .unwrap();
        assert_eq!(git(&work, &["rev-list", range]).trim(), commit);
    };
    assert_pinned(&take);
    server.close().await;

    // Simulate a stored result that still carries the old branch-based steps.
    let state = dir.path().join("state");
    delegate["result"]["branch"] = json!(branch);
    for field in ["ref", "collection", "recovery"] {
        delegate["result"].as_object_mut().unwrap().remove(field);
    }
    let flags = secondo_core::git::PATCH_DIFF_ARGS.join(" ");
    delegate["result"]["take"] = json!([
        format!("git cherry-pick {base}..{branch}"),
        format!(
            "git diff {flags} {base} {branch} | git -C \"$(git rev-parse --show-toplevel)\" apply"
        ),
    ]);
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET envelope = ?1 WHERE id = ?2",
            [delegate.to_string(), id.clone()],
        )
        .unwrap();

    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (retrieved, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{retrieved}");
    assert_eq!(retrieved["result"]["commit"], commit);
    assert_eq!(retrieved["result"]["changed_files"], json!(["notes.txt"]));
    assert_pinned(&retrieved["result"]["take"]);
    let (resource, _) = server
        .request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{id}/result")}),
        )
        .await;
    let envelope: Value =
        serde_json::from_str(resource["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(envelope["result"]["take"], retrieved["result"]["take"]);
    server.close().await;

    // Cleanup deletes no branch, moved or not. Once the branch is gone,
    // take uses the saved patch.
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute("UPDATE jobs SET finished_at = 1 WHERE id = ?1", [&id])
        .unwrap();
    let sup =
        secondo_core::Supervisor::open(secondo_core::SupervisorConfig::new(state.clone())).unwrap();
    let cleanup = sup.cleanup_with(Some(Duration::ZERO), Duration::ZERO);
    assert_eq!(cleanup.branches_kept, 1, "{cleanup:?}");
    git(&work, &["branch", "-f", &branch, &commit]);
    let cleanup = sup.cleanup_with(Some(Duration::ZERO), Duration::ZERO);
    assert_eq!(cleanup.branches_deleted, 0, "{cleanup:?}");
    assert_eq!(cleanup.branches_kept, 1, "{cleanup:?}");
    assert_eq!(git(&work, &["rev-parse", &branch]).trim(), commit);
    git(&work, &["branch", "-D", &branch]);
    let cleanup = sup.cleanup_with(Some(Duration::ZERO), Duration::ZERO);
    assert_eq!(cleanup.branches_deleted, 0, "{cleanup:?}");
    let pruned = sup.record(&id).unwrap().envelope.unwrap().result.unwrap();
    assert!(pruned["branch"].is_null(), "{pruned}");
    assert_eq!(pruned["take"].as_array().unwrap().len(), 1);
    assert!(
        pruned["take"][0].as_str().unwrap().contains("diff.patch"),
        "{pruned}"
    );
    let path = state.join("jobs").join(&id).join("diff.patch");
    git(&work, &["apply", "--check", path.to_str().unwrap()]);
    assert_eq!(git(&work, &["status", "--porcelain"]), "");
}

#[tokio::test]
async fn delegate_warns_about_case_only_paths_in_saved_and_cumulative_patches() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(work.join("sample.txt"), "original\n").unwrap();
    git(&work, &["add", "sample.txt"]);
    git(&work, &["commit", "-qm", "add sample"]);
    let codex = format!(
        "#version codex-cli 0.177.4\n#rename sample.txt=temporary.txt\n#rename temporary.txt=SAMPLE.txt\n{CODEX_FIXTURE}"
    );
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (first, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "rename the sample", "include_uncommitted": true}),
        )
        .await;
    assert!(!is_error, "{first}");
    assert_eq!(
        first["result"]["changed_files"],
        json!(["SAMPLE.txt", "sample.txt"])
    );
    assert_eq!(first["result"]["includes_uncommitted"], true);
    assert_eq!(first["result"]["take"].as_array().unwrap().len(), 1);
    let warn = |envelope: &Value| {
        assert!(
            envelope["warnings"]
                .to_string()
                .contains("case-insensitive checkout"),
            "{envelope}"
        );
    };
    warn(&first);
    let first_id = first["job"]["id"].as_str().unwrap();
    let (diff, _) = server
        .request("resources/read", json!({"uri": first["result"]["diff"]}))
        .await;
    let patch = diff["contents"][0]["text"].as_str().unwrap();
    assert!(
        patch.contains("+++ b/SAMPLE.txt") && patch.contains("--- a/sample.txt"),
        "{patch}"
    );

    let codex =
        format!("#version codex-cli 0.177.4\n#write report.txt=additional edit\n{CODEX_FIXTURE}");
    std::fs::write(dir.path().join("secondo-fake-codex.script"), codex).unwrap();
    let (next, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "add a report", "continue_from": first_id}),
        )
        .await;
    assert!(!is_error, "{next}");
    assert_eq!(next["result"]["changed_files"], json!(["report.txt"]));
    assert_eq!(next["result"]["take"].as_array().unwrap().len(), 1);
    warn(&next);
    server.close().await;

    // Once the commits are gone, take uses the saved patch.
    let state = dir.path().join("state");
    git(
        &work,
        &["update-ref", "-d", next["result"]["ref"].as_str().unwrap()],
    );
    expire_result(&work, &first["result"]);
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let (pruned, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": first_id}))
        .await;
    assert!(!is_error, "{pruned}");
    assert_eq!(pruned["result"]["take_uses_saved_patch"], true, "{pruned}");
    assert!(
        pruned["result"]["take"][0]
            .as_str()
            .unwrap()
            .contains("diff.patch")
    );
    warn(&pruned);

    // Simulate an older stored result without the collection-time advisory.
    let mut stored = first.clone();
    stored["warnings"]
        .as_array_mut()
        .unwrap()
        .retain(|warning| {
            !warning
                .as_str()
                .unwrap()
                .contains("case-insensitive checkout")
        });
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET envelope = ?1 WHERE id = ?2",
            [stored.to_string(), first_id.to_string()],
        )
        .unwrap();
    let (older, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": first_id}))
        .await;
    assert!(!is_error, "{older}");
    warn(&older);
    assert_eq!(older["result"]["take"], pruned["result"]["take"]);
    server.close().await;
}

#[tokio::test]
async fn delegate_result_offers_the_saved_patch_after_the_collected_commit_expires() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=first pass\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (first, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "first", "include_uncommitted": false}),
        )
        .await;
    assert!(!is_error, "{first}");
    let first_id = first["job"]["id"].as_str().unwrap();
    let base = first["result"]["commit"].as_str().unwrap();
    let codex =
        format!("#version codex-cli 0.177.4\n#write notes.txt=second pass\n{CODEX_FIXTURE}");
    std::fs::write(dir.path().join("secondo-fake-codex.script"), &codex).unwrap();
    let (second, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "second", "continue_from": first_id}),
        )
        .await;
    assert!(!is_error, "{second}");
    let id = second["job"]["id"].as_str().unwrap();
    let branch = second["result"]["ref"].as_str().unwrap();
    let commit = second["result"]["commit"].as_str().unwrap();
    assert_eq!(second["result"]["base"], base);
    let (intact, _, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert_eq!(intact["result"]["take"], second["result"]["take"]);
    server.close().await;

    git(&work, &["update-ref", branch, base]);
    git(&work, &["reflog", "expire", "--expire=now", "--all"]);
    git(&work, &["gc", "-q", "--prune=now"]);
    assert_eq!(git(&work, &["rev-parse", branch]).trim(), base);
    assert!(
        !std::process::Command::new("git")
            .args(["cat-file", "-e", commit])
            .current_dir(&work)
            .output()
            .unwrap()
            .status
            .success()
    );

    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (reply, _) = server
        .request(
            "tools/call",
            json!({"name": "secondo_job_result", "arguments": {"job_id": id}}),
        )
        .await;
    let retrieved = &reply["structuredContent"];
    assert_eq!(retrieved["ok"], true, "{retrieved}");
    let result = &retrieved["result"];
    assert_eq!(result["ref"], branch);
    assert_eq!(result["commit"], commit);
    assert_eq!(result["take_uses_saved_patch"], true);
    assert_eq!(result["take"].as_array().unwrap().len(), 1, "{result}");
    assert!(result["take"][0].as_str().unwrap().contains("diff.patch"));
    assert!(result["take_note"].as_str().unwrap().contains(first_id));
    let text = reply["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains(&format!("Diff since job `{first_id}`:")),
        "{text}"
    );
    assert!(
        text.contains("apply this continuation's saved patch"),
        "{text}"
    );
    assert!(
        retrieved["warnings"]
            .to_string()
            .contains("collected commit is missing"),
        "{retrieved}"
    );

    let (resource, _) = server
        .request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{id}/result")}),
        )
        .await;
    let envelope: Value =
        serde_json::from_str(resource["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(envelope["result"], retrieved["result"]);
    assert_eq!(envelope["warnings"], retrieved["warnings"]);

    let patch = dir
        .path()
        .join("state")
        .join("jobs")
        .join(id)
        .join("diff.patch");
    let apply_in = dir.path().join("apply");
    git(
        &work,
        &[
            "worktree",
            "add",
            "--detach",
            apply_in.to_str().unwrap(),
            base,
        ],
    );
    git(&apply_in, &["apply", patch.to_str().unwrap()]);
    assert_eq!(
        std::fs::read_to_string(apply_in.join("notes.txt"))
            .unwrap()
            .trim(),
        "second pass"
    );
    assert_eq!(git(&work, &["status", "--porcelain"]), "");

    // Moving the Git directory leaves the same checkout available.
    git(
        &work,
        &["worktree", "remove", "--force", apply_in.to_str().unwrap()],
    );
    let moved_git = dir.path().join("relocated git directory");
    git(
        &work,
        &["init", "--separate-git-dir", moved_git.to_str().unwrap()],
    );
    assert!(!Path::new(result["repository"].as_str().unwrap()).is_dir());
    let (relocated, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{relocated}");
    assert_eq!(relocated["result"], retrieved["result"], "{relocated}");
    assert_eq!(relocated["warnings"], retrieved["warnings"]);

    std::fs::remove_file(patch).unwrap();
    let (no_patch, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{no_patch}");
    assert!(no_patch["result"]["take"].is_null(), "{no_patch}");
    assert!(no_patch["result"]["diff"].is_null(), "{no_patch}");
    assert!(
        no_patch["warnings"]
            .to_string()
            .contains("saved patch is unavailable"),
        "{no_patch}"
    );

    // A repository that cannot be opened provides no evidence of object expiry.
    std::fs::rename(work.join(".git"), work.join("saved-git")).unwrap();
    let (unavailable, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{unavailable}");
    assert_eq!(unavailable["result"]["take"], intact["result"]["take"]);
    assert_eq!(unavailable["warnings"], intact["warnings"]);
    server.close().await;
}

#[tokio::test]
async fn delegate_take_applies_binary_files() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["config", "diff.noprefix", "true"]);
    git(&work, &["config", "color.ui", "always"]);
    // Marked binary, so git diffs it as a binary file.
    std::fs::write(work.join(".gitattributes"), "*.bin binary\n").unwrap();
    git(&work, &["add", ".gitattributes"]);
    git(&work, &["commit", "-q", "-m", "attributes"]);
    let codex =
        format!("#version codex-cli 0.177.4\n#write img.bin=PNG-ish bytes\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call("secondo_delegate", json!({"task": "add an image"}))
        .await;
    assert!(!is_error, "{envelope}");
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let result = &envelope["result"];
    let take = result["take"][0].as_str().unwrap();
    assert!(take.starts_with("git diff --binary "), "{take}");

    // The patch returned to MCP callers is directly applicable.
    let (resource, _) = server
        .request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{id}/diff")}),
        )
        .await;
    let text = resource["contents"][0]["text"].as_str().unwrap();
    assert!(text.contains("GIT binary patch"), "{text}");

    // The generated step produces the same patch on each platform. The
    // subdirectory test covers the whole pipeline through a POSIX shell.
    let (diff, _) = take.split_once(" | ").unwrap();
    let mut words = diff.split_ascii_whitespace();
    assert_eq!(words.next(), Some("git"));
    let generated = std::process::Command::new("git")
        .args(words)
        .current_dir(&work)
        .output()
        .unwrap();
    assert!(generated.status.success(), "{generated:?}");
    assert_eq!(generated.stdout, text.as_bytes());

    let mut apply = std::process::Command::new("git")
        .args(["apply"])
        .current_dir(&work)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    use std::io::Write as _;
    apply
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    assert!(apply.wait().unwrap().success());
    assert_eq!(
        std::fs::read_to_string(work.join("img.bin")).unwrap(),
        "PNG-ish bytes\n"
    );

    server.close().await;
}

/// A diff over the resource's 1 MiB limit is an error that names the saved
/// patch, never a successful read of its last part (#443).
#[tokio::test]
async fn an_oversized_diff_is_an_error_not_a_partial_patch() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let big = "x".repeat(1_150_000);
    let codex = format!(
        "#version codex-cli 0.177.4\n#write a.txt=first\n#write b.txt={big}\n#write c.txt=last\n{CODEX_FIXTURE}"
    );
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call("secondo_delegate", json!({"task": "add three files"}))
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(
        envelope["result"]["changed_files"],
        json!(["a.txt", "b.txt", "c.txt"])
    );
    let id = envelope["job"]["id"].as_str().unwrap();

    // The job saved the whole patch, and it is over the limit.
    let path = dir
        .path()
        .join("state")
        .join("jobs")
        .join(id)
        .join("diff.patch");
    let patch = std::fs::read_to_string(&path).unwrap();
    assert!(patch.len() > 1024 * 1024, "{} bytes", patch.len());
    assert!(patch.contains("\n+first\n"));
    assert!(patch.contains(&big));
    assert!(patch.contains("\n+last\n"));

    let response = server
        .raw_request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{id}/diff")}),
        )
        .await;
    assert!(response.get("result").is_none(), "{response}");
    assert_eq!(response["error"]["code"], -32602, "{response}");
    let message = response["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("1 MiB") && message.contains(&path.display().to_string()),
        "{message}"
    );

    // A client learns of the limit before it reads.
    let (templates, _) = server.request("resources/templates/list", json!({})).await;
    let diff = templates["resourceTemplates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "job-diff")
        .unwrap();
    let description = diff["description"].as_str().unwrap();
    assert!(
        description.contains("1 MiB") && description.contains("diff.patch"),
        "{description}"
    );
    server.close().await;
}

#[tokio::test]
async fn delegate_keeps_its_git_handoff_when_the_patch_cannot_be_saved() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!(
        "#version codex-cli 0.177.4\n#write saved-note.txt=synthetic edit\n#sleep 2000\n{CODEX_FIXTURE}"
    );
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (started, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "add a note", "backend": "codex", "include_uncommitted": false, "wait_seconds": 0}),
        )
        .await;
    assert!(!is_error, "{started}");
    let id = started["job"]["id"].as_str().unwrap();
    let patch = dir
        .path()
        .join("state")
        .join("jobs")
        .join(id)
        .join("diff.patch");
    std::fs::create_dir(&patch).unwrap();

    let (finished, is_error, _) = server
        .call(
            "secondo_job_result",
            json!({"job_id": id, "wait_seconds": 10}),
        )
        .await;
    assert!(!is_error, "{finished}");
    let result = &finished["result"];
    let reference = result_ref(result, id);
    let commit = git(&work, &["rev-parse", "--verify", &reference]);
    let commit = commit.trim();
    assert_eq!(
        git(&work, &["show", &format!("{commit}:saved-note.txt")]).trim(),
        "synthetic edit"
    );
    assert_eq!(result["commit"], commit);
    assert_eq!(result["changed_files"], json!(["saved-note.txt"]));
    let base = result["base"].as_str().unwrap();
    assert_eq!(
        result["take"][0],
        format!("git cherry-pick {base}..{commit}")
    );
    assert_eq!(result["diff"], Value::Null);
    assert_eq!(result["diff_bytes"], 0);
    assert!(
        finished["warnings"]
            .to_string()
            .contains("could not save the delegate patch"),
        "{finished}"
    );

    // An empty file left by a failed write is not a complete saved patch.
    std::fs::remove_dir(&patch).unwrap();
    std::fs::write(&patch, "").unwrap();
    let response = server
        .raw_request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{id}/diff")}),
        )
        .await;
    assert_eq!(response["error"]["code"], -32602, "{response}");
    server.close().await;
}

/// A branch named `secondo`, which blocks every branch `secondo/<id>`, is
/// not in the way of a result: it goes on a ref of the job's own (#583).
#[tokio::test]
async fn a_branch_named_secondo_is_not_in_the_way_of_a_result() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["branch", "secondo"]);
    let codex = format!("#version codex-cli 0.177.4\n#write added.txt=new\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call("secondo_delegate", json!({"task": "add a file"}))
        .await;
    assert!(!is_error, "{envelope}");
    let id = envelope["job"]["id"].as_str().unwrap();
    let result = &envelope["result"];
    let branch = result_ref(result, id);
    assert_eq!(
        git(&work, &["branch", "--list", "secondo*"]).trim(),
        "secondo"
    );
    let commit = git(&work, &["rev-parse", "--verify", &branch]);
    assert_eq!(result["commit"], commit.trim(), "{envelope}");
    assert_eq!(
        git(&work, &["show", &format!("{branch}:added.txt")]),
        "new\n"
    );
    assert_eq!(result["diff"], format!("secondo://jobs/{id}/diff"));
    let warnings = envelope["warnings"].to_string();
    assert!(!warnings.contains("could not"), "{envelope}");
    // Collected, so the worktree is removed as usual.
    assert!(
        !dir.path().join("state/worktrees").join(id).exists(),
        "{envelope}"
    );
    server.close().await;
}

/// A collection that fails keeps the worktree, names it in the result, and
/// is tried again at a later cleanup (#583).
#[tokio::test]
async fn delegate_keeps_its_worktree_when_collection_fails() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex =
        format!("#version codex-cli 0.177.4\n#write added.txt=new\n#sleep 2000\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (started, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "add a file", "wait_seconds": 0}),
        )
        .await;
    assert!(!is_error, "{started}");
    let id = started["job"]["id"].as_str().unwrap().to_string();
    // A ref where the job's refs go: none of them can be made.
    let blocker = format!("refs/secondo/jobs/{id}");
    git(&work, &["update-ref", &blocker, "HEAD"]);
    let blocked_at = git(&work, &["rev-parse", &blocker]);
    let (finished, is_error, _) = server
        .call(
            "secondo_job_result",
            json!({"job_id": id, "wait_seconds": 10}),
        )
        .await;
    assert!(!is_error, "{finished}");
    assert_eq!(finished["job"]["state"], "completed", "{finished}");
    let worktree = dir.path().join("state/worktrees").join(&id);
    assert!(
        worktree.join("added.txt").exists(),
        "the worktree was removed: {finished}"
    );
    let result = &finished["result"];
    assert_eq!(result["ref"], Value::Null, "{finished}");
    assert_eq!(git(&work, &["rev-parse", &blocker]), blocked_at);
    let kept = result["kept_worktree"].as_str().unwrap_or_default();
    assert_eq!(
        std::fs::canonicalize(kept).ok(),
        std::fs::canonicalize(&worktree).ok(),
        "{finished}"
    );
    let warnings = finished["warnings"].to_string();
    assert!(
        warnings.contains("could not collect the changes")
            && warnings.contains("is kept in the worktree"),
        "{finished}"
    );
    server.close().await;

    // With the ref out of the way, an hour later, cleanup collects the
    // kept worktree and removes it.
    git(&work, &["update-ref", "-d", &blocker]);
    let state = dir.path().join("state");
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET finished_at = finished_at - 7200000 WHERE id = ?1",
            [&id],
        )
        .unwrap();
    let other = dir.path().join("second");
    std::fs::create_dir_all(&other).unwrap();
    let env = [("SECONDO_STATE_DIR", state.to_str().unwrap())];
    let mut second = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    for _ in 0..100 {
        if !worktree.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!worktree.exists(), "cleanup left the worktree");
    let (envelope, _, _) = second
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    let reference = result_ref(&envelope["result"], &id);
    assert_eq!(
        git(&work, &["show", &format!("{reference}:added.txt")]),
        "new\n"
    );
    assert_eq!(
        envelope["result"]["kept_worktree"],
        Value::Null,
        "{envelope}"
    );
    let warnings = envelope["warnings"].to_string();
    assert!(
        warnings.contains("was collected later") && !warnings.contains("could not collect"),
        "{envelope}"
    );
    second.close().await;
}

/// A branch with the name an earlier version gave a job's result is not
/// taken for the result: cleanup leaves it alone and collects the kept
/// worktree on a ref of the job's own (#583).
#[tokio::test]
async fn cleanup_does_not_take_an_unrelated_branch_for_a_kept_worktrees_result() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex =
        format!("#version codex-cli 0.177.4\n#write added.txt=new\n#sleep 2000\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (started, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "add a file", "wait_seconds": 0}),
        )
        .await;
    assert!(!is_error, "{started}");
    let id = started["job"]["id"].as_str().unwrap().to_string();
    let blocker = format!("refs/secondo/jobs/{id}");
    git(&work, &["update-ref", &blocker, "HEAD"]);
    let (finished, _, _) = server
        .call(
            "secondo_job_result",
            json!({"job_id": id, "wait_seconds": 10}),
        )
        .await;
    assert!(
        finished["warnings"]
            .to_string()
            .contains("could not collect the changes"),
        "{finished}"
    );
    server.close().await;
    let worktree = dir.path().join("state/worktrees").join(&id);
    assert!(worktree.join("added.txt").exists(), "{finished}");

    // The old name belongs to a branch without the job's work.
    git(&work, &["update-ref", "-d", &blocker]);
    let primary = format!("secondo/{id}");
    git(&work, &["branch", &primary, "main"]);
    let unrelated = git(&work, &["rev-parse", &primary]);
    let state = dir.path().join("state");
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET finished_at = finished_at - 7200000 WHERE id = ?1",
            [&id],
        )
        .unwrap();
    let other = dir.path().join("second");
    std::fs::create_dir_all(&other).unwrap();
    let env = [("SECONDO_STATE_DIR", state.to_str().unwrap())];
    let mut second = Server::start(&other, &claude_script(), &codex_script(), &env).await;
    for _ in 0..100 {
        if !worktree.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!worktree.exists(), "cleanup left the worktree");
    assert_eq!(git(&work, &["rev-parse", &primary]), unrelated);
    assert_eq!(secondo_branches(&work), primary);
    let (envelope, _, _) = second
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    let reference = result_ref(&envelope["result"], &id);
    assert_eq!(
        git(&work, &["show", &format!("{reference}:added.txt")]),
        "new\n"
    );
    assert_eq!(
        envelope["result"]["changed_files"],
        json!(["added.txt"]),
        "{envelope}"
    );
    second.close().await;
}

#[tokio::test]
async fn a_delegate_diff_is_unavailable_until_collection_is_recorded() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let codex = "#version codex-cli 0.177.4\n#write first.txt=first edit\n#write second.txt=second edit\n#hang\n";
    let mut server = Server::start(dir.path(), &claude_script(), codex, &[]).await;
    let (running, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "add two notes", "backend": "codex", "include_uncommitted": false, "wait_seconds": 0}),
        )
        .await;
    assert!(!is_error, "{running}");
    assert_eq!(running["job"]["state"], "running");
    let id = running["job"]["id"].as_str().unwrap();
    server
        .wait_for_file(&format!("state/worktrees/{id}/second.txt"))
        .await;

    // Model the first complete file diff reaching disk before collection ends.
    let partial = "diff --git a/first.txt b/first.txt\nnew file mode 100644\n--- /dev/null\n+++ b/first.txt\n@@ -0,0 +1 @@\n+first edit\n";
    std::fs::write(
        dir.path().join(format!("state/jobs/{id}/diff.patch")),
        partial,
    )
    .unwrap();
    let uri = json!({"uri": format!("secondo://jobs/{id}/diff")});
    let premature = server.raw_request("resources/read", uri.clone()).await;
    assert_eq!(premature["error"]["code"], -32602, "{premature}");

    // Cancellation collects the work the fake backend already wrote.
    let (cancelled, is_error, _) = server
        .call("secondo_job_cancel", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{cancelled}");
    assert_eq!(cancelled["job"]["state"], "cancelled");
    let (complete, _) = server.request("resources/read", uri).await;
    let diff = complete["contents"][0]["text"].as_str().unwrap();
    assert!(
        diff.contains("+first edit") && diff.contains("+second edit"),
        "{diff}"
    );
    server.close().await;
}

#[tokio::test]
async fn a_truncated_saved_delegate_diff_is_neither_served_nor_offered_for_take() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    std::fs::write(work.join("second.txt"), "second seed\n").unwrap();
    git(&work, &["add", "--", "second.txt"]);
    git(&work, &["commit", "-qm", "second file"]);
    let codex = format!(
        "#version codex-cli 0.177.4\n#write notes.txt=first edit\n#write second.txt=second edit\n{CODEX_FIXTURE}"
    );
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (original, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "edit both files", "backend": "codex", "include_uncommitted": false}),
        )
        .await;
    assert!(!is_error, "{original}");
    let id = original["job"]["id"].as_str().unwrap();
    let state = dir.path().join("state");
    let patch = state.join("jobs").join(id).join("diff.patch");
    expire_result(&work, &original["result"]);
    let (pruned, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{pruned}");
    assert!(pruned["result"]["branch"].is_null(), "{pruned}");
    assert_eq!(pruned["result"]["take_uses_saved_patch"], true);

    let complete = std::fs::read_to_string(&patch).unwrap();
    let (first_diff, _) = complete.split_once("\ndiff --git ").unwrap();
    let shorter = format!("{first_diff}\n");
    std::fs::write(&patch, &shorter).unwrap();
    // A syntactically valid patch can still omit an entire file.
    git(&work, &["apply", "--check", patch.to_str().unwrap()]);
    let uri = &pruned["result"]["diff"];
    let response = server
        .raw_request("resources/read", json!({"uri": uri}))
        .await;
    assert!(response.get("result").is_none(), "{response}");
    assert_eq!(response["error"]["code"], -32602, "{response}");
    let message = response["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!(
            "expected {} bytes, found {}",
            complete.len(),
            shorter.len()
        )),
        "{message}"
    );
    let (incomplete, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{incomplete}");
    assert!(incomplete["result"]["take"].is_null(), "{incomplete}");
    assert!(incomplete["result"]["diff"].is_null(), "{incomplete}");
    assert!(
        incomplete["warnings"].to_string().contains("incomplete"),
        "{incomplete}"
    );

    std::fs::write(&patch, &complete).unwrap();
    let (read, _) = server.request("resources/read", json!({"uri": uri})).await;
    assert_eq!(read["contents"][0]["text"], complete);
    let (restored, _, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert_eq!(restored, pruned);
    server.close().await;
}

#[tokio::test]
async fn a_non_utf8_diff_reports_where_to_find_the_original_patch() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(work.join(".gitattributes"), "legacy.txt diff\n").unwrap();
    std::fs::write(work.join("legacy.txt"), b"legacy byte \xe9\n").unwrap();
    git(&work, &["add", ".gitattributes", "legacy.txt"]);
    git(&work, &["commit", "-qm", "add legacy text"]);
    let codex = format!("#version codex-cli 0.177.4\n#write legacy.txt=ASCII now\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "replace the legacy text", "include_uncommitted": false}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    let id = envelope["job"]["id"].as_str().unwrap();
    let path = dir
        .path()
        .join("state")
        .join("jobs")
        .join(id)
        .join("diff.patch");
    let patch = std::fs::read(&path).unwrap();
    assert!(patch.len() < 1024 * 1024);
    assert!(std::str::from_utf8(&patch).is_err());
    git(&work, &["apply", "--check", path.to_str().unwrap()]);

    let response = server
        .raw_request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{id}/diff")}),
        )
        .await;
    assert!(response.get("result").is_none(), "{response}");
    assert_eq!(response["error"]["code"], -32602, "{response}");
    let message = response["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("UTF-8") && message.contains(&path.display().to_string()),
        "{message}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), patch);
    server.close().await;
}

#[tokio::test]
async fn untruncated_review_and_challenge_diffs_must_match_the_recorded_size() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let second = work.join("second.txt");
    std::fs::write(&second, "second seed\n").unwrap();
    git(&work, &["add", "--", "second.txt"]);
    git(&work, &["commit", "-qm", "second file"]);
    std::fs::write(&second, "second edit\n").unwrap();
    let claude = format!("#version 2.1.353 (Claude Code)\n{CLAUDE_REVIEW}");
    let mut server = Server::start(dir.path(), &claude, &codex_script(), &[]).await;

    for (tool, arguments) in [
        (
            "secondo_review",
            json!({"backend": "claude", "target": "working_tree"}),
        ),
        (
            "secondo_challenge",
            json!({"backend": "claude", "subject": {"target": "working_tree"}}),
        ),
    ] {
        let (envelope, is_error, _) = server.call(tool, arguments).await;
        assert!(!is_error, "{tool}: {envelope}");
        let coverage = &envelope["result"]["coverage"];
        assert_eq!(coverage["truncated"], false, "{coverage}");
        assert_eq!(
            coverage["files_reviewed"],
            json!(["notes.txt", "second.txt"])
        );
        let id = envelope["job"]["id"].as_str().unwrap();
        let uri = format!("secondo://jobs/{id}/diff");
        let patch = dir.path().join("state/jobs").join(id).join("diff.patch");
        let complete = std::fs::read_to_string(&patch).unwrap();
        assert_eq!(coverage["diff_bytes"], complete.len());
        let (first, _) = complete.split_once("\ndiff --git ").unwrap();
        std::fs::write(&patch, format!("{first}\n")).unwrap();

        let response = server
            .raw_request("resources/read", json!({"uri": uri}))
            .await;
        assert!(response.get("result").is_none(), "{tool}: {response}");
        assert_eq!(response["error"]["code"], -32602, "{response}");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("recorded size"),
            "{response}"
        );
        std::fs::write(patch, &complete).unwrap();
        let (restored, _) = server.request("resources/read", json!({"uri": uri})).await;
        assert_eq!(restored["contents"][0]["text"], complete);
    }
    server.close().await;
}

#[tokio::test]
async fn a_review_diff_cut_inside_utf8_can_still_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(work.join("notes.txt"), "A 🦀 at the byte limit.\n").unwrap();
    let codex = format!("#version codex-cli 0.177.4\n{CODEX_REVIEW}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (full, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(!is_error, "{full}");
    let full_id = full["job"]["id"].as_str().unwrap();
    let (full_diff, _) = server
        .request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{full_id}/diff")}),
        )
        .await;
    let patch = full_diff["contents"][0]["text"].as_str().unwrap();
    let char_start = patch.find('🦀').unwrap();

    let (cut, is_error, _) = server
        .call("secondo_review", json!({"max_diff_bytes": char_start + 1}))
        .await;
    assert!(!is_error, "{cut}");
    assert_eq!(cut["result"]["coverage"]["truncated"], true);
    let cut_id = cut["job"]["id"].as_str().unwrap();
    let response = server
        .raw_request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{cut_id}/diff")}),
        )
        .await;
    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(
        response["result"]["contents"][0]["text"],
        &patch[..char_start]
    );
    server.close().await;
}

#[tokio::test]
async fn delegate_from_a_subdirectory_runs_there() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::create_dir_all(work.join("pkg")).unwrap();
    std::fs::write(work.join("pkg").join("lib.txt"), "lib\n").unwrap();
    git(&work, &["add", "pkg"]);
    git(&work, &["commit", "-q", "-m", "pkg"]);
    let codex =
        format!("#version codex-cli 0.177.4\n#write fromsub.txt=from the package\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "work in the package", "workspace": work.join("pkg")}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(
        envelope["result"]["changed_files"],
        json!(["pkg/fromsub.txt"]),
        "{envelope}"
    );
    // Writes stay allowed in the whole worktree.
    let args = server.file("secondo-fake-codex.args").unwrap();
    assert!(
        args.contains("sandbox_workspace_write.writable_roots=["),
        "{args}"
    );
    server.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn delegate_preserves_a_trailing_space_in_the_repository_path() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    git(&work, &["restore", "--", "notes.txt"]);
    let spaced = dir.path().join("work ");
    std::fs::rename(work, &spaced).unwrap();
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=delegated\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "edit the note", "workspace": spaced, "include_uncommitted": false}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["result"]["changed_files"], json!(["notes.txt"]));
    let branch = envelope["result"]["ref"].as_str().unwrap();
    assert_eq!(
        git(&spaced, &["show", &format!("{branch}:notes.txt")]),
        "delegated\n"
    );
    assert_eq!(
        std::fs::read_to_string(spaced.join("notes.txt")).unwrap(),
        "draft\n"
    );
    assert_eq!(git(&spaced, &["status", "--porcelain"]), "");
    server.close().await;
}

#[tokio::test]
async fn stop_review_note_is_dropped_when_the_changes_are_gone() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let config = |mode: &str| {
        std::fs::write(
            dir.path().join("config.toml"),
            format!(
                "[review]\nauto_min_lines = 0\n[hooks]\nstop_review = {mode}\nstop_review_interval_seconds = 0\ninbox = false\n"
            ),
        )
        .unwrap();
    };
    let stop = json!({"session_id": "s-1", "cwd": work, "hook_event_name": "Stop",
        "stop_hook_active": false});
    let prompt = json!({"session_id": "s-1", "cwd": work, "hook_event_name": "UserPromptSubmit",
        "prompt": "next"});

    // Committed before the next prompt: nothing is left to review.
    config("\"note\"");
    hook(dir.path(), "claude", &stop, &[]);
    git(&work, &["commit", "-qam", "done"]);
    let (out, _) = hook(dir.path(), "claude", &prompt, &[]);
    assert!(out.is_empty(), "committed: {out}");

    // Noted, mode switched off and back on after a commit.
    std::fs::write(work.join("notes.txt"), "The answer is 44.\n").unwrap();
    hook(dir.path(), "claude", &stop, &[]);
    config("false");
    let (out, _) = hook(dir.path(), "claude", &prompt, &[]);
    assert!(out.is_empty(), "mode off: {out}");
    git(&work, &["commit", "-qam", "again"]);
    config("\"note\"");
    let (out, _) = hook(dir.path(), "claude", &prompt, &[]);
    assert!(out.is_empty(), "stale note after the mode came back: {out}");

    // Changes still there, even staged: the note is delivered.
    std::fs::write(work.join("notes.txt"), "The answer is 45.\n").unwrap();
    hook(dir.path(), "claude", &stop, &[]);
    git(&work, &["add", "notes.txt"]);
    let (out, _) = hook(dir.path(), "claude", &prompt, &[]);
    assert!(out.contains("secondo_review"), "staged: {out}");

    // A note left in note mode, then block mode gates new changes: the
    // note is not replayed when note mode comes back.
    std::fs::write(work.join("notes.txt"), "The answer is 46.\n").unwrap();
    hook(dir.path(), "claude", &stop, &[]);
    config("true");
    std::fs::write(work.join("notes.txt"), "The answer is 47.\n").unwrap();
    let (out, _) = hook(dir.path(), "claude", &stop, &[]);
    assert!(out.contains("block"), "block mode gates: {out}");
    config("\"note\"");
    let (out, _) = hook(dir.path(), "claude", &prompt, &[]);
    assert!(
        out.is_empty(),
        "already sent for review in block mode: {out}"
    );
    server.close().await;
}

#[tokio::test]
async fn delegate_holds_for_the_configured_wait() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(
        dir.path().join("config.toml"),
        "[delegate]\nwait_seconds = 0\n",
    )
    .unwrap();
    let codex = format!("#version codex-cli 0.177.4\n#hang\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "t", "workspace": work, "timeout_seconds": 30}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["state"], "running", "{envelope}");
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    server
        .call("secondo_job_cancel", json!({"job_id": id}))
        .await;
    server.close().await;
}

#[tokio::test]
async fn an_empty_continue_from_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    for (tool, args) in [
        (
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "continue_from": ""}),
        ),
        (
            "secondo_challenge",
            json!({"subject": {"text": "a plan"}, "backend": "claude", "continue_from": " "}),
        ),
        ("secondo_review", json!({"continue_from": ""})),
    ] {
        let (envelope, is_error, _) = server.call(tool, args).await;
        assert!(is_error, "{tool}: {envelope}");
        assert_eq!(
            envelope["error"]["code"], "invalid_argument",
            "{tool}: {envelope}"
        );
        assert!(
            envelope["error"]["message"]
                .as_str()
                .unwrap()
                .contains("continue_from"),
            "{tool}: {envelope}"
        );
    }
    server.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn delegate_refuses_a_claude_code_too_old_to_require_its_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let claude = format!("#version 2.1.82 (Claude Code)\n{CLAUDE_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude, &codex_script(), &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "t", "backend": "claude", "workspace": work}),
        )
        .await;
    assert!(is_error, "{envelope}");
    assert_eq!(envelope["error"]["code"], "setup_error", "{envelope}");
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("2.1.82") && message.contains("2.1.83"),
        "{message}"
    );
    assert!(message.contains("claude update"), "{message}");
    // Nothing was started: no job branch in the caller's repository.
    let branches = git(&work, &["branch", "--list", "secondo/*"]);
    assert!(branches.trim().is_empty(), "{branches}");

    // secondo_backends reports it too.
    let (out, _, _) = server.call("secondo_backends", json!({})).await;
    let claude = out["backends"]
        .as_array()
        .unwrap()
        .iter()
        .find(|b| b["backend"] == "claude")
        .unwrap();
    assert_eq!(claude["version_status"], "too_old", "{claude}");
    assert_eq!(claude["next_step"], "claude update", "{claude}");
    server.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn delegate_checks_the_claude_code_version_before_starting() {
    // At the minimum or later, the job starts.
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "t", "backend": "claude", "workspace": work}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["backend"], "claude", "{envelope}");
    server.close().await;

    // A version that cannot be read is refused too.
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let claude = format!("#version Claude Code\n{CLAUDE_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude, &codex_script(), &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "t", "backend": "claude", "workspace": work}),
        )
        .await;
    assert!(is_error, "{envelope}");
    assert_eq!(envelope["error"]["code"], "setup_error", "{envelope}");
    server.close().await;
}

#[tokio::test]
async fn git_variables_from_the_servers_environment_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    // Another repository and a bogus index and config, as a server started
    // from inside a git hook would inherit.
    let other = dir.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    git(&other, &["init", "-q"]);
    let other_git = other.join(".git").to_string_lossy().into_owned();
    let index = dir
        .path()
        .join("bogus-index")
        .to_string_lossy()
        .into_owned();
    let codex = format!("#version codex-cli 0.177.4\n#write new.txt=n\n{CODEX_FIXTURE}");
    let mut server = Server::start(
        dir.path(),
        &claude_script(),
        &codex,
        &[
            ("GIT_DIR", other_git.as_str()),
            ("GIT_WORK_TREE", other.to_str().unwrap()),
            ("GIT_INDEX_FILE", index.as_str()),
            ("GIT_CONFIG_PARAMETERS", "'core.bare'='true'"),
        ],
    )
    .await;
    let (envelope, is_error, _) = server
        .call("secondo_delegate", json!({"task": "t", "workspace": work}))
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(
        envelope["result"]["changed_files"],
        json!(["new.txt"]),
        "{envelope}"
    );
    let branch = envelope["result"]["ref"].as_str().unwrap();
    git(&work, &["rev-parse", "--verify", branch]);
    server.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn the_stop_hook_starts_no_fsmonitor() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    std::fs::write(
        dir.path().join("config.toml"),
        "[review]\nauto_min_lines = 0\n[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\n",
    )
    .unwrap();
    let marker = dir.path().join("fsmonitor-ran");
    let script = dir.path().join("fsmonitor.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    git(
        &work,
        &["config", "core.fsmonitor", script.to_str().unwrap()],
    );
    let stop = json!({"session_id": "s-1", "cwd": work, "hook_event_name": "Stop",
        "stop_hook_active": false});
    let (out, _) = hook(dir.path(), "claude", &stop, &[]);
    assert!(out.contains("block"), "the gate still runs: {out}");
    assert!(!marker.exists(), "the hook started the fsmonitor");
    server.close().await;
}

/// The error code of a failed call.
/// The ref a delegate result is on: one of the job's own, and no branch.
fn result_ref(result: &Value, id: &str) -> String {
    let reference = result["ref"]
        .as_str()
        .unwrap_or_else(|| panic!("no ref: {result}"));
    assert!(
        reference.starts_with(&format!("refs/secondo/jobs/{id}/")),
        "{result}"
    );
    assert_eq!(result["branch"], Value::Null, "{result}");
    reference.to_string()
}

/// The branches of `repo` under secondo's old names.
fn secondo_branches(repo: &Path) -> String {
    git(repo, &["branch", "--list", "secondo/*", "secondo-*"])
        .trim()
        .to_string()
}

/// What a gc does once nothing names a commit: drop the result's ref and
/// prune.
fn expire_result(repo: &Path, result: &Value) {
    git(repo, &["update-ref", "-d", result["ref"].as_str().unwrap()]);
    git(
        repo,
        &[
            "reflog",
            "expire",
            "--expire=now",
            "--expire-unreachable=now",
            "--all",
        ],
    );
    git(repo, &["gc", "-q", "--prune=now"]);
}

fn code_of(envelope: &Value, is_error: bool) -> String {
    assert!(is_error, "{envelope}");
    envelope["error"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn setup_and_argument_failures_have_their_own_codes() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let (out, is_error, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "workspace": "relative/path"}),
        )
        .await;
    assert_eq!(code_of(&out, is_error), "workspace_unresolved");
    let missing = dir.path().join("no-such-dir");
    let (out, is_error, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "workspace": missing}),
        )
        .await;
    assert_eq!(code_of(&out, is_error), "workspace_unresolved");
    server.close().await;

    // A backend that is not installed.
    let dir = tempfile::tempdir().unwrap();
    let nowhere = dir.path().join("nowhere").join("claude");
    let nowhere = nowhere.to_str().unwrap();
    let mut server = Server::start(
        dir.path(),
        &claude_script(),
        &codex_script(),
        &[("SECONDO_CLAUDE_BIN", nowhere)],
    )
    .await;
    let (out, is_error, _) = server
        .call("secondo_ask", json!({"question": "q", "backend": "claude"}))
        .await;
    assert_eq!(code_of(&out, is_error), "backend_missing");
    server.close().await;

    // A server running inside a job refuses to start jobs.
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(
        dir.path(),
        &claude_script(),
        &codex_script(),
        &[("SECONDO_DEPTH", "1")],
    )
    .await;
    let (out, is_error, _) = server
        .call("secondo_ask", json!({"question": "q", "backend": "claude"}))
        .await;
    assert_eq!(code_of(&out, is_error), "recursion_refused");
    server.close().await;
}

#[tokio::test]
async fn a_signed_out_backend_is_backend_signed_out() {
    let dir = tempfile::tempdir().unwrap();
    let claude = format!(
        "#version 2.1.353 (Claude Code)\n{}#exit 1\n",
        include_str!("../../secondo-backends/fixtures/claude-2.1.353-signed-out.jsonl")
    );
    let codex = format!(
        "#version codex-cli 0.179.0\n#stderr {}#exit 1\n",
        include_str!("../../secondo-backends/fixtures/codex-0.179.0-signed-out.stderr")
    );
    let mut server = Server::start(dir.path(), &claude, &codex, &[]).await;
    for (backend, login) in [("claude", "claude auth login"), ("codex", "codex login")] {
        let (out, is_error, _) = server
            .call("secondo_ask", json!({"question": "q", "backend": backend}))
            .await;
        assert_eq!(code_of(&out, is_error), "backend_signed_out", "{backend}");
        assert_eq!(out["error"]["retryable"], false, "{out}");
        assert!(
            out["error"]["message"].as_str().unwrap().contains(login),
            "{out}"
        );
    }
    server.close().await;
}

#[tokio::test]
async fn a_cancelled_job_reports_job_cancelled_and_others_cannot_cancel_it() {
    let dir = tempfile::tempdir().unwrap();
    let claude = format!("#version 2.1.353 (Claude Code)\n#hang\n{CLAUDE_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude, &codex_script(), &[]).await;
    let (envelope, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "wait_seconds": 0}),
        )
        .await;
    let id = envelope["job"]["id"].as_str().unwrap().to_string();

    // A second server on the same state directory sees the job but does not
    // own it.
    let other = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let mut second = Server::start(
        other.path(),
        &claude_script(),
        &codex_script(),
        &[("SECONDO_STATE_DIR", state.to_str().unwrap())],
    )
    .await;
    let (out, is_error, _) = second
        .call("secondo_job_cancel", json!({"job_id": id}))
        .await;
    assert_eq!(code_of(&out, is_error), "job_not_owned");
    second.close().await;

    let (out, is_error, _) = server
        .call("secondo_job_cancel", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{out}");
    let (out, is_error, _) = server
        .call(
            "secondo_job_result",
            json!({"job_id": id, "wait_seconds": 0}),
        )
        .await;
    assert_eq!(code_of(&out, is_error), "job_cancelled");
    server.close().await;
}

#[tokio::test]
async fn a_timeout_kills_the_whole_process_tree() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), "#child\n#hang\n", &codex_script(), &[]).await;
    let (envelope, _, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "backend": "claude", "wait_seconds": 0, "timeout_seconds": 5}),
        )
        .await;
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let child: u32 = server
        .wait_for_file("secondo-fake-claude.child")
        .await
        .trim()
        .parse()
        .unwrap();
    let (out, is_error, _) = server
        .call(
            "secondo_job_result",
            json!({"job_id": id, "wait_seconds": 30}),
        )
        .await;
    assert_eq!(code_of(&out, is_error), "job_timeout");
    assert!(gone(child).await, "grandchild {child} survived the timeout");
    server.close().await;
}

#[tokio::test]
async fn cleanup_removes_leftover_worktrees_and_deletes_no_ref() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=changed\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let mut ids = Vec::new();
    let mut refs = Vec::new();
    for task in ["first", "second"] {
        let (envelope, is_error, _) = server
            .call("secondo_delegate", json!({"task": task, "workspace": work}))
            .await;
        assert!(!is_error, "{envelope}");
        let result = &envelope["result"];
        let id = envelope["job"]["id"].as_str().unwrap().to_string();
        let reference = result_ref(result, &id);
        let tip = git(&work, &["rev-parse", &reference]);
        assert_eq!(result["commit"], tip.trim(), "{result}");
        refs.push(reference);
        ids.push(id);
    }
    server.close().await;
    // A backend the server waited on leaves no PID behind: the OS can give
    // it to another process, which cleanup would take for the backend
    // still running (#397).
    let db = rusqlite::Connection::open(dir.path().join("state").join("state.db")).unwrap();
    for id in &ids {
        let pid: Option<u32> = db
            .query_row("SELECT pid FROM jobs WHERE id = ?1", [id], |r| r.get(0))
            .unwrap();
        assert_eq!(pid, None, "{id}");
    }
    drop(db);

    // The second ref moved on, and a branch has the name an earlier
    // version gave the first job's result.
    let second = refs[1].clone();
    git(&work, &["update-ref", &second, "HEAD"]);
    let first = format!("secondo/{}", ids[0]);
    git(&work, &["branch", &first, &refs[0]]);
    let all_refs = git(&work, &["for-each-ref"]);
    // A leftover worktree directory of a finished job, and a fresh one with
    // no job record (a job another server is starting).
    let state = dir.path().join("state");
    let leftover = state.join("worktrees").join(&ids[0]);
    let starting = state.join("worktrees").join("j-starting");
    std::fs::create_dir_all(&leftover).unwrap();
    std::fs::create_dir_all(&starting).unwrap();

    let sup = secondo_core::Supervisor::open(secondo_core::SupervisorConfig::new(state)).unwrap();
    // Just finished: within the grace period, nothing is removed.
    let early = sup.cleanup(None);
    assert_eq!(early.worktrees_removed, 0, "{early:?}");
    assert!(leftover.exists());
    // A worktree whose claim lock looks held is left for the next cleanup.
    // Here the lock can look held for a moment after the cleanup above
    // released it: a child another test forks in that moment holds a copy
    // of the lock's file descriptor until it execs (#397). So retry.
    let mut removed = 0;
    for _ in 0..50 {
        removed += sup.cleanup_with(None, Duration::ZERO).worktrees_removed;
        if removed > 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(removed, 1, "the leftover worktree is removed");
    assert!(!leftover.exists());
    let report = sup.cleanup_with(Some(Duration::ZERO), Duration::ZERO);
    assert_eq!(report.worktrees_removed, 0, "{report:?}");
    assert!(starting.exists());
    // The TTL deletes no ref in the caller's repository: not a result's
    // ref, moved or not, and not a branch with a job's name.
    assert_eq!(report.branches_deleted, 0, "{report:?}");
    assert_eq!(git(&work, &["for-each-ref"]), all_refs);
    let again = sup.cleanup(None);
    assert_eq!(again.branches_deleted + again.branches_kept, 0, "{again:?}");
    drop(sup);

    // Both results still offer their commits.
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    for (id, reference) in ids.iter().zip(&refs) {
        let (kept, _, _) = server
            .call("secondo_job_result", json!({"job_id": id}))
            .await;
        assert_eq!(kept["result"]["ref"], reference.as_str(), "{kept}");
        assert!(
            kept["result"]["take"].to_string().contains("cherry-pick")
                || kept["result"]["includes_uncommitted"] == true,
            "{kept}"
        );
        assert!(kept["result"]["take_uses_saved_patch"].is_null(), "{kept}");
    }
    server.close().await;
}

#[tokio::test]
async fn cleanup_deletes_no_result_ref_whatever_the_saved_patch() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=delegated\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "edit the note", "backend": "codex", "include_uncommitted": false}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    let id = envelope["job"]["id"].as_str().unwrap();
    let result = &envelope["result"];
    let branch = result["ref"].as_str().unwrap();
    let commit = result["commit"].as_str().unwrap();
    server.close().await;

    let state = dir.path().join("state");
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute("UPDATE jobs SET finished_at = 1 WHERE id = ?1", [id])
        .unwrap();
    let patch = state.join("jobs").join(id).join("diff.patch");
    let original = std::fs::read(&patch).unwrap();
    assert_eq!(result["diff_bytes"], original.len());
    std::fs::remove_file(&patch).unwrap();
    let sup = secondo_core::Supervisor::open(secondo_core::SupervisorConfig::new(state)).unwrap();

    for contents in [None, Some(&original[..original.len() - 1])] {
        if let Some(contents) = contents {
            std::fs::write(&patch, contents).unwrap();
        }
        let cleanup = sup.cleanup_with(Some(Duration::ZERO), Duration::ZERO);
        assert_eq!(cleanup.branches_deleted, 0, "{cleanup:?}");
        assert_eq!(git(&work, &["rev-parse", branch]).trim(), commit);
        let stored = sup.record(id).unwrap().envelope.unwrap().result.unwrap();
        assert_eq!(stored, *result);
    }

    std::fs::write(&patch, original).unwrap();
    let cleanup = sup.cleanup_with(Some(Duration::ZERO), Duration::ZERO);
    assert_eq!(cleanup.branches_deleted, 0, "{cleanup:?}");
    assert_eq!(git(&work, &["rev-parse", branch]).trim(), commit);
    let stored = sup.record(id).unwrap().envelope.unwrap().result.unwrap();
    assert_eq!(stored, *result);
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn pruned_take_applies_the_relocated_patch_from_a_subdirectory() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let subdir = work.join("nested");
    std::fs::create_dir(&subdir).unwrap();
    let state = dir.path().join("old state");
    let env = [("SECONDO_STATE_DIR", state.to_str().unwrap())];
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=applied\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &env).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "edit the note", "backend": "codex"}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    assert!(envelope["result"]["ref"].is_string(), "{envelope}");
    let id = envelope["job"]["id"].as_str().unwrap();
    server.close().await;

    expire_result(&work, &envelope["result"]);

    let mut server = Server::start(dir.path(), &claude_script(), &codex, &env).await;
    let (pruned, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{pruned}");
    assert_eq!(pruned["result"]["take_uses_saved_patch"], true, "{pruned}");
    let original_take = pruned["result"]["take"].as_array().unwrap();
    assert!(original_take[0].as_str().unwrap().contains("old state"));
    server.close().await;

    let moved = dir.path().join("author's ‘draft’ $notes");
    std::fs::rename(&state, &moved).unwrap();
    let env = [("SECONDO_STATE_DIR", moved.to_str().unwrap())];
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &env).await;
    let (relocated, is_error, _) = server
        .call("secondo_job_result", json!({"job_id": id}))
        .await;
    assert!(!is_error, "{relocated}");
    assert_eq!(relocated["warnings"], pruned["warnings"]);
    let result = &relocated["result"];
    assert_eq!(result["branch"], pruned["result"]["branch"]);
    assert_eq!(result["commit"], pruned["result"]["commit"]);
    let take = result["take"].as_array().unwrap();
    assert_ne!(
        take, original_take,
        "take still points at the old state directory"
    );
    let command = take[0].as_str().unwrap();
    let (resource, _) = server
        .request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{id}/result")}),
        )
        .await;
    let envelope: Value =
        serde_json::from_str(resource["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(envelope["result"], *result);
    let patch = moved.join("jobs").join(id).join("diff.patch");
    let (diff, _) = server
        .request("resources/read", json!({"uri": result["diff"]}))
        .await;
    assert_eq!(
        diff["contents"][0]["text"],
        std::fs::read_to_string(&patch).unwrap()
    );
    git(&work, &["apply", "--check", patch.to_str().unwrap()]);

    #[cfg(unix)]
    let output = std::process::Command::new("/bin/sh")
        .args(["-c", command])
        .current_dir(&subdir)
        .output()
        .unwrap();
    #[cfg(windows)]
    let output = std::process::Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "& ([scriptblock]::Create($env:SECONDO_TEST_PRUNED_APPLY)); exit $LASTEXITCODE",
        ])
        .env("SECONDO_TEST_PRUNED_APPLY", command)
        .current_dir(&subdir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{command}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(work.join("notes.txt")).unwrap(),
        "applied\n"
    );
    assert_eq!(take.len(), 2, "{result}");
    let note = result["take_note"].as_str().unwrap();
    assert!(
        note.contains("snapshot of your uncommitted changes"),
        "{note}"
    );
    #[cfg(unix)]
    assert!(
        note.contains("first command in a POSIX shell and the second in PowerShell"),
        "{note}"
    );
    #[cfg(windows)]
    assert!(
        note.contains("first command in PowerShell and the second in a POSIX shell"),
        "{note}"
    );
    server.close().await;
}

#[tokio::test]
async fn cleanup_finds_the_repository_after_its_linked_worktree_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let linked = dir.path().join("linked");
    git(
        &work,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat",
            linked.to_str().unwrap(),
        ],
    );
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=changed\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (mut envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "t", "workspace": linked}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    let id = envelope["job"]["id"].as_str().unwrap().to_string();
    let reference = result_ref(&envelope["result"], &id);
    let recorded = envelope["result"]["repository"].as_str().unwrap();
    assert_eq!(
        std::fs::canonicalize(recorded).unwrap(),
        std::fs::canonicalize(work.join(".git")).unwrap()
    );
    server.close().await;
    git(
        &work,
        &["worktree", "remove", "-f", linked.to_str().unwrap()],
    );

    // The result's ref is in the repository, not the removed checkout.
    let commit = envelope["result"]["commit"].as_str().unwrap().to_string();
    assert_eq!(git(&work, &["rev-parse", &reference]).trim(), commit);

    // A result an earlier version put on a branch: cleanup looks for the
    // branch in the repository, deletes nothing, and once the branch is
    // gone the stored result stops offering it.
    let branch = format!("secondo/{id}");
    git(&work, &["branch", &branch, &commit]);
    envelope["result"]["branch"] = json!(branch);
    for field in ["ref", "collection", "recovery"] {
        envelope["result"].as_object_mut().unwrap().remove(field);
    }
    let state = dir.path().join("state");
    rusqlite::Connection::open(state.join("state.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET envelope = ?1 WHERE id = ?2",
            [envelope.to_string(), id.clone()],
        )
        .unwrap();
    let sup = secondo_core::Supervisor::open(secondo_core::SupervisorConfig::new(state)).unwrap();
    let report = sup.cleanup_with(Some(Duration::ZERO), Duration::ZERO);
    assert_eq!(report.branches_deleted, 0, "{report:?}");
    assert_eq!(report.branches_kept, 1, "{report:?}");
    assert_eq!(git(&work, &["rev-parse", &branch]).trim(), commit);
    git(&work, &["branch", "-D", &branch]);
    let report = sup.cleanup_with(Some(Duration::ZERO), Duration::ZERO);
    assert_eq!(report.branches_deleted, 0, "{report:?}");
    let stored = sup.record(&id).unwrap().envelope.unwrap();
    let result = stored.result.as_ref().unwrap();
    assert!(result["branch"].is_null(), "{result}");
    assert!(
        result["take"][0].as_str().unwrap().contains("diff.patch"),
        "{result}"
    );
    assert!(
        stored
            .warnings
            .iter()
            .any(|w| w.contains("no longer exists")),
        "{stored:?}"
    );
}

#[tokio::test]
async fn delegate_copies_what_worktreeinclude_lists() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(
        work.join(".gitignore"),
        ".env\nnode_modules/\n*.log\ncache\\[1\\].dat\ntarget\n",
    )
    .unwrap();
    git(&work, &["add", ".gitignore"]);
    git(&work, &["commit", "-q", "-m", "ignore"]);
    std::fs::write(
        work.join(".worktreeinclude"),
        ".env\nnode_modules/\nsub/*.log\nloose.txt\ncache\\[1\\].dat\n:target\n",
    )
    .unwrap();
    // A copied name is a path, not a pattern: it must not hide the
    // `cache1.dat` the run makes.
    std::fs::write(work.join("cache[1].dat"), "copied\n").unwrap();
    std::fs::write(work.join(".env"), "TOKEN=fake-but-long-enough\n").unwrap();
    std::fs::create_dir_all(work.join("node_modules/pkg")).unwrap();
    std::fs::write(
        work.join("node_modules/pkg/index.js"),
        "module.exports = 1;\n",
    )
    .unwrap();
    std::fs::write(work.join("node_modules/top.js"), "top\n").unwrap();
    std::fs::create_dir_all(work.join("sub")).unwrap();
    std::fs::write(work.join("sub/run.log"), "a log line, long enough\n").unwrap();
    std::fs::write(work.join("top.log"), "not listed\n").unwrap();
    // Listed but not ignored by git: skipped with a warning.
    std::fs::write(work.join("loose.txt"), "loose\n").unwrap();
    // A leading `:` is a name, not pathspec magic: `:target` is not
    // ignored even though a `target` rule would be.
    #[cfg(unix)]
    std::fs::write(work.join(":target"), "colon\n").unwrap();
    // A dangling link the file matches is named, not dropped.
    #[cfg(unix)]
    std::os::unix::fs::symlink("gone", work.join("sub/stale.log")).unwrap();
    let codex = format!(
        "#version codex-cli 0.177.4\n#copy .env=seen-env.txt\n#copy node_modules/pkg/index.js=seen-pkg.txt\n#copy sub/run.log=seen-log.txt\n#copy node_modules/top.js=seen-top.txt\n#write cache1.dat=made by the run\n{CODEX_FIXTURE}"
    );
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "t", "workspace": work, "worktree_copy": ["node_modules/pkg"], "include_uncommitted": false}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    let branch = envelope["result"]["ref"].as_str().unwrap();
    assert_eq!(
        git(&work, &["show", &format!("{branch}:cache1.dat")]),
        "made by the run\n"
    );
    // The run saw the copies: it wrote their content to new names, which
    // are put back to the base because they hold a copy's content (#307).
    let files = envelope["result"]["changed_files"].to_string();
    let put_back = envelope["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w.as_str())
        .find(|w| w.starts_with("put back to the base"))
        .unwrap_or_default()
        .to_string();
    for seen in ["seen-env.txt", "seen-pkg.txt", "seen-log.txt"] {
        assert!(put_back.contains(seen), "{envelope}");
        assert!(!files.contains(seen), "{envelope}");
    }
    assert!(!put_back.contains("seen-top"), "{envelope}");
    assert!(
        !files.contains("node_modules") && !files.contains("top.log"),
        "{envelope}"
    );
    let warnings = envelope["warnings"].to_string();
    // No worktree_copy names these: the warnings name their source (#313).
    assert!(
        !warnings.contains("worktree_copy `loose.txt`"),
        "{warnings}"
    );
    assert!(
        warnings.contains(".worktreeinclude match `loose.txt` is not ignored"),
        "{warnings}"
    );
    #[cfg(unix)]
    {
        assert!(
            warnings.contains(".worktreeinclude match `:target` is not ignored"),
            "{warnings}"
        );
        assert!(
            warnings.contains(
                ".worktreeinclude match `sub/stale.log` was not copied: it does not resolve"
            ),
            "{warnings}"
        );
    }
    // worktree_copy names `node_modules/pkg`, inside the `node_modules/`
    // match: the asked-for path wins and the match is skipped, said so.
    assert!(
        warnings.contains(".worktreeinclude match `node_modules` was not copied because worktree_copy names a path inside it"),
        "{warnings}"
    );
    assert!(!files.contains("seen-top"), "{envelope}");
    {}

    // Turned off, nothing from .worktreeinclude is copied.
    std::fs::write(
        dir.path().join("config.toml"),
        "[delegate]\nworktree_include = false\n",
    )
    .unwrap();
    let (envelope, is_error, _) = server
        .call("secondo_delegate", json!({"task": "t", "workspace": work}))
        .await;
    assert!(!is_error, "{envelope}");
    let warnings = envelope["warnings"].to_string();
    assert!(!warnings.contains("loose.txt"), "{warnings}");
    assert!(
        envelope["result"]["branch"].is_null()
            || !envelope["result"]["changed_files"]
                .to_string()
                .contains("seen-env"),
        "{envelope}"
    );
    server.close().await;
}

#[tokio::test]
async fn delegate_copies_ignored_paths_into_the_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(work.join(".gitignore"), ".env\nnode_modules/\n").unwrap();
    git(&work, &["add", ".gitignore"]);
    git(&work, &["commit", "-q", "-m", "ignore"]);
    std::fs::write(work.join(".env"), "TOKEN=fake-but-long-enough\n").unwrap();
    std::fs::create_dir_all(work.join("node_modules/pkg")).unwrap();
    std::fs::write(
        work.join("node_modules/pkg/index.js"),
        "module.exports = 1;\n",
    )
    .unwrap();
    std::fs::write(work.join("fresh.txt"), "untracked\n").unwrap();
    // A link to a directory, copied as is, is not something the run made.
    #[cfg(unix)]
    std::os::unix::fs::symlink("pkg", work.join("node_modules/alias")).unwrap();
    // The run copies what it sees into tracked files, so the branch shows it.
    let codex = format!(
        "#version codex-cli 0.177.4\n#copy .env=seen-env.txt\n#copy node_modules/pkg/index.js=seen-pkg.txt\n#write node_modules/pkg/extra.js=made by the run\n#write .gitignore=# emptied by the run\n{CODEX_FIXTURE}"
    );
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;

    // Escaping paths are refused before anything runs.
    for bad in ["../outside", "/etc/hosts", ".git/config", ""] {
        let (envelope, is_error, _) = server
            .call(
                "secondo_delegate",
                json!({"task": "t", "workspace": work, "worktree_copy": [bad]}),
            )
            .await;
        assert!(is_error, "{bad}: {envelope}");
        assert_eq!(
            envelope["error"]["code"], "invalid_argument",
            "{bad}: {envelope}"
        );
    }

    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({
                "task": "use the env",
                "workspace": work,
                "worktree_copy": [".env", "./node_modules/", "notes.txt", "absent", "fresh.txt"],
            }),
        )
        .await;
    assert!(!is_error, "{envelope}");
    let files = envelope["result"]["changed_files"].to_string();
    // Copies of ignored paths never reach the branch, under their own
    // names or, holding the same content, under others (#307).
    assert!(
        !files.contains(".env\"") && !files.contains("node_modules"),
        "{envelope}"
    );
    assert!(
        !files.contains("seen-env.txt") && !files.contains("seen-pkg.txt"),
        "{envelope}"
    );
    let warnings = envelope["warnings"].to_string();
    assert!(
        warnings.contains("put back to the base 2 file(s)")
            && warnings.contains("seen-env.txt")
            && warnings.contains("seen-pkg.txt"),
        "{warnings}"
    );
    assert!(
        warnings.contains("`notes.txt` is not ignored"),
        "{warnings}"
    );
    assert!(warnings.contains("`absent` does not exist"), "{warnings}");
    // An untracked file is in the worktree already.
    assert!(
        warnings.contains(
            "`fresh.txt` is not ignored at the job's base commit; it is in the worktree already"
        ),
        "{warnings}"
    );
    // A file the run made under a copied path is named, not the copies.
    assert!(
        warnings.contains("left out 1 file(s) the run created or changed under worktree_copy paths (compared with the workspace now), which never go in the commit: node_modules/pkg/extra.js"),
        "{warnings}"
    );
    // The run emptied .gitignore; the copies still stay out of the commit.
    assert!(files.contains(".gitignore"), "{envelope}");
    assert_eq!(
        envelope["result"]["worktree_copy"],
        json!([
            ".env",
            "./node_modules/",
            "notes.txt",
            "absent",
            "fresh.txt"
        ]),
        "{envelope}"
    );

    // A continuation copies the same paths again without being told. (The
    // job above unignored .env, so start one that keeps .gitignore.)
    std::fs::write(
        dir.path().join("secondo-fake-codex.script"),
        format!("#version codex-cli 0.177.4\n#write notes.txt=first\n{CODEX_FIXTURE}"),
    )
    .unwrap();
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "first", "workspace": work, "worktree_copy": [".env"]}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    let first_id = envelope["job"]["id"].as_str().unwrap().to_string();
    std::fs::write(
        dir.path().join("secondo-fake-codex.script"),
        format!("#version codex-cli 0.177.4\n#copy .env=seen-again.txt\n{CODEX_FIXTURE}"),
    )
    .unwrap();
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "again", "continue_from": first_id}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    // The copy was there: the run wrote its content to a new name, which
    // is put back to the base (#307).
    assert!(
        envelope["warnings"].to_string().contains("seen-again.txt"),
        "{envelope}"
    );
    let stdin = server.file("secondo-fake-codex.stdin").unwrap();
    assert!(
        stdin.contains("These ignored paths, relative to the repository root, were copied in from the workspace: .env."),
        "{stdin}"
    );

    // From a base whose .gitignore does not ignore .env, it is not copied.
    let first = git(&work, &["rev-list", "--max-parents=0", "HEAD"]);
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "t", "workspace": work, "base": first.trim(), "worktree_copy": [".env"]}),
        )
        .await;
    assert!(!is_error, "{envelope}");
    let warnings = envelope["warnings"].to_string();
    assert!(
        warnings.contains("`.env` is not ignored at the job's base"),
        "{warnings}"
    );
    assert!(
        !envelope["result"]["changed_files"]
            .to_string()
            .contains("seen-env"),
        "{envelope}"
    );
    server.close().await;
}

#[tokio::test]
async fn a_timed_out_delegate_still_lists_its_commands() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let started = CODEX_FIXTURE
        .lines()
        .find(|l| l.contains("item.started"))
        .unwrap();
    let codex = format!("#version codex-cli 0.177.4\n{started}\n#hang\n");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (envelope, _, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "t", "workspace": work, "timeout_seconds": 2, "wait_seconds": 30}),
        )
        .await;
    assert_eq!(envelope["error"]["code"], "job_timeout", "{envelope}");
    let commands = &envelope["result"]["commands"];
    assert_eq!(
        commands[0]["command"], "/bin/zsh -lc 'cat notes.txt'",
        "{envelope}"
    );
    assert_eq!(commands[0]["status"], "unknown", "{envelope}");
    server.close().await;
}

#[tokio::test]
async fn a_continuation_that_saved_no_session_leaves_the_chain_open() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=first pass\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (first, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "first", "workspace": work}),
        )
        .await;
    assert!(!is_error, "{first}");
    let first_id = first["job"]["id"].as_str().unwrap().to_string();

    // The continuation fails before the backend reports a session.
    let script = dir.path().join("secondo-fake-codex.script");
    std::fs::write(
        &script,
        "#version codex-cli 0.177.4\n#stderr Error: something broke\n#exit 3\n",
    )
    .unwrap();
    let (failed, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "again", "continue_from": first_id}),
        )
        .await;
    assert!(is_error, "{failed}");
    let failed_id = failed["job"]["id"].as_str().unwrap().to_string();

    // It cannot be continued, and points back at the job it continued.
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "t", "continue_from": failed_id}),
        )
        .await;
    assert!(is_error, "{envelope}");
    assert_eq!(envelope["error"]["code"], "session_not_found", "{envelope}");
    assert_eq!(
        envelope["error"]["next_step"]["arguments"]["continue_from"],
        first_id.as_str(),
        "{envelope}"
    );

    // The earlier job can still be continued.
    std::fs::write(
        &script,
        format!("#version codex-cli 0.177.4\n#write notes.txt=second pass\n{CODEX_FIXTURE}"),
    )
    .unwrap();
    let (second, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "again", "continue_from": first_id}),
        )
        .await;
    assert!(!is_error, "{second}");
    assert_eq!(second["result"]["continued_from"], first_id.as_str());
    server.close().await;
}

#[tokio::test]
async fn a_retry_without_a_session_starts_from_the_collected_commit() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n#write first.txt=first edit\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (initial, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "add a file", "include_uncommitted": false}),
        )
        .await;
    assert!(!is_error, "{initial}");
    let script = dir.path().join("secondo-fake-codex.script");
    std::fs::write(
        &script,
        "#version codex-cli 0.177.4\n#write saved.txt=partial edit\n#exit 3\n",
    )
    .unwrap();
    let (failed, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "add a second file", "continue_from": initial["job"]["id"]}),
        )
        .await;
    assert!(is_error, "{failed}");
    assert!(failed["job"]["session"].is_null(), "{failed}");
    let commit = failed["result"]["commit"].as_str().unwrap();
    let branch = failed["result"]["ref"].as_str().unwrap();
    assert_eq!(
        git(&work, &["show", &format!("{commit}:saved.txt")]),
        "partial edit\n"
    );

    // The follow-up should use the collected commit even if its branch moved.
    git(&work, &["branch", "-f", branch, "HEAD"]);
    let (refused, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "use the saved edit", "continue_from": failed["job"]["id"]}),
        )
        .await;
    assert!(is_error, "{refused}");
    assert_eq!(refused["error"]["code"], "session_not_found");
    let retry = &refused["error"]["next_step"]["arguments"];
    assert_eq!(retry["base"], commit, "{refused}");
    assert_eq!(retry["from_job"], failed["job"]["id"]);
    assert!(retry.get("continue_from").is_none(), "{retry}");

    std::fs::write(
        &script,
        format!("#version codex-cli 0.177.4\n#copy saved.txt=seen.txt\n{CODEX_FIXTURE}"),
    )
    .unwrap();
    let (retried, is_error, _) = server.call("secondo_delegate", retry.clone()).await;
    assert!(!is_error, "{retried}");
    assert_eq!(retried["result"]["base"], commit);
    assert_eq!(retried["result"]["changed_files"], json!(["seen.txt"]));
    let retried_commit = retried["result"]["commit"].as_str().unwrap();
    assert_eq!(
        git(&work, &["show", &format!("{retried_commit}:seen.txt")]),
        "partial edit\n"
    );
    server.close().await;
}

#[tokio::test]
async fn continuing_a_job_whose_commit_is_gone_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=first pass\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (first, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "first", "workspace": work}),
        )
        .await;
    assert!(!is_error, "{first}");
    let first_id = first["job"]["id"].as_str().unwrap().to_string();
    // What deleting the result's ref and a gc lead to.
    expire_result(&work, &first["result"]);

    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "again", "continue_from": first_id}),
        )
        .await;
    assert!(is_error, "{envelope}");
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("no longer in the repository") && !message.contains("base"),
        "{message}"
    );
    let step = &envelope["error"]["next_step"];
    assert_eq!(step["tool"], "secondo_job_result", "{envelope}");
    assert_eq!(step["arguments"], json!({"job_id": first_id}));
    let (recovered, is_error, _) = server
        .call(step["tool"].as_str().unwrap(), step["arguments"].clone())
        .await;
    assert!(!is_error, "{recovered}");
    assert_eq!(
        recovered["result"]["take_uses_saved_patch"], true,
        "{recovered}"
    );

    let patch = dir
        .path()
        .join("state")
        .join("jobs")
        .join(&first_id)
        .join("diff.patch");
    std::fs::remove_file(patch).unwrap();
    let (without_patch, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "again", "continue_from": first_id}),
        )
        .await;
    assert!(is_error, "{without_patch}");
    let step = &without_patch["error"]["next_step"];
    assert_eq!(step["tool"], "secondo_delegate", "{without_patch}");
    assert!(
        step["arguments"]["continue_from"].is_null(),
        "{without_patch}"
    );
    server.close().await;
}

#[tokio::test]
async fn continuation_reports_an_expired_commit_after_the_branch_moves() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=first pass\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (first, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "edit the note", "include_uncommitted": false}),
        )
        .await;
    assert!(!is_error, "{first}");
    let id = first["job"]["id"].as_str().unwrap();
    let branch = first["result"]["ref"].as_str().unwrap();
    let base = first["result"]["base"].as_str().unwrap();
    let commit = first["result"]["commit"].as_str().unwrap();
    assert_eq!(git(&work, &["rev-parse", branch]).trim(), commit);

    git(&work, &["update-ref", branch, base]);
    git(&work, &["reflog", "expire", "--expire=now", "--all"]);
    git(&work, &["gc", "-q", "--prune=now"]);
    assert_eq!(git(&work, &["rev-parse", branch]).trim(), base);

    let (rejected, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "continue the edit", "continue_from": id}),
        )
        .await;
    assert!(is_error, "{rejected}");
    assert_eq!(rejected["error"]["code"], "invalid_argument", "{rejected}");
    let message = rejected["error"]["message"].as_str().unwrap();
    assert!(
        message.contains(&format!(
            "commit {}) is no longer in the repository. Retrieve the saved patch",
            &commit[..12]
        )),
        "{message}"
    );
    server.close().await;
}

#[tokio::test]
async fn retrying_a_stale_delegate_points_to_the_latest_job_in_the_chain() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let script = dir.path().join("secondo-fake-codex.script");
    let mut chain = Vec::new();
    for path in ["first.txt", "second.txt", "third.txt"] {
        std::fs::write(
            &script,
            format!("#version codex-cli 0.177.4\n#write {path}=delegate edit\n{CODEX_FIXTURE}"),
        )
        .unwrap();
        let task = format!("add {path}");
        let args = match chain.last() {
            Some(previous) => json!({"task": task, "continue_from": previous}),
            None => json!({"task": task, "backend": "codex", "include_uncommitted": false}),
        };
        let (job, is_error, _) = server.call("secondo_delegate", args).await;
        assert!(!is_error, "{job}");
        assert_eq!(job["result"]["changed_files"], json!([path]), "{job}");
        chain.push(job["job"]["id"].as_str().unwrap().to_owned());
    }

    let (rejected, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "add a fourth file", "continue_from": chain[0]}),
        )
        .await;
    assert!(is_error, "{rejected}");
    let retry = &rejected["error"]["next_step"];
    assert_eq!(retry["tool"], "secondo_delegate", "{rejected}");
    assert_eq!(retry["arguments"]["continue_from"], chain[2], "{rejected}");

    std::fs::write(
        &script,
        format!("#version codex-cli 0.177.4\n#write fourth.txt=continued edit\n{CODEX_FIXTURE}"),
    )
    .unwrap();
    let (continued, is_error, _) = server
        .call("secondo_delegate", retry["arguments"].clone())
        .await;
    assert!(!is_error, "{continued}");
    assert_eq!(continued["result"]["continued_from"], chain[2]);
    assert_eq!(continued["result"]["changed_files"], json!(["fourth.txt"]));
    server.close().await;
}

/// `path` as a continuation prompt names it.
fn resolved(path: &Path) -> std::path::PathBuf {
    if cfg!(unix) {
        std::fs::canonicalize(path).unwrap()
    } else {
        path.to_path_buf()
    }
}

#[tokio::test]
async fn verification_only_continuations_point_to_the_latest_take_job() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=first pass\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (first, is_error, _) = server
        .call("secondo_delegate", json!({"task": "edit the note"}))
        .await;
    assert!(!is_error, "{first}");
    let first_id = first["job"]["id"].as_str().unwrap();

    let script = dir.path().join("secondo-fake-codex.script");
    std::fs::write(
        &script,
        format!("#version codex-cli 0.177.4\n#write report.txt=second pass\n{CODEX_FIXTURE}"),
    )
    .unwrap();
    let (changed, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "add a report", "continue_from": first_id}),
        )
        .await;
    assert!(!is_error, "{changed}");
    let changed_id = changed["job"]["id"].as_str().unwrap();
    let take = changed["result"]["take"][0].as_str().unwrap();
    assert!(
        take.contains(first["result"]["base"].as_str().unwrap()),
        "{take}"
    );

    std::fs::write(&script, codex_script()).unwrap();
    let mut previous = changed_id.to_string();
    let expected = format!(
        "This continuation made no new changes. Call `secondo_job_result` with `job_id` set to `{changed_id}` for the earlier take instructions."
    );
    for task in ["verify the edits", "verify again"] {
        let (verified, is_error, _) = server
            .call(
                "secondo_delegate",
                json!({"task": task, "continue_from": previous}),
            )
            .await;
        assert!(!is_error, "{verified}");
        let result = &verified["result"];
        assert_eq!(result["continued_from"], previous);
        assert_eq!(result["base"], changed["result"]["commit"]);
        assert_eq!(result["changed_files"], json!([]));
        assert!(
            result["branch"].is_null() && result["diff"].is_null(),
            "{result}"
        );
        assert!(result["take"].is_null(), "{result}");
        assert_eq!(result["take_note"], expected, "{result}");
        previous = verified["job"]["id"].as_str().unwrap().to_string();
    }
    let (reply, _) = server
        .request(
            "tools/call",
            json!({"name": "secondo_job_result", "arguments": {"job_id": previous}}),
        )
        .await;
    let text = reply["content"][0]["text"].as_str().unwrap();
    assert!(text.contains(&expected), "{text}");
    assert_eq!(
        std::fs::read_to_string(work.join("notes.txt")).unwrap(),
        "The answer is 42.\n"
    );
    assert!(!work.join("report.txt").exists());
    server.close().await;

    // Once the commit is gone, the note still points at the job that
    // has the take, and that job offers its saved patch.
    expire_result(&work, &changed["result"]);
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
    let (stored, _, _) = server
        .call("secondo_job_result", json!({"job_id": previous}))
        .await;
    assert_eq!(stored["result"]["take_note"], expected, "{stored}");
    let (earlier, _, _) = server
        .call("secondo_job_result", json!({"job_id": changed_id}))
        .await;
    assert!(
        earlier["result"]["take"][0]
            .as_str()
            .unwrap()
            .contains("diff.patch"),
        "{earlier}"
    );
    server.close().await;
}

#[tokio::test]
async fn a_net_empty_delegate_chain_has_no_take_command() {
    for (include_uncommitted, original) in [(true, "The answer is 42."), (false, "draft")] {
        let dir = tempfile::tempdir().unwrap();
        let work = work_repo(dir.path());
        let codex =
            format!("#version codex-cli 0.177.4\n#write notes.txt=first pass\n{CODEX_FIXTURE}");
        let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
        let (first, is_error, _) = server
            .call(
                "secondo_delegate",
                json!({"task": "first", "include_uncommitted": include_uncommitted}),
            )
            .await;
        assert!(!is_error, "{first}");
        let first_id = first["job"]["id"].as_str().unwrap();
        assert!(first["result"]["take"].is_array(), "{first}");

        std::fs::write(
            dir.path().join("secondo-fake-codex.script"),
            format!("#version codex-cli 0.177.4\n#write notes.txt={original}\n{CODEX_FIXTURE}"),
        )
        .unwrap();
        let (undo, is_error, _) = server
            .call(
                "secondo_delegate",
                json!({"task": "undo the first pass", "continue_from": first_id}),
            )
            .await;
        assert!(!is_error, "{undo}");
        let result = &undo["result"];
        let branch = result["ref"].as_str().unwrap();
        let base = first["result"]["base"].as_str().unwrap();
        assert_eq!(
            git(&work, &["rev-parse", &format!("{branch}^{{tree}}")]),
            git(&work, &["rev-parse", &format!("{base}^{{tree}}")]),
        );
        assert_eq!(result["base"], first["result"]["commit"]);
        assert_eq!(result["changed_files"], json!(["notes.txt"]));
        let (resource, _) = server
            .request("resources/read", json!({"uri": result["diff"]}))
            .await;
        let diff = resource["contents"][0]["text"].as_str().unwrap();
        assert!(diff.contains(&format!("\n+{original}\n")), "{diff}");
        let note = "The delegate chain has no net changes to apply against its starting tree.";
        assert!(
            result["take"].is_null(),
            "a net-empty chain offered a take command: {result}"
        );
        assert_eq!(result["take_note"], note);
        assert_eq!(
            std::fs::read_to_string(work.join("notes.txt")).unwrap(),
            "The answer is 42.\n"
        );
        std::fs::write(dir.path().join("secondo-fake-codex.script"), codex_script()).unwrap();
        let (checked, is_error, _) = server
            .call(
                "secondo_delegate",
                json!({"task": "verify the original was restored", "continue_from": undo["job"]["id"]}),
            )
            .await;
        assert!(!is_error, "{checked}");
        assert!(checked["result"]["take"].is_null(), "{checked}");
        assert_eq!(checked["result"]["take_note"], note, "{checked}");
        server.close().await;

        // Expiring the commits must preserve the cumulative no-op.
        git(&work, &["update-ref", "-d", branch]);
        expire_result(&work, &first["result"]);
        let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;
        let (stored, _, _) = server
            .call("secondo_job_result", json!({"job_id": undo["job"]["id"]}))
            .await;
        assert!(stored["result"]["take"].is_null(), "{stored}");
        assert_eq!(stored["result"]["take_note"], note, "{stored}");
        server.close().await;
    }
}

#[tokio::test]
async fn delegate_text_handoff_survives_worktree_removal() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=first pass\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (first, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "first", "include_uncommitted": false}),
        )
        .await;
    assert!(!is_error, "{first}");
    let first_id = first["job"]["id"].as_str().unwrap();
    let worktree = dir.path().join("state").join("worktrees").join(first_id);
    let root = resolved(worktree.parent().unwrap()).join(first_id);
    let root = root.to_str().unwrap().replace('\\', "/");
    let target = format!("{root}/notes.txt:2");
    let file_url = if cfg!(windows) { "file:///" } else { "file://" };
    let other = format!("{file_url}{}/other%20file.txt#L3", root.replace(' ', "%20"));
    let sibling = format!("{root}-other/notes.txt:2");
    let example = format!("[example](<{root}/example.txt>)");
    let answer = format!(
        "Updated [the note](<{target}>), [more notes](<{other}>), and [docs](https://example.com/notes). \
         Left [the other tree](<{sibling}>) and `{example}`."
    );
    let final_event = json!({"type": "item.completed", "item": {
        "id": "item_5", "type": "agent_message", "text": answer, "phase": "final_answer"
    }});
    let codex = CODEX_FIXTURE
        .lines()
        .map(|line| {
            if line.contains("final_answer") {
                final_event.to_string()
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(
        dir.path().join("secondo-fake-codex.script"),
        format!(
            "#version codex-cli 0.177.4\n#write notes.txt=second pass\n#write other file.txt=more\n{codex}"
        ),
    )
    .unwrap();
    let (reply, _) = server
        .request(
            "tools/call",
            json!({"name": "secondo_delegate", "arguments": {
                "task": "second", "continue_from": first_id
            }}),
        )
        .await;
    assert_eq!(reply["structuredContent"]["ok"], true, "{reply}");
    assert!(!worktree.exists(), "{worktree:?}");
    let envelope = &reply["structuredContent"];
    let result = &envelope["result"];
    assert_eq!(result["answer"], answer, "{result}");
    let branch = result["ref"].as_str().unwrap();
    let text = reply["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains(&format!("`notes.txt:2` on `{branch}`")),
        "{text}"
    );
    assert!(text.contains("`other file.txt#L3`"), "{text}");
    assert!(!text.contains(&target), "{text}");
    assert!(!text.contains(&other), "{text}");
    assert!(text.contains("[docs](https://example.com/notes)"), "{text}");
    assert!(
        text.contains(&format!("[the other tree](<{sibling}>)")),
        "{text}"
    );
    assert!(text.contains(&format!("`{example}`")), "{text}");
    assert!(
        text.contains(&format!(
            "Commit: `{}` (ref `{branch}`)",
            result["commit"].as_str().unwrap()
        )),
        "{text}"
    );
    assert!(!text.contains("Branch:"), "{text}");
    assert!(
        text.contains(&format!(
            "Diff since job `{first_id}`: `{}`",
            result["diff"].as_str().unwrap()
        )),
        "{text}"
    );
    assert!(text.contains("apply the whole delegate chain"), "{text}");
    let take = result["take"].as_array().unwrap();
    assert_eq!(take.len(), 2, "{result}");
    for command in take {
        assert!(text.contains(command.as_str().unwrap()), "{text}");
    }

    let id = &envelope["job"]["id"];
    let (collected, _) = server
        .request(
            "tools/call",
            json!({"name": "secondo_job_result", "arguments": {"job_id": id}}),
        )
        .await;
    assert_eq!(collected["content"], reply["content"]);
    assert_eq!(collected["structuredContent"], *envelope);

    expire_result(&work, result);
    let (pruned, _) = server
        .request(
            "tools/call",
            json!({"name": "secondo_job_result", "arguments": {"job_id": id}}),
        )
        .await;
    let result = &pruned["structuredContent"]["result"];
    assert_eq!(result["take_uses_saved_patch"], true, "{pruned}");
    assert_eq!(result["answer"], answer, "{result}");
    let text = pruned["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("`notes.txt:2`"), "{text}");
    assert!(!text.contains(&target), "{text}");
    assert!(
        !text.contains("Branch:") && !text.contains(branch),
        "{text}"
    );
    assert!(
        text.contains(&format!("Diff since job `{first_id}`:")),
        "{text}"
    );
    assert!(
        text.contains("apply this continuation's saved patch"),
        "{text}"
    );
    assert!(
        text.contains(result["take_note"].as_str().unwrap()),
        "{text}"
    );
    assert!(text.contains(result["take"][0].as_str().unwrap()), "{text}");

    let patch = dir
        .path()
        .join("state/jobs")
        .join(id.as_str().unwrap())
        .join("diff.patch");
    let backup = patch.with_extension("backup");
    std::fs::rename(&patch, &backup).unwrap();
    let (missing, _) = server
        .request(
            "tools/call",
            json!({"name": "secondo_job_result", "arguments": {"job_id": id}}),
        )
        .await;
    let missing_envelope = &missing["structuredContent"];
    let missing_result = &missing_envelope["result"];
    assert_eq!(missing_envelope["ok"], true, "{missing}");
    assert!(missing_result["take"].is_null(), "{missing}");
    assert!(missing_result["take_note"].is_null(), "{missing}");
    assert!(missing_result["diff"].is_null(), "{missing}");
    assert!(
        missing_result.get("take_uses_saved_patch").is_none(),
        "{missing}"
    );
    let text = missing["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("saved patch is unavailable"), "{text}");
    assert!(text.contains("collected commit is missing"), "{text}");
    assert!(!text.contains(branch), "{text}");
    assert!(!text.contains("take the diff instead"), "{text}");
    assert!(
        !text.contains("apply this continuation's saved patch"),
        "{text}"
    );
    let (resource, _) = server
        .request(
            "resources/read",
            json!({"uri": format!("secondo://jobs/{}/result", id.as_str().unwrap())}),
        )
        .await;
    let envelope: Value =
        serde_json::from_str(resource["contents"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(envelope, *missing_envelope);

    std::fs::rename(backup, patch).unwrap();
    let (restored, _) = server
        .request(
            "tools/call",
            json!({"name": "secondo_job_result", "arguments": {"job_id": id}}),
        )
        .await;
    assert_eq!(restored, pruned);
    server.close().await;
}

#[tokio::test]
async fn delegate_text_resolves_working_directory_links() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let before_package = git(&work, &["rev-parse", "HEAD"]);
    let package = work.join("nested package");
    std::fs::create_dir(&package).unwrap();
    std::fs::write(package.join("notes.txt"), "package draft\n").unwrap();
    git(&work, &["add", "nested package"]);
    git(&work, &["commit", "-q", "-m", "package"]);

    let untouched = "[docs](https://example.com/$PWD/notes.txt), \
                     [outside](<$PWD/../notes.txt>), and `[example](<$PWD/notes.txt>)`.";
    let answer = format!(
        "Updated [note](<$PWD/notes.txt:1>) and [same note](<${{PWD}}/notes.txt#L1>). {untouched}"
    );
    let event =
        json!({"type": "result", "subtype": "success", "is_error": false, "result": answer});
    let claude = format!("#version 2.1.353 (Claude Code)\n#write notes.txt=delegated\n{event}\n");
    let mut server = Server::start(dir.path(), &claude, &codex_script(), &[]).await;
    // An older base can lack the requested package. The backend then runs
    // at the root of its worktree, even though the caller is in a subdirectory.
    for (workspace, base, subdir, path) in [
        (&work, "HEAD", "", "notes.txt"),
        (
            &package,
            "HEAD",
            "nested package",
            "nested package/notes.txt",
        ),
        (&package, before_package.trim(), "", "notes.txt"),
    ] {
        let (reply, _) = server
            .request(
                "tools/call",
                json!({"name": "secondo_delegate", "arguments": {
                    "task": "edit the note", "backend": "claude", "workspace": workspace,
                    "include_uncommitted": false, "base": base
                }}),
            )
            .await;
        let envelope = &reply["structuredContent"];
        assert_eq!(envelope["ok"], true, "{reply}");
        assert_eq!(envelope["result"]["answer"], answer);
        assert_eq!(envelope["result"]["worktree_subdir"], subdir);
        assert_eq!(envelope["result"]["changed_files"], json!([path]));
        let branch = envelope["result"]["ref"].as_str().unwrap();
        let text = reply["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains(&format!("`{path}:1` on `{branch}`")),
            "{text}"
        );
        assert!(
            text.contains(&format!("`{path}#L1` on `{branch}`")),
            "{text}"
        );
        assert!(text.contains(untouched), "{text}");
        assert_eq!(worktrees_left(dir.path()), 0);

        let (collected, _) = server
            .request(
                "tools/call",
                json!({"name": "secondo_job_result", "arguments": {"job_id": envelope["job"]["id"]}}),
            )
            .await;
        assert_eq!(collected["content"], reply["content"]);
        assert_eq!(collected["structuredContent"], *envelope);
    }
    server.close().await;
}

#[tokio::test]
async fn delegate_continues_an_earlier_delegate_on_its_branch() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n#write notes.txt=first pass\n{CODEX_FIXTURE}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (first, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "first", "workspace": work}),
        )
        .await;
    assert!(!is_error, "{first}");
    let first_id = first["job"]["id"].as_str().unwrap().to_string();
    let first_branch = result_ref(&first["result"], &first_id);
    let thread = first["job"]["session"]["provider_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        !server
            .file("secondo-fake-codex.args")
            .unwrap()
            .contains("--ephemeral"),
        "delegate sessions are kept"
    );

    // Arguments that do not fit a continuation are refused before it runs.
    for (args, why) in [
        (
            json!({"task": "t", "continue_from": first_id, "base": "HEAD"}),
            "base",
        ),
        (
            json!({"task": "t", "continue_from": first_id, "backend": "claude"}),
            "codex",
        ),
        (json!({"task": "t", "continue_from": "not-a-job"}), "j-"),
    ] {
        let (envelope, is_error, _) = server.call("secondo_delegate", args).await;
        assert!(is_error, "{envelope}");
        assert_eq!(envelope["error"]["code"], "invalid_argument", "{envelope}");
        assert!(
            envelope["error"]["message"].to_string().contains(why),
            "{envelope}"
        );
    }
    // A live claim on the earlier job's worktree path: being continued.
    let claim = dir
        .path()
        .join("state/worktrees")
        .join(format!("{first_id}.claim"));
    std::fs::write(&claim, "j-starting").unwrap();
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "t", "continue_from": first_id}),
        )
        .await;
    assert!(
        is_error && envelope["error"]["message"].to_string().contains("already"),
        "{envelope}"
    );
    std::fs::remove_file(&claim).unwrap();
    // A leftover directory there, without a claim, is cleared.
    let leftover = dir.path().join("state/worktrees").join(&first_id);
    std::fs::create_dir_all(&leftover).unwrap();

    std::fs::write(
        dir.path().join("secondo-fake-codex.script"),
        format!("#version codex-cli 0.177.4\n#write notes.txt=second pass\n{CODEX_FIXTURE}"),
    )
    .unwrap();
    let (second, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "again", "continue_from": first_id}),
        )
        .await;
    assert!(!is_error, "{second}");
    let args = server.file("secondo-fake-codex.args").unwrap();
    assert!(args.contains("resume") && args.contains(&thread), "{args}");
    let result = &second["result"];
    assert_eq!(result["continued_from"], first_id.as_str());
    assert_eq!(result["base"], first["result"]["commit"], "{result}");
    let second_branch = result["ref"].as_str().unwrap();
    // The new branch sits on top of the earlier one.
    git(
        &work,
        &["merge-base", "--is-ancestor", &first_branch, second_branch],
    );
    assert_eq!(
        git(&work, &["show", &format!("{second_branch}:notes.txt")]),
        "second pass\n"
    );
    // `take` starts where the first job started.
    let take = result["take"].to_string();
    assert!(
        take.contains(first["result"]["base"].as_str().unwrap()),
        "{take}"
    );
    let stdin = server.file("secondo-fake-codex.stdin").unwrap();
    assert!(
        stdin.contains(&format!(
            "your working directory is {}",
            // Resolved on Unix, as the backend reports it (#345).
            resolved(dir.path())
                .join("state")
                .join("worktrees")
                .join(&first_id)
                .display()
        )) && !stdin.contains("secondo job"),
        "{stdin}"
    );
    assert_eq!(worktrees_left(dir.path()), 0);
    let second_id = second["job"]["id"].as_str().unwrap().to_string();

    // The first job now has a continuation: continue that one instead.
    let (envelope, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "t", "continue_from": first_id}),
        )
        .await;
    assert!(is_error, "{envelope}");
    assert_eq!(
        envelope["error"]["next_step"]["arguments"]["continue_from"],
        second_id.as_str()
    );

    // A chain: the third job works at the first job's path and its `take`
    // still starts where the first job started.
    std::fs::write(
        dir.path().join("secondo-fake-codex.script"),
        format!("#version codex-cli 0.177.4\n#write notes.txt=third pass\n{CODEX_FIXTURE}"),
    )
    .unwrap();
    let (third, is_error, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "more", "continue_from": second_id}),
        )
        .await;
    assert!(!is_error, "{third}");
    assert_eq!(third["result"]["chain_root"], first_id.as_str());
    let take = third["result"]["take"].to_string();
    assert!(
        take.contains(first["result"]["base"].as_str().unwrap()),
        "{take}"
    );
    // Ask cannot resume a delegate session.
    let (envelope, is_error, _) = server
        .call(
            "secondo_ask",
            json!({"question": "q", "continue_from": second_id}),
        )
        .await;
    assert!(
        is_error
            && envelope["error"]["message"]
                .to_string()
                .contains("secondo_delegate"),
        "{envelope}"
    );

    // While a continuation runs at the earlier job's path, cleanup leaves
    // that worktree alone even though the earlier job is long finished.
    std::fs::write(
        dir.path().join("secondo-fake-codex.script"),
        "#version codex-cli 0.177.4\n#hang\n",
    )
    .unwrap();
    let (running, _, _) = server
        .call(
            "secondo_delegate",
            json!({"task": "slow", "continue_from": third["job"]["id"], "wait_seconds": 0}),
        )
        .await;
    let running_id = running["job"]["id"].as_str().unwrap().to_string();
    let path = dir.path().join("state/worktrees").join(&first_id);
    for _ in 0..50 {
        if path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(path.exists());
    let sup = secondo_core::Supervisor::open(secondo_core::SupervisorConfig::new(
        dir.path().join("state"),
    ))
    .unwrap();
    let report = sup.cleanup_with(None, Duration::ZERO);
    assert_eq!(report.worktrees_removed, 0, "{report:?}");
    assert!(path.exists());
    let (cancelled, _, _) = server
        .call("secondo_job_cancel", json!({"job_id": running_id}))
        .await;
    assert_eq!(cancelled["job"]["state"], "cancelled", "{cancelled}");
    server.close().await;
}

#[tokio::test]
async fn the_review_git_read_tools_read_committed_history_only() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(work.join("notes.txt"), "The answer is 42.\n").unwrap();
    git(&work, &["add", "notes.txt"]);
    git(&work, &["commit", "-q", "-m", "second"]);
    let root = work.display().to_string();
    let outside = dir.path().join("outside.txt");
    std::fs::write(&outside, "CANARY outside\n").unwrap();
    let diff = dir.path().join("diff.patch");
    std::fs::write(&diff, "+The answer is 42.\n").unwrap();
    let diff_arg = diff.display().to_string();
    let mut server = Server::start(
        dir.path(),
        &claude_script(),
        &codex_script(),
        &[
            ("TEST_GIT_READS_ROOT", root.as_str()),
            ("TEST_GIT_READS_FILE", diff_arg.as_str()),
        ],
    )
    .await;
    // Each tool by name (tests/coverage.rs looks for these calls).
    for (_, is_error, _) in [
        server.call("log", json!({})).await,
        server.call("show", json!({"rev": "HEAD"})).await,
        server.call("blame", json!({"path": "notes.txt"})).await,
        server.call("diff", json!({"from": "HEAD~1"})).await,
        server.call("read", json!({"path": "notes.txt"})).await,
        server.call("grep", json!({"pattern": "answer"})).await,
        server.call("glob", json!({"pattern": "*.txt"})).await,
    ] {
        assert!(!is_error);
    }
    let text = |result: &Value| {
        result["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string()
    };
    for (tool, args) in [
        ("log", json!({"oneline": true})),
        ("show", json!({"rev": "HEAD", "stat": true})),
        ("blame", json!({"path": "notes.txt"})),
        ("diff", json!({"from": "HEAD~1"})),
        ("read", json!({"path": "notes.txt"})),
        ("read", json!({"path": diff_arg})),
        ("grep", json!({"pattern": "answer"})),
        ("glob", json!({"pattern": "*.txt"})),
    ] {
        let (result, _) = server
            .request("tools/call", json!({"name": tool, "arguments": args}))
            .await;
        assert!(
            text(&result).contains(match tool {
                "log" => "second",
                "show" => "notes.txt",
                "blame" | "read" | "grep" => "42",
                "glob" => "notes.txt",
                _ => "+The answer is 42.",
            }),
            "{tool}: {result}"
        );
    }
    // Raw options and paths outside the repository are refused, and a
    // refused call writes nothing.
    for (tool, args) in [
        ("diff", json!({"from": "--output=out.txt"})),
        ("blame", json!({"path": "/etc/hosts"})),
        ("log", json!({"paths": ["../x"]})),
        ("log", json!({"args": ["--output=out.txt"]})),
        // The file tools stay in the snapshot and the diff (#363).
        ("read", json!({"path": outside.display().to_string()})),
        ("read", json!({"path": "../outside.txt"})),
        ("grep", json!({"pattern": "CANARY", "path": "../"})),
        (
            "glob",
            json!({"pattern": "*", "path": dir.path().display().to_string()}),
        ),
    ] {
        let response = server
            .raw_request("tools/call", json!({"name": tool, "arguments": args}))
            .await;
        let refused = response.get("error").is_some() || response["result"]["isError"] == true;
        assert!(refused, "{tool}: {response}");
    }
    assert!(!work.join("out.txt").exists());
    assert_eq!(git(&work, &["status", "--porcelain"]).trim(), "");
    server.close().await;
}

#[tokio::test]
async fn a_dismissed_finding_is_not_raised_again_until_undone() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n{CODEX_REVIEW}");
    let mut server = Server::start(dir.path(), &claude_script(), &codex, &[]).await;
    let (first, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(!is_error, "{first}");
    let job = first["job"]["id"].as_str().unwrap().to_string();
    assert_eq!(first["result"]["findings"][0]["id"], "f-1");

    // Refused: no reason, an ID the job does not have, an unknown job.
    for (args, code) in [
        (
            json!({"job_id": job, "finding_ids": ["f-1"]}),
            "invalid_argument",
        ),
        (
            json!({"job_id": job, "finding_ids": ["f-9"], "reason": "known"}),
            "invalid_argument",
        ),
        (
            json!({"job_id": "j-nope", "finding_ids": ["f-1"], "reason": "known"}),
            "job_not_found",
        ),
    ] {
        let (out, is_error, _) = server.call("secondo_dismiss", args).await;
        assert!(is_error, "{out}");
        assert_eq!(out["error"]["code"], code, "{out}");
    }

    let (out, is_error, _) = server
        .call(
            "secondo_dismiss",
            json!({"job_id": job, "finding_ids": ["f-1"], "reason": "not_relevant",
                   "note": "the note is a test fixture"}),
        )
        .await;
    assert!(!is_error, "{out}");
    assert_eq!(out["changed"], json!(["f-1"]));
    assert_eq!(out["dismissals"][0]["file"], "notes.txt");
    assert_eq!(out["dismissals"][0]["reason"], "not_relevant");

    // The next review moves the matching finding to `dismissed`.
    let (second, _, _) = server.call("secondo_review", json!({})).await;
    assert_eq!(second["result"]["findings"], json!([]), "{second}");
    assert_eq!(second["result"]["verdict"], "approve");
    assert_eq!(second["result"]["backend_verdict"], "needs_attention");
    let dismissed = &second["result"]["dismissed"][0];
    assert_eq!(dismissed["id"], "d-1");
    assert_eq!(dismissed["dismissed_as"], "not_relevant");
    assert_eq!(dismissed["dismissal_note"], "the note is a test fixture");
    assert!(
        second["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("matched earlier dismissals")),
        "{second}"
    );

    // Undo by the dismissed finding's ID; the review after raises it again.
    let second_job = second["job"]["id"].as_str().unwrap().to_string();
    let (out, is_error, _) = server
        .call(
            "secondo_dismiss",
            json!({"job_id": second_job, "finding_ids": ["d-1"], "undo": true}),
        )
        .await;
    assert!(!is_error, "{out}");
    assert_eq!(out["changed"], json!(["d-1"]));
    assert_eq!(out["dismissals"], json!([]));
    let (third, _, _) = server.call("secondo_review", json!({})).await;
    assert_eq!(third["result"]["findings"][0]["id"], "f-1", "{third}");
    assert!(third["result"].get("dismissed").is_none());
    server.close().await;
}

#[tokio::test]
async fn backends_reports_selection_unavailable_with_invalid_config() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(dir.path().join("config.toml"), "backends = [\"claude\"]\n").unwrap();
    let claude_dir = dir.path().join("claude-home").display().to_string();
    let mut server = Server::start(
        dir.path(),
        &claude_script(),
        &codex_script(),
        &[("CLAUDE_CONFIG_DIR", &claude_dir)],
    )
    .await;

    let (valid, is_error, _) = server.call("secondo_backends", json!({})).await;
    assert!(!is_error, "{valid}");
    assert_eq!(
        valid["selection"]["default"]["backend"], "claude",
        "{valid}"
    );

    std::fs::write(work.join(".secondo.toml"), "wait_seconds = [\n").unwrap();
    let (blocked, is_error, _) = server.call("secondo_backends", json!({})).await;
    assert!(!is_error, "{blocked}");
    let backends = blocked["backends"].as_array().unwrap();
    assert_eq!(backends.len(), 2, "{blocked}");
    assert!(
        backends.iter().all(|backend| backend["installed"] == true),
        "{blocked}"
    );
    assert_eq!(blocked["selection"]["strategy"], "unavailable", "{blocked}");
    assert!(
        blocked["selection"]["default"]["backend"].is_null(),
        "{blocked}"
    );
    let reason = blocked["selection"]["default"]["reason"].as_str().unwrap();
    assert!(reason.contains(".secondo.toml"), "{reason}");
    server.close().await;
}

#[tokio::test]
async fn backends_pins_a_project_to_one_provider() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    // Codex native review is configured, but the project allows Claude only.
    std::fs::write(
        work.join(".secondo.toml"),
        "backends = [\"claude\"]\n[review]\nnative = true\n",
    )
    .unwrap();
    let claude = format!("#version 2.1.353 (Claude Code)\n{CLAUDE_REVIEW}");
    let codex = format!("#version codex-cli 0.177.4\n{CODEX_NATIVE}");
    let mut server = Server::start(dir.path(), &claude, &codex, &[]).await;

    let (out, _, _) = server.call("secondo_backends", json!({})).await;
    let selection = &out["selection"];
    assert_eq!(selection["allowed"], json!(["claude"]), "{out}");
    assert!(
        selection["allowed_by"]
            .as_str()
            .unwrap()
            .ends_with(".secondo.toml")
    );
    assert_eq!(selection["strategy"], "list_order");
    assert_eq!(selection["default"]["backend"], "claude", "{out}");

    // No backend named: Claude Code runs, and native is skipped.
    let (envelope, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["backend"], "claude");
    // Naming Codex, or asking for native, is refused with the file named.
    for args in [
        json!({"backend": "codex"}),
        json!({"native": true}),
        json!({"native": true, "backend": "codex"}),
    ] {
        let native = args.get("native").is_some();
        let (envelope, is_error, _) = server.call("secondo_review", args).await;
        assert!(is_error, "{envelope}");
        assert_eq!(envelope["error"]["code"], "invalid_argument");
        let message = envelope["error"]["message"].as_str().unwrap();
        assert!(message.contains("allows only claude"), "{message}");
        assert!(message.contains(".secondo.toml"), "{message}");
        let leave_out = if native {
            "leave out `native`"
        } else {
            "leave out `backend`"
        };
        assert!(message.contains(leave_out), "{message}");
    }
    server.close().await;
}

#[tokio::test]
async fn a_pinned_backend_that_is_missing_is_reported_as_missing() {
    let dir = tempfile::tempdir().unwrap();
    let work = work_repo(dir.path());
    std::fs::write(
        work.join(".secondo.toml"),
        "backends = [\"claude\"]\n[review]\nnative = true\n",
    )
    .unwrap();
    let missing = dir.path().join("no-claude").display().to_string();
    let mut server = Server::start(
        dir.path(),
        &claude_script(),
        &codex_script(),
        &[("SECONDO_CLAUDE_BIN", missing.as_str())],
    )
    .await;
    let (envelope, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(is_error, "{envelope}");
    assert_eq!(envelope["error"]["code"], "backend_missing", "{envelope}");
    server.close().await;
}

#[tokio::test]
async fn backends_explains_generic_client_defaults_and_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let claude_dir = dir.path().join("claude-home").display().to_string();
    let mut server = Server::start(
        dir.path(),
        &claude_script(),
        &codex_script(),
        &[("CLAUDE_CONFIG_DIR", &claude_dir)],
    )
    .await;

    let (initial, is_error, _) = server.call("secondo_backends", json!({})).await;
    assert!(!is_error, "{initial}");
    let default = &initial["selection"]["default"];
    assert_eq!(default["backend"], "codex", "{default}");
    let reason = default["reason"].as_str().unwrap();
    assert!(reason.contains("client provider is unknown"), "{reason:?}");
    assert!(reason.contains("Codex before Claude Code"), "{reason:?}");

    std::fs::write(
        dir.path().join("secondo-fake-codex.script"),
        format!("#version codex-cli 0.177.4\n#signed-out\n{CODEX_FIXTURE}"),
    )
    .unwrap();
    let (fallback, is_error, _) = server.call("secondo_backends", json!({})).await;
    assert!(!is_error, "{fallback}");
    let default = &fallback["selection"]["default"];
    assert_eq!(default["backend"], "claude", "{default}");
    let reason = default["reason"].as_str().unwrap();
    assert!(reason.contains("Codex before Claude Code"), "{reason:?}");
    assert!(reason.contains("codex is signed out"), "{reason:?}");
    server.close().await;
}

#[tokio::test]
async fn generic_client_mode_error_explains_a_working_retry() {
    let dir = tempfile::tempdir().unwrap();
    let mut server = Server::start(dir.path(), &claude_script(), &codex_script(), &[]).await;

    for mode in ["cross", "fresh"] {
        for input in [
            json!({"question": "Read the note", "mode": mode}),
            json!({"question": "Read the note", "mode": mode, "backend": "claude"}),
        ] {
            let (result, is_error, _) = server.call("secondo_ask", input).await;
            assert!(is_error, "{result}");
            assert_eq!(result["error"]["code"], "invalid_argument", "{result}");
            let message = result["error"]["message"].as_str().unwrap();
            assert!(message.contains("Omit `mode`."), "{message}");
            assert!(
                message.contains("name a provider with `backend`"),
                "{message}"
            );
        }
    }

    let (retried, is_error, _) = server
        .call(
            "secondo_ask",
            json!({"question": "Read the note", "backend": "claude"}),
        )
        .await;
    assert!(!is_error, "{retried}");
    assert_eq!(retried["job"]["state"], "completed", "{retried}");
    assert_eq!(retried["job"]["backend"], "claude", "{retried}");
    server.close().await;
}

#[tokio::test]
async fn a_signed_out_default_gives_way_to_the_host_provider() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let claude = format!("#version 2.1.353 (Claude Code)\n{CLAUDE_REVIEW}");
    let codex = format!("#version codex-cli 0.177.4\n#signed-out\n{CODEX_REVIEW}");
    // No Codex login: the default from a Claude Code host is Claude Code.
    let mut server = Server::start(
        dir.path(),
        &claude,
        &codex,
        &[("TEST_CLIENT_NAME", "claude-code")],
    )
    .await;
    let (out, _, _) = server.call("secondo_backends", json!({})).await;
    assert_eq!(out["selection"]["default"]["backend"], "claude", "{out}");
    assert!(
        out["selection"]["default"]["reason"]
            .as_str()
            .unwrap()
            .contains("codex is signed out"),
        "{out}"
    );
    let (envelope, is_error, _) = server.call("secondo_review", json!({})).await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["backend"], "claude");
    // The result says it was a fresh context and why Codex was passed over.
    assert_eq!(envelope["job"]["resolved"]["mode"], "fresh", "{envelope}");
    assert_eq!(
        envelope["job"]["resolved"]["skipped"],
        json!([{"backend": "codex", "reason": "signed_out"}])
    );
    // `mode: cross` leaves only Codex, which is signed out while Claude
    // can run: refused with the reason, not run signed out.
    let (envelope, is_error, _) = server
        .call("secondo_review", json!({"mode": "cross"}))
        .await;
    assert!(is_error, "{envelope}");
    let message = envelope["error"]["message"].as_str().unwrap();
    assert!(message.contains("codex is signed out"), "{message}");
    server.close().await;
}

#[tokio::test]
async fn mode_cross_records_a_different_provider() {
    let dir = tempfile::tempdir().unwrap();
    work_repo(dir.path());
    let codex = format!("#version codex-cli 0.177.4\n{CODEX_REVIEW}");
    let mut server = Server::start(
        dir.path(),
        &claude_script(),
        &codex,
        &[("TEST_CLIENT_NAME", "claude-code")],
    )
    .await;
    let (envelope, is_error, _) = server
        .call("secondo_review", json!({"mode": "cross"}))
        .await;
    assert!(!is_error, "{envelope}");
    assert_eq!(envelope["job"]["backend"], "codex");
    assert_eq!(envelope["job"]["resolved"]["mode"], "cross");
    assert!(envelope["job"]["resolved"].get("skipped").is_none());
    // Naming Codex with `mode: fresh` contradicts it.
    let (envelope, is_error, _) = server
        .call(
            "secondo_review",
            json!({"mode": "fresh", "backend": "codex"}),
        )
        .await;
    assert!(is_error, "{envelope}");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap()
            .contains("contradicts `mode`"),
        "{envelope}"
    );
    // With `native`, the message names `native`, not a `backend` the call
    // did not pass (#395).
    for args in [
        json!({"mode": "fresh", "native": true}),
        json!({"mode": "fresh", "native": true, "backend": "codex"}),
    ] {
        let (envelope, is_error, _) = server.call("secondo_review", args).await;
        assert!(is_error, "{envelope}");
        let message = envelope["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("`native` runs codex")
                && message.contains("contradicts `mode` fresh")
                && message.contains("leave out `mode`, or `native` and any `backend`"),
            "{message}"
        );
    }
    server.close().await;
}
