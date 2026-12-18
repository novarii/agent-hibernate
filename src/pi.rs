//! pi (https://pi.dev) support: the same wrapper, with pi's own extension
//! API in place of Claude's hooks and screen rules.
//!
//! The wrapper loads `pi/agent-hibernate.ts` into pi with `-e`. The extension
//! writes the session file, busy/idle (agent_start..agent_settled), queued
//! messages, open dialogs, compaction and unsent editor text to a state file;
//! the wrapper reads it to decide when pi may sleep and resumes it with
//! `pi --session <file>`, which restores the conversation, model and thinking
//! level from the session.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::state::{runtime_dir, write_atomic};

pub const EXTENSION: &str = include_str!("../pi/agent-hibernate.ts");
pub const STATE_ENV: &str = "AGENT_HIBERNATE_PI_STATE";
/// The session id a resume expects; the draft goes back only into it.
pub const EXPECT_ENV: &str = "AGENT_HIBERNATE_PI_SESSION";

/// `pi <command>` subcommands, which never start a session.
const SUBCOMMANDS: &[&str] = &["install", "remove", "uninstall", "update", "list", "config", "auth", "mcp"];
/// Options that always take the next argument (`i + 1 < args.length` in pi's parser).
const VALUE_FLAGS: &[&str] = &[
    "--provider", "--model", "--api-key", "--system-prompt", "--append-system-prompt", "--name", "-n", "--session",
    "--session-id", "--fork", "--session-dir", "--models", "--tools", "-t", "--exclude-tools", "-xt", "--thinking",
    "--export", "--extension", "-e", "--skill", "--prompt-template", "--theme", "--agent-dir",
];
/// Options that take the next argument unless it looks like an option.
const OPTIONAL_VALUE_FLAGS: &[&str] = &["--mode", "--use-theme", "--tui-mode", "--list-models", "--print", "-p"];
/// pi's own options that take no value. Any other `--x` is an extension
/// flag, which pi gives the next argument as a value.
const BOOL_FLAGS: &[&str] = &[
    "--no-session", "--no-tools", "-nt", "--no-builtin-tools", "-nbt", "--no-extensions", "-ne", "--no-mcp",
    "--no-skills", "-ns", "--no-prompt-templates", "-np", "--no-themes", "--no-context-files", "-nc", "--verbose",
    "--approve", "-a", "--no-approve", "-na", "--offline", "--help", "-h", "--version", "-v", "--continue", "-c",
    "--resume", "-r",
];
/// Options that pick or create the session; waking passes `--session <file>`.
const SESSION_FLAGS: &[&str] =
    &["-c", "--continue", "-r", "--resume", "--session", "--session-id", "--fork", "--name", "-n"];
/// Restored from the session on resume; passing them again would override a
/// model or thinking level switched in the session (Ctrl+P, /model).
const SESSION_RESTORED: &[&str] = &["--model", "--provider", "--thinking"];

/// Only interactive TTY sessions that are saved can be resumed.
pub fn wants_wrapping(args: &[String]) -> bool {
    if !crate::args::tty() || args.first().is_some_and(|a| SUBCOMMANDS.contains(&a.as_str())) {
        return false;
    }
    let mut it = args.iter().peekable();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--" => break,
            "-p" | "--print" | "-h" | "--help" | "-v" | "--version" | "--export" | "--list-models" | "--no-session" => {
                return false;
            }
            "--mode" if it.peek().is_some_and(|m| *m == "json" || *m == "rpc") => return false,
            "--mode=json" | "--mode=rpc" => return false,
            _ => {}
        }
    }
    true
}

/// The user's flags without the session pickers, the initial prompt and
/// `@file` arguments (which the first run already sent), and without the
/// model and thinking level the session restores itself. Mirrors the value
/// rules of pi's argument parser, including extension flags (`--x value`).
pub fn resume_args(args: &[String]) -> Vec<String> {
    let has_api_key = groups(args).iter().any(|(n, _)| *n == "--api-key");
    groups(args)
        .into_iter()
        .filter(|(n, _)| n.starts_with('-'))
        .filter(|(n, _)| !SESSION_FLAGS.contains(n) && (!SESSION_RESTORED.contains(n) || has_api_key)) // --api-key needs --model
        .flat_map(|(_, g)| g)
        .collect()
}

