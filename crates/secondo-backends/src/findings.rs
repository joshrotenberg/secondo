//! The findings schema shared by review and challenge, and the prompts that
//! ask for it.

use std::path::Path;

use serde_json::{Map, Value, json};

/// The JSON Schema a backend's structured output must match. It is written
/// for strict structured-output modes: every property is required and no
/// others are allowed, with `null` for an absent file or line.
pub fn schema(with_assumptions: bool) -> Value {
    let finding = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["severity", "confidence", "verified", "title", "file", "line_start", "line_end", "body", "recommendation", "repeats"],
        "properties": {
            "severity": {"type": "string", "enum": ["critical", "high", "medium", "low"]},
            "confidence": {"type": "number", "description": "0 to 1"},
            "verified": {"type": "boolean", "description": "true if you confirmed the problem from the code or its git history; false if you could not, so the asking agent checks it"},
            "title": {"type": "string"},
            "file": {"type": ["string", "null"], "description": "Path relative to the repository root"},
            "line_start": {"type": ["integer", "null"]},
            "line_end": {"type": ["integer", "null"]},
            "body": {"type": "string"},
            "recommendation": {"type": "string"},
            "repeats": {"type": ["string", "null"], "description": "The ID of an earlier dismissal this finding is the same problem as, from the list in the prompt; null otherwise"}
        }
    });
    let mut properties = json!({
        "verdict": {"type": "string", "enum": ["approve", "needs_attention", "block"]},
        "summary": {"type": "string"},
        "findings": {"type": "array", "items": finding}
    });
    let mut required = vec!["verdict", "summary", "findings"];
    if with_assumptions {
        properties["assumptions"] = json!({
            "type": "array",
            "items": {"type": "string"},
            "description": "Assumptions behind the subject that were tested, and what was found"
        });
        required.push("assumptions");
    } else {
        properties["coverage_gaps"] = json!({
            "type": ["array", "null"],
            "description": "Changed files you partly inspected or left unexamined, as your own report. Use [] when you report no gaps, or null when coverage is unknown.",
            "items": {
                "type": "object",
                "additionalProperties": false,
                "required": ["path", "status", "reason"],
                "properties": {
                    "path": {"type": "string", "description": "Path of the changed file relative to the repository root"},
                    "status": {"type": "string", "enum": ["partial", "unexamined"]},
                    "reason": {"type": "string", "description": "Briefly describe the gap and, when relevant, which part was skipped"}
                }
            }
        });
        required.push("coverage_gaps");
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": properties
    })
}

/// Files larger than this are not read to check line ranges.
const MAX_CHECK_BYTES: u64 = 16 * 1024 * 1024;

/// Check each finding's line range against the file it names under
/// `root`. A range that starts before line 1 or ends past the end of the
/// file is cleared, with a warning; models sometimes cite lines of the diff
/// file instead. Findings without lines, or naming files that do not exist
/// (deleted files, text challenges), are left alone.
pub fn check_lines(value: &mut Value, root: &Path) -> Vec<String> {
    let mut warnings = Vec::new();
    let Some(findings) = value.get_mut("findings").and_then(Value::as_array_mut) else {
        return warnings;
    };
    for f in findings {
        let Some(file) = f
            .get("file")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let start = f.get("line_start").and_then(Value::as_i64);
        let end = f.get("line_end").and_then(Value::as_i64).or(start);
        let Some(start) = start else {
            continue;
        };
        let path = root.join(file);
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_CHECK_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let lines = String::from_utf8_lossy(&bytes).lines().count() as i64;
        let end = end.unwrap_or(start);
        if start >= 1 && end >= start && end <= lines {
            continue;
        }
        let id = f
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        let range = if end == start {
            start.to_string()
        } else {
            format!("{start}-{end}")
        };
        warnings.push(format!(
            "finding {id} cited lines {range} of {file}, which has {lines} lines; its line numbers were removed"
        ));
        f["line_start"] = Value::Null;
        f["line_end"] = Value::Null;
    }
    warnings
}

/// The words of a title that carry meaning, lowercased.
fn title_words(title: &str) -> std::collections::BTreeSet<String> {
    title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 3)
        .map(str::to_lowercase)
        .collect()
}

/// Whether `finding` is the one `dismissal` records. Only findings that
/// name a file match. Either the fingerprint is the same, or the file is
/// the same and the title is the same (case and spacing ignored), or the
/// file and line range are the same and the titles share at least two
/// thirds of their words. A different problem at the same lines, or one
/// with a generic title elsewhere in the file, does not match. Word counts
/// cannot tell a reworded title from another problem ("Handle read errors",
/// "Handle write errors"), so a reworded repeat is matched by the
/// reviewer's `repeats` tag, in [`normalize`] (#366).
pub fn matches_dismissal(finding: &Map<String, Value>, fp: &str, dismissal: &Value) -> bool {
    let file = finding
        .get("file")
        .and_then(Value::as_str)
        .filter(|f| !f.is_empty());
    let Some(file) = file else {
        return false;
    };
    if dismissal.get("file").and_then(Value::as_str) != Some(file) {
        return false;
    }
    if dismissal.get("fingerprint").and_then(Value::as_str) == Some(fp) {
        return true;
    }
    let text = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or("").to_string();
    let (ours, theirs) = (text(finding.get("title")), text(dismissal.get("title")));
    let norm = |t: &str| {
        t.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase()
    };
    if !norm(&ours).is_empty() && norm(&ours) == norm(&theirs) {
        return true;
    }
    let lines = |v: &dyn Fn(&str) -> Option<i64>| (v("line_start"), v("line_end"));
    let same_lines = {
        let a = lines(&|k| finding.get(k).and_then(Value::as_i64));
        a.0.is_some() && a == lines(&|k| dismissal.get(k).and_then(Value::as_i64))
    };
    if !same_lines {
        return false;
    }
    let (a, b) = (title_words(&ours), title_words(&theirs));
    let shared = a.intersection(&b).count();
    let total = a.union(&b).count();
    total > 0 && shared * 3 >= total * 2
}

