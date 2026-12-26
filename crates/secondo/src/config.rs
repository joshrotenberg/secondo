//! Config files: the user's `config.toml` and a repository's
//! `.secondo.toml`.
//!
//! Both are read on every call, so edits apply without a restart. A call
//! argument wins over the repository file, which wins over the user file,
//! which wins over the built-in default. A repository file cannot set the
//! keys that raise limits or unlock flags, since a cloned repository is not
//! trusted to do that.

use std::path::{Path, PathBuf};

use secondo_backends::BackendKind;
use secondo_core::{ErrorCode, ErrorInfo, home_dir};
use serde::Deserialize;

/// The repository config file name.
pub const REPO_FILE: &str = ".secondo.toml";

/// Settings for one backend.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackendDefaults {
    /// Passed to the CLI as given.
    pub model: Option<String>,
    /// Passed to the CLI as given.
    pub effort: Option<String>,
    /// Passed to the CLI as given (Codex only).
    pub profile: Option<String>,
}

impl BackendDefaults {
    fn over(self, base: BackendDefaults) -> BackendDefaults {
        BackendDefaults {
            model: self.model.or(base.model),
            effort: self.effort.or(base.effort),
            profile: self.profile.or(base.profile),
        }
    }
}

/// Settings for one verb.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerbDefaults {
    /// `claude` or `codex`.
    pub backend: Option<BackendKind>,
    /// Overrides the top-level `backends` list for this verb.
    pub backends: Option<Vec<BackendKind>>,
    /// How long a call holds before returning a running job.
    pub wait_seconds: Option<u64>,
    /// Hard limit on a job.
    pub timeout_seconds: Option<u64>,
    /// Review and challenge: keep at most this many findings.
    pub max_findings: Option<usize>,
    /// Review: use Codex's built-in reviewer.
    pub native: Option<bool>,
    /// Review, user file only: `manual`, `auto` or `both`.
    pub trigger: Option<Trigger>,
    /// Review, user file only: the fewest changed lines an automatic
    /// review needs.
    pub auto_min_lines: Option<u64>,
    /// Review and challenge: how much the agent tells the user about the
    /// findings: `silent`, `summary` or `discuss`.
    pub report: Option<Report>,
    /// Delegate, user file only: days to keep a finished job's
    /// `secondo/<job>` branch; 0 keeps branches.
    pub branch_ttl_days: Option<u64>,
    /// Delegate: ignored paths copied into the worktree, relative to the
    /// workspace.
    pub worktree_copy: Option<Vec<String>>,
    /// Delegate: also copy what the repository's `.worktreeinclude` lists.
    pub worktree_include: Option<bool>,
    /// Overrides `[claude]` for this verb.
    pub claude: Option<BackendDefaults>,
    /// Overrides `[codex]` for this verb.
    pub codex: Option<BackendDefaults>,
}

impl VerbDefaults {
    fn over(self, base: VerbDefaults) -> VerbDefaults {
        VerbDefaults {
            backend: self.backend.or(base.backend),
            backends: self.backends.or(base.backends),
            wait_seconds: self.wait_seconds.or(base.wait_seconds),
            timeout_seconds: self.timeout_seconds.or(base.timeout_seconds),
            max_findings: self.max_findings.or(base.max_findings),
            native: self.native.or(base.native),
            trigger: self.trigger.or(base.trigger),
            auto_min_lines: self.auto_min_lines.or(base.auto_min_lines),
            report: self.report.or(base.report),
            branch_ttl_days: self.branch_ttl_days.or(base.branch_ttl_days),
            // Lists add up: a repository file adds paths, it does not
            // replace the user's.
            worktree_copy: match (self.worktree_copy, base.worktree_copy) {
                (Some(mut a), Some(b)) => {
                    for p in b {
                        if !a.contains(&p) {
                            a.push(p);
                        }
                    }
                    Some(a)
                }
                (a, b) => a.or(b),
            },
            worktree_include: self.worktree_include.or(base.worktree_include),
            claude: merge_backend(self.claude, base.claude),
            codex: merge_backend(self.codex, base.codex),
        }
    }
}

fn merge_backend(
    top: Option<BackendDefaults>,
    base: Option<BackendDefaults>,
) -> Option<BackendDefaults> {
    match (top, base) {
        (Some(t), Some(b)) => Some(t.over(b)),
        (t, b) => t.or(b),
    }
}

/// Which hooks run. Session and Inbox default to on, the stop review gate
/// to off.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HooksConfig {
    /// Session hook: records sessions, re-announces jobs after compaction.
    pub session: Option<bool>,
    /// Inbox hook: announces finished background jobs.
    pub inbox: Option<bool>,
    /// Stop gate: when Claude Code stops with uncommitted changes, ask it
    /// to run secondo_review first. `true` or `"block"` blocks the stop,
    /// `"note"` suggests a review on the next prompt, `false` or `"off"`
    /// turns it off.
    pub stop_review: Option<StopReviewSetting>,
    /// The least time between two stop gates in one session.
    pub stop_review_interval_seconds: Option<u64>,
}

/// `hooks.stop_review` as written: a boolean or a mode name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(untagged, expecting = "true, false, \"block\", \"note\" or \"off\"")]
pub enum StopReviewSetting {
    /// `true` blocks, `false` is off.
    Flag(bool),
    /// `"block"`, `"note"` or `"off"`.
    Mode(StopReview),
}

/// When reviews start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    /// Only when the user asks: a slash command or a request.
    #[default]
    Manual,
    /// Hooks ask for a review when a turn ends with enough new changes.
    Auto,
    /// Both: hooks ask, and the user can ask.
    Both,
}

impl Trigger {
    /// The setting's name.
    pub fn name(self) -> &'static str {
        match self {
            Trigger::Manual => "manual",
            Trigger::Auto => "auto",
            Trigger::Both => "both",
        }
    }
}

/// How much the agent tells the user about review findings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Report {
    /// Act on findings and give the review one short line.
    Silent,
    /// Say briefly what the review found and what the agent does about it.
    #[default]
    Summary,
    /// Ask the user before acting on findings.
    Discuss,
}

impl Report {
    /// The setting's name.
    pub fn name(self) -> &'static str {
        match self {
            Report::Silent => "silent",
            Report::Summary => "summary",
            Report::Discuss => "discuss",
        }
    }
}

/// Default `[review] auto_min_lines`.
pub const DEFAULT_AUTO_MIN_LINES: u64 = 20;

/// What the stop review gate does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StopReview {
    /// Off.
    Off,
    /// Block the stop and ask for a review.
    Block,
    /// Let the stop happen; suggest a review on the next prompt.
    Note,
}

impl From<StopReviewSetting> for StopReview {
    fn from(s: StopReviewSetting) -> Self {
        match s {
            StopReviewSetting::Flag(true) => StopReview::Block,
            StopReviewSetting::Flag(false) => StopReview::Off,
            StopReviewSetting::Mode(m) => m,
        }
    }
}

/// Default `stop_review_interval_seconds`.
pub const DEFAULT_STOP_REVIEW_INTERVAL_SECONDS: u64 = 600;