/// A command line as pi reads it: each option with its value (`--x v`, or
/// `--x=v` as one), prompts and `@file`s on their own, nothing after `--`.
/// The name of a prompt group is the prompt itself (no leading `-`).
fn groups(args: &[String]) -> Vec<(&str, Vec<String>)> {
    let mut out = vec![];
    let mut i = 0;
    while i < args.len() {
        let whole = args[i].as_str();
        i += 1;
        if whole == "--" {
            break; // everything after is the prompt and files
        }
        // `--flag=value`: the flag's name decides, and it takes nothing more.
        let (a, inline) = match whole.split_once('=') {
            Some((n, _)) if n.starts_with("--") => (n, true),
            _ => (whole, false),
        };
        if !a.starts_with('-') || a.starts_with('@') {
            out.push((whole, vec![])); // a prompt or @file: not passed on
            continue;
        }
        let mut group = vec![whole.to_string()];
        let next = args.get(i);
        let takes = if inline {
            false
        } else if VALUE_FLAGS.contains(&a) {
            next.is_some()
        } else if OPTIONAL_VALUE_FLAGS.contains(&a) {
            next.is_some_and(|v| !v.starts_with('-') && !v.starts_with('@'))
        } else if BOOL_FLAGS.contains(&a) {
            false
        } else if a.starts_with("--") {
            // An extension flag: pi gives it the next argument as a value.
            next.is_some_and(|v| !v.starts_with('-') && !v.starts_with('@'))
        } else {
            false
        };
        if takes {
            group.push(next.cloned().unwrap_or_default());
            i += 1;
        }
        out.push((a, group));
    }
    out
}

/// From the resume command pi reported (OSC 7577: `pi [--agent-dir d]
/// [--session-dir d] --session <id|file> [its restriction flags]`), what picks
/// the session: `--session` with its value, and the directories it is found
/// by unless `have` (the user's flags) names them already.
pub fn session_args(reported: &[String], have: &[String]) -> Option<Vec<String>> {
    let value = |flag: &str| reported_value(reported, flag);
    let mut out = vec![];
    for flag in ["--agent-dir", "--session-dir"] {
        if let Some(v) = value(flag) {
            // The reported one wins over the user's, which may name another.
            if reported_value(have, flag).as_deref() != Some(v.as_str()) {
                out.extend([flag.to_string(), v]);
            }
        }
    }
    out.extend(["--session".to_string(), value("--session")?]);
    Some(out)
}

/// The value of `flag` in a command, read the way pi's parser reads it: a
/// flag's value (`--system-prompt "--session=x"`) is never a flag itself.
fn reported_value(argv: &[String], flag: &str) -> Option<String> {
    // pi's own report starts with the program name.
    let args = if argv.first().is_some_and(|a| !a.starts_with('-')) { &argv[1..] } else { argv };
    groups(args).into_iter().rfind(|(n, _)| *n == flag).and_then(|(_, g)| match g.as_slice() {
        [whole] => whole.split_once('=').map(|(_, v)| v.to_string()),
        [_, v] => Some(v.clone()),
        _ => None,
    })
}

/// The user's flags without the session and agent directories that pi's own
/// report names: its say where the session is. Others stay.
pub fn without_dirs(args: &[String], reported: &[String]) -> Vec<String> {
    let names = ["--session-dir", "--agent-dir"];
    let replaced: Vec<&str> = names.into_iter().filter(|f| reported_value(reported, f).is_some()).collect();
    groups(args).into_iter().filter(|(n, _)| n.starts_with('-') && !replaced.contains(n)).flat_map(|(_, g)| g).collect()
}

