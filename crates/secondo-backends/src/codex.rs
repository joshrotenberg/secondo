//! Codex CLI adapter.

use std::ffi::OsString;
use std::path::Path;

use codex_wrapper::auth::{self, AuthStrategy};

use crate::probe::{Auth, AuthState, ProbeConfig};
use crate::run::{self, Output};

/// Sign-in state for Codex, plus a problem message if the status command
/// could not be run.
///
/// codex-wrapper's `auth::detect` says which credential the CLI would use,
/// without spawning it: `codex login status` reports only stored logins and
/// says "Not logged in" when an API key variable would in fact be used. For
/// a stored login, `codex login status` then checks that it is still valid.
pub(crate) async fn auth(path: &Path, config: &ProbeConfig) -> (Auth, Option<String>) {
    let detected = match &config.codex_home {
        Some(home) => auth::detect_in(home),
        None => auth::detect(),
    };
    // With no file or variable found, Codex may still hold a login in the
    // OS keyring: only `codex login status` can tell.
    let needs_status = matches!(
        detected.strategy,
        AuthStrategy::Stored { .. } | AuthStrategy::None
    );
    let status = if needs_status {
        let envs: Vec<(&str, OsString)> = config
            .codex_home
            .iter()
            .map(|home| ("CODEX_HOME", home.clone().into_os_string()))
            .collect();
        Some(run::run(path, &["login", "status"], &envs, run::PROBE_TIMEOUT).await)
    } else {
        None
    };
    from_strategy(&detected.strategy, status)
}

/// Combine the detected strategy with the result of `codex login status`.
pub(crate) fn from_strategy(
    strategy: &AuthStrategy,
    status: Option<Result<Output, String>>,
) -> (Auth, Option<String>) {
    match strategy {
        AuthStrategy::None => match status {
            // A keyring login reports itself; anything else is signed out.
            Some(Ok(out)) if out.success => parse_login_status(&out, None),
            _ => (
                Auth::new(AuthState::SignedOut).detail("no Codex credentials were found"),
                None,
            ),
        },
        AuthStrategy::Environment { vars } => (
            Auth::new(AuthState::Configured).method(vars.join(", ")),
            None,
        ),
        AuthStrategy::Mixed { vars, stored_mode } => {
            let stored = stored_mode.as_deref().unwrap_or("unknown mode");
            (
                Auth::new(AuthState::Configured)
                    .method(vars.join(", "))
                    .detail(format!(
                        "a stored {stored} login is also present; Codex uses the environment variable"
                    )),
                None,
            )
        }
        AuthStrategy::Stored { mode } => match status {
            Some(Ok(out)) => parse_login_status(&out, mode.as_deref()),
            Some(Err(problem)) => {
                let auth = Auth::new(AuthState::Unknown);
                let auth = match mode {
                    Some(mode) => auth.method(mode.clone()),
                    None => auth,
                };
                (auth, Some(problem))
            }
            None => (Auth::new(AuthState::Unknown), None),
        },
        // AuthStrategy is non_exhaustive: a new variant is reported, not guessed.
        _ => (
            Auth::new(AuthState::Unknown)
                .detail("codex-wrapper reported an authentication strategy secondo does not know"),
            None,
        ),
    }
}

/// `codex login status` exits 0 and prints `Logged in using <method>` for a
/// valid login, and exits non-zero with `Not logged in` otherwise.
pub(crate) fn parse_login_status(
    out: &Output,
    stored_mode: Option<&str>,
) -> (Auth, Option<String>) {
    let line = run::first_non_empty_line(&out.stdout).or_else(|| out.first_line());
    if out.success {
        let method = line
            .as_deref()
            .and_then(|l| l.strip_prefix("Logged in using "))
            .map(str::to_string)
            .or_else(|| stored_mode.map(str::to_string));
        let auth = Auth::new(AuthState::SignedIn);
        let auth = match method {
            Some(method) => auth.method(method),
            None => auth,
        };
        (auth, None)
    } else {
        let auth = Auth::new(AuthState::SignedOut);
        let auth = match line {
            Some(line) => auth.detail(line),
            None => auth,
        };
        (auth, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(success: bool, stdout: &str) -> Output {
        Output {
            success,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    #[test]
    fn a_keyring_login_is_signed_in_with_no_file_or_variable() {
        let (auth, _) = from_strategy(
            &AuthStrategy::None,
            Some(Ok(out(true, "Logged in using ChatGPT\n"))),
        );
        assert_eq!(auth.state, AuthState::SignedIn);
        let (auth, _) = from_strategy(&AuthStrategy::None, Some(Ok(out(false, "Not logged in\n"))));
        assert_eq!(auth.state, AuthState::SignedOut);
        let (auth, _) = from_strategy(&AuthStrategy::None, Some(Err("timed out".into())));
        assert_eq!(auth.state, AuthState::SignedOut);
    }

    fn stored() -> AuthStrategy {
        AuthStrategy::Stored {
            mode: Some("chatgpt".into()),
        }
    }

    #[test]
    fn stored_and_valid_is_signed_in() {
        // Recorded from codex-cli 0.177.4.
        let (auth, problem) =
            from_strategy(&stored(), Some(Ok(out(true, "Logged in using ChatGPT\n"))));
        assert_eq!(auth.state, AuthState::SignedIn);
        assert_eq!(auth.method.as_deref(), Some("ChatGPT"));
        assert!(problem.is_none());
    }

    #[test]
    fn stored_but_rejected_is_signed_out_with_message() {
        // Recorded from codex-cli 0.177.4 with an empty CODEX_HOME.
        let (auth, _) = from_strategy(&stored(), Some(Ok(out(false, "Not logged in\n"))));
        assert_eq!(auth.state, AuthState::SignedOut);
        assert_eq!(auth.detail.as_deref(), Some("Not logged in"));
    }

    #[test]
    fn status_command_failure_is_unknown() {
        let (auth, problem) = from_strategy(&stored(), Some(Err("timed out".into())));
        assert_eq!(auth.state, AuthState::Unknown);
        assert_eq!(auth.method.as_deref(), Some("chatgpt"));
        assert_eq!(problem.as_deref(), Some("timed out"));
    }

    #[test]
    fn nothing_configured_is_signed_out() {
        let (auth, _) = from_strategy(&AuthStrategy::None, None);
        assert_eq!(auth.state, AuthState::SignedOut);
    }

    #[test]
    fn environment_key_is_configured_by_name() {
        let (auth, _) = from_strategy(
            &AuthStrategy::Environment {
                vars: vec!["OPENAI_API_KEY"],
            },
            None,
        );
        assert_eq!(auth.state, AuthState::Configured);
        assert_eq!(auth.method.as_deref(), Some("OPENAI_API_KEY"));
    }

    #[test]
    fn mixed_reports_which_one_wins() {
        let (auth, _) = from_strategy(
            &AuthStrategy::Mixed {
                vars: vec!["CODEX_API_KEY"],
                stored_mode: Some("chatgpt".into()),
            },
            None,
        );
        assert_eq!(auth.state, AuthState::Configured);
        assert_eq!(auth.method.as_deref(), Some("CODEX_API_KEY"));
        assert!(auth.detail.unwrap().contains("chatgpt"));
    }
}