/// One config file as written.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct File {
    /// Backend when a call names none.
    pub default_backend: Option<BackendKind>,
    /// The backends secondo may use; unset allows every one.
    pub backends: Option<Vec<BackendKind>>,
    /// Default `wait_seconds` for every verb.
    pub wait_seconds: Option<u64>,
    /// Default `timeout_seconds` for every verb.
    pub timeout_seconds: Option<u64>,
    /// User file only: jobs at once, across every server.
    pub max_jobs: Option<usize>,
    /// User file only: kill a job after this long with no output.
    pub idle_timeout_seconds: Option<u64>,
    /// User file only: accept `extra_args` on calls.
    pub allow_extra_args: Option<bool>,
    /// User file only: accept `sandbox = "full"` (delegate).
    pub allow_full_access: Option<bool>,
    /// Claude Code defaults.
    pub claude: Option<BackendDefaults>,
    /// Codex defaults.
    pub codex: Option<BackendDefaults>,
    /// `secondo_ask` defaults.
    pub ask: Option<VerbDefaults>,
    /// `secondo_review` defaults.
    pub review: Option<VerbDefaults>,
    /// `secondo_challenge` defaults.
    pub challenge: Option<VerbDefaults>,
    /// `secondo_delegate` defaults.
    pub delegate: Option<VerbDefaults>,
    /// Which hooks run.
    pub hooks: Option<HooksConfig>,
}

/// Keys a repository file may not set, as `table.key` for a table's keys.
/// The stop gate is here because each gate asks for a paid review: a cloned
/// repository must not turn it on.
pub const USER_ONLY: [&str; 9] = [
    "max_jobs",
    "idle_timeout_seconds",
    "allow_extra_args",
    "allow_full_access",
    "hooks.stop_review",
    "hooks.stop_review_interval_seconds",
    "delegate.branch_ttl_days",
    "review.trigger",
    "review.auto_min_lines",
];

/// The longest `wait_seconds` a call may hold.
pub const MAX_WAIT_SECONDS: u64 = 600;

impl File {
    /// Values that parse but that secondo would change or ignore: numbers
    /// out of range, and verb keys in a table they do not apply to (every
    /// verb table shares one struct, so parsing cannot catch those).
    fn value_problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut wait = |key: &str, v: Option<u64>| {
            if v.is_some_and(|v| v > MAX_WAIT_SECONDS) {
                out.push(format!("{key}: must be 0 to {MAX_WAIT_SECONDS}"));
            }
        };
        wait("wait_seconds", self.wait_seconds);
        let verbs = [
            ("ask", &self.ask),
            ("review", &self.review),
            ("challenge", &self.challenge),
            ("delegate", &self.delegate),
        ];
        for (name, v) in verbs {
            wait(
                &format!("{name}.wait_seconds"),
                v.as_ref().and_then(|v| v.wait_seconds),
            );
        }
        if self.backends.as_ref().is_some_and(Vec::is_empty) {
            out.push("backends: must list at least one backend".into());
        }
        for (name, v) in verbs {
            if v.as_ref()
                .and_then(|v| v.backends.as_ref())
                .is_some_and(Vec::is_empty)
            {
                out.push(format!("{name}.backends: must list at least one backend"));
            }
        }
        let mut at_least_one = |key: String, v: Option<u64>| {
            if v == Some(0) {
                out.push(format!("{key}: must be at least 1"));
            }
        };
        at_least_one("timeout_seconds".into(), self.timeout_seconds);
        at_least_one("idle_timeout_seconds".into(), self.idle_timeout_seconds);
        at_least_one("max_jobs".into(), self.max_jobs.map(|n| n as u64));
        for (name, v) in verbs {
            at_least_one(
                format!("{name}.timeout_seconds"),
                v.as_ref().and_then(|v| v.timeout_seconds),
            );
        }
        for (name, v) in verbs {
            let Some(v) = v else { continue };
            let misplaced = [
                ("native", v.native.is_some(), "[review]"),
                ("trigger", v.trigger.is_some(), "[review]"),
                ("auto_min_lines", v.auto_min_lines.is_some(), "[review]"),
                ("report", v.report.is_some(), "[review] and [challenge]"),
                (
                    "max_findings",
                    v.max_findings.is_some(),
                    "[review] and [challenge]",
                ),
                ("branch_ttl_days", v.branch_ttl_days.is_some(), "[delegate]"),
                ("worktree_copy", v.worktree_copy.is_some(), "[delegate]"),
                (
                    "worktree_include",
                    v.worktree_include.is_some(),
                    "[delegate]",
                ),
            ];
            for (key, set, applies) in misplaced {
                let fits = match key {
                    "native" | "trigger" | "auto_min_lines" => name == "review",
                    "report" => name == "review" || name == "challenge",
                    "max_findings" => name == "review" || name == "challenge",
                    _ => name == "delegate",
                };
                if set && !fits {
                    out.push(format!("{name}.{key}: applies only to {applies}"));
                }
            }
        }
        out
    }

    fn user_only_keys_set(&self) -> Vec<&'static str> {
        let hooks = self.hooks.unwrap_or_default();
        let set = [
            self.max_jobs.is_some(),
            self.idle_timeout_seconds.is_some(),
            self.allow_extra_args.is_some(),
            self.allow_full_access.is_some(),
            hooks.stop_review.is_some(),
            hooks.stop_review_interval_seconds.is_some(),
            self.delegate
                .as_ref()
                .is_some_and(|d| d.branch_ttl_days.is_some()),
            self.review.as_ref().is_some_and(|r| r.trigger.is_some()),
            self.review
                .as_ref()
                .is_some_and(|r| r.auto_min_lines.is_some()),
        ];
        USER_ONLY
            .iter()
            .zip(set)
            .filter_map(|(k, s)| s.then_some(*k))
            .collect()
    }

    /// `self` over `base`, key by key.
    fn over(self, base: File) -> File {
        File {
            default_backend: self.default_backend.or(base.default_backend),
            backends: self.backends.or(base.backends),
            wait_seconds: self.wait_seconds.or(base.wait_seconds),
            timeout_seconds: self.timeout_seconds.or(base.timeout_seconds),
            max_jobs: self.max_jobs.or(base.max_jobs),
            idle_timeout_seconds: self.idle_timeout_seconds.or(base.idle_timeout_seconds),
            allow_extra_args: self.allow_extra_args.or(base.allow_extra_args),
            allow_full_access: self.allow_full_access.or(base.allow_full_access),
            claude: merge_backend(self.claude, base.claude),
            codex: merge_backend(self.codex, base.codex),
            ask: merge_verb(self.ask, base.ask),
            review: merge_verb(self.review, base.review),
            challenge: merge_verb(self.challenge, base.challenge),
            delegate: merge_verb(self.delegate, base.delegate),
            hooks: match (self.hooks, base.hooks) {
                (Some(t), Some(b)) => Some(HooksConfig {
                    session: t.session.or(b.session),
                    inbox: t.inbox.or(b.inbox),
                    stop_review: t.stop_review.or(b.stop_review),
                    stop_review_interval_seconds: t
                        .stop_review_interval_seconds
                        .or(b.stop_review_interval_seconds),
                }),
                (t, b) => t.or(b),
            },
        }
    }
}

fn merge_verb(top: Option<VerbDefaults>, base: Option<VerbDefaults>) -> Option<VerbDefaults> {
    match (top, base) {
        (Some(t), Some(b)) => Some(t.over(b)),
        (t, b) => t.or(b),
    }
}

