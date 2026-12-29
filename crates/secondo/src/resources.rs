//! MCP resources for a job's files, and one MCP prompt per verb, for hosts
//! that do not load the plugin.

use std::collections::HashMap;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::sync::Arc;

use secondo_core::{Envelope, ErrorInfo};
use tower_mcp::prompt::{Prompt, PromptBuilder};
use tower_mcp::protocol::{GetPromptResult, ReadResourceResult};
use tower_mcp::resource::{ResourceTemplate, ResourceTemplateBuilder};

use crate::serve::App;

/// The most of a log a resource returns: its last part.
const MAX_LOG_BYTES: u64 = 1024 * 1024;

/// The largest diff a resource returns. A larger one is an error: part of a
/// patch can still apply, so it must not pass for the whole.
const MAX_DIFF_BYTES: u64 = 1024 * 1024;

/// How a resource serves a job's file.
#[derive(Clone, Copy)]
enum Serve {
    /// The last [`MAX_LOG_BYTES`].
    Tail,
    /// The whole file: it is bounded when written and must stay valid JSON.
    Whole,
    /// A UTF-8 patch within [`MAX_DIFF_BYTES`].
    Diff,
}

fn mcp_error(e: ErrorInfo) -> tower_mcp::Error {
    let code = serde_json::to_value(e.code)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default();
    tower_mcp::Error::invalid_params(format!("{code}: {}", e.message))
}

fn job_id(vars: &HashMap<String, String>) -> Result<String, tower_mcp::Error> {
    vars.get("id")
        .cloned()
        .ok_or_else(|| tower_mcp::Error::invalid_params("missing job ID"))
}

/// The bounded log tail, or `None` if all retained bytes belong to a cut line.
fn log_tail(path: &std::path::Path) -> std::io::Result<Option<String>> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    // Include the byte before the cutoff. If it is a newline, dropping
    // through that newline preserves the whole first retained line.
    let start = len.saturating_sub(MAX_LOG_BYTES + 1);
    if start > 0 {
        file.seek(SeekFrom::Start(start))?;
    }
    let mut bytes = Vec::new();
    file.take(len - start).read_to_end(&mut bytes)?;
    let tail = if len > MAX_LOG_BYTES {
        bytes
            .splitn(2, |&byte| byte == b'\n')
            .nth(1)
            .filter(|tail| !tail.is_empty())
    } else {
        Some(bytes.as_slice())
    };
    Ok(tail.map(|bytes| String::from_utf8_lossy(bytes).into_owned()))
}

/// Read a complete UTF-8 patch, with one extra byte to detect oversized files
/// even if they grow during the read.
fn read_diff(
    path: &std::path::Path,
    id: &str,
    expected_size: Option<u64>,
) -> Result<String, tower_mcp::Error> {
    let io_error = |e: std::io::Error| tower_mcp::Error::internal(e.to_string());
    let patch_error = |reason| {
        tower_mcp::Error::invalid_params(format!(
            "the diff of job {id} {reason}. The complete saved patch is on the machine \
             running secondo at {}",
            path.display()
        ))
    };
    let mut file = std::fs::File::open(path).map_err(io_error)?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_DIFF_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    let actual_size = bytes.len() as u64;
    if let Some(expected) = expected_size {
        // Below the limit, validate what was read. Otherwise, the open
        // file's size distinguishes a large complete patch from a mismatch.
        let saved_size = if actual_size <= MAX_DIFF_BYTES {
            actual_size
        } else {
            file.metadata().map_err(io_error)?.len().max(actual_size)
        };
        if saved_size != expected {
            return Err(tower_mcp::Error::invalid_params(format!(
                "the saved diff of job {id} does not match its recorded size: expected {expected} bytes, \
                 found {saved_size}. Restore the saved patch at {} and retry",
                path.display()
            )));
        }
    }
    if actual_size > MAX_DIFF_BYTES {
        return Err(patch_error("exceeds the 1 MiB resource limit"));
    }
    String::from_utf8(bytes).map_err(|_| patch_error("contains invalid UTF-8"))
}

