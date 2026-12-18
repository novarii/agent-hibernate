//! Config file, per-session state files, and the hook-owned timer state.
//!
//! Each running wrapper owns two files in the runtime dir:
//!   <pid>.json        written by the wrapper: what `status` shows
//!   <pid>.hooks.json  written by `agent-hibernate hook`: session id and
//!                     pending /loop and cron timers

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

/// The name before the rename to agent-hibernate. Sessions started by the old
/// binary keep running under it, and its config, shims and env vars carry over.
pub const LEGACY_NAME: &str = "claude-hibernate";

/// A program file name that is this program, under either name.
pub fn our_name(n: impl AsRef<std::ffi::OsStr>) -> bool {
    let n = n.as_ref();
    n == "agent-hibernate" || n == LEGACY_NAME
}

/// A command line that runs this program, under either name.
pub fn mentions_us(s: &str) -> bool {
    s.contains("agent-hibernate") || s.contains(LEGACY_NAME)
}

/// `AGENT_HIBERNATE_<suffix>`, falling back to the pre-rename `CLAUDE_HIBERNATE_<suffix>`.
pub fn env(suffix: &str) -> Option<String> {
    std::env::var(format!("AGENT_HIBERNATE_{suffix}"))
        .or_else(|_| std::env::var(format!("CLAUDE_HIBERNATE_{suffix}")))
        .ok()
}

fn runtime_dir_named(name: &str) -> PathBuf {
    let uid = unsafe { libc::getuid() };
    match std::env::var_os("XDG_RUNTIME_DIR").filter(|b| Path::new(b).is_absolute()) {
        Some(base) => PathBuf::from(base).join(name),
        None => std::env::temp_dir().join(format!("{name}-{uid}")),
    }
}

/// A directory only this user can use: ours, not a symlink, mode 0700.
/// Anything else (say, one another user planted in a shared /tmp) is refused.
fn private_dir(dir: &Path) -> bool {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    let _ = fs::DirBuilder::new().recursive(true).mode(0o700).create(dir);
    let Ok(m) = fs::symlink_metadata(dir) else { return false };
    if !m.is_dir() || m.uid() != unsafe { libc::getuid() } {
        return false;
    }
    if m.mode() & 0o077 != 0 {
        if fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).is_err() {
            return false;
        }
        // It was open to others: drop anything in it that isn't ours or is a link.
        if let Ok(entries) = fs::read_dir(dir) {
            for e in entries.flatten() {
                let bad = fs::symlink_metadata(e.path())
                    .is_ok_and(|m| m.file_type().is_symlink() || m.uid() != unsafe { libc::getuid() });
                if bad {
                    let _ = fs::remove_file(e.path()).or_else(|_| fs::remove_dir_all(e.path()));
                }
            }
        }
    }
    true
}

/// Whether a private runtime directory could be had; checked before a
/// session or `status --watch` touches the terminal.
pub fn runtime_ok() -> bool {
    !runtime_dir().as_os_str().is_empty()
}

pub fn runtime_dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = runtime_dir_named("agent-hibernate");
        if private_dir(&dir) {
            return dir;
        }
        // Someone else holds the usual name: the same private fallback for
        // every process of this user, so `status` still finds the sessions.
        let home_dir = home().join(".local/state/agent-hibernate/run");
        if private_dir(&home_dir) {
            return home_dir;
        }
        // Nothing private to be had: refuse to run (callers check this
        // before touching the terminal), rather than share state.
        PathBuf::new()
    })
    .clone()
}

fn config_dir(name: &str) -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home().join(".config"))
        .join(name)
}

pub fn config_path() -> PathBuf {
    config_dir("agent-hibernate").join("config.toml")
}

pub fn shim_dir() -> PathBuf {
    home().join(".local/share/agent-hibernate/bin")
}

/// Where the pre-rename `install` put its shims (and the PATH line points).
pub fn legacy_shim_dir() -> PathBuf {
    home().join(format!(".local/share/{LEGACY_NAME}/bin"))
}

