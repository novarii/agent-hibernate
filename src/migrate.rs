//! `agent-hibernate migrate`: move Claude Code agents that are already
//! running in herdr panes under the wrapper, without losing their sessions.
//!
//! For each claude agent that is safe to restart (idle, empty prompt, no
//! background shells, no pending /loop or cron job, running directly under the
//! pane's shell), it stops claude with SIGTERM (the conversation is already on
//! disk), runs `cd <cwd> && claude <flags> --resume <id>` at the shell prompt,
//! and puts the agent's name back. Anything unexpected leaves the pane alone
//! and is reported.
//!
//! It never types into a running claude: with the agents panel holding focus
//! (which the screen does not show), typed text such as `/exit` becomes a new
//! background agent task, and `/exit` can also stop at a feedback-draft dialog.
//!
//! Run from a claude pane (Claude running `migrate` for you), that pane is busy
//! running it, so it moves last: a detached helper waits for its turn to end
//! and moves it like the others, by the same checks.

use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::args::{for_resume, shell_quote};
use crate::detect;
use crate::session::log;
use crate::state::{HookState, now, transcript_path};

struct Opts {
    dry_run: bool,
    confirm: bool,
    only: Vec<String>,
    exclude: Vec<String>,
}

fn parse(args: &[String]) -> Result<Opts> {
    let mut o = Opts { dry_run: false, confirm: false, only: vec![], exclude: vec![] };
    let mut list: Option<&mut Vec<String>> = None;
    for a in args {
        match a.as_str() {
            "--dry-run" => o.dry_run = true,
            "--confirm" => o.confirm = true,
            "--only" => list = Some(&mut o.only),
            "--exclude" => list = Some(&mut o.exclude),
            s if s.starts_with('-') => bail!("unknown option {s}"),
            pane => match list.as_deref_mut() {
                Some(l) => l.push(pane.to_string()),
                None => bail!("pane ids follow --only or --exclude"),
            },
        }
    }
    if args.iter().any(|a| a == "--only") && o.only.is_empty() {
        bail!("--only needs at least one pane id");
    }
    Ok(o)
}

// ---------------------------------------------------------------- herdr calls

fn herdr_bin() -> String {
    std::env::var("HERDR_BIN_PATH").unwrap_or_else(|_| "herdr".into())
}