/// `secondo://jobs/{id}/result`, `.../log`, `.../diff` and `.../commands`.
pub fn templates(app: &Arc<App>) -> Vec<ResourceTemplate> {
    let result = {
        let app = Arc::clone(app);
        ResourceTemplateBuilder::new("secondo://jobs/{id}/result")
            .name("job-result")
            .title("Job result")
            .description(
                "A job's result envelope as JSON: the final one when it has finished, its \
                 current state while it runs.",
            )
            .mime_type("application/json")
            .handler(move |uri: String, vars: HashMap<String, String>| {
                let app = Arc::clone(&app);
                async move {
                    let id = job_id(&vars)?;
                    secondo_core::check_job_id(&id).map_err(mcp_error)?;
                    let sup = app.supervisor().map_err(mcp_error)?;
                    let record = sup.record(&id).map_err(mcp_error)?;
                    let envelope = record
                        .envelope
                        .unwrap_or_else(|| Envelope::running(record.info));
                    let envelope = sup.with_current_take(envelope).await;
                    let text = serde_json::to_string_pretty(&envelope)
                        .map_err(|e| tower_mcp::Error::internal(e.to_string()))?;
                    Ok(ReadResourceResult::text_with_mime(
                        uri,
                        text,
                        "application/json",
                    ))
                }
            })
    };
    let file = |name: &'static str,
                title: &'static str,
                file: &'static str,
                mime: &'static str,
                description: &'static str,
                serve: Serve| {
        let app = Arc::clone(app);
        ResourceTemplateBuilder::new(format!("secondo://jobs/{{id}}/{name}"))
            .name(format!("job-{name}"))
            .title(title)
            .description(description)
            .mime_type(mime)
            .handler(move |uri: String, vars: HashMap<String, String>| {
                let app = Arc::clone(&app);
                async move {
                    let id = job_id(&vars)?;
                    let sup = app.supervisor().map_err(mcp_error)?;
                    let Some((path, record)) =
                        sup.job_file_and_record(&id, file).map_err(mcp_error)?
                    else {
                        return Err(tower_mcp::Error::invalid_params(format!(
                            "job {id} has no {name}"
                        )));
                    };
                    let io_error = |e: std::io::Error| tower_mcp::Error::internal(e.to_string());
                    let text = match serve {
                        Serve::Tail => log_tail(&path).map_err(io_error)?.ok_or_else(|| {
                            tower_mcp::Error::invalid_params(format!(
                                "the log of job {id} has no complete line within the last 1 MiB. \
                                 The complete saved log is on the machine running secondo at {}",
                                path.display()
                            ))
                        })?,
                        Serve::Whole => std::fs::read_to_string(&path).map_err(io_error)?,
                        Serve::Diff => {
                            let result = record.envelope.and_then(|envelope| envelope.result);
                            if record.info.kind == "delegate" {
                                // Collection records the branch field (null in
                                // a result on a ref) even when nothing changed.
                                let Some(collected) = result
                                    .as_ref()
                                    .filter(|result| result.get("branch").is_some())
                                else {
                                    return Err(tower_mcp::Error::invalid_params(format!(
                                        "job {id} has no collected delegate diff"
                                    )));
                                };
                                if (collected["branch"].is_string() || collected["ref"].is_string())
                                    && collected["diff"].is_null()
                                    && collected["diff_bytes"].as_u64() == Some(0)
                                {
                                    return Err(tower_mcp::Error::invalid_params(format!(
                                        "the delegate patch for job {id} could not be saved"
                                    )));
                                }
                            }
                            let expected_size =
                                result.and_then(|result| match record.info.kind.as_str() {
                                    "delegate" => result["diff_bytes"].as_u64(),
                                    "review" | "challenge"
                                        if result["coverage"]["truncated"].as_bool()
                                            == Some(false) =>
                                    {
                                        result["coverage"]["diff_bytes"].as_u64()
                                    }
                                    _ => None,
                                });
                            read_diff(&path, &id, expected_size)?
                        }
                    };
                    Ok(ReadResourceResult::text_with_mime(uri, text, mime))
                }
            })
    };
    vec![
        result,
        file(
            "log",
            "Job log",
            "log.jsonl",
            "application/x-ndjson",
            "The last 1 MiB of a job's backend stdout, starting at a line boundary. \
             If discarding a cut line leaves no text, an error gives the saved log.jsonl path.",
            Serve::Tail,
        ),
        file(
            "diff",
            "Job diff",
            "diff.patch",
            "text/x-diff",
            "The diff a review job (or a challenge of git changes) read, or the change a delegate \
             job made. UTF-8 diffs up to 1 MiB are returned in full. An error for larger or \
             non-UTF-8 diffs gives the path to the saved diff.patch on the machine running secondo. \
             A delegate diff or uncapped review or challenge diff must match its recorded byte count, when known.",
            Serve::Diff,
        ),
        file(
            "commands",
            "Job commands",
            "commands.json",
            "application/json",
            "The shell commands a delegate job's backend ran, with exit codes where the CLI reports them.",
            Serve::Whole,
        ),
    ]
}

