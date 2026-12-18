//! agent-hibernate: free the memory of idle coding agent sessions (Claude Code, pi, agy).
//!
//! Invoked through a `claude`, `pi` or `agy` symlink it is the shim: interactive
//! sessions run under the hibernating wrapper, everything else execs the real
//! program.
//! Invoked as `agent-hibernate` it is the management CLI.

mod agy;
mod args;
mod cli;
mod compact;
mod detect;
mod draft;
mod herdr;
mod hook;
mod leader;
mod migrate;
mod pi;
mod proto;
mod retry;
mod session;
mod state;

use std::os::unix::process::CommandExt;
use std::path::Path;

const USAGE: &str = "\
agent-hibernate: free the memory of idle coding agent sessions (Claude Code, pi, agy)

usage:
  claude [args...]                   via the shim: run Claude, hibernate when idle
  agent-hibernate run [args...]     same, without the shim
  pi [args...]                       via the `pi` shim: the same for pi sessions
  agent-hibernate pi [args...]      same, without the shim
  agy [args...]                      via the `agy` shim: the same for agy (Antigravity CLI)
  agent-hibernate agy [args...]     same, without the shim
  agent-hibernate wrap -- <program> [args...]
                                     any program that reports its state (OSC 7501)
                                     and how to resume it (OSC 7577)
  agent-hibernate status [--json|--watch]  wrapped sessions, their state and memory
  agent-hibernate sleep <pid|id|pane|--current|all>  hibernate now (if nothing holds it awake)
  agent-hibernate wake <pid|id|pane|--current|all>   resume a hibernated session
  agent-hibernate migrate [--dry-run|--confirm] [--only PANE...] [--exclude PANE...]
                                     move claude agents already running in herdr panes under the wrapper
  agent-hibernate install [--write-rc]  put the `claude` (and `pi`, `agy`) shims on PATH
  agent-hibernate uninstall
  agent-hibernate config            show the effective config
";

fn shim(args: Vec<String>) -> anyhow::Result<i32> {
    let cfg = state::Config::load();
    let real = args::find_real_claude(cfg.real_claude.as_deref(), args::Wait::ForUpdate)
        .ok_or_else(|| anyhow::anyhow!("real `claude` not found (set real_claude in {})", state::config_path().display()))?;
    if !args::wants_wrapping(&args) {
        let err = retry::exec(std::process::Command::new(&real).arg0("claude").args(&args));
        anyhow::bail!("exec {}: {err}", real.display());
    }
    session::Session::new(session::Agent::Claude, real, args)?.run()
}

fn pi_shim(args: Vec<String>) -> anyhow::Result<i32> {
    let cfg = state::Config::load();
    let real = args::find_real_pi(cfg.real_pi.as_deref(), args::Wait::ForUpdate)
        .ok_or_else(|| anyhow::anyhow!("real `pi` not found (set real_pi in {})", state::config_path().display()))?;
    if !pi::wants_wrapping(&args) {
        let err = retry::exec(std::process::Command::new(&real).arg0("pi").args(&args));
        anyhow::bail!("exec {}: {err}", real.display());
    }
    session::Session::new(session::Agent::Pi, real, args)?.run()
}

fn agy_shim(args: Vec<String>) -> anyhow::Result<i32> {
    let cfg = state::Config::load();
    let real = args::find_real_agy(cfg.real_agy.as_deref(), args::Wait::ForUpdate)
        .ok_or_else(|| anyhow::anyhow!("real `agy` not found (set real_agy in {})", state::config_path().display()))?;
    if !agy::wants_wrapping(&args) {
        let err = retry::exec(std::process::Command::new(&real).arg0("agy").args(&args));
        anyhow::bail!("exec {}: {err}", real.display());
    }
    session::Session::new(session::Agent::Agy, real, args)?.run()
}

/// `wrap -- <program> [args]`: a program that speaks both protocols.
fn wrap(args: Vec<String>) -> anyhow::Result<i32> {
    let args: Vec<String> = match args.first().map(String::as_str) {
        Some("--") => args[1..].to_vec(),
        _ => args,
    };
    let (program, rest) = args.split_first().ok_or_else(|| anyhow::anyhow!("usage: agent-hibernate wrap -- <program> [args...]"))?;
    // Absolute, so a resume in another directory runs the same program; not
    // through its symlink, whose name the program may go by.
    let real = if program.contains('/') { std::path::absolute(program).ok() } else { args::which(program) };
    let real = real.filter(|p| p.is_file()).ok_or_else(|| anyhow::anyhow!("{program} not found"))?;
    let tty = unsafe { libc::isatty(0) == 1 && libc::isatty(1) == 1 };
    if !tty {
        let err = retry::exec(std::process::Command::new(&real).args(rest));
        anyhow::bail!("exec {}: {err}", real.display());
    }
    session::Session::new(session::Agent::Other, real, rest.to_vec())?.run()
}

