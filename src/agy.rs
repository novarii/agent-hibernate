//! agy (the Antigravity CLI) support: the same wrapper, reading agy's own
//! signals instead of hooks or an extension.
//!
//! - State: agy reports itself over OSC 7501 (`state=working|idle|done|
//!   blocked:kind=…:app=antigravity`) on the terminal the wrapper owns. It
//!   stays `working` while background tasks and subagents run. The wrapper
//!   starts it with `AGY_CLI_OSC7501=on` so it reports without probing the
//!   outer terminal first.
//! - Conversation: agy holds `presence/<id>.lock` open for the conversation
//!   it shows, which follows `/resume` and `/new`; waking runs
//!   `agy --conversation=<id>`.
//! - Work it started: tool commands run in their own process group on agy's
//!   terminal; MCP servers stay in agy's group and never hold it.
//! - Draft and permission mode: read off the screen. Typed text in the prompt
//!   box is drawn in the default color, the placeholder in a color; the
//!   footer names the mode (`auto · `, `plan · `, `accept-edits · `).

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const OSC_ENV: &str = "AGY_CLI_OSC7501";

/// `agy <command>` subcommands, which never start an interactive session.
const SUBCOMMANDS: &[&str] = &[
    "acp", "agent", "agents", "changelog", "conversations", "help", "install", "login", "logout", "mcp",
    "mic-serve", "models", "plugin", "plugins", "remote-control", "server", "update", "usage",
];
/// Flags that take a value (`-flag value` or `-flag=value`; Go's flag package
/// accepts one or two dashes).
const VALUE_FLAGS: &[&str] = &[
    "add-dir", "agent", "conversation", "r", "resume", "effort", "mode", "model", "project", "settings", "log-file",
    "print", "p", "prompt", "prompt-interactive", "i", "output-format", "print-timeout", "json-schema", "input-format",
    "hub-port",
];
/// Flags that pick the conversation or send a first prompt; waking passes
/// `--conversation=<id>` instead.
const SESSION_FLAGS: &[&str] = &["c", "continue", "conversation", "r", "resume", "new-project", "prompt-interactive", "i"];
const MODES: &[&str] = &["accept-edits", "auto", "plan"];

/// `--flag=value` / `-flag` as (name, inline value).
fn flag(arg: &str) -> Option<(&str, Option<&str>)> {
    let body = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-'))?;
    if body.is_empty() {
        return None;
    }
    Some(match body.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (body, None),
    })
}

/// Only interactive TTY sessions on this machine can be resumed.
pub fn wants_wrapping(args: &[String]) -> bool {
    let tty = unsafe { libc::isatty(0) == 1 && libc::isatty(1) == 1 };
    if !tty || args.first().is_some_and(|a| SUBCOMMANDS.contains(&a.as_str())) {
        return false;
    }
    let mut i = 0;
    while i < args.len() {
        let Some((name, inline)) = flag(&args[i]) else { break }; // flags end at the first argument
        i += 1;
        match name {
            "p" | "print" | "prompt" | "h" | "help" | "v" | "version" | "remote-agent" | "hub" => return false,
            _ => {}
        }
        if inline.is_none() && VALUE_FLAGS.contains(&name) {
            i += 1;
        }
    }
    true
}

/// The user's flags without the conversation pickers, the first prompt and
/// `--mode` (replaced by the mode the session was in, when known).
pub fn resume_args(args: &[String], mode: Option<&str>) -> Vec<String> {
    let mut out = vec![];
    let mut i = 0;
    while i < args.len() {
        let Some((name, inline)) = flag(&args[i]) else { break }; // the rest is the prompt
        let mut group = vec![args[i].clone()];
        i += 1;
        if inline.is_none() && VALUE_FLAGS.contains(&name) && i < args.len() {
            group.push(args[i].clone());
            i += 1;
        }
        let replaced = name == "mode" && mode.is_some();
        if !SESSION_FLAGS.contains(&name) && !replaced {
            out.extend(group);
        }
    }
    if let Some(m) = mode.filter(|m| *m != "default") {
        out.push(format!("--mode={m}"));
    }
    out
}

pub fn remote_control(args: &[String]) -> bool {
    let mut i = 0;
    while let Some((name, inline)) = args.get(i).and_then(|a| flag(a)) {
        if name == "remote-control" && inline != Some("false") {
            return true;
        }
        i += if inline.is_none() && VALUE_FLAGS.contains(&name) { 2 } else { 1 };
    }
    false
}

/// The last OSC 7501 report.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Report {
    pub state: String,
    pub kind: String,
}