/// A verb with config defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verb {
    /// `secondo_ask`.
    Ask,
    /// `secondo_review`.
    Review,
    /// `secondo_challenge`.
    Challenge,
    /// `secondo_delegate`.
    Delegate,
}

/// The merged config for one call.
#[derive(Debug, Clone, Default)]
pub struct Config {
    /// The files merged key by key, for settings that have one key.
    file: File,
    /// The files as read, repository file first. A setting with both a
    /// per-verb and a top-level key is resolved in each file before the
    /// next, so the repository file's top-level key beats the user file's
    /// per-verb key. Empty when `file` was built directly.
    layers: Vec<File>,
    /// The files that were read, user file first.
    pub sources: Vec<PathBuf>,
}

/// Sources for a message: one, or the first "as narrowed by" the rest.
fn join_sources(mut parts: impl Iterator<Item = String>) -> String {
    let first = parts.next().unwrap_or_else(|| "the secondo config".into());
    let rest: Vec<String> = parts.collect();
    if rest.is_empty() {
        first
    } else {
        format!("{first}, as narrowed by {}", rest.join(" and "))
    }
}

fn verb_of(file: &File, verb: Verb) -> VerbDefaults {
    match verb {
        Verb::Ask => file.ask.clone(),
        Verb::Review => file.review.clone(),
        Verb::Challenge => file.challenge.clone(),
        Verb::Delegate => file.delegate.clone(),
    }
    .unwrap_or_default()
}

impl Verb {
    /// The verb's config table name.
    pub fn name(self) -> &'static str {
        match self {
            Verb::Ask => "ask",
            Verb::Review => "review",
            Verb::Challenge => "challenge",
            Verb::Delegate => "delegate",
        }
    }
}

impl Config {
    /// A config of one file, with no source path.
    #[cfg(test)]
    pub fn from_file(file: File) -> Config {
        Config {
            file,
            ..Config::default()
        }
    }

    fn verb(&self, verb: Verb) -> VerbDefaults {
        verb_of(&self.file, verb)
    }

    /// The files in order of precedence, highest first.
    fn layers(&self) -> Vec<&File> {
        if self.layers.is_empty() {
            vec![&self.file]
        } else {
            self.layers.iter().collect()
        }
    }

    /// The first file, in precedence order, where `pick` finds a value.
    fn first<T>(&self, pick: impl Fn(&File) -> Option<T>) -> Option<T> {
        self.layers().into_iter().find_map(pick)
    }

    /// The backend for a call that names none: in each file, the verb's,
    /// then `default_backend`.
    /// A configured backend that `backends` does not allow is skipped.
    pub fn backend(&self, verb: Verb) -> Option<BackendKind> {
        self.first(|f| verb_of(f, verb).backend.or(f.default_backend))
            .filter(|b| self.allows_for(verb, *b))
    }

    /// The `<tool>.backend` and `default_backend` settings that would pick a
    /// tool's backend but that its `backends` list does not allow, so
    /// [`Config::backend`] skips them: one sentence each, naming the key,
    /// its file and the list (#566).
    pub fn ignored_backends(&self) -> Vec<String> {
        let names = self.layer_names();
        let mut out: Vec<String> = Vec::new();
        for verb in [Verb::Ask, Verb::Review, Verb::Challenge, Verb::Delegate] {
            let found = self.layers().into_iter().enumerate().find_map(|(i, f)| {
                match (verb_of(f, verb).backend, f.default_backend) {
                    (Some(b), _) => Some((i, format!("{}.backend", verb.name()), b)),
                    (None, Some(b)) => Some((i, "default_backend".to_string(), b)),
                    (None, None) => None,
                }
            });
            let Some((i, key, b)) = found else { continue };
            if self.allows_for(verb, b) {
                continue;
            }
            let line = format!(
                "`{key} = \"{}\"` in {} is ignored for {}: it is not in the allowed list (from {})",
                b.program(),
                names[i],
                verb.name(),
                self.backends_source_for(verb)
            );
            out.push(line);
        }
        out
    }

    /// The `backends` lists `pick` finds, layered (#420): the
    /// highest-precedence list, in its own order, keeps only the backends
    /// every lower list also allows. A repository can narrow or reorder
    /// the user's list but not add to it, so it cannot turn back on a
    /// provider the user left out. If nothing is left, the lower lists
    /// decide alone. Also returns which layers decided, for messages.
    fn layered_backends(
        &self,
        pick: impl Fn(&File) -> Option<Vec<BackendKind>>,
    ) -> Option<(Vec<BackendKind>, Vec<usize>)> {
        let lists: Vec<(usize, Vec<BackendKind>)> = self
            .layers()
            .into_iter()
            .enumerate()
            .filter_map(|(i, f)| pick(f).filter(|l| !l.is_empty()).map(|l| (i, l)))
            .collect();
        (0..lists.len()).find_map(|start| {
            let (_, first) = &lists[start];
            let rest = &lists[start + 1..];
            let kept: Vec<BackendKind> = first
                .iter()
                .copied()
                .filter(|k| rest.iter().all(|(_, l)| l.contains(k)))
                .collect();
            (!kept.is_empty()).then(|| (kept, lists[start..].iter().map(|(i, _)| *i).collect()))
        })
    }

    /// The top-level `backends` list, in order; `None` allows every one.
    pub fn backends(&self) -> Option<Vec<BackendKind>> {
        self.layered_backends(|f| f.backends.clone())
            .map(|(l, _)| l)
    }

    /// The `backends` list for a verb, in order of preference: in each
    /// file, the verb's list, then the top-level one, layered as
    /// [`Config::layered_backends`] does. `None` allows every backend.
    pub fn backends_for(&self, verb: Verb) -> Option<Vec<BackendKind>> {
        self.layered_backends(|f| verb_of(f, verb).backends.or_else(|| f.backends.clone()))
            .map(|(l, _)| l)
    }

    /// Whether the verb's `backends` list allows `kind`.
    pub fn allows_for(&self, verb: Verb, kind: BackendKind) -> bool {
        self.backends_for(verb).is_none_or(|b| b.contains(&kind))
    }

    /// The file that sets the top-level `backends`, for messages; both,
    /// "REPO, as narrowed by USER", when the user's list narrows the
    /// repository's.
    pub fn backends_source(&self) -> String {
        let Some((_, used)) = self.layered_backends(|f| f.backends.clone()) else {
            return self.source_of(|f| f.backends.is_some());
        };
        let names = self.layer_names();
        join_sources(used.iter().map(|&i| names[i].clone()))
    }

    /// The file and key that set the verb's `backends` list, for messages;
    /// each file whose list counted when one narrows another.
    pub fn backends_source_for(&self, verb: Verb) -> String {
        let layers = self.layers();
        let names = self.layer_names();
        let Some((_, used)) =
            self.layered_backends(|f| verb_of(f, verb).backends.or_else(|| f.backends.clone()))
        else {
            return "`backends` in the secondo config".into();
        };
        join_sources(used.iter().map(|&i| {
            let key = if verb_of(layers[i], verb).backends.is_some() {
                format!("{}.backends", verb.name())
            } else {
                "backends".into()
            };
            format!("`{key}` in {}", names[i])
        }))
    }