/// Carry the pre-rename config over once. Copied, not moved: sessions the old
/// binary started keep reading it from the old path.
pub fn migrate_legacy_config() {
    let new = config_path();
    let old = config_dir(LEGACY_NAME).join("config.toml");
    if new.symlink_metadata().is_err()
        && let Ok(text) = fs::read(&old)
    {
        let _ = fs::create_dir_all(new.parent().unwrap_or(Path::new("/")));
        write_atomic(&new, &text);
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// Hibernate after this many minutes without screen or keyboard activity.
    pub idle_minutes: f64,
    /// Set to false to keep wrapping sessions but never hibernate them.
    pub enabled: bool,
    /// Sessions whose working directory starts with one of these never sleep.
    pub exclude_dirs: Vec<String>,
    /// The real claude binary; found on PATH when unset.
    pub real_claude: Option<String>,
    /// The real pi binary; found on PATH when unset.
    pub real_pi: Option<String>,
    /// The real agy binary; found on PATH when unset.
    pub real_agy: Option<String>,
    /// Compact a big sleeping conversation before its prompt cache expires,
    /// as Claude does to an idle one it still has open.
    pub compact_while_asleep: bool,
    /// Sleep with unsent text in the prompt, show it on the sleep screen and
    /// put it back on wake; false keeps such a session awake.
    pub sleep_with_draft: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            idle_minutes: 30.0,
            enabled: true,
            exclude_dirs: vec![],
            real_claude: None,
            real_pi: None,
            real_agy: None,
            compact_while_asleep: true,
            sleep_with_draft: true,
        }
    }
}

impl Config {
    /// Read on every check so edits apply to running sessions.
    pub fn load() -> Self {
        let mut cfg = match Self::load_file() {
            Ok(c) => c,
            // A typo must not quietly drop exclusions or a disable: keep
            // sessions awake until the file reads again.
            Err(_) => Config { enabled: false, ..Default::default() },
        };
        if let Some(secs) = env("IDLE_SECS").and_then(|v| v.parse::<f64>().ok()) {
            cfg.idle_minutes = secs / 60.0;
        }
        if env("DISABLE").as_deref() == Some("1") {
            cfg.enabled = false;
        }
        cfg
    }