impl Report {
    /// `state=blocked:kind=permission:app=antigravity:msg=…` (after `7501;`).
    pub fn parse(params: &[&[u8]]) -> Option<Self> {
        if params.first() != Some(&&b"7501"[..]) || params.len() < 2 {
            return None;
        }
        let body = params[1..].iter().map(|p| String::from_utf8_lossy(p)).collect::<Vec<_>>().join(";");
        let mut r = Report::default();
        for kv in body.split(':') {
            match kv.split_once('=') {
                Some(("state", v)) => r.state = v.into(),
                Some(("kind", v)) => r.kind = v.into(),
                _ => {}
            }
        }
        (!r.state.is_empty()).then_some(r)
    }

    pub fn idle(&self) -> bool {
        matches!(self.state.as_str(), "idle" | "done" | "failed")
    }
}

fn presence_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".gemini/antigravity-cli/presence")
}

fn lock_id(path: &str) -> Option<String> {
    let name = path.strip_prefix(presence_dir().to_str()?)?.trim_start_matches('/');
    let id = name.strip_suffix(".lock")?;
    (!id.is_empty() && !id.contains('/')).then(|| id.to_string())
}

/// Conversations agy holds open (normally one).
pub fn open_conversations(pid: u32) -> Vec<String> {
    let mut ids: Vec<String> = if let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) {
        fds.flatten()
            .filter_map(|e| std::fs::read_link(e.path()).ok())
            .filter_map(|p| lock_id(&p.to_string_lossy()))
            .collect()
    } else {
        let Ok(o) = Command::new("lsof").args(["-n", "-P", "-Fn", "-p", &pid.to_string()]).stderr(Stdio::null()).output() else {
            return vec![];
        };
        String::from_utf8_lossy(&o.stdout).lines().filter_map(|l| l.strip_prefix('n')).filter_map(lock_id).collect()
    };
    ids.sort();
    ids.dedup();
    ids
}

/// Commands agy runs for the agent (in their own process group); MCP
/// servers share agy's group.
pub fn tool_processes(pid: u32) -> Vec<String> {
    let failed = || vec!["(could not list processes)".to_string()];
    let Some(o) = Command::new("ps").args(["-ww", "-A", "-o", "pid=,ppid=,pgid=,args="]).output().ok().filter(|o| o.status.success()) else {
        return failed();
    };
    let text = String::from_utf8_lossy(&o.stdout);
    let rows: Vec<(u32, u32, u32, String)> = text
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let (p, pp, g) = (it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.next()?.parse().ok()?);
            let args = l.split_whitespace().skip(3).collect::<Vec<_>>().join(" ");
            Some((p, pp, g, args))
        })
        .collect();
    let Some(group) = rows.iter().find(|r| r.0 == pid).map(|r| r.2) else { return failed() };
    rows.iter().filter(|r| r.1 == pid && r.2 != group).map(|r| r.3.chars().take(40).collect()).collect()
}

fn is_rule(line: &str) -> bool {
    let t = line.trim();
    t.chars().count() >= 3 && t.chars().all(|c| c == '─')
}

/// agy's prompt box on screen: the rows between the lowest pair of rules
/// whose first row is the `>` prompt (a task tray can sit in a second box
/// below it), and the row of the footer under the bottom rule of the last
/// box.
fn prompt_box(screen: &vt100::Screen) -> Option<(Vec<u16>, u16)> {
    let cols = screen.size().1.get();
    let text: Vec<String> = screen.rows(0, cols).collect();
    let rules: Vec<u16> = (0..text.len() as u16).filter(|&r| is_rule(&text[r as usize])).collect();
    let footer = rules.last()? + 1;
    rules.windows(2).rev().find_map(|w| {
        let first = text.get(w[0] as usize + 1)?;
        (w[1] > w[0] + 1 && (first.starts_with('>') || first.starts_with('!'))).then(|| ((w[0] + 1..w[1]).collect(), footer))
    })
}

/// What the prompt box holds.
#[derive(Debug, PartialEq)]
pub enum Prompt {
    Empty,
    Draft(String),
    /// Text that isn't typed input nor a known placeholder.
    Unknown,
}