/// Whether pi's reported command opens the session its extension shows:
/// `--session` names the id or the file.
pub fn same_session(reported: &[String], id: Option<&str>, file: Option<&str>) -> bool {
    match reported_value(reported, "--session") {
        Some(s) => Some(s.as_str()) == id || Some(s.as_str()) == file,
        None => false,
    }
}

/// What the extension reports; see pi/agent-hibernate.ts.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct PiState {
    pub pid: u32,
    pub starts: u64,
    pub session_id: Option<String>,
    pub session_file: Option<String>,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub busy: bool,
    pub pending: bool,
    pub dialogs: u32,
    pub draft: bool,
    pub draft_text: String,
    pub polled_at: f64,
    pub draft_restored: f64,
    pub compacting: bool,
    pub last_submit: f64,
    pub last_event: f64,
    /// Work pi started that is still running (tool calls, `!` commands,
    /// bash-background jobs), as the extension describes it.
    pub work: Vec<String>,
}

impl PiState {
    /// Not `.json`: `status` (in any version) reads every `<pid>.json` there.
    pub fn path(wrapper_pid: u32) -> PathBuf {
        runtime_dir().join(format!("{wrapper_pid}.pi-state"))
    }

    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    /// Why pi must stay awake, judged from its own report. A draft holds it
    /// unless `draft_ok` (it sleeps and comes back with the draft).
    pub fn held_by(&self, draft_ok: bool) -> Option<String> {
        if self.starts == 0 {
            return Some("pi has not started its session yet".into());
        }
        let Some(file) = self.session_file.as_deref() else {
            return Some("session is not saved (--no-session)".into());
        };
        if !Path::new(file).exists() {
            return Some("no saved conversation for this session".into());
        }
        if self.busy {
            return Some("pi working".into());
        }
        if self.compacting {
            return Some("pi compacting".into());
        }
        if self.pending {
            return Some("queued messages".into());
        }
        if self.dialogs > 0 {
            return Some("dialog open".into());
        }
        if let Some(w) = self.work.first() {
            return Some(match self.work.len() {
                1 => format!("running {w}"),
                n => format!("running {w} (+{})", n - 1),
            });
        }
        if self.draft && !draft_ok {
            return Some("unsent text in the prompt".into());
        }
        None
    }
}