/// The most earlier dismissals listed in a review prompt, newest first.
const MAX_PROMPT_DISMISSALS: usize = 50;

/// The most characters of a dismissal's title, or of its note, in a prompt.
const MAX_PROMPT_TEXT: usize = 200;

/// How far, in lines, a tagged repeat may be from its dismissal (the code
/// around it may have moved).
const REPEAT_LINE_SLACK: i64 = 20;

/// Whether a finding tagged as repeating `dismissal` is near enough to it.
/// A dismissal with no lines matches anywhere in its file; one with lines
/// needs a finding with lines near them.
fn near_dismissal(finding: &Map<String, Value>, dismissal: &Value) -> bool {
    let line = |v: Option<&Value>| v.and_then(Value::as_i64);
    let Some(d_start) = line(dismissal.get("line_start")) else {
        return true;
    };
    let d_end = line(dismissal.get("line_end")).unwrap_or(d_start);
    let Some(f_start) = line(finding.get("line_start")) else {
        return false;
    };
    let f_end = line(finding.get("line_end")).unwrap_or(f_start);
    f_start <= d_end + REPEAT_LINE_SLACK && f_end + REPEAT_LINE_SLACK >= d_start
}

/// Tell the reviewer about earlier dismissals in the files under review,
/// so it can tag a repeat with `repeats` however it words the title.
pub fn push_dismissals(p: &mut String, dismissals: &[Value], files: &[String]) {
    let text = |d: &Value, k: &str| {
        let t = d
            .get(k)
            .and_then(Value::as_str)
            .unwrap_or("")
            .replace('\n', " ");
        match t.char_indices().nth(MAX_PROMPT_TEXT) {
            Some((at, _)) => format!("{}...", &t[..at]),
            None => t,
        }
    };
    // Stored oldest first; the newest are the likeliest to come back.
    let listed: Vec<&Value> = dismissals
        .iter()
        .rev()
        .filter(|d| {
            files
                .iter()
                .any(|f| d.get("file").and_then(Value::as_str) == Some(f))
        })
        .take(MAX_PROMPT_DISMISSALS)
        .collect();
    if listed.is_empty() {
        return;
    }
    p.push_str(
        "\nProblems in these files that were reported before and dismissed, each with its ID. \
         Report a problem you find as usual. If it is the same problem as one of these (the \
         same defect at the same place, however you word it), set `repeats` to that ID; for \
         any other problem, even on the same lines, set `repeats` to null:\n",
    );
    for d in listed {
        let lines = match (
            d.get("line_start").and_then(Value::as_i64),
            d.get("line_end").and_then(Value::as_i64),
        ) {
            (Some(a), Some(b)) => format!(":{a}-{b}"),
            (Some(a), None) => format!(":{a}"),
            _ => String::new(),
        };
        p.push_str(&format!(
            "- {}: {}{} {}",
            text(d, "fingerprint"),
            text(d, "file"),
            lines,
            text(d, "title")
        ));
        let note = text(d, "note");
        if !note.is_empty() {
            p.push_str(&format!(" (dismissed: {note})"));
        }
        p.push('\n');
    }
}

/// The reviewer's declared gaps. An absent, null or malformed report leaves
/// coverage unknown. An empty array is an explicit report of no gaps.
pub fn reported_coverage_gaps(value: &Value) -> Option<&[Value]> {
    let gaps = value.get("coverage_gaps")?.as_array()?;
    gaps.iter()
        .all(|gap| {
            gap["path"]
                .as_str()
                .is_some_and(|path| !path.trim().is_empty())
                && matches!(gap["status"].as_str(), Some("partial" | "unexamined"))
                && gap["reason"]
                    .as_str()
                    .is_some_and(|reason| !reason.trim().is_empty())
        })
        .then_some(gaps.as_slice())
}

