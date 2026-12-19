//! The `secondo` binary: `serve`, `hook`, `doctor` and the CLI verbs.

use std::process::ExitCode;

const USAGE: &str = "\
secondo: ask another coding agent to review, challenge or take on work

Usage: secondo <command>

Commands:
  serve     Run the MCP server over stdio
  hook      Handle one host hook event
  doctor    Check backend CLIs, sign-in and state
  version   Print the version

Nothing is implemented yet.";

fn main() -> ExitCode {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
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