fn herdr(args: &[&str]) -> Result<String> {
    let out = Command::new(herdr_bin()).args(args).stdin(Stdio::null()).output().context("running herdr")?;
    if !out.status.success() {
        bail!("herdr {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn herdr_json(args: &[&str]) -> Result<Value> {
    let v: Value = serde_json::from_str(&herdr(args)?).context("herdr returned non-JSON")?;
    Ok(v["result"].clone())
}

fn pane_text(pane: &str) -> String {
    herdr(&["pane", "read", pane, "--source", "visible"]).unwrap_or_default().replace("\r\n", "\n")
}

// ---------------------------------------------------------------- processes

fn ppid(pid: u64) -> Option<u64> {
    let out = Command::new("ps").args(["-o", "ppid=", "-p", &pid.to_string()]).output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn alive(pid: u64) -> bool {
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
}

/// A foreground process that is already a hibernating wrapper: this binary
/// (whatever its argv0), or the Python prototype it replaced.
fn is_wrapper(p: &Value) -> bool {
    let argv: Vec<&str> = p["argv"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let argv0 = argv.first().copied().unwrap_or("");
    let base = argv0.rsplit('/').next().unwrap_or("");
    let ours = |s: &str| s.contains("agent-hibernate") || s.contains(crate::state::LEGACY_NAME);
    if base.starts_with("python") || argv.iter().any(|a| ours(a)) {
        return true;
    }
    // Started as plain `claude` through the shim (no /proc on macOS to ask).
    if p["pid"].as_u64().is_some_and(|pid| crate::state::Status::load_all().iter().any(|s| u64::from(s.pid) == pid)) {
        return true;
    }
    // After an upgrade the old binary shows as "agent-hibernate (deleted)".
    let named = |n: &str| n == "agent-hibernate" || n == crate::state::LEGACY_NAME;
    let exe = p["pid"].as_u64().and_then(|pid| std::fs::read_link(format!("/proc/{pid}/exe")).ok());
    exe.is_some_and(|e| e.file_name().is_some_and(|n| named(n.to_string_lossy().trim_end_matches(" (deleted)"))))
        || std::fs::canonicalize(argv0).ok().is_some_and(|e| e.file_name().is_some_and(|n| named(&n.to_string_lossy())))
}

fn is_claude(p: &Value) -> bool {
    let argv0 = p["argv"][0].as_str().unwrap_or("");
    argv0.rsplit('/').next() == Some("claude") && !is_wrapper(p)
}

// ---------------------------------------------------------------- transcript timers

/// Seconds since the epoch for an ISO-8601 UTC timestamp ("2026-10-23T06:34:50.396Z").
fn iso_epoch(ts: &str) -> Option<f64> {
    let (date, time) = ts.split_once('T')?;
    let mut d = date.split('-').map(|x| x.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let time = time.trim_end_matches('Z');
    let mut t = time.split(':');
    let (hh, mm) = (t.next()?.parse::<f64>().ok()?, t.next()?.parse::<f64>().ok()?);
    let ss: f64 = t.next()?.parse().ok()?;
    // Days from the civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days as f64 * 86400.0 + hh * 3600.0 + mm * 60.0 + ss)
}

/// Replay the transcript's ScheduleWakeup / CronCreate / CronDelete calls
/// through the same rules the live hook uses.
fn pending_timers(path: &PathBuf) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else { return vec!["transcript unreadable".into()] };
    let mut state = HookState::default();
    let mut uses: std::collections::HashMap<String, (String, Value, f64)> = Default::default();
    for line in text.lines() {
        // Results name only the tool_use_id; uses name the tool.
        if !line.contains("ScheduleWakeup") && !line.contains("Cron") && !line.contains("tool_result") {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(line) else { continue };
        // Only the conversation itself; request snapshots repeat old history.
        if !matches!(ev["type"].as_str(), Some("user" | "assistant")) {
            continue;
        }
        let at = ev["timestamp"].as_str().and_then(iso_epoch).unwrap_or_else(now);
        let Some(content) = ev["message"]["content"].as_array() else { continue };
        for c in content {
            match c["type"].as_str() {
                Some("tool_use") => {
                    let name = c["name"].as_str().unwrap_or("");
                    if matches!(name, "ScheduleWakeup" | "CronCreate" | "CronDelete") {
                        let id = c["id"].as_str().unwrap_or("").to_string();
                        uses.insert(id, (name.to_string(), c["input"].clone(), at));
                    }
                }
                Some("tool_result") => {
                    let Some((name, input, used_at)) = c["tool_use_id"].as_str().and_then(|id| uses.get(id)).cloned() else {
                        continue;
                    };
                    // The transcript keeps the result as text; the job id is its first 8-hex word.
                    let text = c["content"].to_string();
                    let id = text
                        .split(|ch: char| !ch.is_ascii_hexdigit())
                        .find(|w| w.len() == 8)
                        .map(str::to_string);
                    let response = match id {
                        Some(id) => serde_json::json!({ "id": id }),
                        None => Value::Null,
                    };
                    let event = serde_json::json!({
                        "hook_event_name": "PostToolUse", "tool_name": name,
                        "tool_input": input, "tool_response": response,
                    });
                    crate::hook::apply(&mut state, &event, used_at);
                }
                _ => {}
            }
        }
    }
    state.pending_timers()
}

// ---------------------------------------------------------------- the check

struct Plan {
    pane: String,
    session_id: String,
    pid: u64,
    argv: Vec<String>,
    cwd: String,
    name: Option<String>,
    title: String,
    /// The permission mode it is in now, which a resume would not restore.
    mode: Option<String>,
}

enum Verdict {
    Move(Plan),
    Skip(String),
    Quiet, // not a claude agent; not worth a line
}

/// Whether the agent can be moved now. `later` is for the pane running
/// `migrate`, busy until its turn ends: only what that won't change is
/// checked, and the helper that moves it runs every check first.
fn check(agent: &Value, later: bool) -> Verdict {
    let pane = agent["pane_id"].as_str().unwrap_or("").to_string();
    if agent["agent"].as_str() != Some("claude") {
        return Verdict::Quiet;
    }
    let status = agent["agent_status"].as_str().unwrap_or("");
    if !later && !matches!(status, "idle" | "done") {
        return Verdict::Skip(status.to_string());
    }
    let Some(session_id) = agent["agent_session"]["value"].as_str().map(str::to_string) else {
        return Verdict::Skip("no session id yet".into());
    };
    let info = match herdr_json(&["pane", "process-info", "--pane", &pane]) {
        Ok(v) => v["process_info"].clone(),
        Err(e) => return Verdict::Skip(format!("{e:#}")),
    };
    let procs = info["foreground_processes"].as_array().cloned().unwrap_or_default();
    if procs.iter().any(is_wrapper) {
        return Verdict::Skip("already hibernating".into());
    }
    let claude: Vec<&Value> = procs.iter().filter(|p| is_claude(p)).collect();
    let [proc_] = claude.as_slice() else {
        return Verdict::Skip("unexpected foreground processes".into());
    };
    let pid = proc_["pid"].as_u64().unwrap_or(0);
    if info["shell_pid"].as_u64().is_none() || ppid(pid) != info["shell_pid"].as_u64() {
        return Verdict::Skip("claude is not running directly under the pane's shell".into());
    }
    // Claude's own record follows the agents panel switching conversations.
    if let Some(shown) = crate::state::claude_registry(pid as u32).and_then(|r| r["sessionId"].as_str().map(str::to_string))
        && shown != session_id
    {
        return Verdict::Skip("conversation changed; herdr hasn't caught up".into());
    }
    if !later {
        let screen = pane_text(&pane);
        let title = agent["terminal_title"].as_str().unwrap_or("");
        if screen.contains("enter to return") || screen.to_lowercase().contains("describe a task for a new session") {
            return Verdict::Skip("the agents panel has keyboard focus".into());
        }
        let state = detect::claude().detect(&screen, title).state;
        if state != detect::State::Idle {
            return Verdict::Skip(format!("claude looks {state:?}").to_lowercase());
        }
        match detect::prompt_box_body(&screen) {
            None => return Verdict::Skip("no prompt box on screen".into()),
            Some(body) if !detect::prompt_is_empty(body) => {
                return Verdict::Skip("unsent text in the prompt".into());
            }
            _ => {}
        }
        if has_tool_processes(nix::unistd::Pid::from_raw(pid as i32)) != Some(false) {
            return Verdict::Skip("background shell running".into());
        }
    }
    let Some(path) = transcript_path(&session_id) else {
        return Verdict::Skip("no saved conversation yet".into());
    };
    let timers = pending_timers(&path);
    if !timers.is_empty() {
        return Verdict::Skip(timers.join(", "));
    }
    if crate::state::claude_registry(pid as u32).is_some_and(|r| r["bridgeSessionId"].is_string()) {
        return Verdict::Skip("Remote Control is on".into());
    }
    let argv = proc_["argv"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let cwd = proc_["cwd"].as_str().map(str::to_string)
        .or_else(|| std::fs::read_link(format!("/proc/{pid}/cwd")).ok().map(|p| p.to_string_lossy().into_owned()));
    let Some(cwd) = cwd else { return Verdict::Skip("working directory unknown".into()) };
    let mode = crate::state::last_permission_mode(&path, &session_id);
    Verdict::Move(Plan {
        pane, session_id, pid, argv, cwd, mode,
        name: agent["name"].as_str().map(str::to_string),
        title: agent["terminal_title_stripped"].as_str().unwrap_or("").to_string(),
    })
}

/// Background Bash/Monitor commands run as `bash -c source
/// .../shell-snapshots/...` under claude; MCP servers do not. `None` when
/// the process list can't be read. For `migrate`, which looks at a claude
/// that isn't ours and so has no status reports to go by.
fn has_tool_processes(pid: nix::unistd::Pid) -> Option<bool> {
    // -ww: never cut the command line to the terminal width (Linux procps).
    let o = std::process::Command::new("ps").args(["-ww", "-A", "-o", "ppid=,args="]).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&o.stdout).lines().any(|l| {
        let mut it = l.split_whitespace();
        it.next() == Some(&pid.to_string()) && l.contains("shell-snapshots")
    }))
}

// ---------------------------------------------------------------- the move

fn wait_until(timeout: Duration, mut done: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    done()
}

/// The `claude` shim to relaunch through: `agent-hibernate install`'s, or
/// AGENT_HIBERNATE_SHIM. It must be a `claude` that resolves to this binary,
/// so herdr still sees a `claude` agent and the session is actually wrapped.
/// A bare `claude` would run whatever each pane's PATH finds first.
fn shim() -> Result<PathBuf> {
    let path = crate::state::env("SHIM").map(PathBuf::from).unwrap_or_else(|| crate::state::shim_dir().join("claude"));
    let me = std::env::current_exe()?.canonicalize()?;
    let ok = path.file_name().is_some_and(|n| n == "claude") && path.canonicalize().ok().as_ref() == Some(&me);
    if !ok {
        bail!("the agent-hibernate shim is not installed at {}; run `agent-hibernate install` first", path.display());
    }
    Ok(path)
}

fn relaunch_command(p: &Plan, shim: &std::path::Path) -> String {
    let flags: Vec<String> = for_resume(p.argv.get(1..).unwrap_or(&[]), p.mode.as_deref(), &[]).iter().map(|f| shell_quote(f)).collect();
    let mut cmd = format!("cd {} && {}", shell_quote(&p.cwd), shell_quote(&shim.to_string_lossy()));
    for f in flags {
        cmd.push(' ');
        cmd.push_str(&f);
    }
    cmd.push_str(" --resume ");
    cmd.push_str(&shell_quote(&p.session_id));
    cmd
}

fn migrate_one(p: &Plan, shim: &std::path::Path) -> Result<()> {
    // Checked again now: since the survey it may have started work, or the
    // pane may run another conversation.
    let agent = herdr_json(&["agent", "get", &p.pane]).context("reading the agent again")?;
    let p = &match check(&agent["agent"], false) {
        Verdict::Move(now) if now.pid == p.pid && now.session_id == p.session_id => now, // fresh mode and cwd
        Verdict::Move(_) => bail!("the pane runs another claude now; left it"),
        Verdict::Skip(why) => bail!("not moved: {why}"),
        Verdict::Quiet => bail!("claude is gone from the pane"),
    };
    nix::sys::signal::kill(nix::unistd::Pid::from_raw(p.pid as i32), nix::sys::signal::Signal::SIGTERM)
        .context("stopping claude")?;
    if !wait_until(Duration::from_secs(20), || !alive(p.pid)) {
        bail!("claude did not exit on SIGTERM; left it running");
    }
    // Only type the relaunch once the shell itself is back in the foreground.
    let shell_back = wait_until(Duration::from_secs(10), || {
        herdr_json(&["pane", "process-info", "--pane", &p.pane])
            .map(|v| {
                let info = &v["process_info"];
                let fg = info["foreground_processes"].as_array().cloned().unwrap_or_default();
                fg.len() == 1 && fg[0]["pid"].as_u64() == info["shell_pid"].as_u64()
            })
            .unwrap_or(false)
    });
    if !shell_back {
        bail!("the shell did not come back after claude exited; run `claude --resume {}` there", p.session_id);
    }
    std::thread::sleep(Duration::from_millis(500));
    let cmd = relaunch_command(p, shim);
    herdr(&["pane", "run", &p.pane, &cmd])?;
    let _ = herdr(&["pane", "wait-output", &p.pane, "--match", "❯", "--source", "visible", "--timeout", "60000"]);
    std::thread::sleep(Duration::from_secs(3));
    let agent = herdr_json(&["agent", "get", &p.pane]).context("agent not detected after the restart")?;
    if agent["agent"]["agent"].as_str() != Some("claude") {
        bail!("no claude agent after `{cmd}`");
    }
    // Running under the wrapper, on the same conversation.
    let wrapped = herdr_json(&["pane", "process-info", "--pane", &p.pane])
        .map(|v| v["process_info"]["foreground_processes"].as_array().is_some_and(|f| f.iter().any(is_wrapper)))
        .unwrap_or(false);
    if !wrapped {
        bail!("claude restarted but not under agent-hibernate; check the pane");
    }
    if agent["agent"]["agent_session"]["value"].as_str() != Some(p.session_id.as_str()) {
        bail!("claude restarted on another conversation; resume {} there", p.session_id);
    }
    if let Some(name) = &p.name
        && agent["agent"]["name"].as_str() != Some(name)
    {
        herdr(&["agent", "rename", &p.pane, name]).context("restoring the agent name")?;
    }
    Ok(())
}

/// How long the helper waits for the pane that ran `migrate` to go idle.
const LATER_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Idle for this long, checked twice, before it moves: not a pause between
/// two steps of the turn.
const LATER_SETTLE: Duration = Duration::from_secs(4);

/// Move the pane running `migrate` once its turn ends, from a process of
/// its own session so it outlives that pane's claude.
fn move_later(pane: &str, session_id: &str) -> Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.args(["__migrate-later", pane, session_id])
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setsid()?;
            Ok(())
        });
    }
    crate::retry::spawn_now(&mut cmd).context("starting the helper")?;
    Ok(())
}

