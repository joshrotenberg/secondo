//! Claude Code adapter.

use std::path::Path;

use serde::Deserialize;

use crate::probe::{Auth, AuthState, ProbeConfig};
use crate::run::{self, Output};

/// The fields of `claude auth status --json` that secondo reads. Account
/// fields such as email and organisation are never deserialized, so they
/// cannot reach a result.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthStatus {
    logged_in: bool,
    auth_method: Option<String>,
    api_provider: Option<String>,
}

/// Sign-in state from `claude auth status --json`, plus a problem message if
/// the status command could not be run or read.
pub(crate) async fn auth(path: &Path, config: &ProbeConfig) -> (Auth, Option<String>) {
    match run::run(path, &["auth", "status", "--json"], &[], run::PROBE_TIMEOUT).await {
        Ok(out) => parse_auth(&out, config.anthropic_api_key_set),
        Err(problem) => (Auth::new(AuthState::Unknown), Some(problem)),
    }
}

/// The status command prints JSON whether or not the user is signed in, so
/// the JSON is read regardless of the exit code.
pub(crate) fn parse_auth(out: &Output, api_key_set: bool) -> (Auth, Option<String>) {
    let api_key = || Auth::new(AuthState::Configured).method("ANTHROPIC_API_KEY");

    let Ok(status) = serde_json::from_str::<AuthStatus>(out.stdout.trim()) else {
        let auth = if api_key_set {
            api_key()
        } else {
            Auth::new(AuthState::Unknown)
        };
        let reason = out.first_line().unwrap_or_else(|| "no output".to_string());
        return (
            auth,
            Some(format!(
                "could not read `claude auth status --json`: {reason}"
            )),
        );
    };

    let auth = if status.logged_in {
        let method = match (status.auth_method, status.api_provider) {
            (Some(method), Some(provider)) if provider != "firstParty" => {
                Some(format!("{method} ({provider})"))
            }
            (Some(method), _) => Some(method),
            (None, provider) => provider,
        };
        let auth = Auth::new(AuthState::SignedIn);
        match method {
            Some(method) => auth.method(method),
            None => auth,
        }
    } else if api_key_set {
        api_key()
    } else {
        Auth::new(AuthState::SignedOut).detail("claude auth status reports no login")
    };
    (auth, None)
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

    /// Shape recorded from Claude Code 2.1.353 with a subscription login;
    /// account values replaced.
    const SIGNED_IN: &str = r#"{
  "loggedIn": true,
  "authMethod": "claude.ai",
  "apiProvider": "firstParty",
  "email": "someone@example.com",
  "orgId": "00000000-0000-0000-0000-000000000000",
  "orgName": "Example Org",
  "subscriptionType": "max"
}"#;

    #[test]
    fn signed_in_keeps_method_and_drops_account_fields() {
        let (auth, problem) = parse_auth(&out(true, SIGNED_IN), false);
        assert_eq!(auth.state, AuthState::SignedIn);
        assert_eq!(auth.method.as_deref(), Some("claude.ai"));
        assert!(problem.is_none());
        let json = serde_json::to_string(&auth).unwrap();
        assert!(!json.contains("example.com"));
        assert!(!json.contains("Example Org"));
    }

    #[test]
    fn third_party_provider_is_named() {
        let (auth, _) = parse_auth(
            &out(
                true,
                r#"{"loggedIn":true,"authMethod":"api_key","apiProvider":"bedrock"}"#,
            ),
            false,
        );
        assert_eq!(auth.method.as_deref(), Some("api_key (bedrock)"));
    }

    #[test]
    fn signed_out_even_with_nonzero_exit() {
        let (auth, problem) = parse_auth(&out(false, r#"{"loggedIn":false}"#), false);
        assert_eq!(auth.state, AuthState::SignedOut);
        assert!(problem.is_none());
    }

    #[test]
    fn api_key_without_login_is_configured() {
        let (auth, _) = parse_auth(&out(false, r#"{"loggedIn":false}"#), true);
        assert_eq!(auth.state, AuthState::Configured);
        assert_eq!(auth.method.as_deref(), Some("ANTHROPIC_API_KEY"));
    }

    #[test]
    fn unreadable_output_is_unknown_with_the_cli_message() {
        let o = Output {
            success: false,
            stdout: String::new(),
            stderr: "error: unknown command 'auth'\n".into(),
        };
        let (auth, problem) = parse_auth(&o, false);
        assert_eq!(auth.state, AuthState::Unknown);
        assert!(problem.unwrap().contains("unknown command 'auth'"));
    }
}