/// Exec the real agent with arguments as given; only for shim names.
fn passthrough(invoked_as: &str, args: &[std::ffi::OsString]) -> i32 {
    let cfg = state::Config::load();
    let real = match invoked_as {
        "claude" => args::find_real_claude(cfg.real_claude.as_deref(), args::Wait::ForUpdate),
        "pi" => args::find_real_pi(cfg.real_pi.as_deref(), args::Wait::ForUpdate),
        "agy" => args::find_real_agy(cfg.real_agy.as_deref(), args::Wait::ForUpdate),
        _ => {
            eprintln!("agent-hibernate: arguments must be UTF-8");
            return 2;
        }
    };
    let Some(real) = real else {
        eprintln!("agent-hibernate: real `{invoked_as}` not found");
        return 127;
    };
    let err = retry::exec(std::process::Command::new(&real).arg0(invoked_as).args(args));
    eprintln!("agent-hibernate: exec {}: {err}", real.display());
    126
}

fn main() {
    let mut argv = std::env::args_os();
    let argv0 = argv.next().unwrap_or_default().to_string_lossy().into_owned();
    let raw: Vec<std::ffi::OsString> = argv.collect();
    // Arguments that aren't UTF-8 (a file name, say): never wrap, run the real one as is.
    let Some(rest) = raw.iter().map(|a| a.to_str().map(str::to_string)).collect::<Option<Vec<String>>>() else {
        std::process::exit(passthrough(Path::new(&argv0).file_name().and_then(|n| n.to_str()).unwrap_or(""), &raw));
    };
    let invoked_as = Path::new(&argv0).file_name().and_then(|n| n.to_str()).unwrap_or("");
    // The PTY leader passes the token we gave the agent straight through.
    let leader = !matches!(invoked_as, "claude" | "pi" | "agy") && rest.first().map(String::as_str) == Some("__pty-leader");
    if !leader {
        proto::take_outer_token();
    }
    state::migrate_legacy_config();

    let result = if invoked_as == "claude" {
        shim(rest)
    } else if invoked_as == "pi" {
        pi_shim(rest)
    } else if invoked_as == "agy" {
        agy_shim(rest)
    } else {
        let (cmd, tail) = rest.split_first().map(|(c, t)| (c.as_str(), t.to_vec())).unwrap_or(("", vec![]));
        match cmd {
            "run" => shim(tail),
            "pi" => pi_shim(tail),
            "agy" => agy_shim(tail),
            "wrap" => wrap(tail),
            "__pty-leader" if !tail.is_empty() => Ok(leader::run(&tail[0], &tail[1..])),
            "__migrate-later" if tail.len() == 2 => Ok(migrate::run_later(&tail[0], &tail[1])),
            "__detect" => {
                // Debug: classify a screen read from stdin; optional window title arg.
                let mut screen = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut screen).ok();
                let screen = screen.replace("\r\n", "\n");
                let d = detect::claude().detect(&screen, tail.first().map(String::as_str).unwrap_or(""));
                println!("{:?} {}", d.state, d.rule.unwrap_or_default());
                Ok(0)
            }
            "hook" if tail.len() == 1 => hook::run(Path::new(&tail[0])).map(|_| 0),
            "status" => cli::status(&tail).map(|_| 0),
            "migrate" => migrate::run(&tail),
            "sleep" => cli::signal(&tail, false).map(|_| 0),
            "wake" => cli::signal(&tail, true).map(|_| 0),
            "install" => cli::install(tail.iter().any(|a| a == "--write-rc")).map(|_| 0),
            "uninstall" => cli::uninstall().map(|_| 0),
            "config" => cli::show_config().map(|_| 0),
            "-V" | "--version" | "version" => {
                println!("agent-hibernate {}", env!("CARGO_PKG_VERSION"));
                Ok(0)
            }
            _ => {
                print!("{USAGE}");
                Ok(if cmd.is_empty() || cmd == "help" || cmd == "-h" || cmd == "--help" { 0 } else { 2 })
            }
        }
    };
    match result {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("agent-hibernate: {e:#}");
            std::process::exit(1);
        }
    }
}
