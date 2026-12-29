//! The host plugin files compiled into the binary, and the local
//! marketplace directory `secondo plugin install` writes them to (ADR 11).
//!
//! The directory holds both hosts' marketplace files and the two plugins:
//!
//! ```text
//! .claude-plugin/marketplace.json
//! .agents/plugins/marketplace.json
//! plugins/claude/...
//! plugins/codex/...
//! .secondo-plugin.json   the ownership marker: the files written
//! ```
//!
//! `plugin.lock` beside the directory, in the state directory, is held
//! while an install or uninstall runs; it is never removed.

use std::collections::BTreeSet;
use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The ownership marker, relative to the managed directory.
pub const MARKER: &str = ".secondo-plugin.json";

/// The suffix of a file being written, before it is renamed into place.
const TMP: &str = ".tmp-secondo";

/// The plugin manifests whose `version` is set to [`plugin_version`].
const MANIFESTS: [&str; 2] = [
    "claude/.claude-plugin/plugin.json",
    "codex/.codex-plugin/plugin.json",
];

macro_rules! embed {
    ($($path:literal),* $(,)?) => {
        &[$((
            $path,
            include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/plugins/", $path)) as &[u8],
        )),*]
    };
}

/// Every file under `crates/secondo/plugins/`, relative to it. A test
/// checks the list against the directory.
pub const EMBEDDED: &[(&str, &[u8])] = embed![
    "claude/.claude-plugin/plugin.json",
    "claude/.mcp.json",
    "claude/commands/ask.md",
    "claude/commands/challenge.md",
    "claude/commands/delegate.md",
    "claude/commands/feedback.md",
    "claude/commands/jobs.md",
    "claude/commands/review.md",
    "claude/commands/setup.md",
    "claude/commands/validate.md",
    "claude/hooks/hooks.json",
    "claude/skills/secondo/SKILL.md",
    "codex/.codex-plugin/plugin.json",
    "codex/.mcp.json",
    "codex/hooks/hooks.json",
    "codex/skills/secondo-feedback/SKILL.md",
    "codex/skills/secondo-validate/SKILL.md",
    "codex/skills/secondo/SKILL.md",
];