/// Add IDs and fingerprints, move findings that match `dismissals` to
/// `dismissed`, apply `max_findings`, and merge `extra` (such as coverage)
/// into a structured result. Returns the result and warnings.
pub fn normalize(
    mut value: Value,
    max_findings: Option<usize>,
    extra: &Map<String, Value>,
    dismissals: &[Value],
) -> (Value, Vec<String>) {
    let mut warnings = Vec::new();
    if value
        .get("coverage_gaps")
        .is_some_and(|gaps| !gaps.is_null())
        && reported_coverage_gaps(&value).is_none()
    {
        value["coverage_gaps"] = Value::Null;
        warnings.push("the reviewer returned a malformed coverage report".to_string());
    }
    let mut dismissed: Vec<Value> = Vec::new();
    let mut none_left = false;
    if let Some(findings) = value.get_mut("findings").and_then(Value::as_array_mut) {
        // `repeats` is for matching here; the fingerprint is taken without it.
        let tags: Vec<Option<Value>> = findings
            .iter_mut()
            .map(|f| f.as_object_mut().and_then(|o| o.remove("repeats")))
            .collect();
        if !dismissals.is_empty() {
            let all = std::mem::take(findings);
            for (mut finding, tag) in all.into_iter().zip(tags) {
                let hit = finding.as_object().and_then(|obj| {
                    let fp = fingerprint(obj);
                    // An exact dismissal of this finding wins over a
                    // looser match with another.
                    let exact = |d: &&Value| {
                        d.get("fingerprint").and_then(Value::as_str) == Some(fp.as_str())
                            && d.get("file") == obj.get("file")
                    };
                    // The reviewer's tag, for a dismissal in the same file.
                    let tagged = |d: &&Value| {
                        tag.as_ref().and_then(Value::as_str).is_some_and(|id| {
                            d.get("fingerprint").and_then(Value::as_str) == Some(id)
                                && obj.get("file").and_then(Value::as_str).is_some()
                                && d.get("file") == obj.get("file")
                                && near_dismissal(obj, d)
                        })
                    };
                    dismissals
                        .iter()
                        .find(exact)
                        .or_else(|| dismissals.iter().find(tagged))
                        .or_else(|| dismissals.iter().find(|d| matches_dismissal(obj, &fp, d)))
                        .map(|d| (fp, d))
                });
                match hit {
                    Some((fp, d)) => {
                        if let Some(obj) = finding.as_object_mut() {
                            obj.insert("id".into(), json!(format!("d-{}", dismissed.len() + 1)));
                            obj.insert("fingerprint".into(), json!(fp));
                            obj.insert(
                                "dismissed_as".into(),
                                d.get("reason").cloned().unwrap_or(Value::Null),
                            );
                            // The dismissal it matched, for an exact undo.
                            obj.insert(
                                "dismissal_fingerprint".into(),
                                d.get("fingerprint").cloned().unwrap_or(Value::Null),
                            );
                            if let Some(note) = d.get("note").filter(|n| !n.is_null()) {
                                obj.insert("dismissal_note".into(), note.clone());
                            }
                        }
                        dismissed.push(finding);
                    }
                    None => findings.push(finding),
                }
            }
            // Before max_findings cuts the list, so a limit never reads as
            // every finding dismissed.
            none_left = findings.is_empty();
            if !dismissed.is_empty() {
                warnings.push(format!(
                    "{} finding{} matched earlier dismissals and moved to `dismissed`",
                    dismissed.len(),
                    if dismissed.len() == 1 { "" } else { "s" }
                ));
            }
        }
        if let Some(max) = max_findings
            && findings.len() > max
        {
            warnings.push(format!(
                "{} findings returned; kept the first {max} (max_findings)",
                findings.len()
            ));
            findings.truncate(max);
        }
        for (i, finding) in findings.iter_mut().enumerate() {
            if let Some(obj) = finding.as_object_mut() {
                let fp = fingerprint(obj);
                obj.insert("id".to_string(), json!(format!("f-{}", i + 1)));
                obj.insert("fingerprint".to_string(), json!(fp));
            }
        }
    } else {
        warnings.push("the structured result has no findings list".to_string());
    }
    if let Some(obj) = value.as_object_mut() {
        if !dismissed.is_empty() {
            obj.insert("dismissed".into(), Value::Array(dismissed));
            // With every finding dismissed, the backend's verdict was about
            // them: report approve and keep the backend's as given.
            if none_left
                && obj.get("verdict").and_then(Value::as_str) != Some("approve")
                && let Some(v) = obj.insert("verdict".into(), json!("approve"))
            {
                obj.insert("backend_verdict".into(), v);
            }
        }
        for (k, v) in extra {
            obj.insert(k.clone(), v.clone());
        }
    }
    (value, warnings)
}

/// A stable fingerprint of a finding's file, lines and title: FNV-1a 64 in
/// hex. Stable across runs and platforms, so a later version can tell a
/// repeated finding from a new one.
pub fn fingerprint(finding: &Map<String, Value>) -> String {
    let field = |k: &str| match finding.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    let key = format!(
        "{}|{}|{}|{}",
        field("file"),
        field("line_start"),
        field("line_end"),
        field("title").trim().to_lowercase()
    );
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The summary and the comments of a native review. Codex heads the
/// comments `Full review comments:`, or `Review comment:` when there is one
/// (codex-cli 0.179, #367); any `Review comment(s):` spelling is taken.
/// With no header, comment lines found anyway start the comments, so a
/// comment is never left in the summary under an `approve`.
fn split_native_review<'a, S: AsRef<str>>(
    text: &'a str,
    roots: &[S],
) -> (&'a str, Option<&'a str>) {
    const HEADERS: [&str; 4] = [
        "full review comments:",
        "full review comment:",
        "review comments:",
        "review comment:",
    ];
    let mut offset = 0;
    let mut fenced = false;
    for line in text.split_inclusive('\n') {
        // A header starts its line; what follows it on the line, if
        // anything, is the first comment.
        let lower = line.to_ascii_lowercase();
        if let Some(h) = HEADERS.iter().find(|h| lower.starts_with(*h)) {
            return (text[..offset].trim(), Some(&text[offset + h.len()..]));
        }
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        } else if !fenced && native_entry(line.trim_end(), roots).is_some() {
            // No header: the comments start at the first entry, outside
            // quoted code; anything after it is theirs.
            return (text[..offset].trim(), Some(&text[offset..]));
        }
        offset += line.len();
    }
    (text.trim(), None)
}

