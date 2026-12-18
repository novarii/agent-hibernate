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
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| "/".into())
}

/// The name before the rename to agent-hibernate. Sessions started by the old
/// binary keep running under it, and its config, shims and env vars carry over.
pub const LEGACY_NAME: &str = "claude-hibernate";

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
        return fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).is_ok();
    }
    true
}

pub fn runtime_dir() -> PathBuf {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(|| {
        let dir = runtime_dir_named("agent-hibernate");
        if private_dir(&dir) {
            return dir;
        }
        // Someone else holds the usual name: use a fresh private one.
        let alt = std::env::temp_dir().join(format!("agent-hibernate-{}-{}", unsafe { libc::getuid() }, std::process::id()));
        if !private_dir(&alt) {
            eprintln!("agent-hibernate: no private runtime directory ({} is not ours)", dir.display());
            std::process::exit(1);
        }
        alt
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
    if !new.exists()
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
        Self { idle_minutes: 30.0, enabled: true, exclude_dirs: vec![], real_claude: None, real_pi: None, real_agy: None, compact_while_asleep: true, sleep_with_draft: true }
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
            fs::symlink_metadata(d).is_ok_and(|m| m.is_dir() && m.uid() == unsafe { libc::getuid() } && m.mode() & mask == 0)
        };
        let legacy_ok = private(&legacy, 0o002)
            && (private(&legacy, 0o022) || legacy.parent().is_some_and(|p| private(p, 0o077)));
        let dirs: Vec<PathBuf> = std::iter::once(runtime_dir()).chain(legacy_ok.then_some(legacy)).collect();
        let mut out: Vec<Status> = dirs
            .iter()
            .filter_map(|d| fs::read_dir(d).ok())
            .flat_map(|entries| entries.flatten())
            .filter_map(|e| {
                let name = e.file_name();
                let pid: u32 = name.to_str()?.strip_suffix(".json")?.parse().ok()?;
                let s = serde_json::from_str::<Status>(&fs::read_to_string(e.path()).ok()?).ok()?;
                (s.pid == pid && pid > 1 && pid <= i32::MAX as u32).then_some(s)
            })
            .filter(|s| is_wrapper_pid(s.pid))
            .collect();
        out.sort_by_key(|s| s.pid);
        out.dedup_by_key(|s| s.pid);
        out
    }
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
    // Started through a shim, the process is named after the agent. Linux
    // cuts names to 15 bytes ("claude-hibernat").
    matches!(base, "agent-hibernate" | "claude-hibernate" | "claude-hibernat" | "claude" | "pi" | "agy") || exe_is_ours(pid)
}

fn exe_is_ours(pid: u32) -> bool {
    std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|e| e.file_name().map(|n| n.to_string_lossy().trim_end_matches(" (deleted)").to_string()))
        .is_some_and(|n| n == "agent-hibernate" || n == LEGACY_NAME)
}

/// Where Claude Code keeps a session's conversation, if it has saved one.
pub fn transcript_path(session_id: &str) -> Option<PathBuf> {
    fs::read_dir(claude_dir().join("projects")).ok()?.flatten()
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
    entries.flatten().filter_map(|e| fs::read_to_string(e.path()).ok())
        .filter_map(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
        .any(|v| {
            let pid = v["pid"].as_u64().unwrap_or(0) as u32;
            v["sessionId"] == session_id && pid > 0 && Some(pid) != except
                && nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid as i32), None).is_ok()
        })
}

pub fn write_atomic(path: &Path, data: &[u8]) -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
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
