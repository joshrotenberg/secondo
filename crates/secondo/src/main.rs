//! The `secondo` binary: `serve`, `hook`, `doctor` and the CLI verbs.

/// `print!` that does not panic when stdout is closed, as in
/// `secondo doctor | head -1`: the rest of the output is dropped. Any other
/// write error (a full disk) stops the command with a message.
macro_rules! out {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        crate::written(write!(std::io::stdout().lock(), $($arg)*));
    }};
}

/// `println!` that does not panic when stdout is closed.
macro_rules! outln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        crate::written(writeln!(std::io::stdout().lock(), $($arg)*));
    }};
}

/// `eprintln!` that does not panic when stderr is closed (`2>&1 | head`).
macro_rules! errln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr().lock(), $($arg)*);
    }};
}

/// A closed reader drops the rest of the output; another write error
/// stops the command.
pub(crate) fn written(result: std::io::Result<()>) {
    if let Err(e) = result
        && e.kind() != std::io::ErrorKind::BrokenPipe
    {
        errln!("secondo: could not write the output: {e}");
        std::process::exit(1);
    }
}

mod config;
mod config_tool;
mod context;
mod delegate;
mod dismiss;
mod doctor;
mod fake;
mod feedback;
mod git_reads;
mod hook;
mod hosts;
mod plugin;
mod plugin_files;
mod resources;
mod review;
mod serve;
mod statusline;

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
    /// Print one line about the last review, for Claude Code's statusLine
    Statusline,
    /// Install or remove the host plugin (`secondo doctor` shows its status)
    Plugin {
        #[command(subcommand)]
        command: PluginCmd,
    },
    /// Check backend CLIs, sign-in and config files
    Doctor,
    /// Print a report to paste into an issue: versions, the doctor report
    /// and recent job metadata, with no prompts, results or home paths
    Feedback,
    /// Print the version
    Version,
    /// Serve git reads for a review over MCP (started by secondo itself)
    #[command(hide = true)]
    GitReads {
        /// The repository to read
        #[arg(long)]
        root: std::path::PathBuf,
        /// A file outside the repository that `read` may also open
        #[arg(long = "file")]
        files: Vec<std::path::PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum PluginCmd {
    /// Install secondo's plugin into a host. Safe to run again.
    Install {
        /// The host to install into
        #[arg(long, value_enum)]
        host: plugin::PluginHost,
        /// Claude Code settings scope (Claude Code only)
        #[arg(long, value_enum)]
        scope: Option<plugin::Scope>,
        /// Print the commands without running them
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove secondo's plugin and its marketplace from a host
    Uninstall {
        /// The host to remove it from
        #[arg(long, value_enum)]
        host: plugin::UninstallHost,
        /// Claude Code settings scope (Claude Code only)
        #[arg(long, value_enum)]
        scope: Option<plugin::Scope>,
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
        Cmd::Statusline => {
            statusline::run();
            return ExitCode::SUCCESS;
        }
        Cmd::Plugin {
            command:
                PluginCmd::Install {
                    host,
                    scope,
                    dry_run,
                },
        } => return plugin::install(host, scope, dry_run),
        Cmd::Plugin {
            command:
                PluginCmd::Uninstall {
                    host,
                    scope,
                    dry_run,
                },
        } => return plugin::uninstall(host, scope, dry_run),
        Cmd::Version => {
            outln!("secondo {}", env!("CARGO_PKG_VERSION"));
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
            errln!("secondo: could not start the async runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn real_main(command: Cmd) -> ExitCode {
    match command {
        Cmd::GitReads { root, files } => match git_reads::run(root, files).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("secondo git-reads: {e}");
                ExitCode::FAILURE
            }
        },
        Cmd::Serve => match serve::run().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("secondo serve: {e}");
                ExitCode::FAILURE
            }
        },
        Cmd::Feedback => {
            let Some(probes) = probe_or_interrupt().await else {
                return ExitCode::from(130);
            };
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let (setup, _) = hosts::render_setup(
                &hosts::SetupPaths::from_env(),
                &cwd,
                config::user_path().as_deref(),
            );
            let doctor = format!("{}{setup}", doctor::render(&probes));
            let state_dir = secondo_core::default_state_dir().ok();
            let jobs = feedback::recent_jobs(state_dir.as_deref());
            out!(
                "{}",
                feedback::render(
                    &probes,
                    &doctor,
                    jobs.as_deref(),
                    secondo_core::home_dir().as_deref()
                )
            );
            ExitCode::SUCCESS
        }
        Cmd::Doctor => {
            let Some(probes) = probe_or_interrupt().await else {
                return ExitCode::from(130);
            };
            out!("{}", doctor::render(&probes));
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            serve::record_sign_in(&probes);
            let loaded = config::load(config::user_path().as_deref(), Some(&cwd));
            match &loaded {
                Ok(config) => out!(
                    "{}",
                    doctor::render_selection(config, &secondo_backends::ProbeConfig::from_env())
                        .await
                ),
                Err(error) => outln!("selection:\n  unavailable: {}", error.message),
            }
            let (report, setup_ok) = hosts::render_setup(
                &hosts::SetupPaths::from_env(),
                &cwd,
                config::user_path().as_deref(),
            );
            out!("{report}");
            let Ok(loaded) = loaded else {
                return ExitCode::FAILURE;
            };
            let overridden: Vec<_> = [
                secondo_backends::BackendKind::Claude,
                secondo_backends::BackendKind::Codex,
            ]
            .into_iter()
            .filter(|k| std::env::var_os(k.override_var()).is_some_and(|v| !v.is_empty()))
            .collect();
            // Passes when any tool has an allowed backend that can run.
            let allowed = doctor::allowed_by_any_tool(&loaded);
            if doctor::passes(&probes, setup_ok, &overridden, allowed.as_deref()) {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Cmd::Hook { .. } | Cmd::Statusline | Cmd::Plugin { .. } | Cmd::Version => ExitCode::SUCCESS,
    }
}

/// Probe the backends, or stop on Ctrl-C. Probes run in their own process
/// groups, which a terminal interrupt does not reach, so the probes are
/// dropped here, which kills them.
async fn probe_or_interrupt() -> Option<Vec<secondo_backends::Probe>> {
    let config = ProbeConfig::from_env();
    tokio::select! {
        probes = probe_all(&config) => Some(probes),
        _ = tokio::signal::ctrl_c() => None,
    }
}
