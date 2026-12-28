//! `secondo_config`: show the config files and settings, and change one.
//! Free: it never starts a model. Every call reads the files again, so a
//! change applies to the next call without a restart.

use std::path::{Path, PathBuf};

use schemars::JsonSchema;
use secondo_core::{ErrorCode, ErrorInfo};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::{USER_ONLY, problems_in, repo_path};
use crate::serve::Unknown;

/// Which config file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// The user file (`$SECONDO_CONFIG` or `~/.config/secondo/config.toml`).
    #[default]
    User,
    /// `.secondo.toml` at the repository root.
    Repository,
}

/// The settings whose value is a list of strings. `SetRequest::value`'s
/// description names them too; a test keeps the two in step.
const LIST_KEYS: [&str; 6] = [
    "backends",
    "ask.backends",
    "review.backends",
    "challenge.backends",
    "delegate.backends",
    "delegate.worktree_copy",
];

/// The settings this tool reads and removes but never assigns: each lifts
/// a limit on what the calling agent's own calls can do, so only the user
/// turns one on, by editing the user file (#585).
const BY_HAND: [&str; 2] = ["allow_extra_args", "allow_full_access"];

/// A change to one setting.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub struct SetRequest {
    /// The setting, dotted for a table key: `wait_seconds`,
    /// `hooks.stop_review`, `review.codex.effort`.
    pub key: String,
    /// The new value: a string, number or boolean, or a list of strings
    /// for `backends`, `ask.backends`, `review.backends`,
    /// `challenge.backends`, `delegate.backends` and
    /// `delegate.worktree_copy`. `null`, or leaving it out, removes the key.
    /// `allow_extra_args` and `allow_full_access` can be removed but not
    /// given a value: the user adds those to the user file by hand.
    #[serde(default)]
    pub value: Value,
    /// The file to change. Default `user`. `max_jobs`, `idle_timeout_seconds`,
    /// `allow_extra_args`, `allow_full_access` and `hooks.stop_review*` can
    /// only be assigned in the user file.
    #[serde(default)]
    pub file: Scope,
    /// Arguments this field does not have.
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: Unknown,
}

/// Arguments of `secondo_config`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(extend("additionalProperties" = false))]
pub struct ConfigInput {
    /// The workspace whose repository file to read. Absolute. Default: the
    /// server's working directory.
    pub workspace: Option<String>,
    /// Change one setting before reporting.
    pub set: Option<SetRequest>,
    /// Arguments this tool does not have; refused before anything runs.
    #[serde(flatten)]
    #[schemars(skip)]
    pub unknown: Unknown,
}

/// One config file.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct FileState {
    /// Which file.
    pub scope: Scope,
    /// Its path.
    pub path: String,
    /// Whether it exists.
    pub exists: bool,
    /// Problems in it; a file with problems fails every paid call.
    pub problems: Vec<String>,
}

/// One setting that a file sets.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Setting {
    /// The dotted key.
    pub key: String,
    /// Its value in effect.
    pub value: Value,
    /// The file it comes from; the repository file wins over the user file.
    pub source: Scope,
    /// For a repository `backends` list: cut to the backends the user's
    /// list also allows, as the value shows (#420).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub narrowed: bool,
    /// The repository key that overrides this user per-tool scalar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shadowed_by: Option<String>,
}

/// The repository scalar that can override a user per-tool key, such as
/// `default_backend` for `ask.backend` or `codex.model` for `review.codex.model`.
/// Backend lists participate in layering.
fn top_level_of(key: &str) -> Option<String> {
    let (verb, rest) = key.split_once('.')?;
    if !["ask", "review", "challenge", "delegate"].contains(&verb) {
        return None;
    }
    match rest {
        "backend" => Some("default_backend".into()),
        "wait_seconds" | "timeout_seconds" => Some(rest.into()),
        _ => {
            let (backend, field) = rest.split_once('.')?;
            (["claude", "codex"].contains(&backend)
                && ["model", "effort", "profile"].contains(&field))
            .then(|| rest.to_string())
        }
    }
}

/// What a `set` changed.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct Change {
    /// The dotted key.
    pub key: String,
    /// The file changed.
    pub path: String,
    /// The value before, `null` when unset.
    pub before: Value,
    /// The value after, `null` when removed.
    pub after: Value,
}

/// Output of `secondo_config`.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
pub struct ConfigOutput {
    /// False when the call failed; `error` says why.
    pub ok: bool,
    /// The failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorInfo>,
    /// The user and repository files.
    pub files: Vec<FileState>,
    /// Every setting a file sets. Anything not listed has its default.
    pub settings: Vec<Setting>,
    /// What `set` changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed: Option<Change>,
    /// Keys only the user file may set.
    pub user_only_keys: Vec<String>,
    /// Backend settings that a `backends` list makes secondo ignore, one
    /// sentence each.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
}

fn invalid(message: impl Into<String>) -> ErrorInfo {
    ErrorInfo::new(ErrorCode::InvalidArgument, message)
}

/// The refusal for assigning a `BY_HAND` key. `true` is answered with where
/// the user puts the line; any other value with how to remove the key.
fn by_hand(key: &str, value: &Value, user: Option<&Path>) -> ErrorInfo {
    let turns_on = match value {
        Value::Bool(on) => *on,
        Value::String(text) => text.trim().eq_ignore_ascii_case("true"),
        _ => false,
    };
    if !turns_on {
        return invalid(format!(
            "secondo_config does not give {key} a value. It is off unless a file sets it: to \
             turn it off, remove the key with `value: null`"
        ));
    }
    let file = match user {
        Some(path) => format!("the user config file {}", path.display()),
        None => "the user config file".to_string(),
    };
    invalid(format!(
        "secondo_config does not set {key}: only the user turns it on. Do not edit the file \
         yourself; ask the user to put the line `{key} = true` at the top level of {file}, \
         above the first `[table]` header, or to change the `{key}` line that is already there"
    ))
}

/// Run the tool without a lock.
#[cfg(test)]
pub fn run(user: Option<&Path>, workspace: &Path, set: Option<&SetRequest>) -> ConfigOutput {
    run_locked(user, workspace, set, None)
}