/// The plugin version the hosts see: the crate version, then the first 12
/// hex digits of a SHA-256 of the embedded files as semver build metadata.
/// A host caches a plugin by version, so changed files must change it.
pub fn plugin_version() -> String {
    let mut hash = Sha256::new();
    for (path, bytes) in EMBEDDED {
        hash.update(path.as_bytes());
        hash.update([0]);
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    let hex: String = hash.finalize()[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("{}+{hex}", env!("CARGO_PKG_VERSION"))
}

/// `text` with the first `"version": "..."` value replaced by `version`.
fn set_version(text: &str, version: &str) -> Option<String> {
    let key = "\"version\"";
    let at = text.find(key)? + key.len();
    let open = at + text[at..].find('"')? + 1;
    let close = open + text[open..].find('"')?;
    Some(format!("{}{version}{}", &text[..open], &text[close..]))
}

fn document(value: Value) -> Vec<u8> {
    format!(
        "{}\n",
        serde_json::to_string_pretty(&value).expect("serialize a manifest")
    )
    .into_bytes()
}

/// Every file the managed directory holds besides the marker and the lock,
/// as (relative path, bytes), in a stable order.
pub fn payload() -> Vec<(String, Vec<u8>)> {
    let version = plugin_version();
    let mut files = vec![
        (
            ".claude-plugin/marketplace.json".to_string(),
            document(json!({
                "name": crate::plugin::MARKETPLACE_NAME,
                "description": "secondo's plugin, installed by `secondo plugin install` from the files in the secondo binary.",
                "owner": {"name": "Josh Rotenberg"},
                "plugins": [{
                    "name": "secondo",
                    "description": "Second opinions from Codex or Claude Code: review, challenge, ask and delegate, with background jobs",
                    "source": "./plugins/claude",
                }],
            })),
        ),
        (
            ".agents/plugins/marketplace.json".to_string(),
            document(json!({
                "name": crate::plugin::MARKETPLACE_NAME,
                "interface": {"displayName": "secondo"},
                "plugins": [{
                    "name": "secondo",
                    "source": {"source": "local", "path": "./plugins/codex"},
                    "policy": {"installation": "AVAILABLE", "authentication": "ON_INSTALL"},
                    "category": "Developer Tools",
                }],
            })),
        ),
    ];
    for (path, bytes) in EMBEDDED {
        let bytes = if MANIFESTS.contains(path) {
            let text = std::str::from_utf8(bytes).expect("a UTF-8 manifest");
            set_version(text, &version)
                .expect("a manifest with a version")
                .into_bytes()
        } else {
            bytes.to_vec()
        };
        files.push((format!("plugins/{path}"), bytes));
    }
    files
}

/// The managed directory: `plugin` under secondo's state directory.
pub fn managed_dir() -> Result<PathBuf, String> {
    Ok(secondo_core::supervisor::default_state_dir()?.join("plugin"))
}

/// Whether `path` is a relative path of plain components.
fn plain_relative(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.contains(':')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

/// The files a marker lists, or why it cannot be used. `Ok(None)` when
/// there is no marker.
fn read_marker(dir: &Path) -> Result<Option<Vec<String>>, String> {
    let path = dir.join(MARKER);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("could not read {}: {e}", path.display())),
    };
    let invalid = || {
        format!(
            "{} is not a marker secondo can read; remove the directory and run the install again",
            path.display()
        )
    };
    let value: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    if value["managed_by"] != "secondo" {
        return Err(invalid());
    }
    let files = value["files"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|f| f.as_str().filter(|f| plain_relative(f)).map(str::to_string))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(invalid)?;
    Ok(Some(files))
}

/// Hold the lock for the managed directory `dir` until the returned file is
/// dropped. The lock file sits beside `dir` and outlives it, so every
/// caller locks the same file.
pub fn lock(dir: &Path) -> Result<File, String> {
    let mut name = dir.file_name().unwrap_or_default().to_os_string();
    name.push(".lock");
    let path = dir.with_file_name(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
    }
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| format!("could not open {}: {e}", path.display()))?;
    file.lock()
        .map_err(|e| format!("could not lock {}: {e}", path.display()))?;
    Ok(file)
}

/// `dir` joined with the plain relative path `rel`, refusing a path whose
/// directories below `dir` are not real directories (a symlink or junction
/// would lead writes and deletions outside it). Missing directories are
/// fine: they are created as real ones.
fn inside(dir: &Path, rel: &str) -> Result<PathBuf, String> {
    if !plain_relative(rel) {
        return Err(format!("refusing the path {rel:?}"));
    }
    let mut at = dir.to_path_buf();
    let parts: Vec<&str> = rel.split('/').collect();
    for part in &parts[..parts.len() - 1] {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
            Ok(_) => {
                return Err(format!(
                    "{} is not a plain directory; remove it and run the install again",
                    at.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("could not inspect {}: {e}", at.display())),
        }
    }
    at.push(parts[parts.len() - 1]);
    Ok(at)
}

/// Remove `rel` under `dir` if it is there.
fn remove_inside(dir: &Path, rel: &str) -> Result<(), String> {
    let path = inside(dir, rel)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("could not remove {}: {e}", path.display())),
    }
}

/// Write `rel` under `dir` through a temporary file created afresh, then
/// renamed into place.
fn write_inside(dir: &Path, rel: &str, bytes: &[u8]) -> Result<(), String> {
    let path = inside(dir, rel)?;
    let tmp_rel = format!("{rel}{TMP}");
    let tmp = inside(dir, &tmp_rel)?;
    let fail = |e: std::io::Error| format!("could not write {}: {e}", path.display());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(fail)?;
    }
    // Check again: the directories exist now.
    inside(dir, rel)?;
    remove_inside(dir, &tmp_rel)?;
    {
        let mut f = File::options()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(fail)?;
        f.write_all(bytes).map_err(fail)?;
        f.sync_all().map_err(fail)?;
    }
    std::fs::rename(&tmp, &path).map_err(fail)
}

