//! agent-hibernate: free the memory of idle coding agent sessions (Claude Code, pi, agy).
//!
//! Invoked through a `claude`, `pi` or `agy` symlink it is the shim: interactive
//! sessions run under the hibernating wrapper, everything else execs the real
//! program.
//! Invoked as `agent-hibernate` it is the management CLI.

mod agy;
mod args;
mod detect;
mod draft;
mod cli;
mod compact;
mod herdr;
mod hook;
mod leader;
mod migrate;
mod pi;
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
        .ok_or_else(|| anyhow::anyhow!("agent-hibernate: real `claude` not found (set real_claude in {})", state::config_path().display()))?;
    if !args::wants_wrapping(&args) {
        let err = retry::exec(std::process::Command::new(&real).arg0("claude").args(&args));
        anyhow::bail!("exec {}: {err}", real.display());
    }
    session::Session::new(session::Agent::Claude, real, args)?.run()
}

fn pi_shim(args: Vec<String>) -> anyhow::Result<i32> {
    let cfg = state::Config::load();
    let real = args::find_real_pi(cfg.real_pi.as_deref(), args::Wait::ForUpdate)
        .ok_or_else(|| anyhow::anyhow!("agent-hibernate: real `pi` not found (set real_pi in {})", state::config_path().display()))?;
    if !pi::wants_wrapping(&args) {
        let err = retry::exec(std::process::Command::new(&real).arg0("pi").args(&args));
        anyhow::bail!("exec {}: {err}", real.display());
    }
    session::Session::new(session::Agent::Pi, real, args)?.run()
}

fn agy_shim(args: Vec<String>) -> anyhow::Result<i32> {
    let cfg = state::Config::load();
    let real = args::find_real_agy(cfg.real_agy.as_deref(), args::Wait::ForUpdate)
        .ok_or_else(|| anyhow::anyhow!("agent-hibernate: real `agy` not found (set real_agy in {})", state::config_path().display()))?;
    if !agy::wants_wrapping(&args) {
        let err = retry::exec(std::process::Command::new(&real).arg0("agy").args(&args));
        anyhow::bail!("exec {}: {err}", real.display());
    }
    session::Session::new(session::Agent::Agy, real, args)?.run()
}

fn main() {
    let mut argv = std::env::args();
    let argv0 = argv.next().unwrap_or_default();
    let rest: Vec<String> = argv.collect();
    let invoked_as = Path::new(&argv0).file_name().and_then(|n| n.to_str()).unwrap_or("");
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
            "__pty-leader" if !tail.is_empty() => Ok(leader::run(&tail[0], &tail[1..])),
            "__migrate-later" if tail.len() == 1 => Ok(migrate::run_later(&tail[0])),
            "__detect" => {
                // Debug: classify a screen read from stdin; optional window title arg.
                let mut screen = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut screen).ok();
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