/// Run the tool, holding a lock under `lock_dir` (the state directory) across
/// the read, edit and write of `set`, so concurrent servers do not lose
/// each other's changes.
pub fn run_locked(
    user: Option<&Path>,
    workspace: &Path,
    set: Option<&SetRequest>,
    lock_dir: Option<&Path>,
) -> ConfigOutput {
    let repo = repo_path(workspace);
    let mut changed = None;
    let mut error = None;
    if let Some(req) = set {
        let path = match req.file {
            Scope::User => user.map(Path::to_path_buf),
            Scope::Repository => Some(repo.clone()),
        };
        match path {
            _ if !req.value.is_null() && BY_HAND.contains(&req.key.as_str()) => {
                error = Some(by_hand(&req.key, &req.value, user));
            }
            Some(path) => match apply(&path, req, lock_dir) {
                Ok(change) => changed = Some(change),
                Err(e) => error = Some(e),
            },
            None => error = Some(invalid("no user config path: set SECONDO_CONFIG or HOME")),
        }
    }
    let mut files = Vec::new();
    let mut settings: Vec<Setting> = Vec::new();
    let mut user_values: Vec<(String, Value)> = Vec::new();
    for (scope, path) in [
        (Scope::User, user.map(Path::to_path_buf)),
        (Scope::Repository, Some(repo)),
    ] {
        let Some(path) = path else { continue };
        let text = std::fs::read_to_string(&path);
        if let Ok(text) = &text
            && let Ok(table) = toml::from_str::<toml::Table>(text)
        {
            let mut leaves = Vec::new();
            flatten("", &table, &mut leaves);
            for (key, value) in leaves {
                let value = serde_json::to_value(value).unwrap_or(Value::Null);
                if scope == Scope::User {
                    user_values.push((key.clone(), value.clone()));
                }
                match settings.iter_mut().find(|s| s.key == key) {
                    Some(s) => {
                        s.value = value;
                        s.source = scope;
                    }
                    None => settings.push(Setting {
                        key,
                        value,
                        source: scope,
                        narrowed: false,
                        shadowed_by: None,
                    }),
                }
            }
        }
        let (exists, problems) = match text {
            Ok(text) => (true, problems_in(&text, scope == Scope::Repository)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (false, Vec::new()),
            Err(e) => (true, vec![format!("could not read: {e}")]),
        };
        files.push(FileState {
            scope,
            exists,
            problems,
            path: path.display().to_string(),
        });
    }
    let from_repo: Vec<String> = settings
        .iter()
        .filter(|s| s.source == Scope::Repository)
        .map(|s| s.key.clone())
        .collect();
    for s in &mut settings {
        if s.source == Scope::User
            && let Some(top) = top_level_of(&s.key)
            && from_repo.contains(&top)
        {
            s.shadowed_by = Some(top);
        }
    }
    // A repository `backends` list is cut to what the user's allows: for
    // `<tool>.backends`, the user's own list for the tool, else theirs at
    // the top level.
    let user_value = |key: &str| user_values.iter().find(|(k, _)| k == key).map(|(_, v)| v);
    for s in &mut settings {
        if s.source != Scope::Repository || !(s.key == "backends" || s.key.ends_with(".backends")) {
            continue;
        }
        let Some(user_list) = user_value(&s.key)
            .or_else(|| user_value("backends"))
            .and_then(Value::as_array)
            .filter(|l| !l.is_empty())
        else {
            continue;
        };
        let Some(repo_list) = s.value.as_array() else {
            continue;
        };
        let kept: Vec<Value> = repo_list
            .iter()
            .filter(|b| user_list.contains(b))
            .cloned()
            .collect();
        if kept.is_empty() {
            s.value = Value::Array(user_list.clone());
            s.source = Scope::User;
        } else if kept.len() < repo_list.len() {
            s.value = Value::Array(kept);
            s.narrowed = true;
        }
    }
    settings.sort_by(|a, b| a.key.cmp(&b.key));
    ConfigOutput {
        ok: error.is_none(),
        error,
        files,
        settings,
        changed,
        user_only_keys: USER_ONLY.iter().map(|k| (*k).to_string()).collect(),
        // From the files as they are now; a file that does not load has
        // its problems listed above instead.
        ignored: crate::config::load(user, Some(workspace))
            .map(|c| c.ignored_backends())
            .unwrap_or_default(),
    }
}

fn flatten(prefix: &str, table: &toml::Table, out: &mut Vec<(String, toml::Value)>) {
    for (k, v) in table {
        let key = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            toml::Value::Table(inner) => flatten(&key, inner, out),
            other => out.push((key, other.clone())),
        }
    }
}

fn to_value(value: &Value) -> Result<Option<toml_edit::Value>, ErrorInfo> {
    let v: toml_edit::Value = match value {
        Value::Null => return Ok(None),
        Value::Bool(b) => (*b).into(),
        Value::String(s) => s.as_str().into(),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => i.into(),
            (None, Some(f)) => f.into(),
            _ => return Err(invalid(format!("value {n} is out of range"))),
        },
        // Lists of strings, for the keys in `LIST_KEYS`.
        Value::Array(items) => {
            let mut list = toml_edit::Array::new();
            for item in items {
                let Value::String(s) = item else {
                    return Err(invalid("a list value must hold only strings"));
                };
                list.push(s.as_str());
            }
            list.into()
        }
        Value::Object(_) => {
            return Err(invalid(
                "value must be a string, number, boolean, list of strings or null",
            ));
        }
    };
    Ok(Some(v))
}