/// Parse the final message of `codex exec review`: a summary, then
/// a comments header (`Full review comments:` or `Review comment:`) and one `- [P<n>] Title — <path>:<start>-<end>`
/// entry per finding, its body indented below. Paths under one of `roots`
/// are made relative to it. `None` when the comments section has no entry that
/// parses.
pub fn parse_native_review<S: AsRef<str>>(text: &str, roots: &[S]) -> Option<Value> {
    let (summary, comments) = split_native_review(text, roots);
    let mut findings = Vec::new();
    if let Some(comments) = comments {
        let mut current: Option<(Map<String, Value>, Vec<String>)> = None;
        let flush = |current: &mut Option<(Map<String, Value>, Vec<String>)>,
                     out: &mut Vec<Value>| {
            if let Some((mut f, body)) = current.take() {
                f.insert("body".into(), json!(body.join(" ").trim()));
                out.push(Value::Object(f));
            }
        };
        for line in comments.lines() {
            if let Some(finding) = native_entry(line.trim_end(), roots) {
                flush(&mut current, &mut findings);
                current = Some((finding, Vec::new()));
            } else if let Some((_, body)) = current.as_mut() {
                let t = line.trim();
                if !t.is_empty() {
                    body.push(t.to_string());
                }
            }
        }
        flush(&mut current, &mut findings);
        if findings.is_empty() {
            return None;
        }
    }
    let rank = |f: &Value| match f["severity"].as_str() {
        Some("critical") => 3,
        Some("high") => 2,
        Some("medium") => 1,
        _ => 0,
    };
    let verdict = match findings.iter().map(rank).max() {
        Some(3) => "block",
        Some(1..=2) => "needs_attention",
        _ => "approve",
    };
    Some(json!({"verdict": verdict, "summary": summary, "findings": findings}))
}

fn native_entry<S: AsRef<str>>(line: &str, roots: &[S]) -> Option<Map<String, Value>> {
    let rest = line.trim_start().strip_prefix("- [P")?;
    let (priority, rest) = rest.split_once(']')?;
    let severity = match priority.trim() {
        "0" => "critical",
        "1" => "high",
        "2" => "medium",
        "3" => "low",
        _ => return None,
    };
    let (title, location) = rest
        .rsplit_once(" — ")
        .or_else(|| rest.rsplit_once(" -- "))
        .or_else(|| rest.rsplit_once(" - "))?;
    let (file, line_start, line_end) = native_location(location.trim(), roots);
    let mut f = Map::new();
    f.insert("severity".into(), json!(severity));
    f.insert("confidence".into(), Value::Null);
    f.insert("verified".into(), Value::Null);
    f.insert("title".into(), json!(title.trim()));
    f.insert("file".into(), json!(file));
    f.insert("line_start".into(), json!(line_start));
    f.insert("line_end".into(), json!(line_end));
    f.insert("recommendation".into(), json!(""));
    Some(f)
}

/// `path:start-end`, `path:line` or `path`, with the first matching root
/// stripped.
fn native_location<S: AsRef<str>>(
    location: &str,
    roots: &[S],
) -> (String, Option<u64>, Option<u64>) {
    let (path, start, end) = match location.rsplit_once(':') {
        Some((path, lines)) if lines.chars().next().is_some_and(|c| c.is_ascii_digit()) => {
            let (a, b) = lines.split_once('-').unwrap_or((lines, lines));
            (path, a.trim().parse().ok(), b.trim().parse().ok())
        }
        _ => (location, None, None),
    };
    let relative = roots
        .iter()
        .find_map(|root| {
            let root = root.as_ref().trim_end_matches(['/', '\\']);
            path.strip_prefix(root)
                .filter(|p| p.starts_with(['/', '\\']))
                .map(|p| p.trim_start_matches(['/', '\\']))
                .filter(|p| !p.is_empty())
        })
        .unwrap_or(path);
    (relative.replace('\\', "/"), start, end)
}

const SEVERITY_GUIDE: &str = "\
Severity: critical (data loss, security hole, or breaks the main path for everyone), \
high (a real bug most users will hit), medium (a bug in a less common case), low (a \
minor issue worth fixing). Confidence is 0 to 1. Verdict: block if any finding is \
critical, needs_attention if any is high or medium, else approve. Give file paths \
relative to the repository root and line numbers in the new version of the file.";

/// The changed-file list, and the changed files left out of the review
/// with why, so the backend does not report the difference as a defect.
fn push_file_lists(p: &mut String, files: &[String], skipped: &[String]) {
    p.push_str("Changed files:\n");
    for f in files {
        p.push_str("- ");
        p.push_str(f);
        p.push('\n');
    }
    if !skipped.is_empty() {
        p.push_str(
            "Changed files left out of the list above on purpose (binary files, symlinks and \
             submodules); they may still appear in the diff. Their absence from the list is \
             not a defect, but you may still report a problem you see in them, such as a \
             symlink pointing outside the repository or a source file treated as binary:\n",
        );
        for f in skipped {
            p.push_str("- ");
            p.push_str(f);
            p.push('\n');
        }
    }
}

/// The review prompt. `skipped` names changed files left out on purpose,
/// each as `path (reason)`.
#[allow(clippy::too_many_arguments)]
pub fn review_prompt(
    git_reads: bool,
    target: &str,
    diff_path: &str,
    files: &[String],
    skipped: &[String],
    truncated: bool,
    focus: Option<&str>,
    context: Option<&str>,
) -> String {
    let mut p = format!(
        "You are reviewing changes another coding agent made: {target}. Your working \
         directory is a read-only snapshot of the repository with those changes applied. \
         The diff is in {diff_path}; read it first. Then read the changed files listed below, \
         and other files only to check a problem you found there.\n\
         Line numbers in findings are lines of the file in your working directory (the new \
         version), never lines of the diff file. In a hunk header `@@ -a,b +c,d @@`, `c` is \
         the file line of the hunk's first line; open the file to confirm.\n"
    );
    if truncated {
        p.push_str(
            "The diff file was cut at its size limit, so read the changed files directly for the rest.\n",
        );
    }
    if git_reads {
        p.push_str(
            "Read the diff and the files with any read-only command. To check the history of \
             the code, you may also run `git log`, `git show`, `git blame` and `git diff`. Do not \
             run tests, builds or anything that writes.\n",
        );
    }
    p.push('\n');
    push_file_lists(&mut p, files, skipped);
    p.push_str(
        "\nLook for correctness bugs, security problems, data loss, race conditions, broken \
         error handling and missed edge cases. Skip style and naming. Report each problem \
         once, with the evidence that shows it. Set `verified` to true only for a problem you \
         confirmed from the code or its history; report one you could not confirm only if it \
         would matter, with `verified` false.\n\n",
    );
    p.push_str(SEVERITY_GUIDE);
    p.push_str(
        "\nIn `coverage_gaps`, report any in-scope changed file you inspected only in part or \
         left unexamined. For each, give its repository-relative path, status and a brief reason. \
         Use an empty array if you report no gaps and null if your coverage is unknown.\n",
    );
    if let Some(context) = context.filter(|c| !c.trim().is_empty()) {
        p.push_str("\nContext from the asking agent:\n");
        p.push_str(context.trim());
        p.push('\n');
    }
    if let Some(focus) = focus.filter(|f| !f.trim().is_empty()) {
        p.push_str("\nFocus on: ");
        p.push_str(focus.trim());
        p.push('\n');
    }
    p
}

