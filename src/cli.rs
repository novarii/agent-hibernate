//! `agent-hibernate status | sleep | wake | install | uninstall | config`.

use std::os::unix::fs::symlink;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use crate::args::{Wait, find_real_agy, find_real_claude, find_real_pi};
use crate::herdr;
use crate::state::{Config, Status, config_path, legacy_shim_dir, now, shim_dir};

fn rss_kb(pid: u32) -> u64 {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(0)
}

fn ago(ts: f64) -> String {
    let s = (now() - ts).max(0.0) as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h{:02}m", s / 3600, s % 3600 / 60),
        _ => format!("{}d{}h", s / 86400, s % 86400 / 3600),
    }
}

fn mb(kb: u64) -> String {
    if kb >= 1024 * 1024 { format!("{:.1} GB", kb as f64 / 1048576.0) } else { format!("{} MB", kb / 1024) }
}

pub fn status(args: &[String]) -> Result<()> {
    if args.iter().any(|a| a == "--json") {
        println!("{}", serde_json::to_string_pretty(&Status::load_all())?);
        return Ok(());
    }
    if args.iter().any(|a| a == "--watch") {
        return watch();
    }
    print!("{}", status_table());
    Ok(())
}

fn status_table() -> String {
    use std::fmt::Write;
    let sessions = Status::load_all();
    if sessions.is_empty() {
        return "no wrapped sessions running\n".into();
    }
    let mut out = String::new();
    let _ = writeln!(out, "{:>8}  {:<6} {:<7} {:>7} {:>8}  {:<28} TITLE", "PID", "AGENT", "STATE", "FOR", "MEMORY", "HELD BY");
    let (mut asleep, mut freed, mut used) = (0, 0u64, 0u64);
    for s in &sessions {
        let wrapper = rss_kb(s.pid);
        let child = s.child_pid.map(rss_kb).unwrap_or(0);
        used += wrapper + child;
        let state = if s.asleep { "asleep" } else if s.held_by.is_some() { "held" } else { "awake" };
        if s.asleep {
            asleep += 1;
            freed += s.freed_kb;
        }
        let title: String = s.title.chars().take(50).collect();
        let _ = writeln!(
            out,
            "{:>8}  {:<6} {:<7} {:>7} {:>8}  {:<28} {}",
            s.pid,
            if s.agent.is_empty() { "claude" } else { s.agent.as_str() },
            state,
            ago(s.since),
            mb(wrapper + child),
            s.held_by.as_deref().unwrap_or("").chars().take(28).collect::<String>(),
            title
        );
    }
    let _ = writeln!(
        out,
        "\n{} sessions, {asleep} asleep · using {} · freed {}",
        sessions.len(),
        mb(used),
        mb(freed)
    );
    out
}

fn term_cols() -> usize {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0;
    if ok { ws.ws_col as usize } else { 120 }
}

/// Redraw the table every 2 s until `q`, Esc or Ctrl+C.
fn watch() -> Result<()> {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    use nix::sys::termios::{self, SetArg};
    use std::io::Write;
    use std::os::fd::BorrowedFd;
    anyhow::ensure!(crate::state::runtime_ok(), "no private runtime directory");
    let stdin = unsafe { BorrowedFd::borrow_raw(0) };
    let saved = termios::tcgetattr(stdin).ok();
    if let Some(t) = &saved {
        let mut raw = t.clone();
        termios::cfmakeraw(&mut raw);
        let _ = termios::tcsetattr(stdin, SetArg::TCSANOW, &raw);
    }
    let mut stdout = std::io::stdout();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    for sig in [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT] {
        let _ = signal_hook::flag::register(sig, stop.clone());
    }
    let _ = write!(stdout, "\x1b[?1049h\x1b[?25l");
    let result = (|| -> Result<()> {
        while !stop.load(std::sync::atomic::Ordering::SeqCst) {
            // Trim to the terminal width so long titles don't wrap and break the table.
            let cols = term_cols();
            let table: String = status_table().lines().map(|l| l.chars().take(cols).collect::<String>() + "\r\n").collect();
            write!(stdout, "\x1b[H\x1b[2J{table}\r\nq to close · refreshes every 2 s\r\n")?;
            stdout.flush()?;
            let mut fds = [PollFd::new(stdin, PollFlags::POLLIN)];
            if poll(&mut fds, PollTimeout::from(2000u16)).unwrap_or(0) > 0 {
                let mut buf = [0u8; 16];
                let n = nix::unistd::read(0, &mut buf).unwrap_or(0);
                // Esc alone; an escape sequence (arrow keys, focus reports) starts with one too.
                if n == 0 || buf[..n] == [27] || buf[..n].iter().any(|&b| matches!(b, b'q' | b'Q' | 3)) {
                    return Ok(());
                }
            }
        }
        Ok(())
    })();
    let _ = write!(stdout, "\x1b[?25h\x1b[?1049l");
    let _ = stdout.flush();
    if let Some(t) = &saved {
        let _ = termios::tcsetattr(stdin, SetArg::TCSANOW, t);
    }
    result
}