/// The helper: wait for the pane to pass every check, then move it. Gives
/// up quietly if it doesn't within LATER_TIMEOUT.
pub fn run_later(pane: &str, session_id: &str) -> i32 {
    let Ok(shim) = shim() else { return 1 };
    let start = Instant::now();
    let mut ready_since: Option<Instant> = None;
    while start.elapsed() < LATER_TIMEOUT {
        std::thread::sleep(Duration::from_secs(2));
        let Ok(agent) = herdr_json(&["agent", "get", pane]) else { return 1 }; // pane closed
        match check(&agent["agent"], false) {
            Verdict::Move(p) if p.session_id != session_id => {
                log(&format!("migrate {pane}: another conversation now; left it"));
                return 0;
            }
            Verdict::Move(p) => match ready_since {
                None => ready_since = Some(Instant::now()),
                Some(t) if t.elapsed() >= LATER_SETTLE => {
                    let result = migrate_one(&p, &shim);
                    log(&format!("migrate {pane} after its turn: {result:?}"));
                    return if result.is_ok() { 0 } else { 1 };
                }
                Some(_) => {}
            },
            Verdict::Skip(why) if why == "already hibernating" => return 0,
            Verdict::Skip(_) => ready_since = None,
            Verdict::Quiet => return 0, // claude was quit
        }
    }
    log(&format!("migrate {pane}: still busy after {}s, left as is", LATER_TIMEOUT.as_secs()));
    0
}

