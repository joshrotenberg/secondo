//! Context handoff: `context_paths`, `from_job` and `continue_from`.

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use secondo_backends::BackendKind;
use secondo_core::{ErrorCode, ErrorInfo, JobState, NextStep, Supervisor};

use crate::serve::render_markdown;

/// Largest share of one file packed into a prompt.
pub(crate) const MAX_FILE_BYTES: usize = 256 * 1024;
/// Largest total of packed files in one prompt.
pub(crate) const MAX_TOTAL_BYTES: usize = 1024 * 1024;
/// Largest earlier result fed in with `from_job`.
pub(crate) const MAX_FROM_JOB_BYTES: usize = 64 * 1024;

/// Extra prompt text from the context arguments, and warnings about what
/// was left out.
#[derive(Debug, Default)]
pub(crate) struct Packed {
    pub text: String,
    pub warnings: Vec<String>,
}

impl Packed {
    /// The caller's `context` text followed by the packed sections, or
    /// `None` when there is nothing.
    pub(crate) fn with_context(&self, context: Option<&str>) -> Option<String> {
        let mut out = String::new();
        if let Some(c) = context.map(str::trim).filter(|c| !c.is_empty()) {
            out.push_str(c);
            out.push('\n');
        }
        if !self.text.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&self.text);
        }
        (!out.trim().is_empty()).then_some(out)
    }
}

/// Build the extra context for a call.
pub(crate) async fn pack(
    sup: &Supervisor,
    workspace: &Path,
    context_paths: Option<&[String]>,
    from_job: Option<&str>,
) -> Result<Packed, ErrorInfo> {
    let mut packed = Packed::default();
    if let Some(id) = from_job {
        packed.text.push_str(&from_job_text(sup, id).await?);
    }
    if let Some(paths) = context_paths.filter(|p| !p.is_empty()) {
        let (text, warnings) = pack_paths(workspace, paths)?;
        if !packed.text.is_empty() {
            packed.text.push('\n');
        }
        packed.text.push_str(&text);
        packed.warnings.extend(warnings);
    }
    Ok(packed)
}

/// An earlier job's result, rendered as it is shown to the host.
async fn from_job_text(sup: &Supervisor, id: &str) -> Result<String, ErrorInfo> {
    let record = sup.record(id)?;
    let Some(envelope) = record.envelope else {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            format!("job {id} is still running; collect it first"),
        )
        .next_step(NextStep::tool(
            "secondo_job_result",
            serde_json::json!({"job_id": id}),
        )));
    };
    let envelope = sup.with_current_take(envelope).await;
    let mut body = render_markdown(&envelope, Some(sup));
    if body.len() > MAX_FROM_JOB_BYTES {
        body.truncate(floor_char_boundary(&body, MAX_FROM_JOB_BYTES));
        body.push_str("\n[cut at 64 KiB]\n");
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Result of an earlier secondo job ({id}, {} on {}):\n",
        record.info.kind, record.info.backend
    );
    out.push_str(body.trim());
    out.push('\n');
    Ok(out)
}

/// Read files for the prompt. A path that does not exist is an error;
/// directories and binary files are skipped with a warning, long files are
/// cut, and files past the total limit are left out.
pub(crate) fn pack_paths(
    workspace: &Path,
    paths: &[String],
) -> Result<(String, Vec<String>), ErrorInfo> {
    let missing: Vec<&str> = paths
        .iter()
        .filter(|p| !resolve(workspace, p).exists())
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            format!(
                "`context_paths` not found in {}: {}",
                workspace.display(),
                missing.join(", ")
            ),
        ));
    }
    let mut text = String::from("Files from the asking agent:\n");
    let mut warnings = Vec::new();
    let mut total = 0usize;
    for p in paths {
        let full = resolve(workspace, p);
        if full.is_dir() {
            warnings.push(format!("context_paths: {p} is a directory; skipped"));
            continue;
        }
        if total >= MAX_TOTAL_BYTES {
            let warning = format!("context_paths: {p} left out; the files passed the 1 MiB total");
            let _ = writeln!(text, "\n[{warning}]");
            warnings.push(warning);
            continue;
        }
        let limit = MAX_FILE_BYTES.min(MAX_TOTAL_BYTES - total);
        let mut bytes = Vec::new();
        let read = std::fs::File::open(&full).and_then(|f| {
            f.take(u64::try_from(limit).unwrap_or(u64::MAX) + 1)
                .read_to_end(&mut bytes)
        });
        if let Err(e) = read {
            warnings.push(format!("context_paths: could not read {p}: {e}"));
            continue;
        }
        if bytes.iter().take(8192).any(|b| *b == 0) {
            warnings.push(format!("context_paths: {p} looks binary; skipped"));
            continue;
        }
        // Lossy decoding can expand invalid sequences, so cap the decoded text.
        let decoded = String::from_utf8_lossy(&bytes);
        let content = &decoded[..floor_char_boundary(&decoded, limit)];
        total += content.len();
        let _ = write!(text, "\n--- {p} ---\n{content}");
        if !content.ends_with('\n') {
            text.push('\n');
        }
        let _ = writeln!(text, "--- end of {p} ---");
        if content.len() < decoded.len() {
            let budget = if limit.is_multiple_of(1024) {
                format!("{} KiB", limit / 1024)
            } else {
                format!("{limit} bytes")
            };
            let warning = format!("context_paths: {p} was cut at {budget}");
            let _ = writeln!(text, "[{warning}]");
            warnings.push(warning);
        }
    }
    Ok((text, warnings))
}