    /// Each layer's file, in layer order (repository first).
    fn layer_names(&self) -> Vec<String> {
        // Layers are repository first, sources user first.
        let mut sources = self.sources.iter().rev();
        self.layers()
            .iter()
            .map(|_| {
                sources
                    .next()
                    .map_or_else(|| "the secondo config".into(), |p| p.display().to_string())
            })
            .collect()
    }

    fn source_of(&self, set: impl Fn(&File) -> bool) -> String {
        self.layers
            .iter()
            .zip(self.sources.iter().rev())
            .find(|(f, _)| set(f))
            .map_or_else(
                || "the secondo config".into(),
                |(_, p)| p.display().to_string(),
            )
    }

    /// Model, effort and profile for a backend: in each file,
    /// `[<verb>.<backend>]` over `[<backend>]`.
    pub fn backend_defaults(&self, verb: Verb, backend: BackendKind) -> BackendDefaults {
        let in_file = |f: &File| {
            let v = verb_of(f, verb);
            let (per_verb, global) = match backend {
                BackendKind::Claude => (v.claude, f.claude.clone()),
                BackendKind::Codex => (v.codex, f.codex.clone()),
            };
            per_verb
                .unwrap_or_default()
                .over(global.unwrap_or_default())
        };
        let files: Vec<BackendDefaults> = self.layers().into_iter().map(in_file).collect();
        BackendDefaults {
            model: files.iter().find_map(|d| d.model.clone()),
            effort: files.iter().find_map(|d| d.effort.clone()),
            profile: files.iter().find_map(|d| d.profile.clone()),
        }
    }

    /// Default `wait_seconds`: in each file, the verb's, then the top
    /// level.
    pub fn wait_seconds(&self, verb: Verb) -> Option<u64> {
        self.first(|f| verb_of(f, verb).wait_seconds.or(f.wait_seconds))
    }

    /// Default `timeout_seconds`: in each file, the verb's, then the top
    /// level.
    pub fn timeout_seconds(&self, verb: Verb) -> Option<u64> {
        self.first(|f| verb_of(f, verb).timeout_seconds.or(f.timeout_seconds))
    }

    /// Default `max_findings`.
    pub fn max_findings(&self, verb: Verb) -> Option<usize> {
        self.verb(verb).max_findings
    }

    /// How long a finished delegate job's branch is kept; `None` keeps it.
    pub fn branch_ttl(&self) -> Option<std::time::Duration> {
        match self.verb(Verb::Delegate).branch_ttl_days.unwrap_or(7) {
            0 => None,
            days => Some(std::time::Duration::from_secs(
                days.saturating_mul(24 * 60 * 60),
            )),
        }
    }

    /// Whether delegate jobs also copy what `.worktreeinclude` lists.
    pub fn worktree_include(&self) -> bool {
        self.verb(Verb::Delegate).worktree_include.unwrap_or(true)
    }

    /// Ignored paths every delegate job copies into its worktree.
    pub fn worktree_copy(&self) -> Vec<String> {
        self.verb(Verb::Delegate).worktree_copy.unwrap_or_default()
    }

    /// Default `native` for review.
    pub fn native(&self) -> bool {
        self.verb(Verb::Review).native.unwrap_or(false)
    }

    /// Whether calls may pass `extra_args`.
    pub fn allow_extra_args(&self) -> bool {
        self.file.allow_extra_args.unwrap_or(false)
    }

    /// Whether `sandbox = "full"` is allowed.
    pub fn allow_full_access(&self) -> bool {
        self.file.allow_full_access.unwrap_or(false)
    }

    /// Whether the Session hook runs.
    pub fn session_hook(&self) -> bool {
        self.file.hooks.and_then(|h| h.session).unwrap_or(true)
    }

    /// Whether the Inbox hook runs.
    pub fn inbox_hook(&self) -> bool {
        self.file.hooks.and_then(|h| h.inbox).unwrap_or(true)
    }

    /// What the stop review gate does. Off unless a file turns it on.
    /// The stop gate: `hooks.stop_review` when set, else `block` for
    /// `[review] trigger = "auto"` or `"both"`.
    pub fn stop_review(&self) -> StopReview {
        match self.file.hooks.and_then(|h| h.stop_review) {
            Some(s) => StopReview::from(s),
            None => match self.trigger() {
                Trigger::Auto | Trigger::Both => StopReview::Block,
                Trigger::Manual => StopReview::Off,
            },
        }
    }

    /// `[review] trigger`.
    pub fn trigger(&self) -> Trigger {
        self.verb(Verb::Review).trigger.unwrap_or_default()
    }

    /// The fewest changed lines an automatic review needs.
    pub fn auto_min_lines(&self) -> u64 {
        self.verb(Verb::Review)
            .auto_min_lines
            .unwrap_or(DEFAULT_AUTO_MIN_LINES)
    }

    /// How much the agent reports about a review or challenge.
    pub fn report(&self, verb: Verb) -> Report {
        self.verb(verb).report.unwrap_or_default()
    }

    /// The least time between two stop gates in one session.
    pub fn stop_review_interval_seconds(&self) -> u64 {
        self.file
            .hooks
            .and_then(|h| h.stop_review_interval_seconds)
            .unwrap_or(DEFAULT_STOP_REVIEW_INTERVAL_SECONDS)
    }

    /// `max_jobs` from the user file.
    pub fn max_jobs(&self) -> Option<usize> {
        self.file.max_jobs
    }

    /// `idle_timeout_seconds` from the user file.
    pub fn idle_timeout_seconds(&self) -> Option<u64> {
        self.file.idle_timeout_seconds
    }
}

/// Where the user config file is: `SECONDO_CONFIG`, else
/// `$XDG_CONFIG_HOME/secondo/config.toml` or `~/.config/secondo/config.toml`
/// (`%APPDATA%\secondo\config.toml` on Windows).
pub fn user_path() -> Option<PathBuf> {
    let env = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if let Some(path) = env("SECONDO_CONFIG") {
        return Some(path);
    }
    let base = if cfg!(windows) {
        env("APPDATA")
    } else {
        env("XDG_CONFIG_HOME")
            .filter(|p| p.is_absolute())
            .or_else(|| home_dir().map(|h| h.join(".config")))
    };
    base.map(|b| b.join("secondo").join("config.toml"))
}

/// The repository config file for a workspace: `.secondo.toml` at the
/// repository root, or in the workspace when it is not in a repository.
/// A root is a directory whose `.git` is a file (a linked worktree or
/// submodule) or a git directory: `HEAD` (a file or a link, which may point
/// at an unborn branch), `objects` and `refs`, as git checks. An empty or
/// partial `.git` directory, which git does not take for a repository, is
/// passed over.
pub fn repo_path(workspace: &Path) -> PathBuf {
    let mut dir = Some(workspace);
    while let Some(d) = dir {
        let git = d.join(".git");
        if git.is_file() || is_git_dir(&git) {
            return d.join(REPO_FILE);
        }
        dir = d.parent();
    }
    workspace.join(REPO_FILE)
}

fn is_git_dir(dir: &Path) -> bool {
    dir.join("HEAD").symlink_metadata().is_ok()
        && dir.join("objects").is_dir()
        && dir.join("refs").is_dir()
}

fn config_error(message: String) -> ErrorInfo {
    ErrorInfo::new(ErrorCode::InvalidArgument, message)
}