// ---------------------------------------------------------------- entry

/// List every claude agent with what would happen to it, and return the
/// ones to move now, the pane running this to move after its turn, and
/// how many were skipped.
fn survey(o: &Opts) -> Result<(Vec<Plan>, Option<Plan>, usize)> {
    let me = std::env::var("HERDR_PANE_ID").ok();
    let agents = herdr_json(&["agent", "list"])?["agents"].as_array().cloned().unwrap_or_default();
    let mut plans = vec![];
    let mut later: Option<Plan> = None;
    let mut skipped = 0;
    for a in &agents {
        let pane = a["pane_id"].as_str().unwrap_or("");
        if o.exclude.iter().any(|x| x == pane) || (!o.only.is_empty() && !o.only.iter().any(|x| x == pane)) {
            continue;
        }
        let own = me.as_deref() == Some(pane);
        let title: String = a["terminal_title_stripped"].as_str().unwrap_or("").chars().take(44).collect();
        match check(a, own) {
            Verdict::Move(p) if own => {
                println!("{:7} {pane:9} {title:44} after this turn", if o.dry_run || o.confirm { "would" } else { "later" });
                later = Some(p);
            }
            Verdict::Move(p) => {
                println!("{:7} {pane:9} {title:44}", if o.dry_run || o.confirm { "would" } else { "move" });
                plans.push(p);
            }
            Verdict::Skip(why) => {
                skipped += 1;
                println!("skip    {pane:9} {title:44} {why}");
            }
            Verdict::Quiet => {}
        }
    }
    let total = plans.len() + usize::from(later.is_some());
    println!("\n{total} to move, {skipped} skipped{}", if later.is_some() { " (this pane after this turn)" } else { "" });
    println!("Agents that are working, waiting on you, or holding unsent text are skipped, so nothing is interrupted.");
    Ok((plans, later, skipped))
}