fn apply(path: &Path, req: &SetRequest, lock_dir: Option<&Path>) -> Result<Change, ErrorInfo> {
    crate::serve::refuse_unknown(&req.unknown, "set.", "")?;
    let parts: Vec<&str> = req.key.split('.').collect();
    if parts.len() > 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
    {
        return Err(invalid(format!(
            "key `{}` is not a setting: use a dotted name such as hooks.stop_review",
            req.key
        )));
    }
    let repository = req.file == Scope::Repository;
    if repository && !req.value.is_null() && USER_ONLY.contains(&req.key.as_str()) {
        return Err(invalid(format!(
            "{} can only be set in the user config file",
            req.key
        )));
    }
    // Write through a symlink to its target, so the link stays.
    let target = resolve_link(path);
    let _lock = lock(lock_dir, &target)?;
    // A read-only file is one the user does not want changed.
    if std::fs::metadata(&target).is_ok_and(|m| m.permissions().readonly()) {
        return Err(invalid(format!("{} is read-only", path.display())));
    }
    let mut found = true;
    let old_text = match std::fs::read_to_string(&target) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            found = false;
            String::new()
        }
        Err(e) => return Err(invalid(format!("could not read {}: {e}", path.display()))),
    };
    let read_text = old_text.clone();
    // Edit without a byte order mark and with LF line endings; write both
    // back as the file had them.
    let bom = old_text.starts_with('\u{feff}');
    let old_text = old_text.trim_start_matches('\u{feff}');
    let crlf = old_text.contains("\r\n");
    let old_text = old_text.replace("\r\n", "\n");
    let mut doc: toml_edit::DocumentMut = old_text
        .parse()
        .map_err(|e| invalid(format!("{} is not valid TOML: {e}", path.display())))?;
    if req.value.is_array() && !LIST_KEYS.contains(&req.key.as_str()) {
        return Err(invalid(format!(
            "{} does not take a list; only backends, <tool>.backends and delegate.worktree_copy do",
            req.key
        )));
    }
    let value = to_value(&req.value)?;
    let unchanged = || Change {
        key: req.key.clone(),
        path: path.display().to_string(),
        before: Value::Null,
        after: Value::Null,
    };

    // Walk to the table that holds the key: standard, dotted or inline.
    // Setting creates missing tables (inline inside an inline table);
    // removing under a missing table changes nothing.
    let (last, tables) = parts.split_last().expect("at least one part");
    let mut table: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    let mut inline = false;
    for name in tables {
        if !table.contains_key(name) {
            if value.is_none() {
                return Ok(unchanged());
            }
            let child = if inline {
                toml_edit::Item::Value(toml_edit::Value::InlineTable(toml_edit::InlineTable::new()))
            } else {
                toml_edit::Item::Table(toml_edit::Table::new())
            };
            table.insert(name, child);
        }
        let current = table;
        let item = current.get_mut(name).expect("present or just inserted");
        inline = inline || item.is_inline_table();
        table = item
            .as_table_like_mut()
            .ok_or_else(|| invalid(format!("`{name}` in {} is not a table", path.display())))?;
    }
    let before = table
        .get(last)
        .and_then(|i| i.as_value())
        .map(|v| toml_value_json(&v.to_string()))
        .unwrap_or(Value::Null);
    match (value, table.get_mut(last)) {
        // Replace the value in place, so the key's comments stay.
        (Some(new), Some(toml_edit::Item::Value(old))) if !old.is_inline_table() => {
            let decor = old.decor().clone();
            *old = new;
            *old.decor_mut() = decor;
        }
        (Some(_), Some(item)) if !item.is_none() => {
            return Err(invalid(format!(
                "`{}` in {} is a table, not a setting",
                req.key,
                path.display()
            )));
        }
        (Some(new), _) => {
            table.insert(last, toml_edit::Item::Value(new));
        }
        (None, Some(item)) if item.as_table_like().is_some_and(|t| !t.is_empty()) => {
            return Err(invalid(format!(
                "`{}` in {} is a table, not a setting: remove its settings one at a time",
                req.key,
                path.display()
            )));
        }
        (None, None) => return Ok(unchanged()),
        (None, Some(_)) => {
            table.remove(last);
            // Drop tables the removal left empty.
            prune_empty(doc.as_table_mut(), tables);
        }
    }
    let new_text = keep_leading_comment(&old_text, doc.to_string());

    let known: Vec<String> = problems_in(&old_text, repository);
    let added: Vec<String> = problems_in(&new_text, repository)
        .into_iter()
        .filter(|p| !known.contains(p))
        .collect();
    if !added.is_empty() {
        return Err(invalid(format!(
            "not changed: {} would have {}",
            path.display(),
            added.join("; ")
        )));
    }
    let new_text = if crlf {
        new_text.replace('\n', "\r\n")
    } else {
        new_text
    };
    let new_text = if bom {
        format!("\u{feff}{new_text}")
    } else {
        new_text
    };
    // A removal that empties the file (nothing left, not even a comment)
    // writes no empty file. The repository's own file, not one behind a
    // link, is deleted, so a set then a remove leaves the tree as it was. A
    // file that was missing or already empty when read is left as it is:
    // only what this removal emptied is cleaned up.
    let emptied = req.value.is_null() && new_text.trim_start_matches('\u{feff}').trim().is_empty();
    if emptied {
        let had_settings = found && !old_text.trim().is_empty();
        // The entry read was the file itself, and it still holds what was
        // read: a file put in its place meanwhile is not deleted.
        let own_file = target == path
            && std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file())
            && std::fs::read_to_string(path).is_ok_and(|now| now == read_text);
        if had_settings && repository && own_file {
            std::fs::remove_file(path)
                .map_err(|e| invalid(format!("could not remove {}: {e}", path.display())))?;
        } else if had_settings {
            write_atomic(&target, &new_text)?;
        }
    } else {
        write_atomic(&target, &new_text)?;
    }
    Ok(Change {
        key: req.key.clone(),
        path: path.display().to_string(),
        before,
        after: req.value.clone(),
    })
}

/// Remove the tables along `path` that are empty, deepest first.
fn prune_empty(table: &mut dyn toml_edit::TableLike, path: &[&str]) {
    let Some((first, rest)) = path.split_first() else {
        return;
    };
    let empty = match table.get_mut(first).and_then(|i| i.as_table_like_mut()) {
        Some(child) => {
            prune_empty(child, rest);
            child.is_empty()
        }
        None => false,
    };
    if empty {
        table.remove(first);
    }
}

/// Keep the file's header comment at the top. The header is the comment
/// and blank lines before the first key or table, up to the last blank
/// line in them; comment lines after that blank line belong to the first
/// key or table. With no blank line the whole block is the header.
/// toml_edit writes a new top-level key above the header when it is decor
/// on a table, and drops it with the first key when that key is removed.
fn keep_leading_comment(old_text: &str, new_text: String) -> String {
    let leading: Vec<&str> = old_text
        .split_inclusive('\n')
        .take_while(|line| {
            let line = line.trim();
            line.is_empty() || line.starts_with('#')
        })
        .collect();
    let split = match leading.iter().rposition(|l| l.trim().is_empty()) {
        Some(i) if i + 1 < leading.len() => i + 1,
        _ => leading.len(),
    };
    let header: String = leading[..split].concat();
    let attached = split < leading.len();
    if !header.contains('#') || new_text.starts_with(&header) {
        return new_text;
    }
    let mut out = header.clone();
    if !out.ends_with('\n') {
        out.push('\n');
    }
    match new_text.find(&header) {
        Some(at) => {
            let (before, after) = (&new_text[..at], &new_text[at + header.len()..]);
            out.push_str(before);
            // Keep the first table's own comment apart from the new keys.
            if attached && !before.is_empty() && !before.ends_with("\n\n") {
                out.push('\n');
            }
            out.push_str(after);
        }
        // Removed with the first key: put it back, without doubling the
        // blank line that ends it.
        None if out.ends_with("\n\n") => out.push_str(new_text.trim_start_matches('\n')),
        None => out.push_str(&new_text),
    }
    out
}