/// Read one file. `check_values` also refuses values that parse but that
/// secondo would change or ignore ([`File::value_problems`]).
fn read(path: &Path, check_values: bool) -> Result<Option<File>, ErrorInfo> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(config_error(format!(
                "config {}: could not read: {e}",
                path.display()
            )));
        }
    };
    let file: File = toml::from_str(&text).map_err(|e| {
        // Name every bad key, as doctor does, instead of serde's first error.
        let found = problems(path, false);
        let detail = if found.is_empty() {
            e.message().to_string()
        } else {
            found.join("; ")
        };
        config_error(format!("config {}: {detail}", path.display()))
    })?;
    let found = if check_values {
        file.value_problems()
    } else {
        Vec::new()
    };
    if !found.is_empty() {
        return Err(config_error(format!(
            "config {}: {}",
            path.display(),
            found.join("; ")
        )));
    }
    Ok(Some(file))
}

/// Every problem in one config file, for `secondo doctor`. Each top-level
/// key, and each key of a table, is checked on its own so one bad key does
/// not hide the rest. `repository` also flags user-only keys.
pub fn problems(path: &Path, repository: bool) -> Vec<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => problems_in(&text, repository),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => vec![format!("could not read: {e}")],
    }
}

/// [`problems`] for config text.
pub fn problems_in(text: &str, repository: bool) -> Vec<String> {
    let table: toml::Table = match toml::from_str(text) {
        Ok(t) => t,
        Err(e) => return vec![e.message().to_string()],
    };
    // Each key alone, so a bad one does not hide the rest: a parse error,
    // or a value that parses but that secondo would change or ignore.
    // Value problems name their own key.
    let check = |t: toml::Table, label: &str| -> Vec<String> {
        match toml::Value::Table(t).try_into::<File>() {
            // A correct key can be newer than this process: the binary was
            // not upgraded, or a session still runs the old one (#434).
            Err(e) if e.message().starts_with("unknown field") => vec![format!(
                "{label}: {} (this is secondo {}; a key from a newer version needs an upgrade and a new session)",
                e.message(),
                env!("CARGO_PKG_VERSION")
            )],
            Err(e) => vec![format!("{label}: {}", e.message())],
            Ok(file) => file.value_problems(),
        }
    };
    let mut out = Vec::new();
    for (key, value) in &table {
        if repository && USER_ONLY.contains(&key.as_str()) {
            out.push(format!("{key} can only be set in the user config file"));
            continue;
        }
        match value {
            toml::Value::Table(inner) if !inner.is_empty() => {
                for (sub, v) in inner {
                    let dotted = format!("{key}.{sub}");
                    if repository && USER_ONLY.contains(&dotted.as_str()) {
                        out.push(format!("{dotted} can only be set in the user config file"));
                        continue;
                    }
                    let mut one = toml::Table::new();
                    one.insert(sub.clone(), v.clone());
                    let mut outer = toml::Table::new();
                    outer.insert(key.clone(), toml::Value::Table(one));
                    out.extend(check(outer, &dotted));
                }
            }
            _ => {
                let mut one = toml::Table::new();
                one.insert(key.clone(), value.clone());
                out.extend(check(one, key));
            }
        }
    }
    out
}

/// Read the user file and, given a workspace, the repository file.
pub fn load(user: Option<&Path>, workspace: Option<&Path>) -> Result<Config, ErrorInfo> {
    load_with(user, workspace, true)
}

/// [`load`] for the hook: a value that parses but that secondo would
/// change or ignore does not cost the user their hook settings. Paid calls
/// and doctor report it.
pub fn load_for_hook(user: Option<&Path>, workspace: Option<&Path>) -> Result<Config, ErrorInfo> {
    load_with(user, workspace, false)
}