fn marker_bytes(files: &[String]) -> Vec<u8> {
    document(json!({
        "managed_by": "secondo",
        "version": plugin_version(),
        "files": files,
    }))
}

/// Remove the now-empty parent directories of `files`, deepest first.
fn prune(dir: &Path, files: &[String]) {
    let mut parents: BTreeSet<PathBuf> = BTreeSet::new();
    for f in files {
        let mut p = Path::new(f).parent();
        while let Some(d) = p.filter(|d| !d.as_os_str().is_empty()) {
            parents.insert(d.to_path_buf());
            p = d.parent();
        }
    }
    let mut parents: Vec<PathBuf> = parents.into_iter().collect();
    parents.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
    for p in parents {
        // Fails when not empty, which is the point.
        let _ = std::fs::remove_dir(dir.join(p));
    }
}

/// Write the payload into `dir`. It refuses a directory that holds other
/// files and no marker, and removes the files an earlier install wrote
/// that this payload no longer has. The caller holds [`lock`].
///
/// The marker is written first, naming every file this run may leave
/// behind, so an interrupted install can be run again or uninstalled.
pub fn install(dir: &Path) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let old = match read_marker(dir)? {
        Some(files) => files,
        None => {
            // A first marker left half written by an interrupted install.
            remove_inside(dir, &format!("{MARKER}{TMP}"))?;
            let foreign = std::fs::read_dir(dir)
                .map_err(|e| format!("could not read {}: {e}", dir.display()))?
                .next()
                .is_some();
            if foreign {
                return Err(format!(
                    "{} holds files secondo did not write; move them away and run the install again",
                    dir.display()
                ));
            }
            Vec::new()
        }
    };
    let files = payload();
    let new: Vec<String> = files.iter().map(|(p, _)| p.clone()).collect();
    let mut intent: BTreeSet<String> = old.iter().cloned().collect();
    for p in &new {
        intent.insert(p.clone());
        intent.insert(format!("{p}{TMP}"));
    }
    write_inside(
        dir,
        MARKER,
        &marker_bytes(&intent.into_iter().collect::<Vec<_>>()),
    )?;
    let stale: Vec<String> = old.into_iter().filter(|p| !new.contains(p)).collect();
    for p in &stale {
        remove_inside(dir, p)?;
    }
    prune(dir, &stale);
    for (p, bytes) in &files {
        write_inside(dir, p, bytes)?;
    }
    write_inside(dir, MARKER, &marker_bytes(&new))
}

/// What [`remove`] did.
#[derive(Debug, PartialEq, Eq)]
pub enum Removed {
    /// The files and the directory are gone.
    All,
    /// There was no managed directory.
    Nothing,
    /// The directory holds files secondo did not write; they were left.
    LeftOthers,
}

