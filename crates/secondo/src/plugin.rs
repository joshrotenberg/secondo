//! `secondo plugin install --host claude|codex|other`: install the host
//! plugin with the host's own CLI, or print an MCP config for other clients.

use std::process::{Command, ExitCode};

/// Where both hosts find the plugin marketplaces.
pub const MARKETPLACE: &str = "joshrotenberg/secondo";

/// The MCP config for clients without a plugin.
pub const OTHER_SNIPPET: &str = r#"{
  "mcpServers": {
    "secondo": {
      "command": "secondo",
      "args": ["serve"]
    }
  }
}"#;

/// The host CLI commands that install the plugin: program and arguments.
pub fn commands(host: &str) -> Option<(String, Vec<Vec<&'static str>>)> {
    let env = |name: &str, default: &str| {
        std::env::var(name)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default.to_string())
    };
    match host {
        "claude" => Some((
            env("SECONDO_CLAUDE_BIN", "claude"),
            vec![
                vec!["plugin", "marketplace", "add", MARKETPLACE],
                vec!["plugin", "install", "secondo@secondo"],
            ],
        )),
        "codex" => Some((
            env("SECONDO_CODEX_BIN", "codex"),
            vec![
                vec!["plugin", "marketplace", "add", MARKETPLACE],
                vec!["plugin", "add", "secondo@secondo"],
            ],
        )),
        _ => None,
    }
}

/// The hosts `secondo plugin install` knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PluginHost {
    /// Claude Code
    Claude,
    /// Codex
    Codex,
    /// Any other MCP client: print a config snippet
    Other,
}

/// Run `secondo plugin install`.
pub fn install(host: PluginHost, dry_run: bool) -> ExitCode {
    let h = match host {
        PluginHost::Other => {
            println!("Add this to your MCP client's config:\n\n{OTHER_SNIPPET}");
            return ExitCode::SUCCESS;
        }
        PluginHost::Claude => "claude",
        PluginHost::Codex => "codex",
    };
    let Some((program, steps)) = commands(h) else {
        return ExitCode::FAILURE;
    };
    for step in &steps {
        println!("$ {program} {}", step.join(" "));
        if dry_run {
            continue;
        }
        match Command::new(&program).args(step).status() {
            Ok(s) if s.success() => {}
            Ok(s) => {
                eprintln!("secondo plugin install: {program} exited with {s}");
                return ExitCode::FAILURE;
            }
            Err(e) => {
                eprintln!("secondo plugin install: could not run {program}: {e}");
                return ExitCode::FAILURE;
            }
        }
    }
    if host == PluginHost::Codex {
        println!(
            "Codex runs plugin hooks only after you trust them: open /hooks in Codex and trust secondo's."
        );
    }
    println!("secondo needs the secondo binary on PATH; `secondo doctor` checks the setup.");
    ExitCode::SUCCESS
}