/// Write the extension where pi can load it; returns its path.
pub fn extension_path() -> PathBuf {
    let path = runtime_dir().join(format!("pi-extension-{}.ts", env!("CARGO_PKG_VERSION")));
    if fs::read_to_string(&path).ok().as_deref() != Some(EXTENSION) {
        write_atomic(&path, EXTENSION.as_bytes());
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn resume_drops_pickers_prompt_and_restored_model() {
        assert_eq!(
            resume_args(&v(&[
                "--model", "sonnet", "--thinking", "high", "-c", "--session-dir", "/s", "fix it", "@a.md"
            ])),
            v(&["--session-dir", "/s"])
        );
        assert_eq!(
            resume_args(&v(&["--session", "abc", "-e", "./x.ts", "--tools", "read,bash", "-n", "My work"])),
            v(&["-e", "./x.ts", "--tools", "read,bash"])
        );
        assert_eq!(resume_args(&v(&["--verbose", "--", "-starts with dash"])), v(&["--verbose"]));
    }

    #[test]
    fn resume_keeps_model_needed_by_api_key() {
        assert_eq!(
            resume_args(&v(&["--api-key", "k", "--model", "openai/gpt-4o", "hi"])),
            v(&["--api-key", "k", "--model", "openai/gpt-4o"])
        );
    }

    #[test]
    fn resume_keeps_extension_flags_with_values() {
        // pi gives an unknown --flag the next argument unless it is an option or @file.
        assert_eq!(
            resume_args(&v(&["--plan", "--mode", "text", "--color", "red", "go"])),
            v(&["--plan", "--mode", "text", "--color", "red"])
        );
        assert_eq!(resume_args(&v(&["--plan", "@f.md"])), v(&["--plan"]));
        assert_eq!(resume_args(&v(&["--x=1", "prompt"])), v(&["--x=1"]));
    }

    #[test]
    fn holds_while_pi_has_anything_to_lose() {
        let dir = std::env::temp_dir().join(format!("ch-pi-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("s.jsonl");
        fs::write(&file, "{}\n").unwrap();
        let idle = PiState { starts: 1, session_file: Some(file.to_string_lossy().into()), ..Default::default() };
        assert_eq!(idle.held_by(false), None);
        assert!(PiState { busy: true, ..idle.clone() }.held_by(false).is_some());
        assert!(PiState { draft: true, ..idle.clone() }.held_by(false).is_some());
        assert_eq!(PiState { draft: true, ..idle.clone() }.held_by(true), None); // sleeps with it
        assert!(PiState { pending: true, ..idle.clone() }.held_by(false).is_some());
        assert!(PiState { dialogs: 1, ..idle.clone() }.held_by(false).is_some());
        // Only work pi started holds it; other children (MCP servers) never reach `work`.
        let job = PiState { work: vec!["background job sleep 300".into()], ..idle.clone() };
        assert_eq!(job.held_by(true).as_deref(), Some("running background job sleep 300"));
        let two = PiState { work: vec!["tool bash".into(), "! make".into()], ..idle.clone() };
        assert_eq!(two.held_by(true).as_deref(), Some("running tool bash (+1)"));
        assert!(PiState { session_file: None, ..idle.clone() }.held_by(false).is_some());
        assert!(
            PiState { session_file: Some(dir.join("missing").to_string_lossy().into()), ..idle }
                .held_by(false)
                .is_some()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn session_from_the_reported_command() {
        let rep = v(&["pi", "--session-dir", "/s", "--session", "abc", "-e", "/x.ts"]);
        assert_eq!(session_args(&rep, &[]), Some(v(&["--session-dir", "/s", "--session", "abc"])));
        assert_eq!(session_args(&rep, &v(&["--session-dir", "/s"])), Some(v(&["--session", "abc"])));
        // The reported directory wins over another the user gave.
        assert_eq!(
            session_args(&rep, &v(&["--session-dir", "/old"])),
            Some(v(&["--session-dir", "/s", "--session", "abc"]))
        );
        assert_eq!(
            without_dirs(&v(&["--session-dir", "/old", "-e", "x", "--agent-dir=/a"]), &rep),
            v(&["-e", "x", "--agent-dir=/a"])
        );
        // A value that looks like a directory flag is a value: the flag after it stays.
        let tricky_args = v(&["--system-prompt", "--session-dir=example", "--no-tools"]);
        assert_eq!(without_dirs(&tricky_args, &rep), tricky_args);
        assert_eq!(resume_args(&tricky_args), tricky_args);
        // A flag's value is not a flag.
        let tricky = v(&["pi", "--session", "abc", "--system-prompt", "--session=other"]);
        assert!(same_session(&tricky, Some("abc"), None));
        assert!(same_session(&rep, Some("abc"), None) && !same_session(&rep, Some("xyz"), Some("/f")));
        assert_eq!(resume_args(&v(&["--session=old", "--model=x", "--tools=a,b", "fix"])), v(&["--tools=a,b"]));
        assert_eq!(resume_args(&v(&["--api-key=k", "--model", "m"])), v(&["--api-key=k", "--model", "m"]));
        assert_eq!(session_args(&v(&["pi"]), &[]), None);
    }

    #[test]
    fn boolean_flags_do_not_take_the_prompt() {
        assert_eq!(resume_args(&v(&["--no-tools", "do something"])), v(&["--no-tools"]));
        assert_eq!(resume_args(&v(&["--verbose", "fix X"])), v(&["--verbose"]));
        assert_eq!(resume_args(&v(&["--my-ext", "val", "fix X"])), v(&["--my-ext", "val"]));
    }
}