fn arg<'a>(args: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    args.get(name).map(|s| s.trim()).filter(|s| !s.is_empty())
}

/// A required argument: blank counts as missing.
fn required<'a>(args: &'a HashMap<String, String>, name: &str) -> Result<&'a str, String> {
    arg(args, name).ok_or_else(|| format!("missing required argument: {name}"))
}

/// The review targets `secondo_review` accepts.
const TARGETS: [&str; 4] = ["working_tree", "staged", "branch", "commit"];

fn ask_text(args: &HashMap<String, String>) -> Result<String, String> {
    let question = required(args, "question")?;
    Ok(format!(
        "Call the secondo_ask tool with question: {question}\n\
         Show its answer, and collect it with secondo_job_result if it is still running."
    ))
}

fn review_text(args: &HashMap<String, String>) -> Result<String, String> {
    let mut parts = Vec::new();
    let target = arg(args, "target");
    if let Some(t) = target {
        if !TARGETS.contains(&t) {
            return Err(format!(
                "unknown target `{t}`; use one of {}",
                TARGETS.join(", ")
            ));
        }
        parts.push(format!("target: {t}"));
    }
    let base = arg(args, "base");
    if target == Some("branch") && base.is_none() {
        return Err("target `branch` needs `base`".to_string());
    }
    if base.is_some() && target != Some("branch") {
        return Err("`base` is used only with target `branch`".to_string());
    }
    let commit = arg(args, "commit");
    if commit.is_some() && target != Some("commit") {
        return Err("`commit` is used only with target `commit`".to_string());
    }
    if let Some(b) = base {
        parts.push(format!("base: {b}"));
    }
    if let Some(c) = commit {
        parts.push(format!("commit: {c}"));
    }
    if let Some(f) = arg(args, "focus") {
        parts.push(format!("focus: {f}"));
    }
    let mut text = String::from("Call the secondo_review tool");
    if !parts.is_empty() {
        text.push_str(" with ");
        text.push_str(&parts.join(", "));
    }
    text.push_str(
        ".\nList its findings by severity. They are claims to check against the code, not \
         facts.",
    );
    Ok(text)
}

fn challenge_text(args: &HashMap<String, String>) -> Result<String, String> {
    let subject = required(args, "subject")?;
    let mut text = format!("Call the secondo_challenge tool with subject.text: {subject}");
    if let Some(f) = arg(args, "focus") {
        text.push_str(&format!("\nand focus: {f}"));
    }
    text.push_str("\nReport its strongest objections and say which ones hold up.");
    Ok(text)
}

fn delegate_text(args: &HashMap<String, String>) -> Result<String, String> {
    let task = required(args, "task")?;
    let mut text = format!("Call the secondo_delegate tool with task: {task}");
    if let Some(j) = arg(args, "from_job") {
        text.push_str(&format!("\nand from_job: {j}"));
    }
    if let Some(j) = arg(args, "continue_from") {
        text.push_str(&format!(
            "\nand continue_from: {j} (the change builds on that delegate job's branch)"
        ));
    }
    text.push_str(
        "\nThe change comes back on a branch and as a diff; nothing is applied. Check the diff, \
         say what changed and which commands ran, and leave applying it to the user. A \
         follow-up change can continue this job with continue_from and its job ID.",
    );
    Ok(text)
}