/// A TOML value's text as JSON, for `before`.
fn toml_value_json(text: &str) -> Value {
    toml::from_str::<toml::Table>(&format!("v = {text}"))
        .ok()
        .and_then(|t| t.get("v").cloned())
        .and_then(|v| serde_json::to_value(v).ok())
        .unwrap_or(Value::Null)
}

/// The file `path` names: itself, or the end of its symlink chain, even
/// when that file does not exist yet.
fn resolve_link(path: &Path) -> PathBuf {
    let mut p = path.to_path_buf();
    for _ in 0..40 {
        match std::fs::read_link(&p) {
            Ok(next) => {
                p = match p.parent() {
                    Some(dir) if next.is_relative() => dir.join(next),
                    _ => next,
                }
            }
            Err(_) => break,
        }
    }
    p
}

/// Take the lock for config file `target`: a file under `dir/locks`
/// named by a hash of the path, so nothing is added beside the config.
fn lock(dir: Option<&Path>, target: &Path) -> Result<Option<std::fs::File>, ErrorInfo> {
    let Some(dir) = dir else { return Ok(None) };
    let dir = dir.join("locks");
    let fail = |e: std::io::Error| invalid(format!("could not lock {}: {e}", target.display()));
    std::fs::create_dir_all(&dir).map_err(fail)?;
    // FNV-1a: stable across builds, unlike the std hasher.
    let hash = target
        .to_string_lossy()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
            (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
        });
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("config-{hash:016x}.lock")))
        .map_err(fail)?;
    file.lock().map_err(fail)?;
    Ok(Some(file))
}