fn targets(sel: &[String]) -> Result<Vec<Status>> {
    let all = Status::load_all();
    if sel.is_empty() {
        bail!("name a session: a PID, a session id prefix, or `all`");
    }
    if sel.iter().any(|s| s == "all") {
        return Ok(all);
    }
    // `--current` is the herdr pane this runs in (or the focused one, for plugin actions).
    let current = std::env::var("HERDR_PANE_ID").ok();
    let sel: Vec<String> = sel
        .iter()
        .map(|q| if q == "--current" { current.clone().unwrap_or_default() } else { q.clone() })
        .collect();
    let mut picked: Vec<Status> = vec![];
    for q in sel.iter().filter(|q| !q.is_empty()) {
        // An exact PID or pane first; a session id prefix only if it names one session.
        let exact: Vec<&Status> = all.iter().filter(|s| *q == s.pid.to_string() || s.herdr_pane.as_deref() == Some(q.as_str())).collect();
        let found = if exact.is_empty() {
            all.iter().filter(|s| s.session_id.as_deref().is_some_and(|id| id.starts_with(q.as_str()))).collect()
        } else {
            exact
        };
        if found.len() > 1 && found.iter().all(|s| s.herdr_pane.as_deref() != Some(q.as_str())) {
            bail!("{q} matches {} sessions; use more of the id, or the PID", found.len());
        }
        for s in found {
            if !picked.iter().any(|p| p.pid == s.pid) {
                picked.push(s.clone());
            }
        }
    }
    if picked.is_empty() {
        bail!("no wrapped session matches {}", sel.join(" "));
    }
    Ok(picked)
}

/// SIGUSR1 asks a wrapper to hibernate now (still subject to its guards);
/// SIGUSR2 wakes it.
pub fn signal(sel: &[String], wake: bool) -> Result<()> {
    let found = match targets(sel) {
        Ok(found) => found,
        Err(e) => {
            herdr::notify("agent-hibernate", &format!("{e:#}"));
            return Err(e);
        }
    };
    let mut asked = vec![];
    for s in found {
        // A session going to sleep takes a wake too: it wakes once down.
        let applies = if wake { s.asleep || s.stopping } else { !s.asleep && !s.stopping };
        if !applies {
            continue;
        }
        if let Err(e) = kill(Pid::from_raw(s.pid as i32), if wake { Signal::SIGUSR2 } else { Signal::SIGUSR1 }) {
            println!("  {} gone ({e})", s.pid); // exited since it was listed
            continue;
        }
        println!("{} {} {}", if wake { "waking" } else { "asked to sleep:" }, s.pid, s.title);
        asked.push(s.pid);
    }
    if wake {
        let body = match asked.len() {
            0 => "nothing asleep there".to_string(),
            1 => "resuming the session".to_string(),
            n => format!("resuming {n} sessions"),
        };
        herdr::notify("agent-hibernate", &body);
        return Ok(());
    }
    let at = now();
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let mut held = vec![];
    for s in Status::load_all().into_iter().filter(|s| asked.contains(&s.pid) && !s.asleep) {
        if let Some((_, why)) = s.refused.filter(|(when, _)| *when >= at - 1.0) {
            println!("  {} stays awake: {why}", s.pid);
            held.push(why);
        }
    }
    let sleeping = asked.len() - held.len();
    let body = if asked.is_empty() {
        "nothing awake to hibernate".to_string()
    } else if held.is_empty() {
        format!("hibernating {sleeping} session{}", if sleeping == 1 { "" } else { "s" })
    } else if asked.len() == 1 {
        format!("stays awake: {}", held[0])
    } else {
        format!("hibernating {sleeping}; {} stay awake ({})", held.len(), held.join("; "))
    };
    herdr::notify("agent-hibernate", &body);
    Ok(())
}

/// A shim we may replace: missing, or a symlink to this program (either name).
fn ours_or_missing(path: &std::path::Path) -> bool {
    let Ok(m) = path.symlink_metadata() else { return true };
    if !m.file_type().is_symlink() {
        return false;
    }
    let target = std::fs::read_link(path).ok();
    let named = target.as_ref().and_then(|t| t.file_name()).is_some_and(|n| n == "agent-hibernate" || n == crate::state::LEGACY_NAME);
    // Pointing at this binary, or at a copy of it that answers as one.
    let me = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok());
    named && (path.canonicalize().ok() == me || answers_as_us(path))
}