/// Remove the files the marker lists, the marker, and the directory once
/// it is empty. The caller holds [`lock`].
pub fn remove(dir: &Path) -> Result<Removed, String> {
    if !dir.exists() {
        return Ok(Removed::Nothing);
    }
    let Some(files) = read_marker(dir)? else {
        return Ok(Removed::LeftOthers);
    };
    for p in &files {
        remove_inside(dir, p)?;
    }
    prune(dir, &files);
    remove_inside(dir, MARKER)?;
    match std::fs::remove_dir(dir) {
        Ok(()) => Ok(Removed::All),
        Err(_) => Ok(Removed::LeftOthers),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on_disk(root: &Path) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(root, &p, out);
                } else {
                    let rel = p.strip_prefix(root).unwrap();
                    out.push(
                        rel.components()
                            .map(|c| c.as_os_str().to_string_lossy().into_owned())
                            .collect::<Vec<_>>()
                            .join("/"),
                    );
                }
            }
        }
        let mut out = Vec::new();
        walk(root, root, &mut out);
        out.sort();
        out
    }

    #[test]
    fn every_plugin_file_is_embedded() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("plugins");
        let mut embedded: Vec<String> = EMBEDDED.iter().map(|(p, _)| p.to_string()).collect();
        embedded.sort();
        assert_eq!(
            embedded,
            on_disk(&root),
            "list every file under plugins/ in EMBEDDED"
        );
    }

    #[test]
    fn the_manifests_carry_the_plugin_version() {
        let version = plugin_version();
        assert!(version.starts_with(concat!(env!("CARGO_PKG_VERSION"), "+")));
        assert_eq!(version.len(), env!("CARGO_PKG_VERSION").len() + 13);
        let files = payload();
        for m in MANIFESTS {
            let (_, bytes) = files
                .iter()
                .find(|(p, _)| *p == format!("plugins/{m}"))
                .unwrap();
            let v: Value = serde_json::from_slice(bytes).unwrap();
            assert_eq!(v["version"], version.as_str(), "{m}");
            assert_eq!(v["name"], "secondo");
        }
        for (p, bytes) in &files {
            if p.ends_with(".json") {
                serde_json::from_slice::<Value>(bytes).unwrap_or_else(|e| panic!("{p}: {e}"));
            }
        }
    }

    #[test]
    fn the_marketplaces_point_at_the_plugins() {
        let dir = tempfile::tempdir().unwrap();
        install(dir.path()).unwrap();
        let claude: Value = serde_json::from_slice(
            &std::fs::read(dir.path().join(".claude-plugin/marketplace.json")).unwrap(),
        )
        .unwrap();
        let src = claude["plugins"][0]["source"].as_str().unwrap();
        assert!(
            dir.path()
                .join(src)
                .join(".claude-plugin/plugin.json")
                .is_file()
        );
        let codex: Value = serde_json::from_slice(
            &std::fs::read(dir.path().join(".agents/plugins/marketplace.json")).unwrap(),
        )
        .unwrap();
        let src = codex["plugins"][0]["source"]["path"].as_str().unwrap();
        assert!(
            dir.path()
                .join(src)
                .join(".codex-plugin/plugin.json")
                .is_file()
        );
    }

    #[test]
    fn install_refreshes_its_own_files_and_refuses_others() {
        let dir = tempfile::tempdir().unwrap();
        let managed = dir.path().join("plugin");
        install(&managed).unwrap();
        // A file an older install wrote and this payload no longer has.
        std::fs::create_dir_all(managed.join("plugins/claude/old")).unwrap();
        std::fs::write(managed.join("plugins/claude/old/gone.md"), "x").unwrap();
        let mut marker: Value =
            serde_json::from_slice(&std::fs::read(managed.join(MARKER)).unwrap()).unwrap();
        marker["files"]
            .as_array_mut()
            .unwrap()
            .push("plugins/claude/old/gone.md".into());
        std::fs::write(managed.join(MARKER), marker.to_string()).unwrap();
        // A changed file is put back.
        std::fs::write(managed.join("plugins/claude/commands/ask.md"), "edited").unwrap();
        install(&managed).unwrap();
        assert!(!managed.join("plugins/claude/old").exists());
        assert_ne!(
            std::fs::read(managed.join("plugins/claude/commands/ask.md")).unwrap(),
            b"edited"
        );
        let mut expected: Vec<String> = payload().into_iter().map(|(p, _)| p).collect();
        expected.push(MARKER.into());
        expected.sort();
        assert_eq!(on_disk(&managed), expected);

        let foreign = dir.path().join("foreign");
        std::fs::create_dir_all(&foreign).unwrap();
        std::fs::write(foreign.join("mine.txt"), "keep").unwrap();
        let err = install(&foreign).unwrap_err();
        assert!(err.contains("did not write"), "{err}");
        assert_eq!(std::fs::read(foreign.join("mine.txt")).unwrap(), b"keep");
    }

    #[test]
    fn a_marker_naming_a_path_outside_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let managed = dir.path().join("plugin");
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::write(dir.path().join("outside.txt"), "keep").unwrap();
        std::fs::write(
            managed.join(MARKER),
            r#"{"managed_by":"secondo","files":["../outside.txt"]}"#,
        )
        .unwrap();
        assert!(remove(&managed).unwrap_err().contains("not a marker"));
        assert!(install(&managed).unwrap_err().contains("not a marker"));
        assert!(dir.path().join("outside.txt").exists());
    }

    #[test]
    fn remove_deletes_only_what_install_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let managed = dir.path().join("plugin");
        assert_eq!(remove(&managed).unwrap(), Removed::Nothing);
        install(&managed).unwrap();
        assert_eq!(remove(&managed).unwrap(), Removed::All);
        assert!(!managed.exists());

        install(&managed).unwrap();
        std::fs::write(managed.join("plugins/claude/notes.txt"), "mine").unwrap();
        assert_eq!(remove(&managed).unwrap(), Removed::LeftOthers);
        assert_eq!(on_disk(&managed), ["plugins/claude/notes.txt"]);
    }

    #[test]
    fn an_interrupted_install_can_be_run_again_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let managed = dir.path().join("plugin");
        // Killed while writing the first marker.
        std::fs::create_dir_all(&managed).unwrap();
        std::fs::write(managed.join(format!("{MARKER}{TMP}")), "{").unwrap();
        install(&managed).unwrap();
        std::fs::remove_dir_all(&managed).unwrap();
        // As if killed after the first marker and part of the payload,
        // with a temporary file left.
        std::fs::create_dir_all(managed.join("plugins/claude/commands")).unwrap();
        let mut intent: Vec<String> = Vec::new();
        for (p, _) in payload() {
            intent.push(format!("{p}{TMP}"));
            intent.push(p);
        }
        std::fs::write(managed.join(MARKER), marker_bytes(&intent)).unwrap();
        std::fs::write(managed.join("plugins/claude/commands/ask.md"), "half").unwrap();
        std::fs::write(
            managed.join(format!("plugins/claude/commands/jobs.md{TMP}")),
            "half",
        )
        .unwrap();
        install(&managed).unwrap();
        let mut expected: Vec<String> = payload().into_iter().map(|(p, _)| p).collect();
        expected.push(MARKER.into());
        expected.sort();
        assert_eq!(on_disk(&managed), expected);

        std::fs::write(
            managed.join(format!("plugins/claude/commands/ask.md{TMP}")),
            "half",
        )
        .unwrap();
        std::fs::write(managed.join(MARKER), marker_bytes(&intent)).unwrap();
        assert_eq!(remove(&managed).unwrap(), Removed::All);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_inside_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let managed = dir.path().join("plugin");
        install(&managed).unwrap();
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("commands")).unwrap();
        std::fs::write(elsewhere.join("commands/ask.md"), "keep").unwrap();
        std::fs::remove_dir_all(managed.join("plugins/claude")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, managed.join("plugins/claude")).unwrap();
        let err = remove(&managed).unwrap_err();
        assert!(err.contains("not a plain directory"), "{err}");
        let err = install(&managed).unwrap_err();
        assert!(err.contains("not a plain directory"), "{err}");
        assert_eq!(
            std::fs::read(elsewhere.join("commands/ask.md")).unwrap(),
            b"keep"
        );
    }

    #[test]
    fn marker_paths_must_be_plain() {
        for bad in ["../x", "/x", "a//b", "C:x", "a\\b", "./a", ""] {
            assert!(!plain_relative(bad), "{bad}");
        }
        assert!(plain_relative("plugins/claude/.mcp.json"));
    }

    #[test]
    fn set_version_replaces_only_the_value() {
        assert_eq!(
            set_version(
                "{\n  \"name\": \"x\",\n  \"version\": \"0.1.0\",\n  \"k\": 1\n}",
                "2+ab"
            )
            .unwrap(),
            "{\n  \"name\": \"x\",\n  \"version\": \"2+ab\",\n  \"k\": 1\n}"
        );
        assert_eq!(set_version("{}", "1"), None);
    }
}