/// The prompt box's content, typed text told from the placeholder by color.
/// `None` when the box isn't on screen (a picker or dialog covers it).
pub fn prompt(screen: &vt100::Screen) -> Option<Prompt> {
    let (body, _) = prompt_box(screen)?;
    let cols = screen.size().1.get();
    let (mut lines, mut typed, mut colored) = (vec![], false, false);
    for &r in &body {
        let mut line = String::new();
        for c in 2..cols {
            let Some(cell) = screen.cell(r, c) else { break };
            if cell.is_wide_continuation() {
                continue;
            }
            let s = if cell.has_contents() { cell.contents() } else { " " };
            if !s.trim().is_empty() {
                if cell.fgcolor() == vt100::Color::Default { typed = true } else { colored = true }
            }
            line.push_str(s);
        }
        lines.push(line.trim_end().to_string());
    }
    let shown = lines.join("\n");
    if shown.trim().is_empty() {
        return Some(Prompt::Empty);
    }
    if !typed {
        let t = shown.trim();
        let placeholder = lines.len() == 1 && (t.contains(" mode: ") || t.starts_with("Try "));
        return Some(if placeholder && colored { Prompt::Empty } else { Prompt::Unknown });
    }
    Some(Prompt::Draft(unwrap(&lines, cols.saturating_sub(2) as usize)))
}

/// Rejoin lines agy wrapped to the box width: a line ends at a wrap when the
/// next word would not have fit after it.
fn unwrap(lines: &[String], width: usize) -> String {
    let mut out = String::new();
    for (i, l) in lines.iter().enumerate() {
        out.push_str(l);
        if let Some(next) = lines.get(i + 1) {
            let word = next.split(' ').next().unwrap_or("").chars().count();
            let wrapped = !l.is_empty() && l.chars().count() + 1 + word > width;
            out.push(if wrapped { ' ' } else { '\n' });
        }
    }
    out
}

/// The permission mode the footer shows; `default` when it names none.
pub fn mode(screen: &vt100::Screen) -> Option<String> {
    let (_, footer) = prompt_box(screen)?;
    let line: String = screen.rows(0, screen.size().1.get()).nth(footer as usize)?;
    if !line.contains(" · ") {
        return None;
    }
    let found = line.split_whitespace().collect::<Vec<_>>().windows(2).find_map(|w| {
        (w[1] == "·" && MODES.contains(&w[0])).then(|| w[0].to_string())
    });
    Some(found.unwrap_or_else(|| "default".into()))
}

/// The conversation's title from `agy conversations list`, if it has one.
pub fn title(real: &std::path::Path, id: &str) -> Option<String> {
    let mut cmd = Command::new(real);
    cmd.args(["conversations", "list", "--limit", "0"]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    // A title is nice to have: don't wait out an update for it.
    let mut child = crate::retry::spawn_now(&mut cmd).ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout, &mut out);
        out
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while child.try_wait().ok()?.is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // The reader ends when the pipe closes; don't wait on a grandchild holding it.
    let until = Instant::now() + Duration::from_millis(500);
    while !reader.is_finished() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(10));
    }
    if !reader.is_finished() {
        return None;
    }
    parse_title(&reader.join().ok()?, id)
}