fn write_atomic(path: &Path, text: &str) -> Result<(), ErrorInfo> {
    let fail = |e: std::io::Error| invalid(format!("could not write {}: {e}", path.display()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(fail)?;
    }
    let tmp: PathBuf = path.with_extension(format!("toml.tmp-{}", std::process::id()));
    std::fs::write(&tmp, text).map_err(fail)?;
    // Keep the file's mode, for example 0600.
    if let Ok(meta) = std::fs::metadata(path) {
        std::fs::set_permissions(&tmp, meta.permissions()).map_err(fail)?;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        fail(e)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_distinguishes_missing_and_unreadable_config_files() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        let repo = repo_path(dir.path());

        let absent = run(Some(&user), dir.path(), None);
        assert!(absent.ok);
        assert_eq!(absent.files.len(), 2);
        for file in absent.files {
            assert!(!file.exists, "{file:?}");
            assert!(file.problems.is_empty(), "{file:?}");
        }

        for path in [&user, &repo] {
            std::fs::write(path, b"# invalid UTF-8: \xff\n").unwrap();
        }
        let unreadable = run(Some(&user), dir.path(), None);
        assert!(unreadable.ok);
        assert!(unreadable.settings.is_empty());
        assert_eq!(unreadable.files.len(), 2);
        for file in unreadable.files {
            assert!(file.exists, "{file:?}");
            assert_eq!(file.problems.len(), 1, "{file:?}");
            assert!(file.problems[0].starts_with("could not read:"), "{file:?}");
        }
    }

    /// The schema an agent reads names every setting that takes a list.
    #[test]
    fn the_value_description_names_every_list_setting() {
        let schema = serde_json::to_value(schemars::schema_for!(SetRequest)).unwrap();
        let description = schema["properties"]["value"]["description"]
            .as_str()
            .unwrap();
        for key in LIST_KEYS {
            assert!(
                description.contains(&format!("`{key}`")),
                "{key}: {description}"
            );
        }
    }

    #[test]
    fn set_takes_a_list_of_strings_for_worktree_copy() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        std::fs::write(&user, "# keep me\n[delegate]\nbranch_ttl_days = 3\n").unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::write(ws.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(ws.join(".git").join("objects")).unwrap();
        std::fs::create_dir_all(ws.join(".git").join("refs")).unwrap();
        let list = serde_json::json!([".env", "secrets/dev.json"]);
        let out = run(
            Some(&user),
            &ws,
            Some(&set("delegate.worktree_copy", list.clone(), Scope::User)),
        );
        assert!(out.ok, "{:?}", out.error);
        let text = std::fs::read_to_string(&user).unwrap();
        assert!(text.contains("# keep me"), "{text}");
        let c = crate::config::load(Some(&user), None).unwrap();
        assert_eq!(c.worktree_copy(), vec![".env", "secrets/dev.json"]);
        assert_eq!(out.changed.unwrap().after, list);

        // `backends` takes a list too, in the repository file.
        let out = run(
            Some(&user),
            &ws,
            Some(&set(
                "backends",
                serde_json::json!(["claude"]),
                Scope::Repository,
            )),
        );
        assert!(out.ok, "{:?}", out.error);
        let c = crate::config::load(Some(&user), Some(&ws)).unwrap();
        assert_eq!(
            c.backends(),
            Some(vec![secondo_backends::BackendKind::Claude])
        );
        assert!(!c.allows_for(
            crate::config::Verb::Review,
            secondo_backends::BackendKind::Codex
        ));
        assert!(c.backends_source().ends_with(".secondo.toml"));
        // A tool's own list too.
        let out = run(
            Some(&user),
            &ws,
            Some(&set(
                "review.backends",
                serde_json::json!(["codex", "claude"]),
                Scope::Repository,
            )),
        );
        assert!(out.ok, "{:?}", out.error);
        let c = crate::config::load(Some(&user), Some(&ws)).unwrap();
        assert_eq!(
            c.backends_for(crate::config::Verb::Review),
            Some(vec![
                secondo_backends::BackendKind::Codex,
                secondo_backends::BackendKind::Claude
            ])
        );
        // An empty list is a config error, so it is refused.
        let out = run(
            Some(&user),
            &ws,
            Some(&set("backends", serde_json::json!([]), Scope::Repository)),
        );
        assert!(!out.ok);

        // A list for any other key, or a list of other things, is refused.
        for key in ["wait_seconds", "review.claude", "codex"] {
            let out = run(
                Some(&user),
                &ws,
                Some(&set(key, serde_json::json!(["a", "b", "c"]), Scope::User)),
            );
            assert!(!out.ok, "{key}");
            assert!(
                out.error.unwrap().message.contains("does not take a list"),
                "{key}"
            );
        }
        let out = run(
            Some(&user),
            &ws,
            Some(&set(
                "delegate.worktree_copy",
                serde_json::json!([1]),
                Scope::User,
            )),
        );
        assert!(!out.ok);
        assert_eq!(
            crate::config::load(Some(&user), None)
                .unwrap()
                .worktree_copy(),
            vec![".env", "secrets/dev.json"]
        );
    }

    fn set(key: &str, value: Value, file: Scope) -> SetRequest {
        SetRequest {
            key: key.into(),
            value,
            file,
            unknown: Unknown::default(),
        }
    }

    #[test]
    fn user_per_tool_key_is_marked_shadowed_by_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        std::fs::write(
            &user,
            "[ask]\nbackend = \"codex\"\nwait_seconds = 0\n[review.codex]\nmodel = \"a\"\neffort = \"low\"\n",
        )
        .unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::write(ws.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(ws.join(".git").join("objects")).unwrap();
        std::fs::create_dir_all(ws.join(".git").join("refs")).unwrap();
        std::fs::write(
            ws.join(".secondo.toml"),
            "default_backend = \"claude\"\n[codex]\nmodel = \"b\"\n",
        )
        .unwrap();
        let out = run(Some(&user), &ws, None);
        let shadow = |key: &str| {
            out.settings
                .iter()
                .find(|s| s.key == key)
                .unwrap()
                .shadowed_by
                .clone()
        };
        assert_eq!(shadow("ask.backend").as_deref(), Some("default_backend"));
        assert_eq!(shadow("review.codex.model").as_deref(), Some("codex.model"));
        assert_eq!(shadow("ask.wait_seconds"), None);
        assert_eq!(shadow("review.codex.effort"), None);
    }

    #[test]
    fn user_per_tool_backend_lists_are_reported_as_part_of_layering() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        let repo = repo_path(dir.path());
        std::fs::write(
            &user,
            "backends = [\"claude\", \"codex\"]\n[ask]\nbackends = [\"claude\"]\n",
        )
        .unwrap();

        for repository_config in [
            "backends = [\"codex\"]\n",
            "backends = [\"codex\", \"claude\"]\n",
        ] {
            std::fs::write(&repo, repository_config).unwrap();
            let report = run(Some(&user), dir.path(), None);
            assert!(report.ok);
            let setting = report
                .settings
                .iter()
                .find(|setting| setting.key == "ask.backends")
                .unwrap();
            assert_eq!(setting.source, Scope::User);
            assert_eq!(setting.value, serde_json::json!(["claude"]));
            assert!(setting.shadowed_by.is_none(), "{setting:?}");
            let config = crate::config::load(Some(&user), Some(dir.path())).unwrap();
            assert_eq!(
                config.backends_for(crate::config::Verb::Ask),
                Some(vec![secondo_backends::BackendKind::Claude])
            );
        }
    }

    #[test]
    fn a_repository_backends_list_is_reported_as_the_users_narrows_it() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        std::fs::write(&user, "backends = [\"claude\"]\n").unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".git").join("objects")).unwrap();
        std::fs::create_dir_all(ws.join(".git").join("refs")).unwrap();
        std::fs::write(ws.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let report = |repo: &str| {
            std::fs::write(ws.join(".secondo.toml"), repo).unwrap();
            run(Some(&user), &ws, None).settings
        };
        let find = |settings: &[Setting], key: &str| {
            let s = settings.iter().find(|s| s.key == key).unwrap();
            (s.value.clone(), s.source, s.narrowed)
        };
        let settings = report(
            "backends = [\"codex\", \"claude\"]\n[review]\nbackends = [\"codex\", \"claude\"]\n",
        );
        assert_eq!(
            find(&settings, "backends"),
            (serde_json::json!(["claude"]), Scope::Repository, true)
        );
        // A tool's list is cut by the user's top-level one.
        assert_eq!(
            find(&settings, "review.backends"),
            (serde_json::json!(["claude"]), Scope::Repository, true)
        );
        // Nothing in common: the user's list is the one in effect.
        let settings = report("backends = [\"codex\"]\n");
        assert_eq!(
            find(&settings, "backends"),
            (serde_json::json!(["claude"]), Scope::User, false)
        );
        // Already within the user's list: unchanged.
        let settings = report("backends = [\"claude\"]\n");
        assert_eq!(
            find(&settings, "backends"),
            (serde_json::json!(["claude"]), Scope::Repository, false)
        );
    }

    /// A set then a remove leaves no empty `.secondo.toml` behind (#384).
    #[test]
    fn removing_the_last_setting_deletes_an_empty_repository_file() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("cfg").join("config.toml");
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".git").join("objects")).unwrap();
        std::fs::create_dir_all(ws.join(".git").join("refs")).unwrap();
        std::fs::write(ws.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let file = ws.join(".secondo.toml");
        let list = Value::from(vec!["claude"]);

        let out = run(
            Some(&user),
            &ws,
            Some(&set("backends", list, Scope::Repository)),
        );
        assert!(out.ok, "{:?}", out.error);
        assert!(file.exists());
        let out = run(
            Some(&user),
            &ws,
            Some(&set("backends", Value::Null, Scope::Repository)),
        );
        assert!(out.ok, "{:?}", out.error);
        assert!(!file.exists(), "{:?}", std::fs::read_to_string(&file));

        // Removing a key that is not there creates no file.
        let out = run(
            Some(&user),
            &ws,
            Some(&set("backends", Value::Null, Scope::Repository)),
        );
        assert!(out.ok, "{:?}", out.error);
        assert!(!file.exists());
        let out = run(
            Some(&user),
            &ws,
            Some(&set("wait_seconds", Value::Null, Scope::User)),
        );
        assert!(out.ok, "{:?}", out.error);
        assert!(!user.exists());

        // A linked file stays, empty: the link's target may be shared.
        #[cfg(unix)]
        {
            let shared = dir.path().join("shared.toml");
            std::fs::write(&shared, "wait_seconds = 30\n").unwrap();
            std::os::unix::fs::symlink(&shared, &file).unwrap();
            let out = run(
                Some(&user),
                &ws,
                Some(&set("wait_seconds", Value::Null, Scope::Repository)),
            );
            assert!(out.ok, "{:?}", out.error);
            assert!(file.symlink_metadata().unwrap().file_type().is_symlink());
            assert_eq!(std::fs::read_to_string(&shared).unwrap(), "");
            std::fs::remove_file(&file).unwrap();
        }

        // A file with a comment left in it stays.
        std::fs::write(&file, "# ours\nwait_seconds = 30\n").unwrap();
        let out = run(
            Some(&user),
            &ws,
            Some(&set("wait_seconds", Value::Null, Scope::Repository)),
        );
        assert!(out.ok, "{:?}", out.error);
        assert_eq!(std::fs::read_to_string(&file).unwrap().trim(), "# ours");
    }

    #[test]
    fn set_keeps_comments_and_reports_sources() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("cfg").join("config.toml");
        std::fs::create_dir_all(user.parent().unwrap()).unwrap();
        std::fs::write(&user, "# my defaults\nwait_seconds = 60 # short\n").unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join(".git")).unwrap();
        std::fs::write(ws.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(ws.join(".git").join("objects")).unwrap();
        std::fs::create_dir_all(ws.join(".git").join("refs")).unwrap();
        std::fs::write(ws.join(".secondo.toml"), "wait_seconds = 30\n").unwrap();

        let out = run(
            Some(&user),
            &ws,
            Some(&set("hooks.stop_review", Value::Bool(true), Scope::User)),
        );
        assert!(out.ok, "{:?}", out.error);
        let text = std::fs::read_to_string(&user).unwrap();
        assert!(
            text.contains("# my defaults") && text.contains("# short"),
            "{text}"
        );
        assert!(text.contains("[hooks]\nstop_review = true"), "{text}");
        let wait = out
            .settings
            .iter()
            .find(|s| s.key == "wait_seconds")
            .unwrap();
        assert_eq!(
            (wait.value.clone(), wait.source),
            (Value::from(30), Scope::Repository)
        );
        let change = out.changed.unwrap();
        assert_eq!(
            (change.before, change.after),
            (Value::Null, Value::Bool(true))
        );

        let out = run(
            Some(&user),
            &ws,
            Some(&set("wait_seconds", Value::Null, Scope::User)),
        );
        assert_eq!(out.changed.unwrap().before, Value::from(60));
        assert!(
            !std::fs::read_to_string(&user)
                .unwrap()
                .contains("wait_seconds")
        );
    }

    #[test]
    fn set_keeps_the_changed_keys_comments() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        std::fs::write(
            &user,
            "# header comment\n\n# how long to wait\nwait_seconds = 60  # short\n\n[hooks]\n# gate on?\nstop_review = false # off for now\n",
        )
        .unwrap();
        for (key, value) in [
            ("wait_seconds", Value::from(90)),
            ("hooks.stop_review", Value::Bool(true)),
        ] {
            let out = run(Some(&user), dir.path(), Some(&set(key, value, Scope::User)));
            assert!(out.ok, "{:?}", out.error);
        }
        assert_eq!(
            std::fs::read_to_string(&user).unwrap(),
            "# header comment\n\n# how long to wait\nwait_seconds = 90  # short\n\n[hooks]\n# gate on?\nstop_review = true # off for now\n"
        );
    }

    #[test]
    fn removing_under_a_missing_table_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        std::fs::write(&user, "wait_seconds = 60\n").unwrap();
        let out = run(
            Some(&user),
            dir.path(),
            Some(&set("review.wait_seconds", Value::Null, Scope::User)),
        );
        assert!(out.ok, "{:?}", out.error);
        let change = out.changed.unwrap();
        assert_eq!((change.before, change.after), (Value::Null, Value::Null));
        assert_eq!(
            std::fs::read_to_string(&user).unwrap(),
            "wait_seconds = 60\n"
        );
    }

    #[test]
    fn removing_a_misplaced_user_only_setting_repairs_repository_config() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        let repo = repo_path(dir.path());
        std::fs::write(&user, "max_jobs = 4\n").unwrap();
        let original = "# Local defaults\nmax_jobs = 2\nwait_seconds = 30\n";
        std::fs::write(&repo, original).unwrap();

        let assignment = run(
            Some(&user),
            dir.path(),
            Some(&set("max_jobs", 3.into(), Scope::Repository)),
        );
        assert!(!assignment.ok);
        assert_eq!(std::fs::read_to_string(&repo).unwrap(), original);

        let repair = run(
            Some(&user),
            dir.path(),
            Some(&set("max_jobs", Value::Null, Scope::Repository)),
        );
        assert!(repair.ok, "{:?}", repair.error);
        let change = repair.changed.unwrap();
        assert_eq!(change.before, 2);
        assert!(change.after.is_null());
        assert!(repair.files.iter().all(|file| file.problems.is_empty()));
        assert_eq!(
            std::fs::read_to_string(&repo).unwrap(),
            "# Local defaults\nwait_seconds = 30\n"
        );
        let config = crate::config::load(Some(&user), Some(dir.path())).unwrap();
        assert_eq!(config.max_jobs(), Some(4));
        assert_eq!(config.wait_seconds(crate::config::Verb::Ask), Some(30));
    }

    #[test]
    fn removing_an_absent_setting_preserves_config_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        let repo = repo_path(dir.path());
        for (scope, file) in [(Scope::Repository, &repo), (Scope::User, &user)] {
            for contents in [
                "[ask] # Local ask settings\n",
                "wait_seconds = 30\n\n[ask] # Local ask settings\n",
            ] {
                std::fs::write(file, contents).unwrap();
                let result = run(
                    Some(&user),
                    dir.path(),
                    Some(&set("ask.wait_seconds", Value::Null, scope)),
                );
                assert!(result.ok, "{:?}", result.error);
                let change = result.changed.unwrap();
                assert_eq!((change.before, change.after), (Value::Null, Value::Null));
                assert_eq!(
                    std::fs::read(file).ok().as_deref(),
                    Some(contents.as_bytes())
                );
            }
        }
    }

    #[test]
    fn set_edits_inline_and_dotted_tables() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        std::fs::write(
            &user,
            "hooks = { session = true }\nclaude.model = \"opus\"\n",
        )
        .unwrap();
        for (key, value) in [
            ("hooks.inbox", Value::Bool(false)),
            ("hooks.session", Value::Bool(false)),
            ("claude.effort", Value::from("high")),
        ] {
            let out = run(Some(&user), dir.path(), Some(&set(key, value, Scope::User)));
            assert!(out.ok, "{key}: {:?}", out.error);
        }
        let text = std::fs::read_to_string(&user).unwrap();
        let table: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(
            table["hooks"]["inbox"],
            toml::Value::Boolean(false),
            "{text}"
        );
        assert_eq!(
            table["hooks"]["session"],
            toml::Value::Boolean(false),
            "{text}"
        );
        assert_eq!(table["claude"]["effort"].as_str(), Some("high"), "{text}");
        assert!(text.starts_with("hooks = {"), "inline form kept: {text}");

        // A table is not a setting.
        let out = run(
            Some(&user),
            dir.path(),
            Some(&set("hooks", Value::Bool(true), Scope::User)),
        );
        assert!(!out.ok);
        assert!(out.error.unwrap().message.contains("is a table"));
    }

    #[cfg(unix)]
    #[test]
    fn set_writes_through_a_symlink_and_keeps_the_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles").join("real.toml");
        std::fs::create_dir_all(real.parent().unwrap()).unwrap();
        std::fs::write(&real, "wait_seconds = 10\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.path().join("config.toml");
        std::os::unix::fs::symlink("dotfiles/real.toml", &link).unwrap();

        let out = run(
            Some(&link),
            dir.path(),
            Some(&set("wait_seconds", Value::from(11), Scope::User)),
        );
        assert!(out.ok, "{:?}", out.error);
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            "wait_seconds = 11\n"
        );
        let mode = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn concurrent_sets_all_land() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        let locks = dir.path().join("state");
        let keys = [
            ("wait_seconds", Value::from(1)),
            ("timeout_seconds", Value::from(100)),
            ("default_backend", Value::from("claude")),
            ("claude.model", Value::from("opus")),
            ("codex.effort", Value::from("high")),
            ("review.max_findings", Value::from(5)),
            ("hooks.session", Value::Bool(true)),
            ("hooks.inbox", Value::Bool(true)),
        ];
        let barrier = std::sync::Barrier::new(keys.len());
        std::thread::scope(|scope| {
            for (key, value) in &keys {
                let (user, locks, barrier, ws) = (&user, &locks, &barrier, dir.path());
                scope.spawn(move || {
                    let req = set(key, value.clone(), Scope::User);
                    barrier.wait();
                    let out = run_locked(Some(user), ws, Some(&req), Some(locks));
                    assert!(out.ok, "{key}: {:?}", out.error);
                });
            }
        });
        let out = run(Some(&user), dir.path(), None);
        let set_keys: Vec<&str> = out.settings.iter().map(|s| s.key.as_str()).collect();
        for (key, _) in &keys {
            assert!(set_keys.contains(key), "{key} missing from {set_keys:?}");
        }
    }

    #[test]
    fn a_leading_comment_stays_on_top() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        for (before, key, value, after) in [
            (
                "# header comment\n",
                "wait_seconds",
                Value::from(3),
                "# header comment\nwait_seconds = 3\n",
            ),
            (
                "# header comment\n\n",
                "claude.model",
                Value::from("haiku"),
                "# header comment\n\n[claude]\nmodel = \"haiku\"\n",
            ),
            (
                "# header comment\n[claude]\nmodel=\"haiku\"\n",
                "wait_seconds",
                Value::from(3),
                "# header comment\nwait_seconds = 3\n[claude]\nmodel=\"haiku\"\n",
            ),
            (
                "# head\ndefault_backend = \"codex\"\n",
                "wait_seconds",
                Value::from(3),
                "# head\ndefault_backend = \"codex\"\nwait_seconds = 3\n",
            ),
        ] {
            std::fs::write(&user, before).unwrap();
            let out = run(Some(&user), dir.path(), Some(&set(key, value, Scope::User)));
            assert!(out.ok, "{before:?}: {:?}", out.error);
            assert_eq!(std::fs::read_to_string(&user).unwrap(), after, "{before:?}");
        }
    }

    #[test]
    fn the_header_survives_removals_table_comments_and_crlf() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        for (before, key, value, after) in [
            // #111: removing the first key keeps the header.
            (
                "# header\nwait_seconds = 1\n",
                "wait_seconds",
                Value::Null,
                "# header\n",
            ),
            (
                "# header\nwait_seconds = 1\n[claude]\nmodel=\"h\"\n",
                "wait_seconds",
                Value::Null,
                "# header\n[claude]\nmodel=\"h\"\n",
            ),
            (
                "# header\n\n# the wait\nwait_seconds = 1\ntimeout_seconds = 9\n",
                "wait_seconds",
                Value::Null,
                "# header\n\ntimeout_seconds = 9\n",
            ),
            // #112: the comment right above a table stays with it.
            (
                "# h1\n# h2\n\n# about claude\n[claude]\nmodel=\"haiku\"\n",
                "wait_seconds",
                Value::from(3),
                "# h1\n# h2\n\nwait_seconds = 3\n\n# about claude\n[claude]\nmodel=\"haiku\"\n",
            ),
            // #113: CRLF files keep the header on top and their line endings.
            (
                "# header\r\n[claude]\r\nmodel = \"h\"\r\n",
                "wait_seconds",
                Value::from(2),
                "# header\r\nwait_seconds = 2\r\n[claude]\r\nmodel = \"h\"\r\n",
            ),
            // Removing a table's last key removes the table.
            (
                "wait_seconds = 1\n\n[claude]\nmodel = \"h\"\n",
                "claude.model",
                Value::Null,
                "wait_seconds = 1\n",
            ),
            (
                "[review.codex]\neffort = \"low\"\n",
                "review.codex.effort",
                Value::Null,
                "",
            ),
            // An empty table can be removed by name.
            (
                "wait_seconds = 1\n[claude]\n",
                "claude",
                Value::Null,
                "wait_seconds = 1\n",
            ),
        ] {
            std::fs::write(&user, before).unwrap();
            let out = run(Some(&user), dir.path(), Some(&set(key, value, Scope::User)));
            assert!(out.ok, "{before:?}: {:?}", out.error);
            assert_eq!(std::fs::read_to_string(&user).unwrap(), after, "{before:?}");
        }
    }

    #[test]
    fn a_bom_is_kept_and_blank_lines_are_not_doubled() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        for (before, key, value, after) in [
            (
                "\u{feff}# bom header\r\nwait_seconds = 1\r\n",
                "timeout_seconds",
                Value::from(5),
                "\u{feff}# bom header\r\nwait_seconds = 1\r\ntimeout_seconds = 5\r\n",
            ),
            (
                "\u{feff}wait_seconds = 1\n",
                "wait_seconds",
                Value::from(2),
                "\u{feff}wait_seconds = 2\n",
            ),
            (
                "# header\n\nwait_seconds = 1\n\n[claude]\nmodel = \"h\"\n",
                "wait_seconds",
                Value::Null,
                "# header\n\n[claude]\nmodel = \"h\"\n",
            ),
        ] {
            std::fs::write(&user, before).unwrap();
            let out = run(Some(&user), dir.path(), Some(&set(key, value, Scope::User)));
            assert!(out.ok, "{before:?}: {:?}", out.error);
            assert_eq!(std::fs::read_to_string(&user).unwrap(), after, "{before:?}");
        }
    }

    #[test]
    fn removing_a_table_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        let text = "wait_seconds = 10\nhooks = { session = true }\n[claude]\nmodel = \"haiku\"\n";
        std::fs::write(&user, text).unwrap();
        for key in ["claude", "hooks"] {
            let out = run(
                Some(&user),
                dir.path(),
                Some(&set(key, Value::Null, Scope::User)),
            );
            assert!(!out.ok, "{key}");
            assert!(out.error.unwrap().message.contains("is a table"), "{key}");
        }
        assert_eq!(std::fs::read_to_string(&user).unwrap(), text);
    }

    #[test]
    fn a_read_only_file_is_not_changed() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        std::fs::write(&user, "wait_seconds = 10\n").unwrap();
        let mut perms = std::fs::metadata(&user).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&user, perms.clone()).unwrap();
        let out = run(
            Some(&user),
            dir.path(),
            Some(&set("wait_seconds", Value::from(11), Scope::User)),
        );
        assert!(!out.ok);
        assert!(out.error.unwrap().message.contains("read-only"));
        assert_eq!(
            std::fs::read_to_string(&user).unwrap(),
            "wait_seconds = 10\n"
        );
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(&user, perms).unwrap();
    }

    /// #585: `allow_extra_args` and `allow_full_access` are not assigned
    /// through the tool, in either file and whatever the value. Removing
    /// one still works.
    #[test]
    fn the_keys_only_the_user_turns_on_are_not_assigned() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        let ws = dir.path();
        for key in ["allow_extra_args", "allow_full_access"] {
            for file in [Scope::User, Scope::Repository] {
                // Turning one off is a removal, and the refusal says so
                // without asking for the line that turns it on.
                // Only `true` gets the line that turns the key on: any other
                // value is refused the same way as `false`.
                for value in [Value::Bool(false), Value::from("false"), Value::from(0)] {
                    let out = run(Some(&user), ws, Some(&set(key, value.clone(), file)));
                    assert!(!out.ok, "{key} = {value} in {file:?}");
                    assert!(out.changed.is_none());
                    let error = out.error.unwrap();
                    assert_eq!(error.code, ErrorCode::InvalidArgument);
                    assert!(
                        error.message.contains("remove the key"),
                        "{}",
                        error.message
                    );
                    assert!(!error.message.contains("= true"), "{}", error.message);
                }

                for value in [Value::Bool(true), Value::from("true")] {
                    let out = run(Some(&user), ws, Some(&set(key, value, file)));
                    assert!(!out.ok, "{key} in {file:?}");
                    assert!(out.changed.is_none());
                    let error = out.error.unwrap();
                    assert_eq!(error.code, ErrorCode::InvalidArgument);
                    assert!(error.message.contains("ask the user"), "{}", error.message);
                    assert!(
                        error.message.contains(&format!("`{key} = true`"))
                            && error.message.contains("above the first `[table]` header"),
                        "{}",
                        error.message
                    );
                    assert!(
                        error.message.contains(&user.display().to_string()),
                        "{}",
                        error.message
                    );
                }
            }
        }
        assert!(!user.exists());
        assert!(!ws.join(".secondo.toml").exists());

        // With no user config path the refusal still stands.
        let out = run(
            None,
            ws,
            Some(&set("allow_extra_args", true.into(), Scope::Repository)),
        );
        assert!(!out.ok);
        assert!(out.error.unwrap().message.contains("ask the user"));
        assert!(!ws.join(".secondo.toml").exists());

        // What the user wrote is reported, and can be removed.
        std::fs::write(&user, "allow_extra_args = true\nallow_full_access = true\n").unwrap();
        let out = run(Some(&user), ws, None);
        assert!(out.ok);
        for key in ["allow_extra_args", "allow_full_access"] {
            assert!(
                out.settings.iter().any(|s| s.key == key && s.value == true),
                "{key}"
            );
            let out = run(Some(&user), ws, Some(&set(key, Value::Null, Scope::User)));
            assert!(out.ok, "{:?}", out.error);
            assert_eq!(out.changed.unwrap().before, true);
        }
        let config = crate::config::load(Some(&user), None).unwrap();
        assert!(!config.allow_extra_args() && !config.allow_full_access());
    }

    #[test]
    fn bad_and_user_only_changes_are_refused_and_nothing_is_written() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("config.toml");
        let ws = dir.path();
        for (req, needle) in [
            (
                set("no_such_key", Value::Bool(true), Scope::User),
                "no_such_key",
            ),
            (
                set("wait_seconds", Value::from("soon"), Scope::User),
                "wait_seconds",
            ),
            (
                set("max_jobs", Value::from(2), Scope::Repository),
                "user config file",
            ),
            (
                set("hooks..x", Value::from(1), Scope::User),
                "not a setting",
            ),
            (
                set("wait_seconds", Value::from(9999), Scope::User),
                "must be 0 to 600",
            ),
            (
                set("ask.native", Value::Bool(true), Scope::User),
                "applies only to [review]",
            ),
            (
                set("wait_seconds", serde_json::json!([1]), Scope::User),
                "does not take a list",
            ),
            (
                set("wait_seconds", serde_json::json!({"a": 1}), Scope::User),
                "string, number",
            ),
        ] {
            let out = run(Some(&user), ws, Some(&req));
            assert!(!out.ok);
            let message = out.error.unwrap().message;
            assert!(message.contains(needle), "{message}");
        }
        assert!(!user.exists());
        assert!(!ws.join(".secondo.toml").exists());
    }
}