fn resolve(workspace: &Path, p: &str) -> PathBuf {
    let path = Path::new(p);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        workspace.join(path)
    }
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// A backend session to resume.
#[derive(Debug)]
pub(crate) struct Resume {
    pub backend: BackendKind,
    pub session: String,
    /// The earlier job's workspace, when `continue_from` named a job.
    pub workspace: Option<PathBuf>,
}

/// Resolve `continue_from`: a secondo job ID (`j-...`) or a backend session
/// ID, which needs `backend`.
pub(crate) fn resolve_continue(
    sup: &Supervisor,
    continue_from: &str,
    requested: Option<BackendKind>,
    tool: &str,
) -> Result<Resume, ErrorInfo> {
    let id = continue_from.trim();
    let fresh = || NextStep::tool(tool, serde_json::json!({"continue_from": null}));
    // A fresh call that keeps the earlier job: its result as `from_job`,
    // run where and on what it ran.
    let fresh_from = |record: &secondo_core::db::JobRecord, base: Option<&str>| {
        let mut arguments = serde_json::json!({
            "continue_from": null,
            "from_job": record.info.id,
            "workspace": record.info.workspace,
            "backend": record.info.backend,
        });
        if let Some(base) = base {
            arguments["base"] = serde_json::json!(base);
        }
        NextStep::tool(tool, arguments)
    };
    if id.is_empty() {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`continue_from` is empty: give a secondo job ID (j-...) or a backend session ID, \
             or leave it out to start a new session",
        )
        .next_step(fresh()));
    }
    if id.starts_with("j-") {
        let record = sup.record(id)?;
        if record.info.state == JobState::Running {
            return Err(ErrorInfo::new(
                ErrorCode::InvalidArgument,
                format!("job {id} is still running; collect it first"),
            )
            .next_step(NextStep::tool(
                "secondo_job_result",
                serde_json::json!({"job_id": id}),
            )));
        }
        let backend = match record.info.backend.as_str() {
            "claude" => BackendKind::Claude,
            "codex" => BackendKind::Codex,
            other => {
                return Err(ErrorInfo::new(
                    ErrorCode::SessionNotFound,
                    format!("job {id} ran on `{other}`, which cannot be resumed"),
                ));
            }
        };
        if let Some(req) = requested
            && req != backend
        {
            return Err(ErrorInfo::new(
                ErrorCode::InvalidArgument,
                format!(
                    "job {id} ran on {}; it cannot be continued on {}",
                    backend.program(),
                    req.program()
                ),
            ));
        }
        if record.info.kind == "delegate" && tool != "secondo_delegate" {
            return Err(ErrorInfo::new(
                ErrorCode::InvalidArgument,
                format!(
                    "job {id} is a delegate job: continue it with secondo_delegate, or pass it as \
                     `from_job` to discuss its result"
                ),
            ));
        }
        let session = record
            .envelope
            .as_ref()
            .and_then(|e| e.job.as_ref())
            .and_then(|j| j.session.clone())
            .or(record.info.session.clone())
            .map(|s| s.provider_id);
        return match session {
            // The ID came from the backend's own output, and goes into
            // the next run's arguments like one the caller gave (#588).
            Some(session) if !secondo_backends::ask::valid_session_id(&session) => {
                Err(ErrorInfo::new(
                    ErrorCode::SessionNotFound,
                    format!(
                        "job {id} recorded a session ID that is not one a backend CLI emits, so \
                         it cannot be continued"
                    ),
                )
                .next_step(fresh_from(&record, None)))
            }
            Some(session) => Ok(Resume {
                backend,
                session,
                workspace: Some(PathBuf::from(&record.info.workspace)),
            }),
            None if record.info.kind == "delegate" => {
                let result = record.envelope.as_ref().and_then(|e| e.result.as_ref());
                let commit = result
                    .and_then(|r| r["commit"].as_str())
                    .and_then(|commit| {
                        secondo_core::git::resolve_commit(Path::new(&record.info.workspace), commit)
                    });
                let earlier = result.and_then(|r| r["continued_from"].as_str());
                let message = format!(
                    "job {id} ended before its backend saved a session, so it cannot be continued"
                );
                Err(if let Some(commit) = commit {
                    ErrorInfo::new(
                        ErrorCode::SessionNotFound,
                        format!("{message}. Start a fresh delegate job from its saved commit"),
                    )
                    .next_step(fresh_from(&record, Some(&commit)))
                } else if let Some(earlier) = earlier {
                    ErrorInfo::new(
                        ErrorCode::SessionNotFound,
                        format!("{message}; continue {earlier}, the job it continued, instead"),
                    )
                    .next_step(NextStep::tool(
                        tool,
                        serde_json::json!({"continue_from": earlier}),
                    ))
                } else {
                    ErrorInfo::new(ErrorCode::SessionNotFound, message)
                        .next_step(fresh_from(&record, None))
                })
            }
            None => Err(ErrorInfo::new(
                ErrorCode::SessionNotFound,
                format!(
                    "job {id} has no resumable session ({} jobs are not kept)",
                    record.info.kind
                ),
            )
            .next_step(fresh_from(&record, None))),
        };
    }
    // A raw session ID goes into the backend CLI's arguments. One that
    // starts with `-` would be read there as an option, which only
    // `extra_args` may pass, and only when the user config allows them
    // (#588). The value as given is checked, not the trimmed one: a
    // session ID with whitespace around it is not one a CLI emitted, and
    // is refused like any other that is not.
    if !secondo_backends::ask::valid_session_id(continue_from) {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`continue_from` is not a secondo job ID (j-...) or a backend session ID: a session \
             ID holds only ASCII letters, digits, `-` and `_`, starts with a letter or digit, \
             is at most 128 characters long, and has no whitespace around it",
        )
        .next_step(fresh()));
    }
    match requested {
        Some(backend) => Ok(Resume {
            backend,
            session: continue_from.to_string(),
            workspace: None,
        }),
        _ => Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "`continue_from` with a backend session ID needs `backend`; a secondo job ID (j-...) does not",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_text_and_skips_what_it_cannot_use() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.md"), "plan").unwrap();
        std::fs::write(dir.path().join("b.bin"), [0u8, 1, 2]).unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        std::fs::write(dir.path().join("big.txt"), "y".repeat(MAX_FILE_BYTES + 10)).unwrap();
        let paths: Vec<String> = ["a.md", "b.bin", "sub", "big.txt"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let (text, warnings) = pack_paths(dir.path(), &paths).unwrap();
        assert!(text.contains("--- a.md ---\nplan\n--- end of a.md ---"));
        assert!(!text.contains("b.bin ---"));
        assert!(text.len() < MAX_FILE_BYTES + 200);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("binary")));
        assert!(warnings.iter().any(|w| w.contains("directory")));
        assert!(warnings.iter().any(|w| w.contains("cut at 256 KiB")));
    }

    #[test]
    fn a_context_file_cut_preserves_utf8_boundaries() {
        let dir = tempfile::tempdir().unwrap();
        let prefix = "x".repeat(MAX_FILE_BYTES - 1);
        std::fs::write(dir.path().join("utf8.txt"), format!("{prefix}🦀")).unwrap();

        let (text, warnings) = pack_paths(dir.path(), &["utf8.txt".to_string()]).unwrap();
        let (_, file) = text.split_once("--- utf8.txt ---\n").unwrap();
        let (body, _) = file.split_once("\n--- end of utf8.txt ---").unwrap();
        assert_eq!(body.len(), prefix.len());
        assert!(body.chars().all(|character| character == 'x'));
        assert!(warnings.iter().any(|w| w.contains("cut at 256 KiB")));
    }

    #[test]
    fn context_file_limits_include_lossy_decoding() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = ["a.txt", "b.txt", "c.txt", "d.txt"];
        for name in legacy {
            std::fs::write(dir.path().join(name), vec![0xe9; MAX_FILE_BYTES]).unwrap();
        }
        std::fs::write(dir.path().join("last.txt"), "abcdef").unwrap();
        std::fs::write(dir.path().join("skipped.txt"), "skipped").unwrap();
        let paths = [
            "a.txt",
            "b.txt",
            "c.txt",
            "d.txt",
            "last.txt",
            "skipped.txt",
        ]
        .map(str::to_owned);

        let (text, warnings) = pack_paths(dir.path(), &paths).unwrap();
        let body = |name| {
            let (_, file) = text.split_once(&format!("--- {name} ---\n")).unwrap();
            file.split_once(&format!("\n--- end of {name} ---"))
                .unwrap()
                .0
        };
        let mut total = 0;
        for name in legacy {
            let content = body(name);
            assert_eq!(content.len(), MAX_FILE_BYTES - 1);
            assert!(content.chars().all(|character| character == '\u{fffd}'));
            total += content.len();
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains(&format!("{name} was cut")))
            );
        }
        assert_eq!(body("last.txt"), "abcd");
        assert_eq!(total + body("last.txt").len(), MAX_TOTAL_BYTES);
        assert!(!text.contains("--- skipped.txt ---"));
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("last.txt was cut at 4 bytes"))
        );
        assert!(warnings.iter().any(|w| w.contains("skipped.txt left out")));
    }

    #[test]
    fn missing_paths_are_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let e = pack_paths(dir.path(), &["nope.md".to_string()]).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument);
        assert!(e.message.contains("nope.md"));
    }

    #[test]
    fn context_and_packed_text_combine() {
        let p = Packed {
            text: "Files\n".into(),
            warnings: vec![],
        };
        assert_eq!(p.with_context(Some(" hint ")).unwrap(), "hint\n\nFiles\n");
        assert_eq!(Packed::default().with_context(Some("  ")), None);
    }
}