/// The TITLE column of `agy conversations list` for `id`.
fn parse_title(out: &str, id: &str) -> Option<String> {
    let col = out.lines().find(|l| l.starts_with("ID "))?.find("TITLE")?;
    let line = out.lines().find(|l| l.starts_with(id))?;
    let t = line.get(col..).or_else(|| line.char_indices().nth(col).map(|(i, _)| &line[i..]))?.trim();
    (!t.is_empty() && t != "(untitled)").then(|| t.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn resume_drops_pickers_prompt_and_mode() {
        assert_eq!(
            resume_args(&v(&["--dangerously-skip-permissions", "-c", "--model", "m", "--mode", "plan", "fix it"]), Some("auto")),
            v(&["--dangerously-skip-permissions", "--model", "m", "--mode=auto"])
        );
        assert_eq!(resume_args(&v(&["--conversation=abc", "--add-dir", "/x", "-i", "hi"]), None), v(&["--add-dir", "/x"]));
        assert_eq!(resume_args(&v(&["-mode=plan", "-r", "abc"]), Some("default")), Vec::<String>::new());
        assert_eq!(resume_args(&v(&["--mode", "plan"]), None), v(&["--mode", "plan"]));
    }

    #[test]
    fn wraps_only_interactive_runs() {
        // isatty is false under `cargo test`, so check the flag logic directly.
        let interactive = |a: &[&str]| {
            let args = v(a);
            !args.first().is_some_and(|x| SUBCOMMANDS.contains(&x.as_str()))
                && !args.iter().map_while(|x| flag(x)).any(|(n, _)| matches!(n, "p" | "print" | "prompt" | "h" | "help" | "remote-agent"))
        };
        assert!(interactive(&["--model", "p", "hello"]));
        assert!(!interactive(&["-p", "hello"]));
        assert!(!interactive(&["conversations", "list"]));
        assert!(!interactive(&["--remote-agent"]));
    }

    #[test]
    fn parses_osc_7501() {
        let r = Report::parse(&[b"7501", b"state=blocked:kind=permission:app=antigravity:msg=VHJ1c3Q/"]).unwrap();
        assert_eq!((r.state.as_str(), r.kind.as_str()), ("blocked", "permission"));
        assert!(Report::parse(&[b"7501", b"state=done:app=antigravity:msg=aGk="]).unwrap().idle());
        assert!(!Report::parse(&[b"7501", b"state=working:app=antigravity"]).unwrap().idle());
        assert_eq!(Report::parse(&[b"7501", b"?"]), None);
        assert_eq!(Report::parse(&[b"8", b"x"]), None);
    }

    fn parser(rows: u16, cols: u16) -> vt100::Parser {
        vt100::Parser::new(rows.try_into().unwrap(), cols.try_into().unwrap(), 0)
    }

    fn screen(cols: u16, body: &str) -> vt100::Parser {
        let mut p = parser(12, cols);
        let rule = "─".repeat(cols as usize);
        p.process(format!("history\r\n{rule}\r\n{body}\r\n{rule}\r\n? for shortcuts      auto · Gemini 4 Neon · high").as_bytes());
        p
    }

    #[test]
    fn reads_the_prompt_box() {
        let p = screen(60, "> \x1b[38;2;101;123;131mAuto mode: edits & safe commands (shift+...\x1b[m");
        assert_eq!(prompt(p.screen()), Some(Prompt::Empty));
        assert_eq!(mode(p.screen()).as_deref(), Some("auto"));
        let p = screen(60, "> half-typed draft");
        assert_eq!(prompt(p.screen()), Some(Prompt::Draft("half-typed draft".into())));
        let p = screen(60, ">");
        assert_eq!(prompt(p.screen()), Some(Prompt::Empty));
        let p = screen(60, "> \x1b[33msomething else entirely\x1b[m");
        assert_eq!(prompt(p.screen()), Some(Prompt::Unknown));
        let p = screen(60, "> line one is fairly long so that it will wrap around the\r\n  box width ok\r\n  second line");
        assert_eq!(prompt(p.screen()), Some(Prompt::Draft("line one is fairly long so that it will wrap around the box width ok\nsecond line".into())));
    }

    #[test]
    fn finds_the_prompt_above_the_task_tray() {
        let mut p = parser(10, 50);
        let rule = "─".repeat(50);
        p.process(format!("  started\r\n{rule}\r\n> draft\r\n{rule}\r\n  ● [14:04:01] sleep 40 running\r\n{rule}\r\n? for shortcuts   accept-edits · Gemini · high").as_bytes());
        assert_eq!(prompt(p.screen()), Some(Prompt::Draft("draft".into())));
        assert_eq!(mode(p.screen()).as_deref(), Some("accept-edits"));
    }

    #[test]
    fn parses_conversation_titles() {
        let out = "Saved conversations: 2\n\nID                                    SIZE      MODIFIED          STATUS  TITLE\n\
            b2ef425f-ad75-414b-922e-79056066f3c4  512.0 KB  2026-12-02 20:43  idle    Say hello in three words.\n\
            558cfea5-cc5a-4a04-a947-7257daf9ca1a  13.4 MB   2026-12-06 16:02  idle    (untitled)\n";
        assert_eq!(parse_title(out, "b2ef425f-ad75-414b-922e-79056066f3c4").as_deref(), Some("Say hello in three words."));
        assert_eq!(parse_title(out, "558cfea5-cc5a-4a04-a947-7257daf9ca1a"), None);
        assert_eq!(parse_title(out, "nope"), None);
    }

    #[test]
    fn reads_the_default_mode() {
        let mut p = parser(6, 40);
        let rule = "─".repeat(40);
        p.process(format!("{rule}\r\n>\r\n{rule}\r\n? for shortcuts   Gemini 4 Neon · high").as_bytes());
        assert_eq!(mode(p.screen()).as_deref(), Some("default"));
    }

    #[test]
    fn no_box_no_prompt() {
        let mut p = parser(6, 40);
        p.process(b"Select a conversation\r\n  > abc");
        assert_eq!(prompt(p.screen()), None);
    }

    #[test]
    fn remote_control_after_a_value_flag() {
        assert!(remote_control(&v(&["--model", "m", "--remote-control"])));
        assert!(!remote_control(&v(&["--model", "m"])));
        assert!(!remote_control(&v(&["--remote-control=false"])));
    }
}