/// What `migrate` would do, as `--dry-run` shows it; how many it would move.
pub fn preview() -> Result<usize> {
    let o = parse(&["--dry-run".into()])?;
    let (plans, later, _) = survey(&o)?;
    Ok(plans.len() + usize::from(later.is_some()))
}

pub fn run(args: &[String]) -> Result<i32> {
    detect::refresh_in_background();
    let o = parse(args)?;
    let shim = match shim() {
        Ok(shim) => Some(shim),
        Err(e) if o.dry_run => {
            println!("note: {e:#}\n");
            None
        }
        Err(e) => return Err(e),
    };
    let (plans, later, skipped) = survey(&o)?;
    let total = plans.len() + usize::from(later.is_some());
    if o.dry_run || total == 0 {
        return Ok(0);
    }
    if o.confirm {
        print!("Move {total} agents under agent-hibernate? Each one exits and resumes in place. [y/N] ");
        std::io::stdout().flush()?;
        let mut answer = String::new();
        std::io::stdin().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            println!("nothing moved");
            return Ok(0);
        }
    }
    let (mut moved, mut failed) = (0, 0);
    for p in &plans {
        let title: String = p.title.chars().take(44).collect();
        let Some(shim) = shim.as_deref() else { break };
        match migrate_one(p, shim) {
            Ok(()) => {
                moved += 1;
                println!("ok      {:9} {title}", p.pane);
            }
            Err(e) => {
                failed += 1;
                println!("FAIL    {:9} {title:44} {e:#}", p.pane);
            }
        }
    }
    if !plans.is_empty() {
        println!("\nmoved {moved}, failed {failed}, skipped {skipped}");
    }
    if let (Some(p), Some(_)) = (&later, &shim) {
        match move_later(&p.pane, &p.session_id) {
            Ok(()) => println!("this pane moves once this turn ends (it resumes the same conversation)"),
            Err(e) => {
                failed += 1;
                println!("FAIL    {:9} {e:#}", p.pane);
            }
        }
    }
    Ok(if failed > 0 { 1 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_timestamps() {
        assert_eq!(iso_epoch("1970-01-01T00:00:00Z"), Some(0.0));
        assert_eq!(iso_epoch("2026-10-23T06:34:50.5Z"), Some(1792737290.5));
    }

    #[test]
    fn relaunch_keeps_flags_and_quotes_cwd() {
        let p = Plan {
            pane: "w1:p1".into(), session_id: "abc".into(), pid: 1, name: None, title: String::new(),
            argv: vec!["claude".into(), "--model".into(), "opus".into(), "--resume".into(), "old".into()],
            cwd: "/tmp/my dir".into(), mode: Some("plan".into()),
        };
        let shim = std::path::Path::new("/home/me/.local/share/agent-hibernate/bin/claude");
        assert_eq!(relaunch_command(&p, shim),
            "cd '/tmp/my dir' && /home/me/.local/share/agent-hibernate/bin/claude --model opus --permission-mode plan --resume abc");
    }


    #[test]
    fn options() {
        let o = parse(&["--dry-run".into(), "--only".into(), "w1:p1".into(), "w1:p2".into()]).unwrap();
        assert!(o.dry_run && o.only == ["w1:p1", "w1:p2"]);
        assert!(parse(&["w1:p1".into()]).is_err());
    }
}
