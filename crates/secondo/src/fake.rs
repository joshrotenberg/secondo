//! A fake backend CLI for tests.
//!
//! When the binary's file name starts with `secondo-fake-`, it acts as a
//! backend: tests copy the built `secondo` binary to such a name and put a
//! script next to it, `<file stem>.script`. It never runs from a normal
//! install, whose binary is named `secondo`.
//!
//! - `--version` prints the script's `#version` line, or `0.0.0`.
//! - `auth status ...` and `login status` print a signed-in status, or a
//!   signed-out one when the script has a `#signed-out` line.
//! - Anything else reads stdin to the end, saves it to `<file stem>.stdin`,
//!   then plays the script: plain lines go to stdout, and directives are
//!   `#sleep <ms>`, `#stderr <text>`, `#exit <code>`, `#hang` (sleep a long
//!   time), `#child` (start a grandchild that sleeps a long time and
//!   write its PID to `<file stem>.child`), and `#write <path>=<text>`
//!   (write `<text>` and a newline to `<path>`, relative to the working
//!   directory, as a backend editing files would), and `#copy <from>=<to>`
//!   (copy a file, so a test can see what the run could read),
//!   `#rename <from>=<to>` (rename a file relative to the working directory),
//!   `#stdout-file <name>` (copy a sibling fixture file to stdout as bytes),
//!   `#hold` (like `#child`, but the grandchild inherits stdout and stderr
//!   and so holds them open after this process exits), `#hold-detached`
//!   (the same, in a process group of its own on Unix), `#chatter-detached`
//!   (like `#hold-detached`, but after a second the grandchild writes to
//!   stdout and stderr without pause), and `#signal <n>`
//!   (on Unix, send this process signal `n`).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

const PREFIX: &str = "secondo-fake-";

/// The script path when this binary is a fake backend.
pub fn script() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let stem = exe.file_stem()?.to_str()?;
    if !stem.starts_with(PREFIX) {
        return None;
    }
    Some(exe.with_file_name(format!("{stem}.script")))
}

/// Act as the fake backend.
pub fn run(script: &Path) -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let text = std::fs::read_to_string(script).unwrap_or_default();
    let mut out = std::io::stdout().lock();

    if args.first().map(String::as_str) == Some("--fake-chatter") {
        // Quiet while the backend that started this writes and exits,
        // then lines on stdout and stderr with no pause, until both are
        // closed or five minutes pass.
        std::thread::sleep(Duration::from_secs(1));
        let started = std::time::Instant::now();
        let mut err = std::io::stderr().lock();
        while started.elapsed() < Duration::from_secs(300) {
            let wrote = writeln!(out, "chatter from a process the backend left behind");
            let wrote_err = writeln!(err, "chatter");
            if wrote.is_err() && wrote_err.is_err() {
                break;
            }
        }
        return ExitCode::SUCCESS;
    }
    if args.first().map(String::as_str) == Some("--fake-sleep") {
        std::thread::sleep(Duration::from_secs(600));
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--version") {
        let version = text
            .lines()
            .find_map(|l| l.strip_prefix("#version "))
            .unwrap_or("0.0.0");
        let _ = writeln!(out, "{version}");
        return ExitCode::SUCCESS;
    }
    match args.first().map(String::as_str) {
        Some("auth") => {
            let _ = writeln!(
                out,
                r#"{{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty"}}"#
            );
            return ExitCode::SUCCESS;
        }
        Some("login") if text.lines().any(|l| l == "#signed-out") => {
            let _ = writeln!(out, "Not logged in");
            return ExitCode::FAILURE;
        }
        Some("login") => {
            let _ = writeln!(out, "Logged in using ChatGPT");
            return ExitCode::SUCCESS;
        }
        _ => {}
    }

    let mut stdin = String::new();
    let _ = std::io::stdin().read_to_string(&mut stdin);
    let _ = std::fs::write(script.with_extension("stdin"), &stdin);
    let _ = std::fs::write(script.with_extension("args"), args.join("\n"));

    for line in text.lines() {
        if line.starts_with("#version ") || line == "#signed-out" {
            continue;
        }
        if let Some(ms) = line.strip_prefix("#sleep ") {
            let _ = out.flush();
            std::thread::sleep(Duration::from_millis(ms.trim().parse().unwrap_or(0)));
        } else if let Some(msg) = line.strip_prefix("#stderr ") {
            eprintln!("{msg}");
        } else if let Some(code) = line.strip_prefix("#exit ") {
            let _ = out.flush();
            return ExitCode::from(code.trim().parse::<u8>().unwrap_or(1));
        } else if let Some(name) = line.strip_prefix("#stdout-file ") {
            if let Ok(mut fixture) = std::fs::File::open(script.with_file_name(name)) {
                let _ = std::io::copy(&mut fixture, &mut out);
            }
        } else if let Some(spec) = line.strip_prefix("#write ") {
            if let Some((path, body)) = spec.split_once('=') {
                let _ = std::fs::write(path.trim(), format!("{body}\n"));
            }
        } else if let Some(spec) = line.strip_prefix("#copy ") {
            // `#copy from=to`: shows a later check what the run could see.
            if let Some((from, to)) = spec.split_once('=') {
                let _ = std::fs::copy(from.trim(), to.trim());
            }
        } else if let Some(spec) = line.strip_prefix("#rename ") {
            if let Some((from, to)) = spec.split_once('=') {
                let _ = std::fs::rename(from.trim(), to.trim());
            }
        } else if line == "#hang" {
            let _ = out.flush();
            std::thread::sleep(Duration::from_secs(600));
        } else if line == "#hold" || line == "#hold-detached" || line == "#chatter-detached" {
            let _ = out.flush();
            if let Ok(exe) = std::env::current_exe() {
                let mut command = std::process::Command::new(exe);
                command
                    .arg(if line == "#chatter-detached" {
                        "--fake-chatter"
                    } else {
                        "--fake-sleep"
                    })
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::inherit())
                    .stderr(std::process::Stdio::inherit());
                #[cfg(unix)]
                if line != "#hold" {
                    std::os::unix::process::CommandExt::process_group(&mut command, 0);
                }
                if let Ok(child) = command.spawn() {
                    let _ = std::fs::write(script.with_extension("child"), child.id().to_string());
                }
            }
        } else if let Some(signal) = line.strip_prefix("#signal ") {
            let _ = out.flush();
            #[cfg(unix)]
            {
                let _ = std::process::Command::new("kill")
                    .arg(format!("-{}", signal.trim()))
                    .arg(std::process::id().to_string())
                    .status();
                std::thread::sleep(Duration::from_secs(600));
            }
            #[cfg(not(unix))]
            let _ = signal;
        } else if line == "#child" {
            if let Ok(exe) = std::env::current_exe()
                && let Ok(child) = std::process::Command::new(exe)
                    .arg("--fake-sleep")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
            {
                let _ = std::fs::write(script.with_extension("child"), child.id().to_string());
            }
        } else {
            let _ = writeln!(out, "{line}");
        }
    }
    let _ = out.flush();
    ExitCode::SUCCESS
}
