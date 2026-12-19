//! The `secondo` binary: `serve`, `hook`, `doctor` and the CLI verbs.

mod config;
mod context;
mod doctor;
mod fake;
mod hook;
mod plugin;
mod review;
mod serve;

use std::process::ExitCode;

use secondo_backends::{ProbeConfig, probe_all};

const USAGE: &str = "\
secondo: ask another coding agent to review, challenge or take on work

Usage: secondo <command>

Commands:
  serve     Run the MCP server over stdio
  hook      Handle a host hook event (secondo hook --host claude|codex)
  plugin    Install the host plugin (secondo plugin install --host claude|codex|other)
  doctor    Check backend CLIs and sign-in
  version   Print the version";

fn main() -> ExitCode {
    if let Some(script) = fake::script() {
        return fake::run(&script);
    }
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("hook") {
        // No async runtime: a hook has to be fast.
        hook::run(&args[2..]);
        return ExitCode::SUCCESS;
    }
    match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(real_main()),
        Err(e) => {
            eprintln!("secondo: could not start the async runtime: {e}");
            ExitCode::FAILURE
        }
    }
}

async fn real_main() -> ExitCode {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        Some("serve") => match serve::run().await {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("secondo serve: {e}");
                ExitCode::FAILURE
            }
        },
        Some("plugin") => {
            let args: Vec<String> = std::env::args().skip(2).collect();
            plugin::run(&args)
        }
        Some("doctor") => {
            let probes = probe_all(&ProbeConfig::from_env()).await;
            print!("{}", doctor::render(&probes));
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let (report, config_ok) = doctor::render_config(config::user_path().as_deref(), &cwd);
            print!("{report}");
            if probes.iter().any(|p| p.installed) && config_ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Some("version" | "--version" | "-V") => {
            println!("secondo {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        Some("help" | "--help" | "-h") | None => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some(other) => {
            eprintln!("secondo: `{other}` is not implemented yet\n\n{USAGE}");
            ExitCode::from(2)
        }
    }
}