    /// The config file as written; defaults when there is none.
    pub fn load_file() -> Result<Self, String> {
        match fs::read_to_string(config_path()) {
            Ok(s) => toml::from_str(&s).map_err(|e| format!("{}: {e}", config_path().display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("{}: {e}", config_path().display())),
        }
    }

    pub fn excludes(&self, cwd: &Path) -> bool {
        self.exclude_dirs.iter().any(|d| {
            let d = d.strip_prefix("~/").map(|rest| home().join(rest)).unwrap_or_else(|| d.into());
            cwd.starts_with(d)
        })
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct HookState {
    pub session_id: Option<String>,
    /// Bumped on every SessionStart, so a resume can tell when claude is up.
    pub session_starts: u64,
    /// When the last prompt was submitted.
    pub last_submit: f64,
    /// A /loop wake-up is due before this time.
    pub wake_until: f64,
    /// Cron job id -> time after which it can no longer fire.
    pub crons: BTreeMap<String, f64>,
    /// Claude's last conversation compaction (PreCompact, PostCompact).
    pub compact_started: f64,
    pub compact_ended: f64,
    /// Directories added with /add-dir, which a resume doesn't restore.
    pub added_dirs: Vec<String>,
}

impl HookState {
    pub fn path(pid: u32) -> PathBuf {
        runtime_dir().join(format!("{pid}.hooks.json"))
    }

    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
    }

    /// Claude is compacting the conversation, or just finished and is
    /// redrawing it. Seconds after PostCompact that still count.
    pub fn compacting(&self, now: f64) -> bool {
        const SETTLE_SECS: f64 = 10.0;
        self.compact_started > 0.0
            && (self.compact_ended < self.compact_started || now - self.compact_ended < SETTLE_SECS)
    }

    pub fn pending_timers(&self) -> Vec<String> {
        let now = now();
        let mut out = vec![];
        if self.wake_until > now {
            out.push("/loop wake-up".to_string());
        }
        for (id, until) in &self.crons {
            if *until > now {
                out.push(format!("cron {id}"));
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Status {
    pub pid: u32,
    /// "claude", "pi" or "agy"; empty in files written before pi support (claude).
    pub agent: String,
    pub cwd: String,
    pub session_id: Option<String>,
    pub title: String,
    pub asleep: bool,
    /// When the session last went idle (awake) or went to sleep (asleep).
    pub since: f64,
    /// Why it is being kept awake, if it is idle but not eligible.
    pub held_by: Option<String>,
    /// The last `agent-hibernate sleep` request that was refused: (when, why).
    pub refused: Option<(f64, String)>,
    pub child_pid: Option<u32>,
    /// The agent's RSS just before it was stopped, for `status` savings.
    pub freed_kb: u64,
    pub herdr_pane: Option<String>,
    /// Going to sleep: the agent was asked to exit. `wake` still applies.
    pub stopping: bool,
    /// When the wrapper process started (epoch seconds): with the PID, which
    /// process this record is, so a reused PID isn't mistaken for it.
    pub started: f64,
}

impl Status {
    pub fn path(pid: u32) -> PathBuf {
        runtime_dir().join(format!("{pid}.json"))
    }

    pub fn save(&self) {
        write_atomic(&Self::path(self.pid), &serde_json::to_vec_pretty(self).unwrap_or_default());
    }

    pub fn load_all() -> Vec<Status> {
        // Sessions the pre-rename binary started still write to its runtime dir.
        let legacy = runtime_dir_named(LEGACY_NAME);
        // Ours, and nobody else can write to it or to the folder it is in
        // (the old binary made it 0775, inside a private XDG_RUNTIME_DIR).
        let private = |d: &Path, mask: u32| {
            use std::os::unix::fs::MetadataExt;
            fs::symlink_metadata(d)
                .is_ok_and(|m| m.is_dir() && m.uid() == unsafe { libc::getuid() } && m.mode() & mask == 0)
        };
        let legacy_ok =
            private(&legacy, 0o002) && (private(&legacy, 0o022) || legacy.parent().is_some_and(|p| private(p, 0o077)));
        let dirs: Vec<PathBuf> = std::iter::once(runtime_dir()).chain(legacy_ok.then_some(legacy)).collect();
        let mut out: Vec<Status> = dirs
            .iter()
            .filter_map(|d| fs::read_dir(d).ok())
            .flat_map(|entries| entries.flatten())
            .filter_map(|e| {
                use std::os::unix::fs::MetadataExt;
                let m = fs::symlink_metadata(e.path()).ok()?;
                if !m.is_file() || m.uid() != unsafe { libc::getuid() } {
                    return None;
                }
                let name = e.file_name();
                let pid: u32 = name.to_str()?.strip_suffix(".json")?.parse().ok()?;
                let s = serde_json::from_str::<Status>(&fs::read_to_string(e.path()).ok()?).ok()?;
                (s.pid == pid && pid > 1 && pid <= i32::MAX as u32).then_some(s)
            })
            .filter(|s| {
                if s.started > 0.0 {
                    // Within a few seconds of when that process started.
                    process_started(s.pid).is_some_and(|t| (t - s.started).abs() < 5.0)
                } else {
                    is_wrapper_pid(s.pid) // a record from the pre-rename binary
                }
            })
            .collect();
        out.sort_by_key(|s| s.pid);
        out.dedup_by_key(|s| s.pid);
        out
    }
}

/// A process's resident memory, in KB; 0 when it can't be read.
pub fn rss_kb(pid: u32) -> u64 {
    std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(0)
}

/// When a process started, from `ps -o etime=` (`[[dd-]hh:]mm:ss`).
pub fn process_started(pid: u32) -> Option<f64> {
    let o = std::process::Command::new("ps").args(["-o", "etime=", "-p", &pid.to_string()]).output().ok()?;
    let t = String::from_utf8_lossy(&o.stdout).trim().to_string();
    let (days, rest) = match t.split_once('-') {
        Some((d, r)) => (d.parse::<f64>().ok()?, r.to_string()),
        None => (0.0, t),
    };
    let parts: Vec<f64> = rest.split(':').map(|p| p.parse::<f64>().ok()).collect::<Option<_>>()?;
    let secs = match parts.as_slice() {
        [m, s] => m * 60.0 + s,
        [h, m, s] => h * 3600.0 + m * 60.0 + s,
        _ => return None,
    };
    Some(now() - days * 86400.0 - secs)
}

/// A live process running this program (either name): not a stale status
/// file whose PID now belongs to something else.
fn is_wrapper_pid(pid: u32) -> bool {
    if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_err() {
        return false;
    }
    let Ok(o) = std::process::Command::new("ps").args(["-o", "comm=", "-p", &pid.to_string()]).output() else {
        return false;
    };
    let comm = String::from_utf8_lossy(&o.stdout);
    let base = comm.trim().rsplit('/').next().unwrap_or("");
    if std::path::Path::new(&format!("/proc/{pid}/exe")).exists() {
        return exe_is_ours(pid.into()); // Linux: the binary itself decides
    }
    // macOS: started through a shim, the wrapper is named after the agent,
    // like the real agent is. A wrapper has a `__pty-leader` child (awake),
    // or no agent child at all (asleep); a real agent has neither marker.
    match base {
        "claude" | "pi" | "agy" => wrapper_by_children(pid),
        _ => our_name(base),
    }
}

fn wrapper_by_children(pid: u32) -> bool {
    let Ok(o) = std::process::Command::new("ps").args(["-ww", "-A", "-o", "ppid=,args="]).output() else {
        return false;
    };
    let text = String::from_utf8_lossy(&o.stdout);
    let kids: Vec<&str> = text
        .lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let (pp, args) = l.split_once(char::is_whitespace)?;
            (pp == pid.to_string()).then_some(args.trim_start())
        })
        .collect();
    // Awake: its PTY leader. Asleep: no children, or only a compactor (`claude -p`).
    kids.iter().any(|a| a.contains("__pty-leader")) || kids.iter().all(|a| a.contains(" -p ") && a.contains("/compact"))
}

/// Linux: the process runs this program, under either name. After an
/// upgrade the old binary shows as "agent-hibernate (deleted)".
pub fn exe_is_ours(pid: u64) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|e| e.file_name().map(|n| our_name(n.to_string_lossy().trim_end_matches(" (deleted)"))))
        .unwrap_or(false)
}

/// Where Claude Code keeps a session's conversation, if it has saved one.
pub fn transcript_path(session_id: &str) -> Option<PathBuf> {
    fs::read_dir(claude_dir().join("projects"))
        .ok()?
        .flatten()
        .map(|d| d.path().join(format!("{session_id}.jsonl")))
        .find(|p| p.exists())
}

/// Claude Code's config directory.
pub fn claude_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".claude"))
}