/// What a challenge argues against.
pub enum Subject<'a> {
    /// A plan or decision as text.
    Text(&'a str),
    /// Files to read.
    Paths(&'a [String]),
    /// A git target, prepared like a review.
    Diff {
        /// Description of the target.
        target: &'a str,
        /// The diff file.
        diff_path: &'a str,
        /// Changed files.
        files: &'a [String],
        /// Changed files left out on purpose, each as `path (reason)`.
        skipped: &'a [String],
        /// Whether the diff was cut.
        truncated: bool,
    },
}

/// The prompt for a challenge.
pub fn challenge_prompt(
    subject: &Subject<'_>,
    context: Option<&str>,
    focus: Option<&str>,
) -> String {
    let mut p = String::from(
        "Another coding agent wants an adversarial second opinion. Argue against the subject \
         below: find wrong assumptions, missing cases, failure modes, risks, and simpler or \
         cheaper alternatives. Check claims against the code in your working directory where \
         you can; you have read-only access. List the assumptions you tested and what you \
         found in `assumptions`. Be specific; do not pad with generic advice.\n\n",
    );
    match subject {
        Subject::Text(text) => {
            p.push_str("Subject:\n");
            p.push_str(text.trim());
            p.push('\n');
        }
        Subject::Paths(paths) => {
            p.push_str("Subject: the design and code in these files:\n");
            for path in paths.iter() {
                p.push_str("- ");
                p.push_str(path);
                p.push('\n');
            }
        }
        Subject::Diff {
            target,
            diff_path,
            files,
            skipped,
            truncated,
        } => {
            p.push_str(&format!(
                "Subject: {target}. Your working directory is a read-only snapshot with the \
                 changes applied, and the diff is in {diff_path}.\n"
            ));
            if *truncated {
                p.push_str("The diff file was cut at its size limit; read the changed files directly for the rest.\n");
            }
            push_file_lists(&mut p, files, skipped);
        }
    }
    if let Some(context) = context.filter(|c| !c.trim().is_empty()) {
        p.push_str("\nContext from the asking agent:\n");
        p.push_str(context.trim());
        p.push('\n');
    }
    p.push('\n');
    p.push_str(SEVERITY_GUIDE);
    p.push('\n');
    if let Some(focus) = focus.filter(|f| !f.trim().is_empty()) {
        p.push_str("\nFocus on: ");
        p.push_str(focus.trim());
        p.push('\n');
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_schema_requests_a_nullable_coverage_report() {
        let review = schema(false);
        let required = review["required"].as_array().unwrap();
        assert!(required.contains(&json!("coverage_gaps")));
        assert_eq!(
            review["properties"]["coverage_gaps"]["type"],
            json!(["array", "null"])
        );
        let challenge = schema(true);
        assert!(challenge["properties"].get("coverage_gaps").is_none());

        let (result, warnings) = normalize(
            json!({"findings": [], "coverage_gaps": [{"path": "notes.txt", "status": "partial"}]}),
            None,
            &Map::new(),
            &[],
        );
        assert!(result["coverage_gaps"].is_null());
        assert_eq!(
            warnings,
            ["the reviewer returned a malformed coverage report"]
        );
    }

    #[test]
    fn prompts_name_the_files_left_out_and_why() {
        let files = vec!["src/a.rs".to_string()];
        let skipped = vec!["bin.dat (binary)".to_string(), "link (symlink)".to_string()];
        let review = review_prompt(
            false,
            "commit abc",
            "/d.patch",
            &files,
            &skipped,
            false,
            None,
            None,
        );
        let challenge = challenge_prompt(
            &Subject::Diff {
                target: "commit abc",
                diff_path: "/d.patch",
                files: &files,
                skipped: &skipped,
                truncated: false,
            },
            None,
            None,
        );
        for p in [&review, &challenge] {
            assert!(p.contains("- src/a.rs\n"), "{p}");
            assert!(p.contains("left out of the list above on purpose"), "{p}");
            assert!(p.contains("absence from the list is not a defect"), "{p}");
            assert!(!p.contains("Do not report them"), "{p}");
            assert!(p.contains("- bin.dat (binary)\n- link (symlink)\n"), "{p}");
        }
        let none = review_prompt(
            false,
            "commit abc",
            "/d.patch",
            &files,
            &[],
            false,
            None,
            None,
        );
        assert!(!none.contains("left out"), "{none}");
    }

    #[test]
    fn the_review_prompt_reads_changed_files_first_and_allows_git_reads_on_request() {
        let files = vec!["src/a.rs".to_string()];
        let codex = review_prompt(
            true,
            "commit abc",
            "/d.patch",
            &files,
            &[],
            false,
            None,
            None,
        );
        assert!(
            codex.contains("read the changed files listed below"),
            "{codex}"
        );
        assert!(
            codex.contains("`git log`, `git show`, `git blame` and `git diff`"),
            "{codex}"
        );
        assert!(codex.contains("Do not run tests, builds"), "{codex}");
        assert!(codex.contains("any read-only command"), "{codex}");
        assert!(codex.contains("`verified` false"), "{codex}");
        let plain = review_prompt(
            false,
            "commit abc",
            "/d.patch",
            &files,
            &[],
            false,
            None,
            None,
        );
        assert!(!plain.contains("git blame"), "{plain}");
    }

    #[test]
    fn schema_is_strict() {
        for with in [false, true] {
            let s = schema(with);
            assert_eq!(s["additionalProperties"], false);
            let props = s["properties"].as_object().unwrap();
            assert_eq!(
                s["properties"]["findings"]["items"]["properties"]["verified"]["type"],
                "boolean"
            );
            let required: Vec<_> = s["required"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str())
                .collect();
            assert_eq!(props.len(), required.len());
            let item = &s["properties"]["findings"]["items"];
            assert_eq!(
                item["properties"].as_object().unwrap().len(),
                item["required"].as_array().unwrap().len()
            );
            assert_eq!(props.contains_key("assumptions"), with);
        }
    }

    #[test]
    fn normalize_adds_ids_fingerprints_and_extra() {
        let v = json!({"verdict": "needs_attention", "summary": "s", "findings": [
            {"severity": "high", "title": "A", "file": "x.rs", "line_start": 1, "line_end": 2},
            {"severity": "low", "title": "B", "file": null, "line_start": null, "line_end": null},
            {"severity": "low", "title": "C", "file": "y.rs", "line_start": 3, "line_end": 3}
        ]});
        let mut extra = Map::new();
        extra.insert("coverage".into(), json!({"truncated": false}));
        let (out, warnings) = normalize(v, Some(2), &extra, &[]);
        let findings = out["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0]["id"], "f-1");
        assert_eq!(findings[1]["id"], "f-2");
        assert_eq!(findings[0]["fingerprint"].as_str().unwrap().len(), 16);
        assert_ne!(findings[0]["fingerprint"], findings[1]["fingerprint"]);
        assert_eq!(out["coverage"]["truncated"], false);
        assert_eq!(warnings.len(), 1);
    }

    /// A finding the reviewer tags as a repeat matches that dismissal in the
    /// same file, whatever its title; the tag is not in the result.
    #[test]
    fn a_finding_tagged_as_a_repeat_is_dismissed() {
        let dismissals = [json!({"file": "m.py", "line_start": 6, "line_end": 6,
            "title": "avg adds 1 to the mean", "fingerprint": "abcdabcdabcdabcd",
            "reason": "known"})];
        let v = json!({"verdict": "needs_attention", "summary": "s", "findings": [
            {"severity": "high", "title": "avg returns the mean plus 1", "file": "m.py",
             "line_start": 6, "line_end": 6, "body": "b", "repeats": "abcdabcdabcdabcd"},
            {"severity": "high", "title": "Mean is inflated", "file": "other.py",
             "line_start": 6, "line_end": 6, "body": "b", "repeats": "abcdabcdabcdabcd"},
            {"severity": "medium", "title": "avg raises ZeroDivisionError", "file": "m.py",
             "line_start": 6, "line_end": 6, "body": "b", "repeats": null},
            {"severity": "high", "title": "Parser drops input", "file": "m.py",
             "line_start": 90, "line_end": 95, "body": "b", "repeats": "abcdabcdabcdabcd"}
        ]});
        let (out, _) = normalize(v, None, &Map::new(), &dismissals);
        let titles = |k: &str| -> Vec<String> {
            out[k]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["title"].as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(titles("dismissed"), ["avg returns the mean plus 1"]);
        assert_eq!(
            titles("findings"),
            // Another file, no tag, or a tag far from the dismissed lines.
            [
                "Mean is inflated",
                "avg raises ZeroDivisionError",
                "Parser drops input"
            ]
        );
        for k in ["findings", "dismissed"] {
            for f in out[k].as_array().unwrap() {
                assert!(f.get("repeats").is_none(), "{f}");
            }
        }
    }

    #[test]
    fn the_prompt_lists_dismissals_in_the_files_under_review() {
        let dismissals = [
            json!({"file": "m.py", "line_start": 6, "line_end": 6, "title": "avg adds 1",
                   "fingerprint": "aaaa", "note": "tracked\nin #9"}),
            json!({"file": "gone.py", "title": "elsewhere", "fingerprint": "bbbb"}),
        ];
        let mut p = String::new();
        push_dismissals(&mut p, &dismissals, &["m.py".to_string()]);
        assert!(
            p.contains("- aaaa: m.py:6-6 avg adds 1 (dismissed: tracked in #9)\n"),
            "{p}"
        );
        assert!(p.contains("`repeats`"));
        assert!(!p.contains("bbbb"));
        let mut none = String::new();
        push_dismissals(&mut none, &dismissals, &["x.py".to_string()]);
        assert!(none.is_empty());
    }

    #[test]
    fn dismissed_findings_move_out_before_the_limit() {
        let v = json!({"verdict": "needs_attention", "summary": "s", "findings": [
            {"file": "a.rs", "line_start": 3, "line_end": 4, "title": "Loop bound is off by one"},
            {"file": "a.rs", "line_start": 30, "line_end": 31, "title": "loop  BOUND is off by one"},
            {"file": "a.rs", "line_start": 3, "line_end": 4, "title": "Off by one in the loop bound check"},
            {"file": "a.rs", "line_start": 3, "line_end": 4, "title": "Sensitive input is logged"},
            {"file": "b.rs", "line_start": 3, "line_end": 4, "title": "Loop bound is off by one"},
            {"title": "Loop bound is off by one"}
        ]});
        let dismissals = [json!({
            "fingerprint": "0000000000000000", "file": "a.rs", "line_start": 3,
            "line_end": 4, "title": "Loop bound is off by one", "reason": "known",
            "note": "tracked in #9"
        })];
        let (out, warnings) = normalize(v, Some(2), &Map::new(), &dismissals);
        let titles = |k: &str| {
            out[k]
                .as_array()
                .unwrap()
                .iter()
                .map(|f| f["title"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        // The same title anywhere in the file, or the same lines with a
        // similar title. Another problem at those lines, another file, and
        // a finding with no file stay.
        assert_eq!(
            titles("dismissed"),
            [
                "Loop bound is off by one",
                "loop  BOUND is off by one",
                "Off by one in the loop bound check"
            ]
        );
        assert_eq!(
            titles("findings"),
            ["Sensitive input is logged", "Loop bound is off by one"],
            "the limit applies after"
        );
        assert_eq!(out["verdict"], "needs_attention");
        assert!(out.get("backend_verdict").is_none());
        assert_eq!(out["findings"][0]["id"], "f-1");
        let d = &out["dismissed"][0];
        assert_eq!(d["id"], "d-1");
        assert_eq!(d["dismissed_as"], "known");
        assert_eq!(d["dismissal_note"], "tracked in #9");
        assert_eq!(d["dismissal_fingerprint"], "0000000000000000");
        assert!(
            warnings[0].contains("3 findings matched earlier dismissals"),
            "{warnings:?}"
        );

        // Half the words is not enough: another failure path at those lines.
        let read = json!({"file": "io.rs", "line_start": 1, "line_end": 2, "title": "Handle write errors"});
        let fp = fingerprint(read.as_object().unwrap());
        let d = json!({"file": "io.rs", "line_start": 1, "line_end": 2,
                       "title": "Handle read errors", "fingerprint": "x"});
        assert!(!matches_dismissal(read.as_object().unwrap(), &fp, &d));
        // A limit of zero does not turn a remaining finding into approve.
        let v = json!({"verdict": "block", "findings": [
            {"file": "a.rs", "line_start": 3, "line_end": 4, "title": "Loop bound is off by one"},
            {"file": "z.rs", "line_start": 1, "line_end": 1, "title": "Critical"}
        ]});
        let (out, _) = normalize(v, Some(0), &Map::new(), &dismissals);
        assert_eq!(out["verdict"], "block");
        // An exact dismissal wins over an older looser one.
        let f = json!({"file": "a.rs", "line_start": 9, "line_end": 9, "title": "Loop bound is off by one"});
        let fp = fingerprint(f.as_object().unwrap());
        let both = [
            dismissals[0].clone(),
            json!({"file": "a.rs", "fingerprint": fp, "title": "x", "reason": "not_relevant"}),
        ];
        let (out, _) = normalize(json!({"findings": [f]}), None, &Map::new(), &both);
        assert_eq!(out["dismissed"][0]["dismissed_as"], "not_relevant");

        // Every finding dismissed: the verdict is approve, the backend's kept.
        let v = json!({"verdict": "block", "findings": [
            {"file": "a.rs", "line_start": 3, "line_end": 4, "title": "Loop bound is off by one"}
        ]});
        let (out, _) = normalize(v, None, &Map::new(), &dismissals);
        assert_eq!(out["verdict"], "approve");
        assert_eq!(out["backend_verdict"], "block");
        // Nothing to dismiss: no `dismissed` key.
        let (out, _) = normalize(json!({"findings": []}), None, &Map::new(), &[]);
        assert!(out.get("dismissed").is_none());
    }

    #[test]
    fn fingerprint_is_stable_and_ignores_title_case() {
        let a = json!({"file": "a.rs", "line_start": 3, "line_end": 4, "title": "Off by one"});
        let b = json!({"file": "a.rs", "line_start": 3, "line_end": 4, "title": " off by ONE "});
        assert_eq!(
            fingerprint(a.as_object().unwrap()),
            fingerprint(b.as_object().unwrap())
        );
        // Pinned so the algorithm does not change by accident.
        assert_eq!(fingerprint(a.as_object().unwrap()), "ec90772d3d8f010a");
    }

    const NATIVE: &str = include_str!("../fixtures/codex-0.177.4-native-review.jsonl");

    fn native_text() -> String {
        NATIVE
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .find(|v| v["item"]["type"] == "agent_message")
            .and_then(|v| v["item"]["text"].as_str().map(str::to_string))
            .unwrap()
    }

    #[test]
    fn native_review_from_recorded_run() {
        let v = parse_native_review(&native_text(), &["/home/user/project"]).unwrap();
        assert_eq!(v["verdict"], "needs_attention");
        assert!(
            v["summary"]
                .as_str()
                .unwrap()
                .starts_with("The new loop skips")
        );
        let f = v["findings"].as_array().unwrap();
        assert_eq!(f.len(), 3);
        assert_eq!(f[0]["severity"], "high");
        assert_eq!(f[0]["title"], "Include the first element in the average");
        assert_eq!(f[0]["file"], "stats.py");
        assert_eq!(f[0]["line_start"], 3);
        assert_eq!(f[0]["line_end"], 3);
        assert!(f[0]["body"].as_str().unwrap().contains("range(1, len(xs))"));
        assert_eq!(f[1]["severity"], "medium");
        assert!(f[0]["confidence"].is_null());
    }

    /// One comment comes under `Review comment:` (codex-cli 0.179); it is
    /// a finding, not part of the summary under an `approve` (#367).
    #[test]
    fn a_single_native_comment_is_a_finding() {
        let text = "The new `avg` function returns an incorrect result.\n\nReview comment:\n\n\
                    - [P1] Remove the extra increment from `avg` — /r/m.py:6-6\n  \
                    `avg` adds 1 after computing the mean.";
        let v = parse_native_review(text, &["/r"]).unwrap();
        assert_eq!(v["verdict"], "needs_attention", "{v}");
        assert_eq!(
            v["summary"],
            "The new `avg` function returns an incorrect result."
        );
        let f = v["findings"].as_array().unwrap();
        assert_eq!(f.len(), 1);
        assert_eq!(f[0]["file"], "m.py");
        assert_eq!(f[0]["line_start"], 6);
        assert!(f[0]["body"].as_str().unwrap().contains("adds 1"));
        // Other spellings, and comment lines with no header at all.
        for header in ["Review comments:", "Full review comment:", ""] {
            let text = format!("Summary.\n\n{header}\n\n- [P2] Off by one — /r/m.py:3-4\n  Body.");
            let v = parse_native_review(&text, &["/r"]).unwrap();
            assert_eq!(
                v["findings"].as_array().unwrap().len(),
                1,
                "{header:?}: {v}"
            );
            assert_eq!(v["summary"], "Summary.", "{header:?}");
            assert_eq!(v["verdict"], "needs_attention");
        }
        // A header on the same line as the first comment.
        let v = parse_native_review(
            "S\n\nFull review comments: - [P1] Reject bad input — /r/m.py:6\n  Body.",
            &["/r"],
        )
        .unwrap();
        assert_eq!(v["findings"].as_array().unwrap().len(), 1, "{v}");
        // Without a header, a heading in a comment's body stays body.
        let v = parse_native_review(
            "S\n\n- [P1] First — /r/m.py:1-1\n  Review comment:\n  more\n- [P3] Second — /r/m.py:2-2\n  b",
            &["/r"],
        )
        .unwrap();
        assert_eq!(v["findings"].as_array().unwrap().len(), 2, "{v}");
        assert_eq!(v["verdict"], "needs_attention");
        // An entry quoted in code in a clean summary is not a finding.
        let v = parse_native_review(
            "Docs only.\n\n```\n- [P0] Example — /r/docs/review.md:8\n```\nNo issues.",
            &["/r"],
        )
        .unwrap();
        assert_eq!(v["verdict"], "approve", "{v}");
    }

    #[test]
    fn native_review_without_findings_approves() {
        let v =
            parse_native_review("The commit only adds a script that prints hi.", &["/r"]).unwrap();
        assert_eq!(v["verdict"], "approve");
        assert_eq!(v["findings"], json!([]));
    }

    #[test]
    fn native_review_with_unreadable_comments_is_none() {
        assert!(
            parse_native_review(
                "Summary.\n\nFull review comments:\n\nsomething else",
                &["/r"]
            )
            .is_none()
        );
    }

    #[test]
    fn native_locations() {
        assert_eq!(
            native_location("/r/a/b.rs:3-9", &["/x", "/r"]),
            ("a/b.rs".into(), Some(3), Some(9))
        );
        assert_eq!(
            native_location("/r/a.rs:4", &["/r/"]),
            ("a.rs".into(), Some(4), Some(4))
        );
        assert_eq!(
            native_location("C:\\r\\src\\x.rs:2-2", &["C:\\r"]),
            ("src/x.rs".into(), Some(2), Some(2))
        );
        assert_eq!(
            native_location("other/x.rs", &["/r"]),
            ("other/x.rs".into(), None, None)
        );
        let v = parse_native_review(
            "S\n\nFull review comments:\n\n- [P0] Drops data — /r/db.rs:10-12\n  Body.",
            &["/r"],
        )
        .unwrap();
        assert_eq!(v["verdict"], "block");
        // A root that is only a prefix of a directory name does not match.
        assert_eq!(native_location("/rx/a.rs:1", &["/r"]).0, "/rx/a.rs");
    }

    #[test]
    fn check_lines_clears_ranges_outside_the_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.py"), "1\n2\n3\n4\n5\n").unwrap();
        let mut v = json!({"findings": [
            {"id": "f-1", "file": "a.py", "line_start": 2, "line_end": 5},
            {"id": "f-2", "file": "a.py", "line_start": 5, "line_end": 9},
            {"id": "f-3", "file": "a.py", "line_start": 0, "line_end": 1},
            {"id": "f-4", "file": "gone.py", "line_start": 50, "line_end": 60},
            {"id": "f-5", "file": "a.py", "line_start": null, "line_end": null},
            {"id": "f-6", "file": "a.py", "line_start": 9, "line_end": null}
        ]});
        let w = check_lines(&mut v, dir.path());
        let f = &v["findings"];
        assert_eq!(f[0]["line_start"], 2);
        assert!(f[1]["line_start"].is_null() && f[1]["line_end"].is_null());
        assert!(f[2]["line_start"].is_null());
        assert_eq!(
            f[3]["line_start"], 50,
            "files not in the snapshot are left alone"
        );
        assert!(f[5]["line_start"].is_null());
        assert_eq!(w.len(), 3, "{w:?}");
        assert_eq!(
            w[0],
            "finding f-2 cited lines 5-9 of a.py, which has 5 lines; its line numbers were removed"
        );
        assert!(w[2].contains("cited lines 9 of a.py"), "{w:?}");
    }
}