fn prompt_result(text: Result<String, String>) -> Result<GetPromptResult, tower_mcp::Error> {
    text.map(GetPromptResult::user_message)
        .map_err(tower_mcp::Error::invalid_params)
}

/// One prompt per verb.
pub fn prompts() -> Vec<Prompt> {
    vec![
        PromptBuilder::new("secondo_ask")
            .title("Ask another agent")
            .description("Ask the other coding agent a read-only question.")
            .required_arg("question", "The question")
            .handler(|args: HashMap<String, String>| async move { prompt_result(ask_text(&args)) })
            .build(),
        PromptBuilder::new("secondo_review")
            .title("Review changes")
            .description("Ask the other coding agent to review the current git changes.")
            .optional_arg("target", "working_tree (default), staged, branch or commit")
            .optional_arg("base", "The base ref for target branch")
            .optional_arg("commit", "The commit for target commit (default HEAD)")
            .optional_arg("focus", "What to look at hardest")
            .handler(
                |args: HashMap<String, String>| async move { prompt_result(review_text(&args)) },
            )
            .build(),
        PromptBuilder::new("secondo_challenge")
            .title("Challenge a plan")
            .description("Ask the other coding agent to argue against a plan or decision.")
            .required_arg("subject", "The plan, decision or claim, as text")
            .optional_arg("focus", "What to press on")
            .handler(
                |args: HashMap<String, String>| async move { prompt_result(challenge_text(&args)) },
            )
            .build(),
        PromptBuilder::new("secondo_delegate")
            .title("Delegate a change")
            .description(
                "Ask the other coding agent to make a change in a temporary worktree; it comes \
                 back as a branch and a diff.",
            )
            .required_arg("task", "What to change")
            .optional_arg(
                "from_job",
                "A finished job whose result to hand over, such as a review",
            )
            .optional_arg(
                "continue_from",
                "An earlier delegate job to continue, on top of its branch",
            )
            .handler(
                |args: HashMap<String, String>| async move { prompt_result(delegate_text(&args)) },
            )
            .build(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[test]
    fn a_file_is_read_whole_up_to_the_limit_and_not_past_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("diff.patch");
        let mut bytes = vec![b'a'; MAX_DIFF_BYTES as usize];
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(read_diff(&path, "j-test", None).unwrap().len(), bytes.len());

        bytes.push(b'a');
        std::fs::write(&path, &bytes).unwrap();
        let error = read_diff(&path, "j-test", None).unwrap_err();
        assert!(error.to_string().contains("1 MiB"), "{error}");
    }

    #[test]
    fn blank_required_arguments_are_missing() {
        let err = ask_text(&args(&[("question", "  ")])).unwrap_err();
        assert_eq!(err, "missing required argument: question");
        let err = challenge_text(&args(&[("subject", "\t")])).unwrap_err();
        assert_eq!(err, "missing required argument: subject");
        assert!(
            ask_text(&args(&[("question", "why?")]))
                .unwrap()
                .contains("why?")
        );
    }

    #[test]
    fn review_checks_target_and_passes_base_and_commit() {
        let err = review_text(&args(&[("target", "bogus")])).unwrap_err();
        assert!(
            err.contains("working_tree, staged, branch, commit"),
            "{err}"
        );
        let err = review_text(&args(&[("target", "branch")])).unwrap_err();
        assert!(err.contains("needs `base`"), "{err}");
        let text = review_text(&args(&[("target", "branch"), ("base", "main")])).unwrap();
        assert!(text.contains("target: branch, base: main"), "{text}");
        let text = review_text(&args(&[("target", "commit"), ("commit", "abc123")])).unwrap();
        assert!(text.contains("target: commit, commit: abc123"), "{text}");
        for bad in [
            &[("base", "main")][..],
            &[("target", "working_tree"), ("base", "main")][..],
            &[("target", "staged"), ("commit", "abc")][..],
        ] {
            assert!(review_text(&args(bad)).is_err(), "{bad:?}");
        }
        let text = review_text(&args(&[])).unwrap();
        assert!(
            text.starts_with("Call the secondo_review tool.\n"),
            "{text}"
        );
    }
}
