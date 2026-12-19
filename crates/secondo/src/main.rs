//! The `secondo` binary: `serve`, `hook`, `doctor` and the CLI verbs.

mod config;
mod context;
mod doctor;
mod fake;
mod hook;
mod hosts;
mod plugin;
mod resources;
mod review;
mod serve;

use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use secondo_backends::{ProbeConfig, probe_all};

/// Ask another coding agent to review, challenge or take on work.
#[derive(Debug, Parser)]
#[command(name = "secondo", version, about, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Run the MCP server over stdio
    Serve,
    /// Handle a host hook event read from stdin
    Hook {
        /// The host that runs the hook
        #[arg(long, value_enum, default_value = "claude")]
        host: HookHost,
    },
    /// Install the host plugin
    Plugin {
        #[command(subcommand)]
        command: PluginCmd,
    },
    /// Check backend CLIs, sign-in and config files
    Doctor,
    /// Print the version
    Version,
}

#[derive(Debug, Subcommand)]
enum PluginCmd {
    /// Install secondo's plugin into a host
    Install {
        /// The host to install into
        #[arg(long, value_enum)]
        host: plugin::PluginHost,
        /// Print the commands without running them
        #[arg(long)]
        dry_run: bool,
    },
}

/// Hosts that send hook events.
#[derive(Debug, Clone, Copy, ValueEnum)]
enum HookHost {
    /// Claude Code
    Claude,
    /// Codex
    Codex,
}

impl From<HookHost> for secondo_hooks::Host {
    fn from(h: HookHost) -> Self {
        match h {
            HookHost::Claude => secondo_hooks::Host::Claude,
            HookHost::Codex => secondo_hooks::Host::Codex,
        }
    }
}

fn main() -> ExitCode {
    if let Some(script) = fake::script() {
        return fake::run(&script);
    }
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            // A hook never fails the host, whatever it was given. Help and
            // version requests are not failures, so they still print.
            let display = matches!(
                e.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            );
            if !display && std::env::args().nth(1).as_deref() == Some("hook") {
                return ExitCode::SUCCESS;
            }
            e.exit();
        }
    };
    let command = match cli.command {
        Cmd::Hook { host } => {
            // No async runtime: a hook has to be fast.
            hook::run(host.into());
            return ExitCode::SUCCESS;
        }
        Cmd::Plugin {
            command: PluginCmd::Install { host, dry_run },
        } => return plugin::install(host, dry_run),
        Cmd::Version => {
            println!("secondo {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        other => other,
    };
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(real_main(command)),
        Err(e) => {
            eprintln!("secondo: could not start the async runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn real_main(command: Cmd) -> ExitCode {
    match command {
        Cmd::Serve => match serve::run().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("secondo serve: {e}");
                ExitCode::FAILURE
            }
        },
        Cmd::Doctor => {
            let probes = probe_all(&ProbeConfig::from_env()).await;
            print!("{}", doctor::render(&probes));
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let (report, config_ok) = doctor::render_config(config::user_path().as_deref(), &cwd);
            print!("{report}");
            let (report, state_ok) = hosts::render_setup(
                &hosts::SetupPaths::from_env(),
                &cwd,
                config::user_path().as_deref(),
            );
            print!("{report}");
            if probes.iter().any(|p| p.installed) && config_ok && state_ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Cmd::Hook { .. } | Cmd::Plugin { .. } | Cmd::Version => ExitCode::SUCCESS,
    }
}