fn load_with(
    user: Option<&Path>,
    workspace: Option<&Path>,
    check_values: bool,
) -> Result<Config, ErrorInfo> {
    let mut config = Config::default();
    if let Some(path) = user
        && let Some(file) = read(path, check_values)?
    {
        config.layers.push(file.clone());
        config.file = file;
        config.sources.push(path.to_path_buf());
    }
    if let Some(ws) = workspace {
        let path = repo_path(ws);
        if let Some(file) = read(&path, check_values)? {
            let keys = file.user_only_keys_set();
            if !keys.is_empty() {
                return Err(config_error(format!(
                    "config {}: {} can only be set in the user config file",
                    path.display(),
                    keys.join(", ")
                )));
            }
            config.layers.insert(0, file.clone());
            config.file = file.over(std::mem::take(&mut config.file));
            config.sources.push(path);
        }
    }
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = include_str!("../../../secondo.example.toml");

    /// The sample with every commented-out setting and table header turned
    /// on: lines of the form `# key = ...` or `# [table]`.
    fn sample_with_everything() -> String {
        SAMPLE
            .lines()
            .map(|line| {
                let rest = line.strip_prefix("# ").unwrap_or("");
                let key = rest.split(" = ").next().unwrap_or("");
                let is_key = rest.contains(" = ")
                    && !key.is_empty()
                    && key.chars().all(|c| c.is_ascii_lowercase() || c == '_');
                let is_table = rest.starts_with('[')
                    && rest
                        .split_whitespace()
                        .next()
                        .is_some_and(|t| t.ends_with(']'));
                if is_key || is_table { rest } else { line }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn backend_full(b: &Option<BackendDefaults>, name: &str) {
        let BackendDefaults {
            model,
            effort,
            profile,
        } = b.clone().unwrap_or_else(|| panic!("[{name}] missing"));
        assert!(
            model.is_some() && effort.is_some() && profile.is_some(),
            "[{name}] lacks a key"
        );
    }

    #[test]
    fn an_empty_git_directory_is_not_a_repository_root() {
        let dir = tempfile::tempdir().unwrap();
        let outer = dir.path().join("outer");
        let ws = outer.join("sample");
        std::fs::create_dir_all(outer.join(".git")).unwrap();
        std::fs::create_dir_all(&ws).unwrap();
        // #302: the empty marker is passed over.
        assert_eq!(repo_path(&ws), ws.join(REPO_FILE));
        // A partial one (HEAD only) is passed over too.
        std::fs::write(outer.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert_eq!(repo_path(&ws), ws.join(REPO_FILE));
        // A real repository root, with HEAD a link to an unborn branch, or a
        // linked worktree's `.git` file, counts.
        std::fs::create_dir_all(outer.join(".git").join("objects")).unwrap();
        std::fs::create_dir_all(outer.join(".git").join("refs")).unwrap();
        assert_eq!(repo_path(&ws), outer.join(REPO_FILE));
        #[cfg(unix)]
        {
            std::fs::remove_file(outer.join(".git").join("HEAD")).unwrap();
            std::os::unix::fs::symlink("refs/heads/main", outer.join(".git").join("HEAD")).unwrap();
            assert_eq!(repo_path(&ws), outer.join(REPO_FILE));
        }
        std::fs::write(ws.join(".git"), "gitdir: /elsewhere\n").unwrap();
        assert_eq!(repo_path(&ws), ws.join(REPO_FILE));
    }

    #[test]
    fn the_sample_config_holds_every_key_with_its_default() {
        // As shipped, it sets only defaults.
        let shipped: File = toml::from_str(SAMPLE).unwrap();
        let shipped = Config {
            file: shipped,
            ..Default::default()
        };
        let defaults = Config::default();
        for verb in [Verb::Ask, Verb::Review, Verb::Challenge, Verb::Delegate] {
            assert_eq!(shipped.backend(verb), defaults.backend(verb));
            assert_eq!(
                shipped.wait_seconds(verb),
                Some(crate::serve::DEFAULT_WAIT_SECONDS)
            );
            assert_eq!(
                shipped.timeout_seconds(verb),
                Some(crate::serve::DEFAULT_TIMEOUT_SECONDS)
            );
            assert_eq!(shipped.max_findings(verb), defaults.max_findings(verb));
            for b in [BackendKind::Claude, BackendKind::Codex] {
                assert_eq!(
                    shipped.backend_defaults(verb, b),
                    defaults.backend_defaults(verb, b)
                );
            }
        }
        let sup = secondo_core::SupervisorConfig::new(PathBuf::new());
        assert_eq!(shipped.max_jobs(), Some(sup.max_jobs));
        assert_eq!(
            shipped.idle_timeout_seconds(),
            Some(sup.idle_timeout.as_secs())
        );
        assert_eq!(shipped.native(), defaults.native());
        assert_eq!(shipped.branch_ttl(), defaults.branch_ttl());
        assert_eq!(shipped.worktree_copy(), defaults.worktree_copy());
        assert_eq!(shipped.allow_extra_args(), defaults.allow_extra_args());
        assert_eq!(shipped.allow_full_access(), defaults.allow_full_access());
        assert_eq!(shipped.session_hook(), defaults.session_hook());
        assert_eq!(shipped.inbox_hook(), defaults.inbox_hook());
        assert_eq!(shipped.stop_review(), defaults.stop_review());
        assert_eq!(
            shipped.stop_review_interval_seconds(),
            defaults.stop_review_interval_seconds()
        );

        // With the examples turned on, every key of every table is set. The
        // destructuring has no `..`, so a new field fails to compile here
        // until the sample shows it.
        let full: File = toml::from_str(&sample_with_everything()).unwrap();
        let File {
            default_backend,
            backends,
            wait_seconds,
            timeout_seconds,
            max_jobs,
            idle_timeout_seconds,
            allow_extra_args,
            allow_full_access,
            claude,
            codex,
            ask,
            review,
            challenge,
            delegate,
            hooks,
        } = full;
        assert!(default_backend.is_some() && wait_seconds.is_some() && timeout_seconds.is_some());
        assert!(backends.is_some());
        assert!(max_jobs.is_some() && idle_timeout_seconds.is_some());
        assert!(allow_extra_args.is_some() && allow_full_access.is_some());
        backend_full(&claude, "claude");
        backend_full(&codex, "codex");
        for (name, verb) in [
            ("ask", ask),
            ("review", review),
            ("challenge", challenge),
            ("delegate", delegate),
        ] {
            let VerbDefaults {
                backend,
                backends,
                wait_seconds,
                timeout_seconds,
                max_findings,
                native,
                trigger,
                auto_min_lines,
                report,
                branch_ttl_days,
                worktree_copy,
                worktree_include,
                claude,
                codex,
            } = verb.unwrap_or_else(|| panic!("[{name}] missing"));
            if name == "delegate" {
                assert!(branch_ttl_days.is_some(), "[delegate] branch_ttl_days");
                assert!(worktree_copy.is_some(), "[delegate] worktree_copy");
                assert!(worktree_include.is_some(), "[delegate] worktree_include");
            }
            assert!(
                backend.is_some()
                    && backends.is_some()
                    && wait_seconds.is_some()
                    && timeout_seconds.is_some(),
                "[{name}]"
            );
            if name == "review" || name == "challenge" {
                assert!(max_findings.is_some(), "[{name}] max_findings");
                assert!(report.is_some(), "[{name}] report");
            }
            if name == "review" {
                assert!(native.is_some(), "[review] native");
                assert!(trigger.is_some(), "[review] trigger");
                assert!(auto_min_lines.is_some(), "[review] auto_min_lines");
            }
            assert!(
                claude.is_some() && codex.is_some(),
                "[{name}.claude] and [{name}.codex]"
            );
        }
        let HooksConfig {
            session,
            inbox,
            stop_review,
            stop_review_interval_seconds,
        } = hooks.unwrap();
        assert!(
            session.is_some()
                && inbox.is_some()
                && stop_review.is_some()
                && stop_review_interval_seconds.is_some()
        );

        // A key is marked "User file only" in the comment above it exactly
        // when it is in USER_ONLY, examples included.
        let full = sample_with_everything();
        let mut table = String::new();
        let mut comment: Vec<&str> = Vec::new();
        let mut seen = Vec::new();
        for line in full.lines() {
            let line = line.trim_end();
            if line.starts_with('#') {
                comment.push(line);
                continue;
            }
            if let Some(header) = line.strip_prefix('[') {
                table = header.split(']').next().unwrap().to_string();
            } else if let Some((key, _)) = line.split_once(" = ") {
                let dotted = if table.is_empty() {
                    key.to_string()
                } else {
                    format!("{table}.{key}")
                };
                let marked = comment.iter().any(|l| l.contains("User file only"));
                let user_only = USER_ONLY.contains(&dotted.as_str());
                assert_eq!(
                    marked, user_only,
                    "{dotted}: marked {marked}, user-only {user_only}"
                );
                seen.push(dotted);
            }
            comment.clear();
        }
        for key in USER_ONLY {
            assert!(seen.iter().any(|k| k == key), "{key} not in the sample");
        }
        assert!(
            problems_in(SAMPLE, false).is_empty(),
            "{:?}",
            problems_in(SAMPLE, false)
        );
    }

    #[test]
    fn a_bad_stop_review_names_the_allowed_values() {
        let err = toml::from_str::<File>("[hooks]\nstop_review = \"sometimes\"\n")
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"block\", \"note\" or \"off\""), "{err}");
        assert!(!err.contains("untagged"), "{err}");
    }

    #[test]
    fn a_backend_setting_the_list_does_not_allow_is_reported() {
        let config = Config::from_file(
            toml::from_str("backends = [\"claude\"]\n[review]\nbackend = \"codex\"\n").unwrap(),
        );
        assert_eq!(config.backend(Verb::Review), None);
        let ignored = config.ignored_backends();
        assert_eq!(ignored.len(), 1, "{ignored:?}");
        assert!(
            ignored[0].starts_with("`review.backend = \"codex\"`"),
            "{ignored:?}"
        );
        assert!(ignored[0].contains("ignored for review"), "{ignored:?}");
        assert!(
            ignored[0].contains("not in the allowed list"),
            "{ignored:?}"
        );

        // default_backend, once per tool it would pick for.
        let config = Config::from_file(
            toml::from_str("default_backend = \"codex\"\n[ask]\nbackends = [\"claude\"]\n")
                .unwrap(),
        );
        let ignored = config.ignored_backends();
        assert_eq!(ignored.len(), 1, "{ignored:?}");
        assert!(ignored[0].contains("ignored for ask"), "{ignored:?}");
        assert!(ignored[0].contains("`ask.backends`"), "{ignored:?}");

        // Allowed settings say nothing.
        let config = Config::from_file(
            toml::from_str("backends = [\"claude\", \"codex\"]\n[review]\nbackend = \"codex\"\n")
                .unwrap(),
        );
        assert!(config.ignored_backends().is_empty());
    }

    #[test]
    fn stop_review_takes_a_flag_or_a_mode() {
        let mode = |text: &str| {
            let file: File = toml::from_str(text).unwrap();
            Config {
                file,
                ..Default::default()
            }
            .stop_review()
        };
        assert_eq!(mode(""), StopReview::Off);
        assert_eq!(mode("[hooks]\nstop_review = true\n"), StopReview::Block);
        assert_eq!(mode("[hooks]\nstop_review = false\n"), StopReview::Off);
        assert_eq!(mode("[hooks]\nstop_review = \"note\"\n"), StopReview::Note);
        assert_eq!(
            mode("[hooks]\nstop_review = \"block\"\n"),
            StopReview::Block
        );
        assert!(toml::from_str::<File>("[hooks]\nstop_review = \"maybe\"\n").is_err());
        // Unset, it follows `[review] trigger`; set, it wins.
        assert_eq!(mode("[review]\ntrigger = \"auto\"\n"), StopReview::Block);
        assert_eq!(mode("[review]\ntrigger = \"both\"\n"), StopReview::Block);
        assert_eq!(mode("[review]\ntrigger = \"manual\"\n"), StopReview::Off);
        assert_eq!(
            mode("[review]\ntrigger = \"auto\"\n[hooks]\nstop_review = \"note\"\n"),
            StopReview::Note
        );
        assert!(toml::from_str::<File>("[review]\ntrigger = \"often\"\n").is_err());
        assert!(toml::from_str::<File>("[review]\nreport = \"loud\"\n").is_err());
    }

    #[test]
    fn an_unknown_key_names_the_running_version() {
        let version = format!("this is secondo {};", env!("CARGO_PKG_VERSION"));
        for text in ["later = 1\n", "[review]\nlater = \"auto\"\n"] {
            let found = problems_in(text, false);
            assert_eq!(found.len(), 1, "{found:?}");
            assert!(
                found[0].contains("unknown field `later`") && found[0].contains(&version),
                "{found:?}"
            );
        }
        // A known key with a bad value is not a version problem.
        let found = problems_in("[review]\nreport = \"loud\"\n", false);
        assert!(!found[0].contains("this is secondo"), "{found:?}");
        // The error a call gets says it too.
        let dir = tempfile::tempdir().unwrap();
        let user = write(dir.path(), "config.toml", "[review]\nlater = 1\n");
        let error = load(Some(&user), None).unwrap_err();
        assert!(error.message.contains(&version), "{}", error.message);
    }

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn repository_file_overrides_user_file_key_by_key() {
        let dir = tempfile::tempdir().unwrap();
        let user = write(
            dir.path(),
            "user.toml",
            r#"
default_backend = "codex"
wait_seconds = 60
max_jobs = 2
[codex]
model = "gpt-a"
effort = "high"
[review]
max_findings = 10
[review.codex]
effort = "xhigh"
"#,
        );
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(repo.join(".git").join("objects")).unwrap();
        std::fs::create_dir_all(repo.join(".git").join("refs")).unwrap();
        std::fs::create_dir_all(repo.join("sub")).unwrap();
        write(
            &repo,
            REPO_FILE,
            r#"
[codex]
model = "gpt-b"
[review]
native = true
"#,
        );
        let c = load(Some(&user), Some(&repo.join("sub"))).unwrap();
        assert_eq!(c.sources.len(), 2);
        assert_eq!(c.backend(Verb::Ask), Some(BackendKind::Codex));
        assert_eq!(c.wait_seconds(Verb::Review), Some(60));
        assert_eq!(c.max_jobs(), Some(2));
        assert!(c.native());
        assert_eq!(c.max_findings(Verb::Review), Some(10));
        let review = c.backend_defaults(Verb::Review, BackendKind::Codex);
        assert_eq!(review.model.as_deref(), Some("gpt-b"));
        assert_eq!(review.effort.as_deref(), Some("xhigh"));
        let ask = c.backend_defaults(Verb::Ask, BackendKind::Codex);
        assert_eq!(ask.effort.as_deref(), Some("high"));
        assert_eq!(
            c.backend_defaults(Verb::Ask, BackendKind::Claude),
            BackendDefaults::default()
        );
    }

    #[test]
    fn a_repository_backends_list_narrows_the_users_but_cannot_add_to_it() {
        use BackendKind::{Claude, Codex};
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git").join("objects")).unwrap();
        std::fs::create_dir_all(repo.join(".git").join("refs")).unwrap();
        std::fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let load_with = |user_text: &str, repo_text: &str| {
            let user = write(dir.path(), "user.toml", user_text);
            write(&repo, REPO_FILE, repo_text);
            load(Some(&user), Some(&repo)).unwrap()
        };
        // The user left codex out: the repository cannot bring it back.
        let c = load_with(
            "backends = [\"claude\"]\n",
            "backends = [\"codex\", \"claude\"]\n",
        );
        assert_eq!(c.backends(), Some(vec![Claude]));
        assert!(!c.allows_for(Verb::Review, Codex));
        let source = c.backends_source_for(Verb::Review);
        assert!(
            source.contains(REPO_FILE)
                && source.contains("as narrowed by")
                && source.contains("user.toml"),
            "{source}"
        );
        // The repository can narrow and reorder.
        let c = load_with(
            "backends = [\"codex\", \"claude\"]\n",
            "backends = [\"claude\", \"codex\"]\n",
        );
        assert_eq!(c.backends(), Some(vec![Claude, Codex]));
        let c = load_with(
            "backends = [\"codex\", \"claude\"]\n",
            "[review]\nbackends = [\"codex\"]\n",
        );
        assert_eq!(c.backends_for(Verb::Review), Some(vec![Codex]));
        assert_eq!(c.backends_for(Verb::Ask), Some(vec![Codex, Claude]));
        // Nothing in common: the user's list decides alone.
        let c = load_with("backends = [\"claude\"]\n", "backends = [\"codex\"]\n");
        assert_eq!(c.backends(), Some(vec![Claude]));
        assert!(
            c.backends_source().contains("user.toml"),
            "{}",
            c.backends_source()
        );
        assert!(!c.backends_source().contains(REPO_FILE));
        // No user list: the repository's applies as before.
        let c = load_with("wait_seconds = 1\n", "backends = [\"codex\"]\n");
        assert_eq!(c.backends(), Some(vec![Codex]));
        assert!(
            c.backends_source().ends_with(REPO_FILE),
            "{}",
            c.backends_source()
        );
    }

    #[test]
    fn repository_top_level_key_beats_user_per_verb_key() {
        let dir = tempfile::tempdir().unwrap();
        let user = write(
            dir.path(),
            "user.toml",
            r#"
[ask]
backend = "codex"
wait_seconds = 0
timeout_seconds = 30
[review.codex]
model = "user-review"
effort = "low"
"#,
        );
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(repo.join(".git").join("objects")).unwrap();
        std::fs::create_dir_all(repo.join(".git").join("refs")).unwrap();
        write(
            &repo,
            REPO_FILE,
            r#"
default_backend = "claude"
wait_seconds = 7
timeout_seconds = 900
[codex]
model = "repo-model"
"#,
        );
        let c = load(Some(&user), Some(&repo)).unwrap();
        assert_eq!(c.backend(Verb::Ask), Some(BackendKind::Claude));
        assert_eq!(c.wait_seconds(Verb::Ask), Some(7));
        assert_eq!(c.timeout_seconds(Verb::Ask), Some(900));
        let review = c.backend_defaults(Verb::Review, BackendKind::Codex);
        assert_eq!(review.model.as_deref(), Some("repo-model"));
        // The repository file sets no effort, so the user's applies.
        assert_eq!(review.effort.as_deref(), Some("low"));
        // Without the repository file, the user's per-verb keys apply.
        let c = load(Some(&user), None).unwrap();
        assert_eq!(c.backend(Verb::Ask), Some(BackendKind::Codex));
        assert_eq!(c.wait_seconds(Verb::Ask), Some(0));
    }

    #[test]
    fn out_of_range_values_and_misplaced_verb_keys_are_problems() {
        let text = "wait_seconds = 9999\ntimeout_seconds = 0\nmax_jobs = 0\nidle_timeout_seconds = 0\n\
                    [ask]\nnative = true\nmax_findings = 3\nwait_seconds = 601\n\
                    [review]\nbranch_ttl_days = 3\nworktree_copy = []\nnative = true\nmax_findings = 2\n\
                    [challenge]\nmax_findings = 1\ntimeout_seconds = 0\n\
                    [delegate]\nnative = false\nworktree_copy = [\".env\"]\nwait_seconds = 600\n";
        let found = problems_in(text, false);
        for expected in [
            "wait_seconds: must be 0 to 600",
            "ask.wait_seconds: must be 0 to 600",
            "timeout_seconds: must be at least 1",
            "challenge.timeout_seconds: must be at least 1",
            "max_jobs: must be at least 1",
            "idle_timeout_seconds: must be at least 1",
            "ask.native: applies only to [review]",
            "delegate.native: applies only to [review]",
            "ask.max_findings: applies only to [review] and [challenge]",
            "review.branch_ttl_days: applies only to [delegate]",
            "review.worktree_copy: applies only to [delegate]",
        ] {
            assert!(found.iter().any(|p| p == expected), "{expected}: {found:?}");
        }
        assert_eq!(found.len(), 11, "{found:?}");

        // A key that does not parse does not hide a value problem in another.
        let found = problems_in("timeout_seconds = \"30m\"\n[ask]\nnative = true\n", false);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found.iter().any(|p| p.starts_with("timeout_seconds: ")),
            "{found:?}"
        );
        assert!(
            found
                .iter()
                .any(|p| p == "ask.native: applies only to [review]"),
            "{found:?}"
        );

        // The hook still reads the user's hook settings from such a file.
        let dir = tempfile::tempdir().unwrap();
        let user = write(
            dir.path(),
            "hook.toml",
            "[challenge]\nnative = true\n[hooks]\nstop_review = \"block\"\n",
        );
        assert!(load(Some(&user), None).is_err());
        let c = load_for_hook(Some(&user), None).unwrap();
        assert_eq!(c.stop_review(), StopReview::Block);

        // A paid call's load refuses the file, naming the keys.
        let dir = tempfile::tempdir().unwrap();
        let user = write(dir.path(), "user.toml", "[ask]\nnative = true\n");
        let err = load(Some(&user), None).unwrap_err().message;
        assert!(
            err.contains("ask.native: applies only to [review]"),
            "{err}"
        );
    }

    #[test]
    fn load_errors_name_every_bad_key() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            REPO_FILE,
            "wait_seconds = -5\n[review]\nmax_findings = 'x'\n",
        );
        let e = load(None, Some(dir.path())).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument);
        assert!(e.message.contains("review.max_findings: "), "{}", e.message);
        assert!(e.message.contains("wait_seconds: "), "{}", e.message);

        let user = write(dir.path(), "user.toml", "wait_seconds = -5\n");
        let e = load(Some(&user), None).unwrap_err();
        assert!(e.message.contains("wait_seconds: "), "{}", e.message);
    }

    #[test]
    fn repository_file_cannot_turn_on_the_stop_gate() {
        let dir = tempfile::tempdir().unwrap();
        let repo = write(
            dir.path(),
            REPO_FILE,
            "[hooks]\nstop_review = true\nstop_review_interval_seconds = 0\ninbox = false\n",
        );
        let e = load(None, Some(dir.path())).unwrap_err();
        assert!(
            e.message
                .contains("hooks.stop_review, hooks.stop_review_interval_seconds"),
            "{}",
            e.message
        );
        let found = problems(&repo, true);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found.iter().all(|p| p.contains("user config file")),
            "{found:?}"
        );

        // Other hook keys stay allowed in a repository file.
        write(dir.path(), REPO_FILE, "[hooks]\ninbox = false\n");
        assert!(load(None, Some(dir.path())).is_ok());
    }

    #[test]
    fn repository_file_cannot_unlock_flags() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            REPO_FILE,
            "allow_extra_args = true\nmax_jobs = 50\n",
        );
        let e = load(None, Some(dir.path())).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidArgument);
        assert!(
            e.message.contains("max_jobs, allow_extra_args"),
            "{}",
            e.message
        );
    }

    #[test]
    fn typos_and_bad_values_name_the_file_and_key() {
        let dir = tempfile::tempdir().unwrap();
        let user = write(dir.path(), "u.toml", "[codex]\nmodle = \"x\"\n");
        let e = load(Some(&user), None).unwrap_err();
        assert!(e.message.contains("u.toml"), "{}", e.message);
        assert!(e.message.contains("modle"), "{}", e.message);
        let user = write(dir.path(), "v.toml", "default_backend = \"gemini\"\n");
        let e = load(Some(&user), None).unwrap_err();
        assert!(e.message.contains("gemini"), "{}", e.message);
    }

    #[test]
    fn missing_files_are_fine() {
        let dir = tempfile::tempdir().unwrap();
        let c = load(Some(&dir.path().join("none.toml")), Some(dir.path())).unwrap();
        assert!(c.sources.is_empty());
        assert!(!c.allow_extra_args());
        assert!(!c.native());
    }

    #[test]
    fn problems_lists_every_bad_key() {
        let dir = tempfile::tempdir().unwrap();
        let repo = write(
            dir.path(),
            "repo.toml",
            "wait_seconds = \"soon\"\nnope = 1\nmax_jobs = 2\n[review]\nmax_findings = \"x\"\nbogus = true\n",
        );
        let p = problems(&repo, true);
        assert_eq!(p.len(), 5, "{p:?}");
        assert!(p.iter().any(|x| x.starts_with("wait_seconds:")), "{p:?}");
        assert!(p.iter().any(|x| x.starts_with("nope:")), "{p:?}");
        assert!(
            p.iter()
                .any(|x| x == "max_jobs can only be set in the user config file"),
            "{p:?}"
        );
        assert!(
            p.iter().any(|x| x.starts_with("review.max_findings:")),
            "{p:?}"
        );
        assert!(p.iter().any(|x| x.starts_with("review.bogus:")), "{p:?}");
        let user = write(
            dir.path(),
            "user.toml",
            "max_jobs = 2\n[hooks]\nsession = true\n",
        );
        assert!(
            problems(&user, false).is_empty(),
            "{:?}",
            problems(&user, false)
        );
        assert!(problems(&dir.path().join("missing.toml"), false).is_empty());
    }
}