/// A binary that prints "agent-hibernate <v>" or "claude-hibernate <v>" for --version.
fn answers_as_us(path: &std::path::Path) -> bool {
    let Ok(real) = path.canonicalize() else { return true }; // dangling: an old install removed
    std::process::Command::new(&real)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .is_ok_and(|o| {
            let v = String::from_utf8_lossy(&o.stdout);
            v.starts_with("agent-hibernate ") || v.starts_with("claude-hibernate ")
        })
}

/// Point `link` at `exe` in one step (a new link renamed over the old).
fn replace_link(exe: &std::path::Path, link: &std::path::Path) -> Result<()> {
    let tmp = link.with_extension(format!("new{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    symlink(exe, &tmp)?;
    std::fs::rename(&tmp, link)?;
    Ok(())
}

fn place_shim(exe: &std::path::Path, shim: &std::path::Path) -> Result<()> {
    if !ours_or_missing(shim) {
        bail!("{} exists and is not an agent-hibernate shim; move it away first", shim.display());
    }
    replace_link(exe, shim)?;
    println!("shim       {} -> {}", shim.display(), exe.display());
    Ok(())
}

pub fn install(write_rc: bool) -> Result<()> {
    let exe = std::env::current_exe()?.canonicalize()?;
    let mut cfg = Config::load();
    // Shims the pre-rename install left go to this binary first, so finding
    // the real binaries below can't pick the old wrapper.
    let legacy = legacy_shim_dir();
    let dir = shim_dir();
    // Check every path first, so a refusal changes nothing.
    for name in ["claude", "pi", "agy"] {
        if !ours_or_missing(&dir.join(name)) {
            bail!("{} exists and is not an agent-hibernate shim; move it away first", dir.join(name).display());
        }
    }
    for name in ["claude", "pi", "agy"] {
        let old = legacy.join(name);
        if old.symlink_metadata().is_ok() && ours_or_missing(&old) {
            replace_link(&exe, &old)?;
            println!("updated    {} -> {}", old.display(), exe.display());
        }
    }
    let real = [
        ("claude", find_real_claude(cfg.real_claude.as_deref(), Wait::No)),
        ("pi", find_real_pi(cfg.real_pi.as_deref(), Wait::No)),
        ("agy", find_real_agy(cfg.real_agy.as_deref(), Wait::No)),
    ];
    if real.iter().all(|(_, r)| r.is_none()) {
        bail!("found none of claude, pi or agy; install one first");
    }
    std::fs::create_dir_all(&dir)?;
    for (name, r) in &real {
        let Some(r) = r else { continue };
        place_shim(&exe, &dir.join(name))?;
        println!("real       {}", r.display());
        // A pre-rename PATH line may come first: give it every shim too.
        if legacy.is_dir() {
            let old = legacy.join(name);
            if old.symlink_metadata().is_err() {
                symlink(&exe, &old)?;
            }
        }
    }

    let path = config_path();
    if path.symlink_metadata().is_err() {
        // From the environment only for this run, not saved.
        cfg = toml::from_str("").unwrap_or_default();
        let s = |p: &Option<PathBuf>| p.as_ref().map(|p| p.to_string_lossy().into_owned());
        cfg.real_claude = s(&real[0].1);
        cfg.real_pi = s(&real[1].1);
        cfg.real_agy = s(&real[2].1);
        std::fs::create_dir_all(path.parent().unwrap())?;
        std::fs::write(&path, toml::to_string_pretty(&cfg)?)?;
        println!("config     {}", path.display());
    }

    let home = std::env::var("HOME").unwrap_or_default();
    let mut line = format!("export PATH=\"{}:$PATH\"", dir.display());
    if !home.is_empty() {
        line = line.replace(&home, "$HOME");
    }
    let installed: Vec<&str> = real.iter().filter(|(_, r)| r.is_some()).map(|(n, _)| *n).collect();
    let on_path = installed.iter().all(|name| {
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|d| d.join(name))
            .find(|p| p.exists())
            .is_some_and(|p| p.canonicalize().ok().as_ref() == Some(&exe))
    });
    let names = installed.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", ");
    if on_path {
        println!("\n{names} already resolve to the shim. New sessions will hibernate when idle.");
    } else if write_rc {
        let rc = rc_file().context("unknown shell; add the PATH line yourself")?;
        let existing = match std::fs::read(&rc) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => vec![],
            Err(e) => bail!("reading {}: {e}", rc.display()),
        };
        if !String::from_utf8_lossy(&existing).contains(&line) {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).create(true).open(&rc)?;
            f.write_all(format!("\n# agent-hibernate\n{line}\n").as_bytes())?;
        }
        println!("\nadded to {}. Open a new shell (or `source` it) and start {names}.", rc.display());
    } else {
        println!("\nPut the shims ahead of the real {names} on your PATH:\n\n    {line}\n");
        if let Some(rc) = rc_file() {
            println!("Or run `agent-hibernate install --write-rc` to append it to {}.", rc.display());
        }
    }
    report_running();
    Ok(())
}

