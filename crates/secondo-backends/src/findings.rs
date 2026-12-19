//! The findings schema shared by review and challenge, and the prompts that
//! ask for it.

use serde_json::{Map, Value, json};

/// The JSON Schema a backend's structured output must match. It is written
/// for strict structured-output modes: every property is required and no
/// others are allowed, with `null` for an absent file or line.
pub fn schema(with_assumptions: bool) -> Value {
    let finding = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["severity", "confidence", "title", "file", "line_start", "line_end", "body", "recommendation"],
        "properties": {
            "severity": {"type": "string", "enum": ["critical", "high", "medium", "low"]},
            "confidence": {"type": "number", "description": "0 to 1"},
            "title": {"type": "string"},
            "file": {"type": ["string", "null"], "description": "Path relative to the repository root"},
            "line_start": {"type": ["integer", "null"]},
            "line_end": {"type": ["integer", "null"]},
            "body": {"type": "string"},
            "recommendation": {"type": "string"}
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
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": required,
        "properties": properties
    })
}

/// Add IDs and fingerprints, apply `max_findings`, and merge `extra` (such
/// as coverage) into a structured result. Returns the result and warnings.
pub fn normalize(
    mut value: Value,
    max_findings: Option<usize>,
    extra: &Map<String, Value>,
) -> (Value, Vec<String>) {
    let mut warnings = Vec::new();
    if let Some(findings) = value.get_mut("findings").and_then(Value::as_array_mut) {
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

const SEVERITY_GUIDE: &str = "\
Severity: critical (data loss, security hole, or breaks the main path for everyone), \
high (a real bug most users will hit), medium (a bug in a less common case), low (a \
minor issue worth fixing). Confidence is 0 to 1. Verdict: block if any finding is \
critical, needs_attention if any is high or medium, else approve. Give file paths \
relative to the repository root and line numbers in the new version of the file.";

/// The prompt for a review.
pub fn review_prompt(
    target: &str,
    diff_path: &str,
    files: &[String],
    truncated: bool,
    focus: Option<&str>,
) -> String {
    let mut p = format!(
        "You are reviewing changes another coding agent made: {target}. Your working \
         directory is a read-only snapshot of the repository with those changes applied. \
         The diff is in {diff_path}; read it first, then read the surrounding code as needed.\n"
    );
    if truncated {
        p.push_str(
            "The diff file was cut at its size limit, so read the changed files directly for the rest.\n",
        );
    }
    p.push_str("\nChanged files:\n");
    for f in files {
        p.push_str("- ");
        p.push_str(f);
        p.push('\n');
    }
    p.push_str(
        "\nLook for correctness bugs, security problems, data loss, race conditions, broken \
         error handling and missed edge cases. Skip style and naming. Report each problem \
         once, with the evidence that shows it. Do not report what you could not confirm \
         from the code.\n\n",
    );
    p.push_str(SEVERITY_GUIDE);
    p.push('\n');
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
            truncated,
        } => {
            p.push_str(&format!(
                "Subject: {target}. Your working directory is a read-only snapshot with the \
                 changes applied, and the diff is in {diff_path}.\n"
            ));
            if *truncated {
                p.push_str("The diff file was cut at its size limit; read the changed files directly for the rest.\n");
            }
            p.push_str("Changed files:\n");
            for f in files.iter() {
                p.push_str("- ");
                p.push_str(f);
                p.push('\n');
            }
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
    fn schema_is_strict() {
        for with in [false, true] {
            let s = schema(with);
            assert_eq!(s["additionalProperties"], false);
            let props = s["properties"].as_object().unwrap();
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
        let (out, warnings) = normalize(v, Some(2), &extra);
        let findings = out["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0]["id"], "f-1");
        assert_eq!(findings[1]["id"], "f-2");
        assert_eq!(findings[0]["fingerprint"].as_str().unwrap().len(), 16);
        assert_ne!(findings[0]["fingerprint"], findings[1]["fingerprint"]);
        assert_eq!(out["coverage"]["truncated"], false);
        assert_eq!(warnings.len(), 1);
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
}