/// The permission mode a session was last in. Claude records every change
/// (shift+tab included) but a resume starts in the mode its flags or
/// settings give, so the wrapper carries it over itself.
pub fn last_permission_mode(transcript: &Path, session_id: &str) -> Option<String> {
    use std::io::BufRead;
    const NEEDLE: &[u8] = b"\"type\":\"permission-mode\"";
    let mut mode = None;
    let mut line = vec![];
    let mut r = std::io::BufReader::new(File::open(transcript).ok()?);
    while r.read_until(b'\n', &mut line).ok()? > 0 {
        if line.windows(NEEDLE.len()).any(|w| w == NEEDLE)
            && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line)
            && v["sessionId"] == session_id
            && let Some(m) = v["permissionMode"].as_str()
        {
            mode = Some(m.to_string());
        }
        line.clear();
    }
    mode
}

/// What a running claude process reports about itself in Claude's session
/// registry (`<claude dir>/sessions/<pid>.json`).
pub fn claude_registry(pid: u32) -> Option<serde_json::Value> {
    let s = fs::read_to_string(claude_dir().join(format!("sessions/{pid}.json"))).ok()?;
    serde_json::from_str(&s).ok()
}

/// A live claude process other than `except` has this session open.
pub fn session_open_elsewhere(session_id: &str, except: Option<u32>) -> bool {
    let Ok(entries) = fs::read_dir(claude_dir().join("sessions")) else { return false };
    entries
        .flatten()
        .filter_map(|e| fs::read_to_string(e.path()).ok())
        .filter_map(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .any(|v| {
            let pid = v["pid"].as_u64().unwrap_or(0) as u32;
            v["sessionId"] == session_id
                && pid > 0
                && Some(pid) != except
                && nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
        })
}

pub fn write_atomic(path: &Path, data: &[u8]) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    let tmp = path.with_extension(format!("tmp{}-{nanos}", std::process::id()));
    let ok = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| f.write_all(data))
        .and_then(|_| fs::rename(&tmp, path))
        .is_ok();
    if !ok {
        let _ = fs::remove_file(&tmp);
    }
    ok
}

pub fn cleanup(pid: u32) {
    let _ = fs::remove_file(Status::path(pid));
    let _ = fs::remove_file(HookState::path(pid));
    let _ = fs::remove_file(HookState::path(pid).with_extension("lock"));
    let _ = fs::remove_file(crate::pi::PiState::path(pid));
    let _ = fs::remove_file(crate::draft::out_path(pid));
    let _ = fs::remove_file(crate::draft::in_path(pid));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn start_time_of_this_process() {
        let t = process_started(std::process::id()).unwrap();
        assert!((now() - t).abs() < 120.0);
    }
}