/// Sessions started before the shim keep running without it: say so, and
/// inside herdr show what `migrate` would move.
fn report_running() {
    let n = unwrapped_claudes().len();
    if n == 0 {
        return;
    }
    println!("\n{n} Claude session{} already running without agent-hibernate.", if n == 1 { " is" } else { "s are" });
    if std::env::var("HERDR_ENV").as_deref() != Ok("1") {
        println!("They'll hibernate once restarted with `claude` (`claude --resume` picks up where each left off).");
        return;
    }
    println!("`agent-hibernate migrate` restarts them under it in place, keeping each conversation:\n");
    match crate::migrate::preview() {
        Ok(0) => println!("\nNone can move right now; run `agent-hibernate migrate` once they're idle."),
        Ok(_) => println!("\nTo move them: agent-hibernate migrate"),
        Err(e) => println!("(could not list them: {e:#})"),
    }
}

/// Interactive claude processes not under the wrapper. A wrapped claude
/// carries our hook in its `--settings`, or runs under our PTY leader; a
/// sleeping wrapper has no claude at all and is known by its status file.
pub fn unwrapped_claudes() -> Vec<u32> {
    let Ok(out) = std::process::Command::new("ps").args(["-A", "-o", "pid=,ppid=,tty=,args="]).output() else {
        return vec![];
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let procs: Vec<(u32, u32, &str, &str)> = text
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (pid, ppid, tty) = (f.next()?.parse().ok()?, f.next()?.parse().ok()?, f.next()?);
            let args = l.split_once(tty).map_or("", |(_, rest)| rest.trim());
            Some((pid, ppid, tty, args))
        })
        .collect();
    let wrappers: Vec<u32> = Status::load_all().iter().map(|s| s.pid).collect();
    let args_of = |pid: u32| procs.iter().find(|p| p.0 == pid).map_or("", |p| p.3);
    let ours = |a: &str| a.contains("agent-hibernate") || a.contains(crate::state::LEGACY_NAME);
    procs
        .iter()
        .filter(|&&(pid, ppid, tty, args)| {
            let argv0 = args.split_whitespace().next().unwrap_or("");
            argv0.rsplit('/').next() == Some("claude")
                && !matches!(tty, "?" | "??" | "-") // headless: claude -p from scripts
                && !args.split_whitespace().any(|a| a == "-p" || a == "--print")
                && !ours(args)
                && !ours(args_of(ppid))
                && !wrappers.contains(&pid)
                && !procs.iter().any(|c| c.1 == pid && c.3.contains("__pty-leader"))
        })
        .map(|p| p.0)
        .collect()
}

fn rc_file() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    let shell = std::env::var("SHELL").unwrap_or_default();
    if shell.ends_with("zsh") {
        Some(home.join(".zshrc"))
    } else if shell.ends_with("bash") {
        Some(home.join(".bashrc"))
    } else if shell.ends_with("fish") {
        None
    } else {
        Some(home.join(".profile"))
    }
}

pub fn uninstall() -> Result<()> {
    for name in ["claude", "pi", "agy"] {
        for shim in [shim_dir().join(name), legacy_shim_dir().join(name)] {
            if shim.symlink_metadata().is_ok() && ours_or_missing(&shim) && std::fs::remove_file(&shim).is_ok() {
                println!("removed {}", shim.display());
            }
        }
    }
    println!("Running sessions keep their wrapper until they exit. Remove the PATH line from your shell rc if you added one.");
    Ok(())
}

pub fn show_config() -> Result<()> {
    let path = config_path();
    if let Err(e) = Config::load_file() {
        println!("# error: {e}\n# sessions stay awake until it is fixed");
    }
    println!("# {}{}", path.display(), if path.exists() { "" } else { " (not created; defaults)" });
    print!("{}", toml::to_string_pretty(&Config::load())?);
    Ok(())
}
