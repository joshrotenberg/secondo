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

/// The last `max` bytes of a file, and whether it was cut.
fn tail(path: &std::path::Path, max: u64) -> std::io::Result<(String, bool)> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let cut = len > max;
    if cut {
        file.seek(SeekFrom::Start(len - max))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if cut {
        // Drop the partial first line.
        if let Some(i) = text.find('\n') {
            text.drain(..=i);
        }
    }
    Ok((text, cut))
}

/// `secondo://jobs/{id}/result`, `.../log` and `.../diff`.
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
                description: &'static str| {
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
                    let Some(path) = sup.job_file(&id, file).map_err(mcp_error)? else {
                        return Err(tower_mcp::Error::invalid_params(format!(
                            "job {id} has no {name}"
                        )));
                    };
                    let (text, _) = tail(&path, MAX_LOG_BYTES)
                        .map_err(|e| tower_mcp::Error::internal(e.to_string()))?;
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
            "The backend's raw output for a job, one JSON event per line; the last 1 MiB.",
        ),
        file(
            "diff",
            "Job diff",
            "diff.patch",
            "text/x-diff",
            "The diff a review job (or a challenge of git changes) read.",
        ),
    ]
}

fn arg<'a>(args: &'a HashMap<String, String>, name: &str) -> Option<&'a str> {
    args.get(name).map(|s| s.trim()).filter(|s| !s.is_empty())
}

/// One prompt per verb.
pub fn prompts() -> Vec<Prompt> {
    vec![
        PromptBuilder::new("secondo_ask")
            .title("Ask another agent")
            .description("Ask the other coding agent a read-only question.")
            .required_arg("question", "The question")
            .handler(|args: HashMap<String, String>| async move {
                let question = arg(&args, "question").unwrap_or("(no question given)");
                Ok(GetPromptResult::user_message(format!(
                    "Call the secondo_ask tool with question: {question}\n\
                     Show its answer, and collect it with secondo_job_result if it is still \
                     running."
                )))
            })
            .build(),
        PromptBuilder::new("secondo_review")
            .title("Review changes")
            .description("Ask the other coding agent to review the current git changes.")
            .optional_arg("target", "working_tree (default), staged, branch or commit")
            .optional_arg("focus", "What to look at hardest")
            .handler(|args: HashMap<String, String>| async move {
                let mut text = String::from("Call the secondo_review tool");
                let mut parts = Vec::new();
                if let Some(t) = arg(&args, "target") {
                    parts.push(format!("target: {t}"));
                }
                if let Some(f) = arg(&args, "focus") {
                    parts.push(format!("focus: {f}"));
                }
                if !parts.is_empty() {
                    text.push_str(" with ");
                    text.push_str(&parts.join(", "));
                }
                text.push_str(
                    ".\nList its findings by severity. They are claims to check against the \
                     code, not facts.",
                );
                Ok(GetPromptResult::user_message(text))
            })
            .build(),
        PromptBuilder::new("secondo_challenge")
            .title("Challenge a plan")
            .description("Ask the other coding agent to argue against a plan or decision.")
            .required_arg("subject", "The plan, decision or claim, as text")
            .optional_arg("focus", "What to press on")
            .handler(|args: HashMap<String, String>| async move {
                let subject = arg(&args, "subject").unwrap_or("(no subject given)");
                let mut text =
                    format!("Call the secondo_challenge tool with subject.text: {subject}");
                if let Some(f) = arg(&args, "focus") {
                    text.push_str(&format!("\nand focus: {f}"));
                }
                text.push_str("\nReport its strongest objections and say which ones hold up.");
                Ok(GetPromptResult::user_message(text))
            })
            .build(),
    ]
}
