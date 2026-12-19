//! Checks that the test suite keeps up with the surface: every error code
//! and every MCP tool has a test, and every test named in docs/testing.md
//! exists.

use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n != "target") {
                rust_files(&path, out);
            }
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn all_sources() -> Vec<(PathBuf, String)> {
    let mut files = Vec::new();
    rust_files(&root().join("crates"), &mut files);
    files
        .into_iter()
        .map(|p| {
            let text = std::fs::read_to_string(&p).unwrap();
            (p, text)
        })
        .collect()
}

fn snake(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Codes no test reaches, with the reason, mirrored in docs/testing.md.
const UNTESTED_CODES: &[&str] = &["internal"];

#[test]
fn every_error_code_has_a_test() {
    let envelope =
        std::fs::read_to_string(root().join("crates/secondo-core/src/envelope.rs")).unwrap();
    let body = envelope
        .split("pub enum ErrorCode {")
        .nth(1)
        .unwrap()
        .split('}')
        .next()
        .unwrap();
    let variants: Vec<&str> = body
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with("//") && l.ends_with(','))
        .map(|l| l.trim_end_matches(','))
        .collect();
    assert!(variants.len() >= 15, "{variants:?}");
    let sources = all_sources();
    let mut missing = Vec::new();
    for v in &variants {
        let code = snake(v);
        if UNTESTED_CODES.contains(&code.as_str()) {
            continue;
        }
        let quoted = format!("\"{code}\"");
        let path = format!("ErrorCode::{v}");
        let tested = sources.iter().any(|(p, text)| {
            let in_tests = p.components().any(|c| c.as_os_str() == "tests");
            (in_tests && text.contains(&quoted))
                || text
                    .lines()
                    .any(|l| l.contains("assert") && l.contains(&path))
        });
        if !tested {
            missing.push(code);
        }
    }
    assert!(missing.is_empty(), "error codes with no test: {missing:?}");
}

#[test]
fn every_tool_is_called_by_a_test() {
    let mut tools = Vec::new();
    for entry in std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("src")).unwrap() {
        let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        for part in text.split("ToolBuilder::new(\"").skip(1) {
            tools.push(part.split('"').next().unwrap().to_string());
        }
    }
    assert!(tools.len() >= 9, "{tools:?}");
    let tests: String =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/jobs.rs"))
            .unwrap()
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
    let missing: Vec<&String> = tools
        .iter()
        .filter(|t| !tests.contains(&format!(".call(\"{t}\"")))
        .collect();
    assert!(missing.is_empty(), "tools no test calls: {missing:?}");
}

#[test]
fn the_bug_class_table_names_real_tests() {
    let doc = std::fs::read_to_string(root().join("docs/testing.md")).unwrap();
    let table = doc
        .split("## Bug classes")
        .nth(1)
        .unwrap()
        .split("\n## ")
        .next()
        .unwrap();
    let sources: String = all_sources().into_iter().map(|(_, t)| t).collect();
    let mut named = 0;
    let mut missing = Vec::new();
    for row in table
        .lines()
        .filter(|l| l.starts_with("| ") && !l.starts_with("| Bug"))
    {
        let tests = row.split('|').nth(2).unwrap_or_default();
        for name in tests.split('`').skip(1).step_by(2) {
            named += 1;
            if !sources.contains(&format!("fn {name}(")) {
                missing.push(name.to_string());
            }
        }
    }
    assert!(named >= 40, "only {named} tests named");
    assert!(
        missing.is_empty(),
        "named tests that do not exist: {missing:?}"
    );
    for code in UNTESTED_CODES {
        assert!(
            doc.contains(&format!("`{code}`")),
            "docs/testing.md does not explain {code}"
        );
    }
}
