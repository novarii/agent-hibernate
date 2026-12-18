//! The wrapper: runs the agent on a PTY it owns, passes the terminal through,
//! and swaps the agent for a small sleep screen once the agent itself says it
//! is at rest and has been for long enough.
//!
//!   Awake ──at rest, idle, nothing held──▶ Stopping ──exit──▶ Asleep
//!     ▲                                                         │
//!     └── at its prompt ◀── Waking ◀── a key, or `wake` ────────┘
//!
//! Each phase owns the keys typed while it lasts: Awake writes them to the
//! agent, Stopping keeps them for the wake that follows, Asleep starts a wake
//! with them, Waking holds them until the agent is at its prompt. A failed
//! wake goes back to Asleep with them. Nothing else holds keys.
//!
//! What the agent is doing comes from the agent: OSC 7501 status reports
//! (Claude Code, pi and agy send them once the wrapper answers their query)
//! and, from agents that send it, the OSC 7577 resume command (pi, and any
//! agent run with `agent-hibernate wrap`). See proto.rs. Sleep needs positive
//! evidence: an agent that hasn't reported stays awake. Per-agent checks
//! cover what the protocols can't say: Claude's scheduled wake-ups and its
//! draft (hooks and a Claude Code mod), pi's draft and queued messages (its
//! extension), agy's open conversation and draft (its screen).

use std::collections::VecDeque;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::pty::{Winsize, openpty};
use nix::sys::signal::{Signal, kill};
use nix::sys::termios::{self, SetArg, Termios};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;

use crate::pi::{self, PiState};
use crate::proto::{self, StatusEvent};
use crate::state::{Config, HookState, Status, now};
use crate::{agy, args, compact, detect, draft, herdr, hook};

nix::ioctl_read_bad!(get_winsize, libc::TIOCGWINSZ, Winsize);
nix::ioctl_write_ptr_bad!(set_winsize, libc::TIOCSWINSZ, Winsize);

/// Tests run the clock faster: AGENT_HIBERNATE_TIME_SCALE=0.1 makes every
/// wait below a tenth as long. Unset (always, outside tests) it is 1.
fn scale() -> f64 {
    static S: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *S.get_or_init(|| crate::state::env("TIME_SCALE").and_then(|v| v.parse().ok()).filter(|v: &f64| *v > 0.0 && *v <= 1.0).unwrap_or(1.0))
}

fn scaled(ms: u64) -> Duration {
    Duration::from_secs_f64(ms as f64 / 1000.0 * scale())
}

fn tick() -> Duration {
    scaled(1000)
}
/// How often to check a resuming agent while it starts.
const WAKE_POLL: Duration = Duration::from_millis(50);
/// Output must be quiet this long before a resumed agent counts as ready.
const READY_QUIET: Duration = Duration::from_millis(150);
/// Show the agent even though it isn't ready yet, in case it waits on
/// something it doesn't report.
fn reveal_after() -> Duration {
    scaled(8000)
}
/// Stop holding keys for a resumed agent that isn't ready by then.
fn ready_timeout() -> Duration {
    scaled(30_000)
}
fn kill_grace() -> Duration {
    scaled(15_000)
}
/// Keys typed this recently always keep a session awake: the agent's own
/// report may not have caught up with them.
fn recent_input_secs() -> f64 {
    3.0 * scale()
}
/// Between replayed text and the Enter after it: Claude takes text and Enter
/// arriving together as a paste, where Enter is a newline.
const REPLAY_ENTER_GAP: Duration = Duration::from_millis(250);
/// A report from the Claude mod or pi extension older than this (they write
/// every few seconds) means they stopped: it vouches for nothing.
const SIDECAR_FRESH: f64 = 30.0;
/// Stop reading the terminal while this much waits for the agent.
const QUEUE_LIMIT: usize = 1 << 20;
/// How long a resumed agent has to put the draft back before it is pasted.
fn draft_wait() -> Duration {
    scaled(8000)
}
/// Turn off the terminal modes an agent may have left on: kitty keyboard,
/// bracketed paste, mouse and focus reporting, alternate screen; show the cursor.
const RESET_MODES: &str = "\x1b[<u\x1b[>4m\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?1049l\x1b[?25h\x1b[0m";
/// Enter as a terminal sends it: CR, or kitty-protocol CSI 13 u.
const ENTERS: &[&[u8]] = &[b"\r", b"\x1b[13u", b"\x1b[13;1u"];

/// Split what the terminal sent into what it generates on its own (focus
/// in/out, replies to queries: CSI ? and CSI > reports, cursor position and
/// status reports, OSC/DCS/APC strings) and the keys the user typed. Replies
/// go to the agent that asked; only keys count as use or wake a sleeping
/// session (a theme change must not wake every session). A sequence cut off
/// at the end comes back as the third part, to finish with the next read.
fn split_input(data: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let (mut replies, mut keys) = (vec![], vec![]);
    let mut i = 0;
    while i < data.len() {
        let rest = &data[i..];
        if rest[0] != 0x1b {
            keys.push(rest[0]);
            i += 1;
            continue;
        }
        if rest.len() == 1 {
            return (replies, keys, rest.to_vec()); // Escape alone, or the start of more
        }
        let n = match rest[1] {
            b'[' => {
                let Some(end) = rest[2..].iter().position(|b| (0x40..=0x7e).contains(b)) else {
                    return (replies, keys, rest.to_vec());
                };
                let (params, fin) = (&rest[2..2 + end], rest[2 + end]);
                let reply = rest.starts_with(b"\x1b[I") || rest.starts_with(b"\x1b[O")
                    || params.first().is_some_and(|b| *b == b'?' || *b == b'>')
                    // Cursor position (CSI row;col R) and status (CSI 0 n);
                    // a key with modifiers is CSI 1;mod R (F3), never CSI n;m R
                    // with a row other than 1.
                    || (fin == b'R' && !is_modified_f3(params))
                    || (fin == b'n' && !params.is_empty());
                if !reply {
                    keys.extend_from_slice(&rest[..3 + end]);
                    i += 3 + end;
                    continue;
                }
                3 + end
            }
            b']' | b'P' | b'_' => {
                let mut j = 2;
                while j < rest.len() && rest[j] != 0x07 && !rest[j..].starts_with(b"\x1b\\") {
                    j += 1;
                }
                if j >= rest.len() || (rest[j] == 0x1b && j + 1 >= rest.len()) {
                    return (replies, keys, rest.to_vec());
                }
                if rest[j] == 0x07 { j + 1 } else { j + 2 }
            }
            _ => {
                keys.push(rest[0]);
                i += 1;
                continue;
            }
        };
        replies.extend_from_slice(&rest[..n]);
        i += n;
    }
    (replies, keys, vec![])
}

/// `CSI 1;<mod> R` with a modifier of 2 to 16 is F3 with Shift, Ctrl or Alt;
/// any other `CSI <row>;<col> R` is a cursor position report.
fn is_modified_f3(params: &[u8]) -> bool {
    params.strip_prefix(b"1;").and_then(|m| std::str::from_utf8(m).ok()).and_then(|m| m.parse::<u8>().ok()).is_some_and(|m| (2..=16).contains(&m))
}

/// The agent's output without its OSC 7501 query, which the wrapper answers.
fn strip_status_query(data: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    const HEAD: &[u8] = b"\x1b]7501;";
    if !data.windows(HEAD.len()).any(|w| w == HEAD) {
        return std::borrow::Cow::Borrowed(data);
    }
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        // `?` with optional spaces around it, then BEL or ST.
        let query_len = data[i..].strip_prefix(HEAD).and_then(|rest| {
            let body = rest.iter().position(|b| *b == 0x07 || *b == 0x1b)?;
            if rest[..body].iter().filter(|b| **b != b' ').eq(b"?".iter()) {
                let end = if rest[body] == 0x07 {
                    body + 1
                } else if rest.get(body + 1) == Some(&b'\\') {
                    body + 2
                } else {
                    return None;
                };
                Some(HEAD.len() + end)
            } else {
                None
            }
        });
        if let Some(n) = query_len {
            i += n;
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Output held while waking, without the queries in it: device attributes
/// and status (CSI c, CSI n, CSI ? u), and OSC color and status queries.
fn strip_queries(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let rest = &data[i..];
        if rest.starts_with(b"\x1b[") {
            if let Some(end) = rest[2..].iter().position(|b| (0x40..=0x7e).contains(b)) {
                let (params, fin) = (&rest[2..2 + end], rest[2 + end]);
                let query = matches!(fin, b'c' | b'n') || (fin == b'u' && params == b"?") || (fin == b'p' && params.ends_with(b"$"));
                if query {
                    i += 3 + end;
                    continue;
                }
            }
        } else if rest.starts_with(b"\x1b]") {
            let mut j = 2;
            while j < rest.len() && rest[j] != 0x07 && !rest[j..].starts_with(b"\x1b\\") {
                j += 1;
            }
            let body = &rest[2..j.min(rest.len())];
            if j < rest.len() && body.ends_with(b"?") {
                i += if rest[j] == 0x07 { j + 1 } else { j + 2 };
                continue;
            }
        }
        out.push(rest[0]);
        i += 1;
    }
    out
}

/// A command line with a key, token or password on it.
fn has_secret(argv: &[String]) -> bool {
    argv.iter().any(|a| {
        let name = a.split('=').next().unwrap_or("").trim_start_matches('-').to_lowercase();
        a.starts_with('-') && (name.contains("key") || name.contains("token") || name.contains("password") || name.contains("secret"))
    })
}

/// What the agent tells the terminal: its window title, its status records
/// (OSC 7501) and resume command (OSC 7577). vt100 reports them by callback.
#[derive(Default)]
struct Cb {
    title: String,
    status: proto::Statuses,
    resume: proto::ResumeState,
    /// The agent asked whether we take OSC 7501; the reply is owed.
    queried: bool,
    /// OSC 7577 bodies, checked once the agent's pid is known.
    resume_reports: Vec<Vec<u8>>,
}

impl vt100::Callbacks for Cb {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = String::from_utf8_lossy(title).into_owned();
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        let Some((code, rest)) = params.split_first() else { return };
        let body = rest.join(&b";"[..]);
        match *code {
            b"7501" => {
                if self.status.apply(&body) == StatusEvent::Query {
                    self.queried = true;
                }
            }
            // Only reports signed with the token are kept: output that merely
            // passes through can't crowd out the agent's own.
            b"7577" if self.resume.verified(&body) => {
                if self.resume_reports.len() >= 64 {
                    self.resume_reports.remove(0); // the newest counts
                }
                self.resume_reports.push(body);
            }
            _ => {}
        }
    }
}

fn nz(n: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(n).unwrap_or(std::num::NonZeroU16::MIN)
}

/// The program the wrapper runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Pi,
    Agy,
    /// Any program that reports its state (OSC 7501) and resume command
    /// (OSC 7577): `agent-hibernate wrap -- <program>`.
    Other,
}

struct Signals {
    winch: Arc<AtomicBool>,
    chld: Arc<AtomicBool>,
    term: Arc<AtomicBool>,
    sleep_now: Arc<AtomicBool>,
    wake_now: Arc<AtomicBool>,
    pipe: UnixStream,
}

impl Signals {
    fn install() -> Result<Self> {
        let (rx, tx) = UnixStream::pair()?;
        rx.set_nonblocking(true)?;
        tx.set_nonblocking(true)?;
        let flag = |sigs: &[i32]| -> Result<Arc<AtomicBool>> {
            let f = Arc::new(AtomicBool::new(false));
            for &s in sigs {
                signal_hook::flag::register(s, f.clone())?;
                signal_hook::low_level::pipe::register(s, tx.try_clone()?)?;
            }
            Ok(f)
        };
        Ok(Self {
            winch: flag(&[libc::SIGWINCH])?,
            chld: flag(&[libc::SIGCHLD])?,
            term: flag(&[libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT])?,
            sleep_now: flag(&[libc::SIGUSR1])?,
            wake_now: flag(&[libc::SIGUSR2])?,
            pipe: rx,
        })
    }

    fn drain(&self) {
        let mut buf = [0u8; 64];
        while nix::unistd::read(self.pipe.as_raw_fd(), &mut buf).is_ok_and(|n| n > 0) {}
    }
}

fn take(f: &AtomicBool) -> bool {
    f.swap(false, Ordering::SeqCst)
}

/// A running agent: the PTY leader we started, the agent beneath it, the
/// PTY, what the agent has drawn and reported, and bytes on their way to it.
struct Child {
    leader: Pid,
    /// The agent itself, the leader's child; looked up once it exists.
    agent: Option<Pid>,
    master: OwnedFd,
    parser: vt100::Parser<Cb>,
    /// Bytes for the agent it hasn't read yet, written as it reads, so a large
    /// paste can't stall the loop while the agent is busy writing.
    queue: Vec<u8>,
    /// Held keys replayed after a wake: each Enter is sent on its own, a
    /// moment after the text before it (see `step_replay`).
    replay: VecDeque<Vec<u8>>,
    replay_at: Option<Instant>,
    /// The PTY reported end of file: not polled again.
    eof: bool,
    /// The last read ended in ESC: a reset (ESC c) may finish in the next.
    esc_carry: bool,
    /// Claude's SessionStart count before this process started: a hook
    /// report about it must come after.
    starts_before: u64,
    /// When replayed text (not an Enter) last went to the agent: typed for
    /// its prompt as far as sleep is concerned (epoch seconds).
    replayed_text_at: f64,
    /// When the last replay step, an Enter, went in: the next waits for the
    /// turn it started to end (epoch seconds).
    entered_at: Option<f64>,
    /// Claude: its session registry entry has been seen; from then on, a
    /// missing entry means the conversation is unknown, not the hook's.
    registry_seen: bool,
}

impl Child {
    fn cb(&self) -> &Cb {
        self.parser.callbacks()
    }

    fn agent_pid(&mut self) -> Option<Pid> {
        if self.agent.is_none() {
            self.agent = child_of(self.leader);
        }
        self.agent
    }

    /// The visible screen as plain text.
    fn screen_text(&self) -> String {
        let s = self.parser.screen();
        s.rows(0, s.size().1.get()).map(|r| r.trim_end().to_string()).collect::<Vec<_>>().join("\n")
    }

    fn buffered(&self) -> usize {
        self.queue.len() + self.replay.iter().map(Vec::len).sum::<usize>()
    }

    /// Write what the agent will take now; the rest waits for POLLOUT.
    fn flush(&mut self) {
        let fd = unsafe { BorrowedFd::borrow_raw(self.master.as_raw_fd()) };
        while !self.queue.is_empty() {
            match nix::unistd::write(fd, &self.queue) {
                Ok(n) => {
                    self.queue.drain(..n);
                }
                Err(Errno::EINTR) => {}
                Err(Errno::EAGAIN) => return,
                Err(_) => {
                    self.queue.clear();
                    return;
                }
            }
        }
    }

    /// Feed the replay to the agent without blocking: text goes on the write
    /// queue at once; an Enter waits until the text before it was taken and a
    /// moment has passed. For Claude it first checks that focus isn't on the
    /// agents panel (keyboard focus can sit there with nothing on screen
    /// showing it), where Enter would start a background task: the panel is
    /// closed and the rest kept as text, never submitted there.
    fn step_replay(&mut self, claude: bool) {
        while let Some(front) = self.replay.front() {
            // Each step waits for the one before to be taken and drawn.
            if !self.queue.is_empty() || self.replay_at.is_some_and(|t| Instant::now() < t) {
                break;
            }
            // After an Enter, a dialog may have opened (a permission prompt):
            // the rest waits until it is answered, never answering it. And
            // until the agent is back at rest from what the Enter sent.
            if self.replay_at.is_some() && self.cb().status.blocked() {
                break;
            }
            if let Some(at) = self.entered_at {
                // The agent has to show it took the Enter (its status moved)
                // and be back at rest; one that never reports anything for it
                // gets a moment.
                let st = &self.cb().status;
                let answered = st.changed_at >= at || now() - at >= 1.0;
                if !answered || !st.resting() {
                    break;
                }
            }
            self.entered_at = None;
            if !ENTERS.contains(&front.as_slice()) {
                let chunk = self.replay.pop_front().unwrap_or_default();
                self.queue.extend_from_slice(&chunk);
                self.replay_at = Some(Instant::now() + REPLAY_ENTER_GAP);
                self.replayed_text_at = now();
                continue;
            }
            if claude && agents_panel_open(&self.screen_text()) {
                self.queue.extend_from_slice(b"\x1b");
                let rest: Vec<u8> = self.replay.drain(..).filter(|c| !ENTERS.contains(&c.as_slice())).flatten().collect();
                self.queue.extend_from_slice(&rest);
                break;
            }
            let enter = self.replay.pop_front().unwrap_or_default();
            self.queue.extend_from_slice(&enter);
            self.replay_at = Some(Instant::now() + REPLAY_ENTER_GAP);
            self.entered_at = Some(now());
        }
        self.flush();
    }

    /// Keys on their way that the agent never took (its own queries' replies dropped).
    fn untaken(self) -> Vec<u8> {
        let mut all = self.queue;
        all.extend(self.replay.into_iter().flatten());
        let (_, mut keys, partial) = split_input(&all);
        keys.extend(partial);
        keys
    }
}

/// Typed keys as replay chunks: text, then each Enter on its own. A
/// bracketed paste stays whole, newlines and all: it is one paste, never
/// several submitted lines.
fn replay_chunks(data: &[u8]) -> Vec<Vec<u8>> {
    const START: &[u8] = b"\x1b[200~";
    const END: &[u8] = b"\x1b[201~";
    let (mut out, mut start, mut i) = (vec![], 0, 0);
    while i < data.len() {
        if data[i..].starts_with(START) {
            let end = data[i..].windows(END.len()).position(|w| w == END).map_or(data.len(), |p| i + p + END.len());
            i = end;
            continue;
        }
        let Some(enter) = ENTERS.iter().find(|e| data[i..].starts_with(e)) else {
            i += 1;
            continue;
        };
        if start < i {
            out.push(data[start..i].to_vec());
        }
        out.push(enter.to_vec());
        i += enter.len();
        start = i;
    }
    if start < data.len() {
        out.push(data[start..].to_vec());
    }
    out
}

struct Asleep {
    /// What was typed for a resume that failed, kept for the next try; how
    /// many failed in a row; the first Ctrl+C of the two that quit.
    retry: Vec<u8>,
    failed: u32,
    ctrl_c_at: Option<Instant>,
    /// When to compact the conversation, the compaction running now (with
    /// its lock), and when one finished.
    compact_plan: Option<compact::Plan>,
    compactor: Option<(std::process::Child, std::fs::File)>,
    compacted_at: Option<f64>,
}

impl Asleep {
    fn new(retry: Vec<u8>, failed: u32) -> Self {
        Self { retry, failed, ctrl_c_at: None, compact_plan: None, compactor: None, compacted_at: None }
    }
}

struct Waking {
    child: Child,
    since: Instant,
    /// The ready timeout: pushed back while the agent waits on the user.
    deadline: Instant,
    /// When it first looked ready, waiting for the draft to go back, and
    /// when the agent's own checks last ran.
    ready_since: Option<Instant>,
    checked_at: Option<Instant>,
    /// Claude's SessionStart count before the resume.
    starts_before: u64,
    /// Keys typed for the agent's prompt, written once it is there.
    held: Vec<u8>,
    /// The agent's output until it is shown, then shown in one go instead of
    /// the startup flicker.
    output: Vec<u8>,
    revealed: bool,
    /// The agent reports it waits on the user (login, trust): keys go to it.
    blocked: bool,
    failed: u32,
}

enum Phase {
    Awake(Child),
    Stopping {
        child: Child,
        since: Instant,
        keys: Vec<u8>,
        wake: bool,
    },
    Asleep(Asleep),
    Waking(Waking),
    /// Before the first start, and in passing.
    Gone,
}

pub struct Session {
    kind: Agent,
    name: String,
    real: PathBuf,
    args: Vec<String>,
    exe: String,
    me: u32,
    cwd: PathBuf,
    track_timers: bool,
    orig_termios: Termios,
    phase: Phase,
    status: Status,
    cfg: Config,
    /// When the user last typed a key, and when the agent last came back
    /// (epoch seconds).
    last_key: f64,
    /// When a key last went to the prompt rather than answering a dialog
    /// the agent reported: what may sit there unsent.
    last_prompt_key: f64,
    woke_at: f64,
    last_output: Instant,
    /// The resume command the agent reported (OSC 7577): the running agent's
    /// while awake; while asleep or waking, the one it went to sleep with.
    resume: Option<proto::Resume>,
    /// Some agent process has reported over OSC 7577 at all.
    resume_reporting: bool,
    /// Claude: the permission mode to wake in, read when it went to sleep.
    resume_mode: Option<String>,
    /// pi that doesn't report a resume command: the session file and
    /// directory its extension named when it went to sleep.
    pi_resume: Option<(String, PathBuf)>,
    pi_seen_event: f64,
    /// agy: the conversation and permission mode to resume; the
    /// conversation's title; when the open conversation was last looked up.
    agy_resume: Option<(String, Option<String>)>,
    agy_title: Option<(String, String)>,
    /// A title lookup running in the background (it runs a second agy).
    agy_title_job: Option<std::sync::mpsc::Receiver<(String, Option<String>)>>,
    agy_checked: Option<Instant>,
    agy_title_at: Option<Instant>,
    /// Unsent text the prompt held when it went to sleep: shown on the sleep
    /// screen and put back on wake.
    draft: Option<String>,
    /// The terminal we run in, if it takes OSC 7577: its token, and the
    /// command last reported to it (pi's and wrapped agents' own, which
    /// start through the shim and so come back under the wrapper).
    outer_token: Option<String>,
    outer_sent: Option<proto::Resume>,
    /// Claude's permission mode for the outer report: the transcript's size
    /// when last read, and the mode.
    outer_mode: std::cell::RefCell<(String, u64, Option<String>)>,
    /// When a changed outer report goes out even without a pause.
    outer_due: Option<Instant>,
    quit: bool,
    /// The session ended because the user quit (not a signal).
    user_quit: bool,
    /// Bytes of an escape sequence from the terminal cut off at the end of a
    /// read, and when they came.
    partial_input: Vec<u8>,
    partial_at: Option<Instant>,
    buf: Vec<u8>,
}

static TERMIOS: std::sync::OnceLock<libc::termios> = std::sync::OnceLock::new();

/// Put the outer terminal back as it was: for a panic, which aborts.
fn restore_terminal() {
    if let Some(t) = TERMIOS.get() {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, t) };
    }
    out(RESET_MODES.as_bytes());
}

/// Terminal output as plain text: escape sequences removed.
fn strip_escapes(s: &str) -> String {
    let mut out = String::new();
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('[') => {
                for n in it.by_ref() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
            }
            Some(']' | 'P' | '_') => {
                while let Some(n) = it.next() {
                    if n == '\x07' || (n == '\x1b' && it.next_if_eq(&'\\').is_some()) {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    out.replace('\r', "")
}

/// Text safe to print: control characters (escape sequences) become spaces.
fn printable(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn stdin() -> BorrowedFd<'static> {
    unsafe { BorrowedFd::borrow_raw(0) }
}

fn write_all(fd: RawFd, mut data: &[u8]) {
    while !data.is_empty() {
        match nix::unistd::write(unsafe { BorrowedFd::borrow_raw(fd) }, data) {
            Ok(n) => data = &data[n..],
            Err(Errno::EAGAIN | Errno::EINTR) => {
                let mut fds = [PollFd::new(unsafe { BorrowedFd::borrow_raw(fd) }, PollFlags::POLLOUT)];
                let _ = poll(&mut fds, PollTimeout::from(100u16));
            }
            Err(_) => return,
        }
    }
}

fn out(data: &[u8]) {
    write_all(1, data);
}

fn winsize() -> Winsize {
    let mut ws = Winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
    unsafe {
        let _ = get_winsize(0, &mut ws);
    }
    ws
}

fn rss_kb(pid: Pid) -> u64 {
    Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()
        .and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok())
        .unwrap_or(0)
}

fn child_of(parent: Pid) -> Option<Pid> {
    let o = Command::new("ps").args(["-A", "-o", "pid=,ppid="]).output().ok()?;
    String::from_utf8_lossy(&o.stdout).lines().find_map(|l| {
        let mut it = l.split_whitespace();
        let (pid, ppid) = (it.next()?, it.next()?);
        (ppid == parent.to_string()).then(|| pid.parse().ok().map(Pid::from_raw)).flatten()
    })
}

/// A resume report for the terminal we run in: the agent's command, owned by
/// this wrapper, signed with that terminal's token. `None` (clear) when there
/// is no command or it doesn't fit.
fn outer_report(token: &str, me: u32, record: Option<&proto::Resume>) -> Vec<u8> {
    let head = format!("pid={me}:time={}", now() as i64);
    let report = record.filter(|r| proto::reportable(r)).map(|r| {
        let argv: Vec<String> = r.argv.iter().map(|a| proto::b64(a)).collect();
        let mut body = format!("{head}:argv={}", argv.join(","));
        if let Some(cwd) = &r.cwd {
            body.push_str(&format!(":cwd={}", proto::b64(&cwd.to_string_lossy())));
        }
        proto::sign(&body, token)
    });
    match report {
        Some(r) if r.len() <= 2048 => r.into_bytes(),
        _ => proto::sign(&format!("{head}:clear=1"), token).into_bytes(),
    }
}

impl Session {
    pub fn new(kind: Agent, real: PathBuf, args: Vec<String>) -> Result<Self> {
        let exe = std::env::current_exe()?.canonicalize()?.to_string_lossy().into_owned();
        let me = std::process::id();
        let cwd = std::env::current_dir().unwrap_or_default();
        let name = match kind {
            Agent::Claude => "claude".to_string(),
            Agent::Pi => "pi".to_string(),
            Agent::Agy => "agy".to_string(),
            Agent::Other => real.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "agent".into()),
        };
        // A token is for the first process on the terminal that set it: us.
        // main took it out of the environment; the agent gets one of ours.
        let outer_token = proto::outer_token();
        Ok(Self {
            track_timers: kind == Agent::Claude && !args::has_own_settings(&args),
            status: Status {
                pid: me,
                agent: name.clone(),
                cwd: cwd.to_string_lossy().into_owned(),
                since: now(),
                herdr_pane: herdr::pane(),
                started: crate::state::process_started(me).unwrap_or_else(now),
                ..Default::default()
            },
            kind,
            name,
            real,
            args,
            exe,
            me,
            cwd,
            orig_termios: termios::tcgetattr(stdin()).context("stdin is not a terminal")?,
            phase: Phase::Gone,
            cfg: Config::load(),
            last_key: 0.0,
            last_prompt_key: 0.0,
            woke_at: now(),
            last_output: Instant::now(),
            resume: None,
            resume_reporting: false,
            resume_mode: None,
            pi_resume: None,
            pi_seen_event: 0.0,
            agy_resume: None,
            agy_title: None,
            agy_title_job: None,
            agy_checked: None,
            agy_title_at: None,
            draft: None,
            outer_token,
            outer_sent: None,
            outer_mode: Default::default(),
            outer_due: None,
            quit: false,
            user_quit: false,
            partial_input: vec![],
            partial_at: None,
            buf: vec![0u8; 64 * 1024],
        })
    }

    fn pi_state(&self) -> PiState {
        PiState::load(&PiState::path(self.me))
    }

    fn hooks(&self) -> HookState {
        HookState::load(&HookState::path(self.me))
    }

    fn child(&self) -> Option<&Child> {
        match &self.phase {
            Phase::Awake(c) | Phase::Stopping { child: c, .. } => Some(c),
            Phase::Waking(w) => Some(&w.child),
            _ => None,
        }
    }

    fn child_mut(&mut self) -> Option<&mut Child> {
        match &mut self.phase {
            Phase::Awake(c) | Phase::Stopping { child: c, .. } => Some(c),
            Phase::Waking(w) => Some(&mut w.child),
            _ => None,
        }
    }

    fn asleep(&self) -> bool {
        matches!(self.phase, Phase::Asleep(_))
    }

    fn raw_mode(&self) {
        let mut raw = self.orig_termios.clone();
        termios::cfmakeraw(&mut raw);
        let _ = termios::tcsetattr(stdin(), SetArg::TCSANOW, &raw);
    }

    fn cooked_mode(&self) {
        let _ = termios::tcsetattr(stdin(), SetArg::TCSANOW, &self.orig_termios);
    }

    /// Start `program` on a new PTY under a PTY leader. `waking`: a resume
    /// of the conversation that went to sleep.
    fn spawn(&self, program: &Path, arg0: &str, user_args: &[String], cwd: Option<&Path>, waking: bool) -> Result<Child> {
        // A directory the command needs and that is gone: not somewhere else.
        if let Some(dir) = cwd
            && !dir.is_dir()
        {
            anyhow::bail!("{} no longer exists", dir.display());
        }
        let ws = winsize();
        let pty = openpty(Some(&ws), None)?;
        for fd in [pty.master.as_raw_fd(), pty.slave.as_raw_fd()] {
            nix::fcntl::fcntl(fd, nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC))?;
        }
        let mut argv: Vec<String> = vec![];
        if self.track_timers {
            argv.push("--settings".into());
            argv.push(hook::settings_json(&self.exe, &HookState::path(self.me)));
        }
        match self.kind {
            Agent::Pi => {
                // Explicit -e paths load even with --no-extensions.
                argv.push("-e".into());
                argv.push(pi::extension_path().to_string_lossy().into_owned());
            }
            Agent::Claude => {
                // Reports the prompt draft and puts it back on resume.
                argv.push("--plugin-dir".into());
                argv.push(draft::claude_mod_dir().to_string_lossy().into_owned());
            }
            Agent::Agy | Agent::Other => {}
        }
        argv.extend_from_slice(user_args);
        // A report is this process's: never one left by the one before.
        let _ = std::fs::remove_file(draft::out_path(self.me));
        let slave = pty.slave;
        let cb = Cb::default();
        // A leader process owns the PTY session and runs the agent beneath it;
        // see leader.rs for why the agent cannot lead the session itself.
        let mut cmd = Command::new(&self.exe);
        cmd.arg("__pty-leader")
            .arg(program)
            .args(&argv)
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave.try_clone()?)
            .env("AGENT_HIBERNATE_PID", self.me.to_string())
            .env("AGENT_HIBERNATE_ARG0", arg0);
        // Only agents whose resume command we use get a token: anything else
        // that holds one (a tool Claude runs) could report a command.
        match self.kind {
            Agent::Pi | Agent::Other => cmd.env(proto::TOKEN_ENV, cb.resume.token()),
            Agent::Claude | Agent::Agy => cmd.env_remove(proto::TOKEN_ENV),
        };
        if self.kind == Agent::Claude {
            // The mod puts a draft back only into the conversation it came from.
            match &self.status.session_id {
                Some(id) if waking => cmd.env(draft::SESSION_ENV, id),
                _ => cmd.env_remove(draft::SESSION_ENV),
            };
        }
        if self.kind == Agent::Pi {
            cmd.env(pi::STATE_ENV, PiState::path(self.me));
            // The draft is only for the session it came from.
            match &self.status.session_id {
                Some(id) if waking => cmd.env(pi::EXPECT_ENV, id),
                _ => cmd.env_remove(pi::EXPECT_ENV),
            };
        }
        if self.kind == Agent::Agy {
            // Report state on our terminal without probing the outer one.
            cmd.env(agy::OSC_ENV, "on");
        }
        cmd.env(draft::OUT_ENV, draft::out_path(self.me)).env_remove(draft::IN_ENV);
        if draft::in_path(self.me).exists() {
            cmd.env(draft::IN_ENV, draft::in_path(self.me));
        }
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        unsafe {
            cmd.pre_exec(|| {
                nix::unistd::setsid()?;
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let leader = crate::retry::spawn_now(&mut cmd).with_context(|| format!("starting {}", program.display()))?;
        drop(slave);
        nix::fcntl::fcntl(pty.master.as_raw_fd(), nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK))?;
        Ok(Child {
            leader: Pid::from_raw(leader.id() as i32),
            agent: None,
            master: pty.master,
            parser: vt100::Parser::new_with_callbacks(nz(ws.ws_row), nz(ws.ws_col), 0, cb),
            queue: vec![],
            replay: VecDeque::new(),
            replay_at: None,
            eof: false,
            esc_carry: false,
            registry_seen: false,
            starts_before: self.hooks().session_starts,
            replayed_text_at: 0.0,
            entered_at: None,
        })
    }

    pub fn run(mut self) -> Result<i32> {
        anyhow::ensure!(crate::state::runtime_ok(), "no private runtime directory to keep session state in");
        let signals = Signals::install()?;
        let _ = TERMIOS.set(libc::termios::from(self.orig_termios.clone()));
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            default_hook(info);
        }));
        self.raw_mode();
        // Nothing a dead wrapper with this PID left counts.
        crate::state::cleanup(self.me);
        let (real, first, name) = (self.real.clone(), self.args.clone(), self.name.clone());
        match self.spawn(&real, &name, &first, None, false) {
            Ok(c) => self.phase = Phase::Awake(c),
            Err(e) => {
                self.cooked_mode();
                return Err(e);
            }
        }
        let code = self.event_loop(&signals);
        // The user quit: nothing to resume. Ended by the terminal (a signal),
        // the record stays; that is when the terminal needs it.
        if self.user_quit
            && self.outer_sent.take().is_some()
            && let Some(token) = &self.outer_token
        {
            out(&outer_report(token, self.me, None));
        }
        out(RESET_MODES.as_bytes());
        self.cooked_mode();
        crate::state::cleanup(self.me);
        Ok(code)
    }

    /// Keys and bytes waiting anywhere for the agent.
    fn buffered(&self) -> usize {
        let phase = match &self.phase {
            Phase::Stopping { keys, .. } => keys.len(),
            Phase::Waking(w) => w.held.len(),
            _ => 0,
        };
        phase + self.child().map_or(0, Child::buffered)
    }

    fn event_loop(&mut self, signals: &Signals) -> i32 {
        let mut last_tick = Instant::now();
        loop {
            let master = self.child().filter(|c| !c.eof).map(|c| (c.master.as_raw_fd(), !c.queue.is_empty()));
            // A full queue for the agent: stop reading the terminal until it
            // drains. Only while awake: asleep a key must get through to wake
            // it, and waking a dialog may need an answer (keys past the limit
            // are dropped there).
            let full = self.buffered() > QUEUE_LIMIT && matches!(self.phase, Phase::Awake(_) | Phase::Stopping { .. });
            let stdin_flags = if full { PollFlags::empty() } else { PollFlags::POLLIN };
            let mut fds = vec![PollFd::new(stdin(), stdin_flags), PollFd::new(signals.pipe.as_fd(), PollFlags::POLLIN)];
            if let Some((fd, pending)) = master {
                let flags = if pending { PollFlags::POLLIN | PollFlags::POLLOUT } else { PollFlags::POLLIN };
                fds.push(PollFd::new(unsafe { BorrowedFd::borrow_raw(fd) }, flags));
            }
            let fast = matches!(self.phase, Phase::Waking(_)) || self.child().is_some_and(|c| !c.replay.is_empty()) || self.partial_at.is_some();
            let timeout = if fast { WAKE_POLL } else { Duration::from_millis(250) };
            let _ = poll(&mut fds, PollTimeout::from(timeout.as_millis() as u16));
            let ready = |i: usize| fds.get(i).and_then(|f| f.revents()).is_some_and(|r| !r.is_empty());
            let writable = fds.get(2).and_then(|f| f.revents()).is_some_and(|r| r.contains(PollFlags::POLLOUT));
            let (stdin_ready, sig_ready, master_ready) = (ready(0), ready(1), ready(2));
            drop(fds);
            if writable && let Some(c) = self.child_mut() {
                c.flush();
            }
            if sig_ready {
                signals.drain();
            }
            // What the agent said first: a dialog it opened stops the replay.
            if master_ready {
                self.pump_output();
            }
            self.step_replay();
            if stdin_ready {
                let mut buf = std::mem::take(&mut self.buf);
                let read = nix::unistd::read(0, &mut buf);
                match read {
                    Ok(0) | Err(Errno::EIO) => {
                        self.buf = buf;
                        return self.shutdown(Signal::SIGHUP);
                    }
                    Ok(n) => self.on_input(&buf[..n]),
                    Err(_) => {}
                }
                self.buf = buf;
            }
            // An escape cut off at the end of a read that nothing followed:
            // a key (Alt+]), not the start of a reply.
            if self.partial_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(50)) {
                self.partial_at = None;
                let keys = std::mem::take(&mut self.partial_input);
                self.on_keys(keys);
            }
            if take(&signals.winch) {
                self.resize();
            }
            if take(&signals.term) {
                return self.shutdown(Signal::SIGTERM);
            }
            if take(&signals.chld)
                && let Some(code) = self.reap()
            {
                return code;
            }
            if self.quit {
                self.user_quit = true;
                return 130;
            }
            if take(&signals.wake_now) {
                match &mut self.phase {
                    Phase::Asleep(a) => {
                        let held = std::mem::take(&mut a.retry);
                        self.wake(held);
                    }
                    Phase::Stopping { wake, .. } => *wake = true,
                    _ => {}
                }
            }
            if take(&signals.sleep_now) {
                self.try_hibernate(true);
            }
            if matches!(self.phase, Phase::Waking(_)) {
                self.check_ready();
            }
            if last_tick.elapsed() >= tick() {
                last_tick = Instant::now();
                self.tick();
            }
        }
    }

    fn step_replay(&mut self) {
        let claude = self.kind == Agent::Claude;
        if let Phase::Awake(c) = &mut self.phase
            && !c.replay.is_empty()
        {
            c.step_replay(claude);
            // Replayed keys are typed keys: the agent's reports must catch up.
            if c.replayed_text_at > self.last_key {
                self.last_key = c.replayed_text_at;
            }
        }
    }

    /// Read what the agent wrote: show it (or hold it while waking), keep the
    /// screen model and its reports up to date, answer its status query.
    /// At most a few reads per call, so a flood of output can't starve keys
    /// and signals.
    fn pump_output(&mut self) {
        let awake = matches!(self.phase, Phase::Awake(_));
        let (child, mut hold, stopping) = match &mut self.phase {
            Phase::Awake(c) => (c, None, false),
            Phase::Stopping { child, .. } => (child, None, true),
            Phase::Waking(Waking { child, output, revealed: false, .. }) => (child, Some(output), false),
            Phase::Waking(w) => (&mut w.child, None, false),
            _ => return,
        };
        let fd = child.master.as_raw_fd();
        for _ in 0..16 {
            let n = match nix::unistd::read(fd, &mut self.buf) {
                Ok(0) | Err(Errno::EIO) => {
                    child.eof = true;
                    break;
                }
                Err(_) => break, // EAGAIN
                Ok(n) => n,
            };
            self.last_output = Instant::now();
            if stopping {
                continue; // its goodbye; the sleep screen replaces it
            }
            let chunk = &self.buf[..n];
            // A full reset (RIS) drops every status record, at its place in the
            // stream: reports after it in the same read stand.
            let mut start = 0;
            if std::mem::take(&mut child.esc_carry) && chunk.first() == Some(&b'c') {
                child.parser.process(&chunk[..1]);
                child.parser.callbacks_mut().status.reset();
                start = 1;
            }
            for i in start.max(1)..chunk.len() {
                if chunk[i - 1] == 0x1b && chunk[i] == b'c' {
                    child.parser.process(&chunk[start..=i]);
                    child.parser.callbacks_mut().status.reset();
                    start = i + 1;
                }
            }
            child.parser.process(&chunk[start..]);
            child.esc_carry = chunk.last() == Some(&0x1b);
            // The status query is ours to answer: an outer terminal that takes
            // OSC 7501 must not answer it too.
            let shown = strip_status_query(chunk);
            match &mut hold {
                Some(h) => h.extend_from_slice(&shown),
                None => out(&shown),
            }
            let cb = child.parser.callbacks_mut();
            if std::mem::take(&mut cb.queried) && child.queue.len() < QUEUE_LIMIT {
                // Before the outer terminal's reply to the query after it
                // (DA1), which would say the protocol is unsupported.
                child.queue.extend_from_slice(proto::STATUS_REPLY);
                child.flush();
            }
            let reports = std::mem::take(&mut child.parser.callbacks_mut().resume_reports);
            if reports.is_empty() {
                continue;
            }
            let agent = child.agent_pid().map(|p| p.as_raw() as u32);
            for body in reports {
                let event = child.parser.callbacks_mut().resume.apply(&body, now() as i64, |p| Some(p) == agent);
                log(&format!(
                    "resume report: {}",
                    match &event {
                        proto::ResumeEvent::Rejected(why) => format!("rejected ({why})"),
                        e => format!("{e:?}").to_lowercase(),
                    }
                ));
            }
            // Only the running agent's word counts, and only while awake: a
            // resuming agent's is taken once it is ready (finish_waking).
            if awake && child.cb().resume.reported {
                self.resume_reporting = true;
                self.resume = child.cb().resume.record.clone();
            }
        }
        if let Some(h) = &hold
            && h.len() > QUEUE_LIMIT
        {
            self.reveal(); // too much to hold back
        }
        if let Some(c) = self.child_mut() {
            c.flush();
        }
    }

    /// Stop holding the resuming agent's output back: clear the resume screen
    /// and show everything it drew since it started.
    fn reveal(&mut self) {
        if let Phase::Waking(w) = &mut self.phase
            && !w.revealed
        {
            w.revealed = true;
            out(b"\x1b[2J\x1b[H");
            // Queries it made while hidden were long given up on: answers
            // arriving now would land in its input.
            out(&strip_queries(&std::mem::take(&mut w.output)));
            herdr::mark_awake(&self.name);
        }
    }

    fn on_input(&mut self, data: &[u8]) {
        let mut all = std::mem::take(&mut self.partial_input);
        all.extend_from_slice(data);
        self.partial_at = None;
        let (replies, mut keys, partial) = split_input(&all);
        if partial.len() > 4096 {
            keys.extend(partial); // not a reply anyone sends: as typed
        } else if !partial.is_empty() {
            self.partial_input = partial;
            self.partial_at = Some(Instant::now());
        }
        // Replies answer the agent's own queries, whatever the phase.
        if !replies.is_empty()
            && let Some(c) = self.child_mut()
            && c.queue.len() < QUEUE_LIMIT
        {
            c.queue.extend_from_slice(&replies);
            c.flush();
        }
        self.on_keys(keys);
    }

    fn on_keys(&mut self, keys: Vec<u8>) {
        if keys.is_empty() {
            return;
        }
        let claude = self.kind == Agent::Claude;
        let draft_pending = self.draft.is_some();
        match &mut self.phase {
            Phase::Awake(c) => {
                let answering = c.cb().status.blocked();
                if c.replay.is_empty() || answering {
                    c.queue.extend_from_slice(&keys); // answering what the replay paused for
                } else {
                    c.replay.extend(replay_chunks(&keys)); // after the replay, in order
                }
                self.last_key = now();
                if !answering {
                    self.last_prompt_key = self.last_key;
                }
                c.step_replay(claude);
                c.flush();
            }
            // Going to sleep: they wake it once it's down.
            Phase::Stopping { keys: k, .. } => k.extend_from_slice(&keys), // reading stops past the limit
            Phase::Waking(w) => {
                // Held until the agent is at its prompt, even once its screen
                // shows: a key there would go to whatever it shows first. A
                // dialog it reports before the prompt (login, trust) gets new
                // keys; held ones (and the draft) wait for the prompt they
                // were typed for.
                // Shown after the reveal with nothing held, it is the user's
                // to drive (a dialog it doesn't report); keys go to it.
                let blocked = w.child.cb().status.blocked();
                if w.revealed && (blocked || (w.held.is_empty() && !draft_pending)) && w.child.queue.len() < QUEUE_LIMIT {
                    w.child.queue.extend_from_slice(&keys);
                    w.child.flush();
                    self.last_key = now();
                    if !blocked {
                        self.last_prompt_key = self.last_key;
                    }
                } else if w.held.len() < QUEUE_LIMIT {
                    w.held.extend_from_slice(&keys);
                    if !w.revealed {
                        self.draw_waking_screen();
                    }
                } else {
                    log("held keys past the limit dropped");
                }
            }
            Phase::Asleep(a) => {
                if a.failed > 0 && !keys.is_empty() && keys.iter().all(|k| *k == 0x03) {
                    if keys.len() >= 2 {
                        self.quit = true;
                        return;
                    }
                    // After a failed resume, Ctrl+C twice leaves.
                    if a.ctrl_c_at.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                        self.quit = true;
                        return;
                    }
                    a.ctrl_c_at = Some(Instant::now());
                    out(b"\r\n  press Ctrl+C again to quit (the conversation is saved)\r\n");
                    return;
                }
                let mut held = std::mem::take(&mut a.retry);
                if held.len() < QUEUE_LIMIT {
                    held.extend_from_slice(&keys);
                }
                self.wake(held);
            }
            Phase::Gone => {}
        }
    }

    fn resize(&mut self) {
        let ws = winsize();
        if let Some(c) = self.child_mut() {
            c.parser.screen_mut().set_size(nz(ws.ws_row), nz(ws.ws_col));
            unsafe {
                let _ = set_winsize(c.master.as_raw_fd(), &ws);
            }
        } else if self.asleep() {
            self.draw_sleep_screen();
        }
    }

    /// Returns the exit code when the session is over.
    fn reap(&mut self) -> Option<i32> {
        let leader = self.child()?.leader;
        match waitpid(leader, Some(WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED)).ok()? {
            WaitStatus::Stopped(..) => {
                self.pump_output(); // its cleanup before it stopped
                self.suspend();
                None
            }
            WaitStatus::Exited(_, code) => self.child_gone(code),
            WaitStatus::Signaled(_, sig, _) => self.child_gone(128 + sig as i32),
            _ => None,
        }
    }

    fn child_gone(&mut self, code: i32) -> Option<i32> {
        self.pump_output(); // its last words
        match std::mem::replace(&mut self.phase, Phase::Gone) {
            Phase::Awake(_) => {
                // Ended by a signal (the terminal going away, a shutdown): the
                // terminal's resume record is still wanted.
                self.user_quit = code < 128;
                Some(code)
            }
            // Shown and in the user's hands with nothing held for it: quitting
            // it is the user quitting.
            Phase::Waking(w) if w.revealed && w.held.is_empty() && self.draft.is_none() && code == 0 => {
                self.user_quit = true;
                Some(code)
            }
            Phase::Stopping { child, keys, wake, .. } => {
                let mut all = child.untaken();
                all.extend_from_slice(&keys);
                self.went_down(all, wake);
                None
            }
            Phase::Waking(w) => {
                // Exited before it was ready: the resume failed (a flag it
                // rejects, a conversation it can't open, a crash). Stay asleep
                // with what was typed, show why, and let a key try again.
                let failed = w.failed + 1;
                log(&format!("resume exited with {code} before it was ready (attempt {failed})"));
                self.phase = Phase::Asleep(Asleep::new(w.held, failed));
                self.status.asleep = true;
                self.draw_sleep_screen();
                if w.revealed {
                    herdr::mark_asleep(&self.name);
                }
                let shown = if w.revealed { w.child.screen_text() } else { String::from_utf8_lossy(&w.output).into_owned() };
                let why = shown;
                let why: Vec<String> = strip_escapes(&why).lines().map(str::trim).filter(|l| !l.is_empty()).map(printable).collect();
                let mut msg = format!("\r\n  the resume exited ({code}) before it was ready");
                for l in why.iter().rev().take(4).rev() {
                    msg.push_str(&format!("\r\n  │ {}", l.chars().take(winsize().ws_col.saturating_sub(6) as usize).collect::<String>()));
                }
                msg.push_str("\r\n  press a key to try again, Ctrl+C twice to quit\r\n");
                out(msg.as_bytes());
                self.status.save();
                None
            }
            other => {
                self.phase = other;
                None
            }
        }
    }

    /// The agent exited because we asked it to: asleep now. Keys typed while
    /// it went down, or a wake asked for, start a wake at once.
    fn went_down(&mut self, keys: Vec<u8>, wake: bool) {
        // The modes the agent left on, whatever comes next.
        out(RESET_MODES.as_bytes());
        let mut asleep = Asleep::new(vec![], 0);
        self.status.stopping = false;
        self.status.asleep = true;
        self.status.since = now();
        let id = self.status.session_id.clone().unwrap_or_default();
        if self.kind == Agent::Pi && self.cfg.sleep_with_draft {
            // Its shutdown report has the editor's last state.
            self.draft = self.last_draft(None).or(self.draft.take());
        }
        if let Some(d) = &self.draft {
            log(&format!("asleep with a draft of {} chars", d.len()));
        }
        if self.kind == Agent::Claude {
            self.resume_mode = crate::state::transcript_path(&id).and_then(|t| crate::state::last_permission_mode(&t, &id));
            asleep.compact_plan = compact::plan(&id, &self.cwd);
            if let Some(p) = &asleep.compact_plan {
                log(&format!("will compact {} tokens in {:.0}s", p.tokens, p.at - now()));
            }
        }
        self.phase = Phase::Asleep(asleep);
        if !keys.is_empty() || wake {
            self.status.save();
            self.wake(keys); // straight back: no sleep screen, no 💤 label
            if self.asleep() {
                herdr::mark_asleep(&self.name);
            }
            return;
        }
        self.draw_sleep_screen();
        herdr::mark_asleep(&self.name);
        self.status.save();
    }

    /// The agent handled Ctrl+Z and stopped, so the PTY leader stopped. Stop
    /// too so the shell gets the terminal back; on `fg`, resume the agent.
    fn suspend(&mut self) {
        // The shell gets the terminal back as it was.
        out(RESET_MODES.as_bytes());
        self.cooked_mode();
        let _ = kill(Pid::from_raw(0), Signal::SIGSTOP); // our process group
        // Continued by `fg`.
        self.raw_mode();
        self.last_key = now();
        // Another program may have reported to the terminal meanwhile.
        self.outer_sent = None;
        self.resize();
        if let Some(c) = self.child() {
            let _ = kill(c.leader, Signal::SIGCONT);
            // Nudge a full redraw: agents repaint on a size change.
            let real = winsize();
            let shrunk = Winsize { ws_row: real.ws_row.saturating_sub(1).max(1), ..real };
            unsafe {
                let _ = set_winsize(c.master.as_raw_fd(), &shrunk);
                let _ = set_winsize(c.master.as_raw_fd(), &real);
            }
        }
    }

    fn shutdown(&mut self, sig: Signal) -> i32 {
        self.stop_compacting();
        let Some(leader) = self.child().map(|c| c.leader) else { return 128 + sig as i32 };
        self.reveal();
        let _ = kill(leader, sig);
        let deadline = Instant::now() + kill_grace();
        while Instant::now() < deadline {
            // Pass the agent's cleanup output through so it can restore the terminal.
            self.pump_output();
            match waitpid(leader, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) => std::thread::sleep(Duration::from_millis(50)),
                _ => {
                    self.pump_output();
                    return 128 + sig as i32;
                }
            }
        }
        if let Some(agent) = self.child_mut().and_then(Child::agent_pid) {
            let _ = kill(Pid::from_raw(-agent.as_raw()), Signal::SIGKILL);
        }
        let _ = kill(leader, Signal::SIGKILL);
        let _ = waitpid(leader, None);
        128 + sig as i32
    }

    fn title(&self) -> String {
        let id = self.status.session_id.clone().unwrap_or_default();
        let t = match self.kind {
            Agent::Agy => match &self.agy_title {
                Some((tid, t)) if *tid == id => t.clone(),
                _ => String::new(),
            },
            Agent::Pi => self.pi_state().title.unwrap_or_default(),
            Agent::Claude => {
                let t = self.child().map(|c| c.cb().title.clone()).unwrap_or_else(|| self.status.title.clone());
                // Drop claude's status glyph (spinner, ✳) before the session title.
                t.trim_start_matches(|c: char| !c.is_alphanumeric()).trim().to_string()
            }
            Agent::Other => self.child().map(|c| c.cb().title.trim().to_string()).unwrap_or_else(|| self.status.title.clone()),
        };
        if !t.is_empty() {
            t
        } else if !id.is_empty() {
            id
        } else {
            self.name.clone()
        }
    }

    /// The conversation this claude shows: Claude's own record for the
    /// process (which follows the agents panel switching conversations
    /// without a SessionStart), else the last SessionStart hook.
    /// Once the registry entry has been seen, losing it makes the
    /// conversation unknown rather than the hook's, which can be stale.
    fn claude_session_id(c: &Child, hooks: &HookState) -> Option<String> {
        let registry = c.agent.and_then(|p| crate::state::claude_registry(p.as_raw() as u32));
        match registry.as_ref().and_then(|r| r["sessionId"].as_str()) {
            Some(id) => Some(id.to_string()),
            None if c.registry_seen => None,
            None => hooks.session_id.clone(),
        }
    }

    /// Note that a Claude's registry entry exists (see `claude_session_id`).
    fn note_registry(c: &mut Child) {
        if !c.registry_seen
            && let Some(p) = c.agent
        {
            c.registry_seen = crate::state::claude_registry(p.as_raw() as u32).is_some();
        }
    }

    /// The resumed agent is on the conversation it was asked to resume, at
    /// its prompt. Its status report says it's at rest; this is the rest.
    fn at_resumed_prompt(&self, w: &Waking) -> bool {
        match self.kind {
            Agent::Claude => {
                let hooks = self.hooks();
                let started = !self.track_timers || hooks.session_starts > w.starts_before;
                let same = Self::claude_session_id(&w.child, &hooks).is_some_and(|id| self.status.session_id.as_deref() == Some(id.as_str()));
                // Its own prompt, not a picker or the agents panel.
                started && same && at_prompt(&w.child.screen_text())
            }
            Agent::Pi => {
                // The state file was cleared before the resume: a start in it
                // is the new pi's.
                let st = self.pi_state();
                let pid_ok = w.child.agent.is_some_and(|p| st.pid == p.as_raw() as u32);
                let file_ok = self.pi_resume.as_ref().is_none_or(|(f, _)| st.session_file.as_deref() == Some(f.as_str()));
                let id_ok = self.status.session_id.is_some() && st.session_id == self.status.session_id;
                pid_ok && st.starts > 0 && file_ok && id_ok && !st.busy && st.dialogs == 0
            }
            Agent::Agy => {
                // The prompt first: the conversation lookup runs lsof.
                let pid = w.child.agent.map(|p| p.as_raw() as u32);
                let want = self.agy_resume.as_ref().map(|(id, _)| id.clone());
                agy::prompt(w.child.parser.screen()).is_some() && pid.is_some_and(|p| agy::open_conversations(p).as_slice() == want.as_slice())
            }
            // The command it reports now is the one it was resumed with.
            Agent::Other => {
                let now = w.child.cb().resume.record.as_ref().map(|r| (&r.argv, &r.cwd));
                now.is_some() && now == self.resume.as_ref().map(|r| (&r.argv, &r.cwd))
            }
        }
    }

    /// While waking: once the agent is at its prompt, put the draft back,
    /// replay the held keys and show it. A dialog it reports first is shown
    /// and gets new keys; the held ones wait for the prompt.
    fn check_ready(&mut self) {
        let Phase::Waking(w) = &mut self.phase else { return };
        let elapsed = w.since.elapsed();
        let blocked = w.child.cb().status.blocked();
        if blocked {
            // Time spent answering it doesn't count against the timeout.
            w.deadline = w.deadline.max(Instant::now() + scaled(10_000));
        }
        if blocked != w.blocked {
            w.blocked = blocked;
            if blocked && !w.revealed {
                log(&format!("revealed after {:.2}s: {}", elapsed.as_secs_f64(), w.child.cb().status.held_by(&self.name).unwrap_or_default()));
            }
        }
        let timed_out = Instant::now() >= w.deadline;
        let reveal = blocked || elapsed >= reveal_after();
        // Ready needs a quiet moment, so the prompt is drawn; the deadlines don't.
        let quiet = self.last_output.elapsed() >= READY_QUIET;
        let w = match &self.phase {
            Phase::Waking(w) => w,
            _ => return,
        };
        let status = &w.child.cb().status;
        // The per-agent check reads files or lists processes: not every poll.
        let checked = w.checked_at.is_some_and(|t| t.elapsed() < Duration::from_millis(200));
        let ready = quiet && status.resting() && !blocked && !checked && self.at_resumed_prompt(w);
        if quiet
            && status.resting()
            && !blocked
            && !checked
            && let Phase::Waking(w) = &mut self.phase
        {
            w.checked_at = Some(Instant::now());
        }
        let Phase::Waking(w) = &self.phase else { return };
        let status = &w.child.cb().status;
        if crate::state::env("DEBUG_WAKE").is_some() {
            log(&format!("check_ready {:.1}s quiet={quiet} resting={} blocked={blocked} ready={ready}", elapsed.as_secs_f64(), status.resting()));
        }
        if ready {
            let mut paste = None;
            if let Some(d) = &self.draft {
                // The draft goes back before any held key, so those land after
                // it. The agent gets a while to do it from when it is ready.
                let since = match &mut self.phase {
                    Phase::Waking(w) => {
                        let since = *w.ready_since.get_or_insert_with(Instant::now);
                        // Waiting for the draft is not timing out, for as long as that takes.
                        w.deadline = w.deadline.max(since + draft_wait() + scaled(2000));
                        since
                    }
                    _ => return,
                };
                match self.draft_restored() {
                    None if since.elapsed() < draft_wait() => return,
                    Some(true) => log("draft put back"),
                    _ => {
                        // The mod or extension couldn't: paste it, newlines as
                        // newlines (bracketed paste), never as Enter.
                        log("draft not put back by the agent; pasting it");
                        let bracketed = self.child().is_some_and(|c| c.parser.screen().bracketed_paste());
                        paste = Some(draft::paste(d, bracketed));
                    }
                }
                self.draft = None;
                let _ = std::fs::remove_file(draft::in_path(self.me));
            }
            log(&format!("ready after {:.2}s", elapsed.as_secs_f64()));
            self.finish_waking(true, paste);
            return;
        }
        if reveal {
            self.reveal();
        }
        // Up and on screen past the timeout, but not at the prompt it resumed
        // (another conversation, a screen it doesn't report): it is awake, and
        // its own reports take over. Held keys are never typed into it.
        // A wrapped program that came up reporting another command (or none)
        // is not where the keys were typed for: show it, and don't wait the
        // whole timeout. Until then an exit is still a failed wake, which
        // keeps the keys and the command they were for.
        let elsewhere = self.kind == Agent::Other && matches!(&self.phase, Phase::Waking(w) if w.child.cb().resume.reported && !self.at_resumed_prompt(w));
        if elsewhere && let Phase::Waking(w) = &mut self.phase {
            w.deadline = w.deadline.min(Instant::now() + scaled(3000));
            self.reveal();
        }
        if timed_out && !blocked {
            self.finish_waking(false, None);
        }
    }

    /// Waking is over: Awake with the agent. `at_prompt`: replay the held keys
    /// into it; otherwise they are dropped, with a note where they went.
    fn finish_waking(&mut self, at_prompt: bool, paste: Option<Vec<u8>>) {
        self.reveal();
        let Phase::Waking(w) = std::mem::replace(&mut self.phase, Phase::Gone) else { return };
        let mut child = w.child;
        // From here the running agent's resume command is the one that counts.
        if child.cb().resume.reported {
            self.resume_reporting = true;
            self.resume = child.cb().resume.record.clone();
        } else if matches!(self.kind, Agent::Other | Agent::Pi) {
            self.resume = None; // the old process's word, not this one's
        }
        if at_prompt {
            child.replay.extend(paste);
            child.replay.extend(replay_chunks(&w.held));
            if !w.held.is_empty() {
                self.last_key = now();
                self.last_prompt_key = self.last_key;
            }
        } else {
            // Not typed into whatever is on screen. Kept where the user can
            // get them back: the outer terminal's scrollback, above the agent.
            let text = typed_preview(&w.held).replace(" ⏎ ", " ");
            let draft = self.draft.take();
            // Never put back later, into whatever it is on by then.
            let _ = std::fs::remove_file(draft::in_path(self.me));
            if !text.trim().is_empty() || draft.is_some() {
                log(&format!("not ready by the timeout; {} held chars and a draft of {} left unsent", text.len(), draft.as_ref().map_or(0, String::len)));
                let mut note = String::from("\r\n[agent-hibernate] not at the resumed prompt in time; not sent:");
                for t in draft.iter().map(String::as_str).chain((!text.trim().is_empty()).then_some(text.as_str())) {
                    note.push_str(&format!("\r\n  {}", printable(t)));
                }
                out(format!("{note}\r\n").as_bytes());
                herdr::notify("agent-hibernate", "not sent after the wake; see the pane");
                child.queue.extend_from_slice(b"\x0c"); // a redraw (Ctrl+L) over the note
            }
        }
        child.step_replay(self.kind == Agent::Claude);
        self.phase = Phase::Awake(child);
        self.woke_at = now();
    }

    /// The latest time the session was in use: a key, the agent's last report
    /// (working, then at rest), pi's own events, the last wake.
    fn last_used(&self) -> f64 {
        let mut t = self.last_key.max(self.woke_at);
        if let Some(c) = self.child() {
            let st = &c.cb().status;
            // Working, and coming to rest after it, are use.
            t = t.max(st.worked_at);
            if st.worked_at > 0.0 {
                t = t.max(st.changed_at);
            }
        }
        if self.kind == Agent::Pi {
            t = t.max(self.pi_seen_event);
        }
        t
    }

    fn tick(&mut self) {
        if !matches!(self.phase, Phase::Awake(_)) {
            self.report_outer();
        }
        match &mut self.phase {
            Phase::Waking(w) => {
                w.child.agent_pid();
                if self.kind == Agent::Claude {
                    Self::note_registry(&mut w.child);
                }
                return;
            }
            Phase::Stopping { child, since, .. } => {
                if since.elapsed() >= kill_grace() {
                    // The agent runs in its own process group under the leader.
                    if let Some(agent) = child.agent {
                        let _ = kill(Pid::from_raw(-agent.as_raw()), Signal::SIGKILL);
                    }
                    let _ = kill(child.leader, Signal::SIGKILL);
                }
                return;
            }
            Phase::Asleep(_) => {
                self.tick_asleep();
                return;
            }
            Phase::Gone => return,
            Phase::Awake(c) => {
                c.agent_pid();
                if self.kind == Agent::Claude {
                    Self::note_registry(c);
                }
                self.status.child_pid = c.agent.map(|p| p.as_raw() as u32);
            }
        }
        self.cfg = Config::load();
        match self.kind {
            Agent::Claude => {
                let hooks = self.hooks();
                match self.child().map(|c| (Self::claude_session_id(c, &hooks), c.registry_seen)) {
                    Some((Some(id), _)) => self.status.session_id = Some(id),
                    // Its own record gone: which conversation is unknown.
                    Some((None, true)) => self.status.session_id = None,
                    _ => {}
                }
            }
            Agent::Pi => {
                let st = self.pi_state();
                self.pi_seen_event = self.pi_seen_event.max(st.last_event);
                if st.session_id.is_some() {
                    self.status.session_id = st.session_id;
                }
            }
            Agent::Agy => self.refresh_agy(),
            Agent::Other => {}
        }
        self.status.title = self.title();
        let used = self.last_used();
        if now() - used >= self.cfg.idle_minutes * 60.0 {
            self.try_hibernate(false);
        } else {
            self.status.held_by = None; // checked once idle long enough
        }
        self.status.since = used;
        self.status.save();
        self.report_outer();
    }

    /// Tell the terminal we run in how to bring this session back, when that
    /// changed. Between the agent's writes, never inside an escape sequence
    /// it is in the middle of.
    fn report_outer(&mut self) {
        if self.outer_token.is_none() {
            return;
        }
        let want = self.outer_command();
        if want == self.outer_sent {
            self.outer_due = None;
            return;
        }
        // Wait for a pause in the agent's output, but not forever.
        let due = *self.outer_due.get_or_insert_with(|| Instant::now() + scaled(5000));
        if self.last_output.elapsed() < Duration::from_millis(200) && Instant::now() < due {
            return;
        }
        self.outer_due = None;
        if let Some(token) = &self.outer_token {
            out(&outer_report(token, self.me, want.as_ref()));
        }
        self.outer_sent = want;
    }

    /// The command that brings this session back from a fresh shell: through
    /// the shim, so it comes back under the wrapper.
    fn outer_command(&self) -> Option<proto::Resume> {
        let mut argv = vec![self.name.clone()];
        let mut cwd = Some(self.cwd.clone());
        match self.kind {
            Agent::Other => {
                // Back under the wrapper: `agent-hibernate wrap -- <command>`.
                let r = self.resume.as_ref()?;
                argv = vec![self.exe.clone(), "wrap".into(), "--".into()];
                argv.extend(r.argv.iter().cloned());
                cwd = r.cwd.clone().or(cwd);
            }
            Agent::Pi => {
                // The local plan's checks hold here too (relative flags, dirs).
                let (_, _, flags, plan_cwd) = self.resume_plan()?;
                self.resume.as_ref()?;
                argv.extend(flags);
                cwd = plan_cwd.or(cwd);
            }
            Agent::Claude => {
                let id = self.status.session_id.clone()?;
                // A worktree session resumes in the worktree, which only the
                // conversation knows: not reported.
                let worktree = self.args.iter().any(|a| a == "-w" || a == "--worktree" || a.starts_with("--worktree="));
                let transcript = crate::state::transcript_path(&id)?;
                if worktree {
                    return None;
                }
                let mode = self.claude_mode(&transcript, &id);
                argv.extend(args::for_resume(&self.args, mode.as_deref(), &self.hooks().added_dirs));
                argv.extend(["--resume".to_string(), id]);
            }
            Agent::Agy => {
                let id = self.status.session_id.clone()?;
                // Awake, the mode on screen; otherwise the one it slept in.
                let mode = match &self.phase {
                    Phase::Awake(c) => agy::mode(c.parser.screen()),
                    _ => self.agy_resume.as_ref().and_then(|(_, m)| m.clone()),
                };
                argv.extend(agy::resume_args(&self.args, mode.as_deref()));
                argv.push(format!("--conversation={id}"));
            }
        }
        // Secrets on the command line stay out of the terminal's records.
        if has_secret(&argv) {
            return None;
        }
        Some(proto::Resume { argv, cwd, pid: self.me })
    }

    /// Claude's current permission mode, read from the transcript when it grew.
    fn claude_mode(&self, transcript: &Path, id: &str) -> Option<String> {
        let size = std::fs::metadata(transcript).map(|m| m.len()).unwrap_or(0);
        let mut cache = self.outer_mode.borrow_mut();
        if cache.0 != id || cache.1 != size {
            *cache = (id.to_string(), size, crate::state::last_permission_mode(transcript, id));
        }
        cache.2.clone()
    }

    /// The conversation agy shows follows /resume and /new: look it up now and
    /// then, and fetch the title of a new one.
    fn refresh_agy(&mut self) {
        if let Some(rx) = &self.agy_title_job
            && let Ok((id, t)) = rx.try_recv()
        {
            self.agy_title_job = None;
            if let Some(t) = t.filter(|t| !t.is_empty()) {
                self.agy_title = Some((id, t));
            }
        }
        let every = if self.status.session_id.is_none() { Duration::ZERO } else { Duration::from_secs(30) };
        if self.agy_checked.is_some_and(|t| t.elapsed() < every) {
            return;
        }
        let Some(pid) = self.child().and_then(|c| c.agent) else { return };
        self.agy_checked = Some(Instant::now());
        if let [id] = agy::open_conversations(pid.as_raw() as u32).as_slice() {
            // agy names a conversation a little after it starts; asking runs a
            // second agy, so not more than every few minutes.
            let changed = self.status.session_id.as_deref() != Some(id);
            let untitled = self.agy_title.as_ref().is_none_or(|(t, _)| t != id);
            let due = self.agy_title_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(300));
            if (changed || (untitled && due)) && self.agy_title_job.is_none() {
                self.agy_title_at = Some(Instant::now());
                let (tx, rx) = std::sync::mpsc::channel();
                let (real, id) = (self.real.clone(), id.clone());
                std::thread::spawn(move || {
                    let t = agy::title(&real, &id);
                    let _ = tx.send((id, t));
                });
                self.agy_title_job = Some(rx);
            }
            self.status.session_id = Some(id.clone());
        } else {
            self.status.session_id = None; // none open, or several: unknown
        }
    }

    /// Why the session cannot sleep right now, if anything. Only an agent
    /// that has said it is at rest, with nothing else pending, may sleep.
    fn held_by(&self) -> Option<String> {
        if !self.cfg.enabled {
            return Some("disabled in config".into());
        }
        if self.cfg.excludes(&self.cwd) {
            return Some("excluded directory".into());
        }
        let Phase::Awake(c) = &self.phase else { return Some("not awake".into()) };
        // Keys just typed, or still queued, may not be in the agent's report yet.
        if c.buffered() > 0 || now() - self.last_key < recent_input_secs() {
            return Some("typing".into());
        }
        let Some(agent) = c.agent else {
            return Some(format!("{} not started yet", self.name));
        };
        if let Some(why) = c.cb().status.held_by(&self.name) {
            return Some(why);
        }
        match self.kind {
            Agent::Claude => self.claude_held_by(c, agent),
            Agent::Pi => {
                let st = self.pi_state();
                // The extension's report is this pi's, and newer than the last key.
                if st.pid != agent.as_raw() as u32 {
                    return Some("pi extension not reporting".into());
                }
                if st.polled_at < self.last_key || st.polled_at == 0.0 {
                    return Some("typing".into());
                }
                if now() - st.polled_at > SIDECAR_FRESH {
                    return Some("pi editor not reported lately".into());
                }
                if let Some(why) = st.held_by(self.cfg.sleep_with_draft) {
                    return Some(why);
                }
                // pi's own resume command must name the session the extension does.
                if let Some(r) = &self.resume
                    && !pi::same_session(&r.argv, st.session_id.as_deref(), st.session_file.as_deref())
                {
                    return Some("session changed; re-checking".into());
                }
                None
            }
            Agent::Agy => self.agy_held_by(c, agent),
            Agent::Other => {
                if self.resume.is_none() {
                    Some(format!("{} has not reported how to resume it (OSC 7577)", self.name))
                } else if self.resume_plan().is_none() {
                    Some("its resume command can't be run".into())
                } else if self.last_prompt_key.max(c.replayed_text_at) > c.cb().status.worked_at || !c.replay.is_empty() {
                    // Only a turn it started after the last key says the
                    // prompt was sent; otherwise text may sit in it unsent.
                    Some("typed since its last turn".into())
                } else {
                    None
                }
            }
        }
    }

    fn claude_held_by(&self, c: &Child, agent: Pid) -> Option<String> {
        if !self.track_timers {
            return Some("--settings passed; cannot track timers".into());
        }
        let hooks = self.hooks();
        // The hooks report timers and compaction; without them those can't be
        // seen. A report must be this process's, not the one before.
        if hooks.session_starts <= c.starts_before {
            return Some("hooks not reporting".into());
        }
        let Some(id) = Self::claude_session_id(c, &hooks) else {
            return Some("no session id yet".into());
        };
        // What a wake resumes must be what is on screen now.
        if self.status.session_id.as_deref() != Some(id.as_str()) {
            return Some("conversation changed; re-checking".into());
        }
        if crate::state::transcript_path(&id).is_none() {
            return Some("no saved conversation for this session".into());
        }
        let timers = hooks.pending_timers();
        if !timers.is_empty() {
            return Some(timers.join(", "));
        }
        if hooks.compacting(now()) {
            return Some("claude compacting".into());
        }
        // Remote Control reaches the session through this process, from
        // claude.ai or the phone; asleep, it would show as offline.
        if crate::state::claude_registry(agent.as_raw() as u32).is_some_and(|r| r["bridgeSessionId"].is_string()) {
            return Some("Remote Control is on".into());
        }
        // Claude reports idle with a picker or dialog open (/model, /resume):
        // only sleep with its own prompt in view.
        let text = c.screen_text();
        let Some(body) = detect::prompt_box_body(&text).filter(|_| at_prompt(&text)) else {
            return Some("no prompt box on screen".into());
        };
        match draft::ClaudeReport::load(&draft::out_path(self.me)) {
            // The mod's view of the prompt box, newer than the last key.
            // Another conversation's box, or a stale report: not this prompt.
            Some(r) if r.session.as_deref().is_some_and(|s| Some(s) != self.status.session_id.as_deref()) => {
                Some("draft report is for another conversation".into())
            }
            Some(r) if now() - r.at / 1000.0 > SIDECAR_FRESH => Some("prompt not reported lately".into()),
            Some(r) if r.at / 1000.0 >= self.last_key => {
                if r.text.trim().is_empty() {
                    None
                } else if !self.cfg.sleep_with_draft {
                    Some("unsent text in the prompt".into())
                } else {
                    draft::unrestorable(&r.text).map(|why| format!("unsent text in the prompt ({why})"))
                }
            }
            Some(_) => Some("typing".into()), // keys the mod hasn't seen yet
            // No mod (an older Claude, mods off): only a visibly empty box
            // with nothing typed since the last prompt went in.
            None if detect::prompt_is_empty(body) && self.last_key <= hooks.last_submit => None,
            None => Some("unsent text in the prompt".into()),
        }
    }

    /// What agy doesn't report: its conversation, Remote Control, and the
    /// prompt box, read off the screen.
    fn agy_held_by(&self, c: &Child, agent: Pid) -> Option<String> {
        if agy::remote_control(&self.args) {
            return Some("Remote Control is on".into());
        }
        match agy::open_conversations(agent.as_raw() as u32).as_slice() {
            [] => return Some("no saved conversation yet".into()),
            [id] if self.status.session_id.as_deref() != Some(id) => return Some("conversation changed; re-checking".into()),
            [_] => {}
            _ => return Some("several conversations open".into()),
        }
        let screen = c.parser.screen();
        match agy::prompt(screen) {
            None => return Some("agy dialog or picker open".into()),
            Some(agy::Prompt::Unknown) => return Some("unrecognized text in the prompt".into()),
            Some(agy::Prompt::Draft(_)) if !self.cfg.sleep_with_draft => return Some("unsent text in the prompt".into()),
            _ => {}
        }
        if agy::mode(screen).is_none() {
            return Some("permission mode not shown".into());
        }
        None
    }

    /// The draft as last reported: read just before stopping the agent (which
    /// `held_by` checked is newer than the last key), and for pi again once it
    /// exited, from its shutdown report. agy's comes off its screen.
    fn last_draft(&self, screen: Option<&vt100::Screen>) -> Option<String> {
        let text = match self.kind {
            Agent::Claude => draft::ClaudeReport::load(&draft::out_path(self.me))?.text,
            Agent::Pi => self.pi_state().draft_text,
            Agent::Agy => match agy::prompt(screen?)? {
                agy::Prompt::Draft(t) => t,
                _ => return None,
            },
            Agent::Other => return None,
        };
        (!text.trim().is_empty()).then_some(text)
    }

    /// While waking with a draft: put back yet, or given up on (and pasted).
    fn draft_restored(&self) -> Option<bool> {
        let restored = match self.kind {
            Agent::Claude => draft::ClaudeReport::load(&draft::out_path(self.me)).map_or(0.0, |r| r.restored),
            Agent::Pi => self.pi_state().draft_restored,
            Agent::Agy | Agent::Other => -1.0, // no way to put it back: paste it
        };
        (restored != 0.0).then_some(restored > 0.0)
    }

    /// While asleep, compact the conversation when Claude would have, had it
    /// stayed open: one headless `/compact` before the prompt cache expires.
    fn tick_asleep(&mut self) {
        let Phase::Asleep(a) = &mut self.phase else { return };
        if let Some((child, _)) = &mut a.compactor {
            let Ok(Some(exit)) = child.try_wait() else { return };
            log(&format!("compaction finished: {exit}"));
            a.compactor = None; // releases the lock
            if exit.success() {
                a.compacted_at = Some(now());
            }
            self.status.held_by = None;
            self.draw_sleep_screen();
            self.status.save();
            return;
        }
        let Some(plan) = &a.compact_plan else { return };
        let t = now();
        if t < plan.at {
            return;
        }
        self.cfg = Config::load();
        if t > plan.deadline || !self.cfg.compact_while_asleep {
            a.compact_plan = None;
            return;
        }
        let Some(id) = self.status.session_id.clone() else { return };
        // Opened in another terminal meanwhile: it is that claude's to
        // compact. Or it was used there and closed: plan again.
        if crate::state::session_open_elsewhere(&id, None) {
            log("not compacting: the session is open elsewhere");
            a.compact_plan = None;
            return;
        }
        let cwd = match compact::plan(&id, &self.cwd) {
            Some(fresh) if fresh.at <= t => fresh.cwd,
            fresh => {
                a.compact_plan = fresh;
                return;
            }
        };
        // Another session may hold the lock; try again next tick.
        if let Some(running) = compact::start(&self.real, &args::resume_args(&self.args), &id, &cwd) {
            log("compacting");
            a.compactor = Some(running);
            a.compact_plan = None;
            self.status.held_by = Some("compacting".into());
            self.status.save();
        }
    }

    /// Waking or exiting: a compaction still running is abandoned. Claude
    /// writes the compacted conversation only once it has the summary.
    fn stop_compacting(&mut self) {
        let Phase::Asleep(a) = &mut self.phase else { return };
        a.compact_plan = None;
        let Some((mut child, _lock)) = a.compactor.take() else { return };
        let pid = Pid::from_raw(child.id() as i32);
        let _ = kill(Pid::from_raw(-pid.as_raw()), Signal::SIGTERM); // its own session (setsid)
        for _ in 0..40 {
            if child.try_wait().ok().flatten().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = kill(Pid::from_raw(-pid.as_raw()), Signal::SIGKILL);
        let _ = child.wait();
        log("compaction stopped");
        self.status.held_by = None;
    }

    fn try_hibernate(&mut self, forced: bool) {
        if !matches!(self.phase, Phase::Awake(_)) {
            return;
        }
        let why = self.held_by();
        self.status.held_by = why.clone();
        if let Some(why) = why {
            if forced {
                log(&format!("sleep refused: {why}"));
                self.status.refused = Some((now(), why));
                self.status.save();
            }
            return;
        }
        self.draft = if self.cfg.sleep_with_draft { self.last_draft(self.child().map(|c| c.parser.screen())) } else { None };
        match self.kind {
            Agent::Agy => {
                let id = self.status.session_id.clone().unwrap_or_default();
                let mode = self.child().and_then(|c| agy::mode(c.parser.screen()));
                self.agy_resume = Some((id, mode));
            }
            Agent::Pi => {
                let st = self.pi_state();
                let cwd = st.cwd.map(PathBuf::from).unwrap_or_else(|| self.cwd.clone());
                self.pi_resume = st.session_file.map(|f| (f, cwd));
                self.status.session_id = st.session_id.or(self.status.session_id.take());
            }
            Agent::Claude | Agent::Other => {}
        }
        // Nothing to bring it back with: stop here, before the costly part.
        if !self.resume_plan().is_some_and(|(_, _, _, cwd)| cwd.is_none_or(|d| d.is_dir())) {
            self.status.held_by = Some("nothing to resume it with".into());
            if forced {
                self.status.refused = Some((now(), "nothing to resume it with".into()));
            }
            self.draft = None;
            self.status.save();
            return;
        }
        let Some((leader, agent)) = self.child().map(|c| (c.leader, c.agent)) else { return };
        self.status.freed_kb = rss_kb(leader) + agent.map(rss_kb).unwrap_or(0);
        self.status.title = self.title();
        // The steps above take time (agy's title, process lists): look again.
        self.pump_output();
        let plan_ok = self.resume_plan().is_some_and(|(_, _, _, cwd)| cwd.is_none_or(|d| d.is_dir()));
        let why = self.held_by().or_else(|| (!plan_ok).then(|| "nothing to resume it with".to_string()));
        if let Some(why) = why {
            log(&format!("sleep called off: {why}"));
            if forced {
                self.status.refused = Some((now(), why.clone()));
            }
            self.status.held_by = Some(why);
            self.draft = None;
            self.status.save();
            return;
        }
        // The draft as it stands now, after that last look.
        self.draft = if self.cfg.sleep_with_draft { self.last_draft(self.child().map(|c| c.parser.screen())) } else { None };
        match std::mem::replace(&mut self.phase, Phase::Gone) {
            Phase::Awake(child) => {
                let _ = kill(child.leader, Signal::SIGTERM);
                self.phase = Phase::Stopping { child, since: Instant::now(), keys: vec![], wake: false };
                self.status.stopping = true;
                self.status.save();
            }
            other => self.phase = other,
        }
    }

    fn draw_sleep_screen(&self) {
        let title = &printable(&self.status.title);
        let compacted_at = match &self.phase {
            Phase::Asleep(a) => a.compacted_at,
            _ => None,
        };
        let mut s = String::new();
        // Undo the modes the agent left on, then show the cursor and clear.
        s.push_str(RESET_MODES);
        s.push_str("\x1b[2J\x1b[H");
        s.push_str(&format!("\x1b]0;💤 {title}\x07"));
        // A paste that wakes it arrives marked as one, and is replayed as one.
        s.push_str("\x1b[?2004h");
        let since = chrono_like(self.status.since);
        let freed = if self.status.freed_kb > 0 { format!(" · freed {} MB", self.status.freed_kb / 1024) } else { String::new() };
        let cols = winsize().ws_col as usize;
        let session = self.status.session_id.as_deref().map(|id| format!("  session {id}")).unwrap_or_default();
        for line in [
            String::new(),
            format!("  💤  hibernated — {title}"),
            String::new(),
            session,
            format!("  asleep since {since}{freed}"),
            compacted_at.map(|t| format!("  compacted at {}, before the prompt cache expired", chrono_like(t))).unwrap_or_default(),
            String::new(),
        ]
        .into_iter()
        .chain(
            self.draft
                .as_deref()
                .map(|d| {
                    let mut lines = vec!["  unsent draft, back in the prompt on wake:".to_string()];
                    lines.extend(draft::preview(d, cols, 8));
                    lines.push(String::new());
                    lines
                })
                .unwrap_or_default(),
        )
        .chain(["  press any key to resume".to_string()])
        {
            s.extend(line.chars().take(cols));
            s.push_str("\r\n");
        }
        out(s.as_bytes());
    }

    /// Shown while the agent resumes, with what has been typed so far so the
    /// keys visibly land somewhere.
    ///
    /// Herdr reads Claude's state off the screen: a braille spinner title and
    /// a `✻ …` status line count as working, so `herdr agent prompt --wait`
    /// sees activity while the session resumes.
    fn draw_waking_screen(&self) {
        let cols = winsize().ws_col as usize;
        let held = match &self.phase {
            Phase::Waking(w) => typed_preview(&w.held),
            _ => String::new(),
        };
        let mut s = format!("\x1b]0;⠂ {}\x07\x1b[2J\x1b[H\r\n✻ Resuming session…\r\n", printable(&self.status.title));
        if !held.is_empty() {
            // Keep the end of long input in view.
            let room = cols.saturating_sub(4).max(1);
            let skip = held.chars().count().saturating_sub(room);
            s.push_str("\r\n\x1b[2m❯ ");
            s.extend(held.chars().skip(skip));
            s.push_str("\x1b[0m\r\n");
        }
        out(s.as_bytes());
    }

    /// What to run to bring the agent back: program, arguments, directory.
    fn resume_plan(&self) -> Option<(PathBuf, String, Vec<String>, Option<PathBuf>)> {
        match self.kind {
            Agent::Claude => {
                let id = self.status.session_id.clone()?;
                let hooks = self.hooks();
                let mut argv = args::for_resume(&self.args, self.resume_mode.as_deref(), &hooks.added_dirs);
                argv.push("--resume".into());
                // Started in a worktree (--worktree): resume there, not in the repo.
                let worktree = self.args.iter().any(|a| a == "-w" || a == "--worktree" || a.starts_with("--worktree="));
                let cwd = worktree.then(|| crate::state::transcript_path(&id).and_then(|t| compact::last_cwd(&t))).flatten();
                argv.push(id);
                if worktree && cwd.is_none() {
                    return None; // never the repo in place of the worktree
                }
                Some((self.real.clone(), self.name.clone(), argv, cwd))
            }
            Agent::Pi => {
                // The user's flags as before; the session from pi's own report
                // (it follows /new, /resume and forks), else from the extension.
                let flags = pi::resume_args(&self.args);
                let mut argv = flags.clone();
                // From the extension's view: as pi does, not when flags typed in
                // one directory (relative paths) would run in another.
                let fallback = self
                    .pi_resume
                    .as_ref()
                    .filter(|(_, c)| argv.is_empty() || *c == self.cwd)
                    .map(|(f, c)| (vec!["--session".to_string(), f.clone()], Some(c.clone())));
                let reported = self.resume.as_ref().and_then(|r| {
                    let cwd = r.cwd.clone().or_else(|| self.pi_resume.as_ref().map(|(_, c)| c.clone()));
                    // Flags typed here, run in another directory: as pi does, no.
                    if !flags.is_empty() && cwd.as_ref().is_some_and(|c| *c != self.cwd) {
                        return None;
                    }
                    Some((pi::session_args(&r.argv, &pi::without_dirs(&flags, &r.argv))?, cwd))
                });
                // A pi that reports and then clears its command (a session it
                // can't resume) isn't resumed from the extension's view either.
                if self.resume_reporting && reported.is_none() {
                    return None;
                }
                let (session, cwd) = reported.or(fallback)?;
                if let Some(r) = &self.resume {
                    argv = pi::without_dirs(&argv, &r.argv);
                }
                argv.extend(session);
                Some((self.real.clone(), self.name.clone(), argv, cwd))
            }
            Agent::Agy => {
                let (id, mode) = self.agy_resume.clone()?;
                let mut argv = agy::resume_args(&self.args, mode.as_deref());
                argv.push(format!("--conversation={id}"));
                Some((self.real.clone(), self.name.clone(), argv, None))
            }
            Agent::Other => {
                let r = self.resume.as_ref()?;
                let (first, rest) = r.argv.split_first()?;
                Some((self.resolve_program(first)?, first.clone(), rest.to_vec(), r.cwd.clone()))
            }
        }
    }

    /// The program a reported command names. The agent's own name is the
    /// program we started (on PATH it may be a shim leading back to us).
    fn resolve_program(&self, name: &str) -> Option<PathBuf> {
        if name.starts_with('/') {
            // Exactly what it named, if that can run.
            use std::os::unix::fs::PermissionsExt;
            let p = PathBuf::from(name);
            return p.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0).then_some(p);
        }
        // A bare name is looked up on PATH, as the protocol says; our own
        // program if it isn't there (started by path).
        args::which(name).or_else(|| (name == self.name).then(|| self.real.clone()))
    }

    fn wake(&mut self, held: Vec<u8>) {
        let failed = match &self.phase {
            Phase::Asleep(a) => a.failed,
            _ => return,
        };
        self.stop_compacting();
        let Some((program, arg0, argv, cwd)) = self.resume_plan() else {
            log("wake: nothing to resume with");
            self.phase = Phase::Asleep(Asleep::new(held, failed + 1));
            self.draw_sleep_screen();
            out(b"\r\n  could not resume: no command to resume it with\r\n  press a key to try again, Ctrl+C twice to quit\r\n");
            return;
        };
        log(&format!("wake with {} held bytes", held.len()));
        self.stop_compacting();
        self.status.asleep = false;
        self.status.freed_kb = 0;
        let starts_before = self.hooks().session_starts;
        if self.kind == Agent::Pi {
            // The next start in it is the resumed pi's.
            let _ = std::fs::remove_file(PiState::path(self.me));
        }
        match &self.draft {
            Some(d) => draft::write_in(self.me, d),
            None => {
                let _ = std::fs::remove_file(draft::in_path(self.me));
            }
        }
        log(&format!("resume with {program:?} {}", if has_secret(&argv) { "(arguments withheld)".to_string() } else { format!("{argv:?}") }));
        match self.spawn(&program, &arg0, &argv, cwd.as_deref(), true) {
            Ok(child) => {
                self.phase = Phase::Waking(Waking {
                    child,
                    since: Instant::now(),
                    deadline: Instant::now() + ready_timeout(),
                    ready_since: None,
                    checked_at: None,
                    starts_before,
                    held,
                    output: vec![],
                    revealed: false,
                    blocked: false,
                    failed,
                });
                self.draw_waking_screen();
                self.status.since = now();
            }
            Err(e) => {
                log(&format!("resume could not start: {e:#}"));
                self.phase = Phase::Asleep(Asleep::new(held, failed + 1));
                self.status.asleep = true;
                self.draw_sleep_screen();
                out(format!("\r\n  could not resume: {}\r\n  press a key to try again, Ctrl+C twice to quit\r\n", printable(&format!("{e:#}"))).as_bytes());
            }
        }
        self.status.save();
    }
}

/// Claude's own prompt is what is on screen: its box with the `❯` input
/// line, and not the agents panel, which draws a similar box.
fn at_prompt(screen: &str) -> bool {
    !agents_panel_open(screen) && detect::prompt_box_body(screen).is_some_and(|b| b.lines().next().is_some_and(|l| l.trim_start().starts_with('❯')))
}

/// Claude's agents panel, open for a new task: typing there and pressing
/// Enter starts a background agent rather than sending a prompt.
fn agents_panel_open(screen: &str) -> bool {
    let s = screen.to_lowercase();
    s.contains("describe a task for a new session") || (s.contains("enter to return") && s.contains("space to reply"))
}

/// Held keystrokes as text for the resume screen: printable characters,
/// Enter as ⏎, backspace applied, escape sequences (arrows and the like) dropped.
fn typed_preview(data: &[u8]) -> String {
    let mut out = String::new();
    let text = String::from_utf8_lossy(data);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                // A CSI or SS3 sequence runs to its final letter or `~`.
                let mut seq = String::new();
                if let Some(intro) = chars.next() {
                    seq.push(intro);
                    if matches!(intro, '[' | 'O') {
                        for n in chars.by_ref() {
                            seq.push(n);
                            if n.is_ascii_alphabetic() || n == '~' {
                                break;
                            }
                        }
                    }
                }
                if seq == "[13u" || seq == "[13;1u" {
                    out.push_str(" ⏎ ");
                }
            }
            '\r' | '\n' => out.push_str(" ⏎ "),
            '\x7f' | '\x08' => {
                out.pop();
            }
            c if !c.is_control() => out.push(c),
            _ => {}
        }
    }
    out.trim_end().to_string()
}

pub(crate) fn log(msg: &str) {
    if let Some(path) = crate::state::env("LOG") {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path) {
            let _ = writeln!(f, "{:.3} {}", now(), redact(msg));
        }
    }
}

/// A log line without the value of `--api-key` (pi) or similar flags.
fn redact(msg: &str) -> String {
    let re = regex::Regex::new(r#"(?i)("--?(?:api-key|token|password)",\s*")[^"]*"|(--?(?:api-key|token|password)[= ])\S+"#).unwrap();
    re.replace_all(msg, |c: &regex::Captures| match (c.get(1), c.get(2)) {
        (Some(p), _) => format!("{}***\"", p.as_str()),
        (_, Some(p)) => format!("{}***", p.as_str()),
        _ => String::new(),
    })
    .into_owned()
}

/// Local "Oct 23 14:05" without pulling in a date crate.
fn chrono_like(ts: f64) -> String {
    let t = ts as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&t, &mut tm) };
    let mut buf = [0u8; 32];
    let fmt = c"%b %d %H:%M";
    let n = unsafe { libc::strftime(buf.as_mut_ptr() as *mut _, buf.len(), fmt.as_ptr(), &tm) };
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(data: &[u8]) -> Vec<u8> {
        let (_, mut k, p) = split_input(data);
        k.extend(p);
        k
    }

    #[test]
    fn replies_are_not_keystrokes() {
        assert!(keys(b"\x1b[I").is_empty());
        assert!(keys(b"\x1b[O\x1b[I").is_empty());
        assert_eq!(keys(b"\x1b[Ifix"), b"fix");
        assert_eq!(keys(b"\x1b[A"), b"\x1b[A"); // arrow keys still wake
        assert!(keys(b"\x1b[?997;1n").is_empty());
        assert!(keys(b"\x1b]11;rgb:fdfd/f6f6/e3e3\x1b\\").is_empty());
        assert!(keys(b"\x1b]10;rgb:5858/6e6e/7575\x07").is_empty());
        assert!(keys(b"\x1b[?1;2c\x1b[>1;10;0c").is_empty());
        assert_eq!(keys(b"\x1b[?997;1na"), b"a");
        assert_eq!(keys(b"\r"), b"\r");
        assert_eq!(keys(b"\x1b"), b"\x1b");
        // The replies themselves still reach the agent that asked.
        assert_eq!(split_input(b"x\x1b]7501;?\x1b\\y").0, b"\x1b]7501;?\x1b\\");
        // Cursor position and status reports are replies; F3 with a modifier is a key.
        assert!(keys(b"\x1b[24;1R\x1b[0n\x1b[1;1R\x1b[1;40R").is_empty());
        assert_eq!(keys(b"\x1b[1;2R"), b"\x1b[1;2R");
        // A reply cut off at the end of a read is held for the next one.
        let (r, k, p) = split_input(b"a\x1b]11;rgb:00");
        assert!(r.is_empty() && k == b"a" && p == b"\x1b]11;rgb:00");
        let (r, k, p) = split_input(b"\x1b[?1;");
        assert!(r.is_empty() && k.is_empty() && p == b"\x1b[?1;");
    }

    #[test]
    fn held_output_loses_its_queries() {
        assert_eq!(strip_queries(b"a\x1b[cb\x1b]11;?\x07c\x1b[?u\x1b[6n\x1b[31md"), b"abc\x1b[31md");
        assert_eq!(&*strip_status_query(b"x\x1b]7501;?\x1b\\y"), b"xy");
        assert_eq!(&*strip_status_query(b"\x1b]7501;?\x07"), b"");
        assert_eq!(&*strip_status_query(b"\x1b]7501; ? \x1b\\z"), b"z");
        assert_eq!(&*strip_status_query(b"\x1b]7501;state=idle\x07"), b"\x1b]7501;state=idle\x07");
    }

    #[test]
    fn secrets_stay_out_of_reports() {
        let v = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert!(has_secret(&v(&["pi", "--api-key", "x"])));
        assert!(has_secret(&v(&["x", "--token=abc"])));
        assert!(!has_secret(&v(&["claude", "--model", "opus", "--resume", "id"])));
    }

    #[test]
    fn replay_splits_enters() {
        assert_eq!(replay_chunks(b"hi\rthere\x1b[13u"), vec![b"hi".to_vec(), b"\r".to_vec(), b"there".to_vec(), b"\x1b[13u".to_vec()]);
        assert_eq!(replay_chunks(b"abc"), vec![b"abc".to_vec()]);
        // A paste is one chunk, its newlines included.
        assert_eq!(replay_chunks(b"\x1b[200~a\rb\x1b[201~\r"), vec![b"\x1b[200~a\rb\x1b[201~".to_vec(), b"\r".to_vec()]);
    }

    #[test]
    fn previews_typed_input() {
        assert_eq!(typed_preview(b"fix the testx\x7f\r"), "fix the test ⏎");
        assert_eq!(typed_preview(b"hi\x1b[Dthere\x1b[13u"), "hithere ⏎");
        assert_eq!(typed_preview(b"\x1b[A"), "");
    }

    #[test]
    fn detects_the_agents_panel() {
        // As drawn by Claude 2.1.30x when text lands in the panel.
        let panel = "──────\n❯ describe a task for a new session\n──────\n  ⏵⏵ bypass permissions · enter to return · space to reply · ctrl+x to delete · ? for shortcuts";
        assert!(agents_panel_open(panel));
        let prompt = "──────\n❯ fix the redirect\n──────\n  ⏵⏵ bypass permissions on (shift+tab to cycle) · ← 3 agents";
        assert!(!agents_panel_open(prompt));
    }

    #[test]
    fn redacts_keys_in_logs() {
        assert_eq!(redact(r#"resume with ["--api-key", "sk-123", "--session", "f"]"#), r#"resume with ["--api-key", "***", "--session", "f"]"#);
        assert_eq!(redact("pi --api-key=sk-1 x"), "pi --api-key=*** x");
    }

    #[test]
    fn strips_escapes() {
        assert_eq!(strip_escapes("\x1b[31merror:\x1b[0m bad flag\r\n\x1b]0;t\x07ok"), "error: bad flag\nok");
    }

    #[test]
    fn prompt_means_claudes_input_line() {
        let prompt = "hi\n────────\n❯ half typed\n────────\nfooter";
        assert!(at_prompt(prompt));
        let dialog = "x\n────────\n Choose a workspace\n────────\n";
        assert!(!at_prompt(dialog));
        let panel = "────────\n❯ describe a task for a new session\n────────\n";
        assert!(!at_prompt(panel));
    }

    #[test]
    fn reports_reach_the_status_records() {
        let mut p = vt100::Parser::new_with_callbacks(nz(10), nz(40), 0, Cb::default());
        p.process(b"\x1b]7501;?\x1b\\");
        assert!(p.callbacks().queried);
        p.process(b"hello\x1b]7501;state=working:app=claude-code\x07");
        assert!(!p.callbacks().status.resting());
        p.process(b"\x1b]7501;state=idle:app=claude-code\x1b\\");
        assert!(p.callbacks().status.resting());
        let token = p.callbacks().resume.token().to_string();
        p.process(proto::sign(&format!("pid=5:time=1:argv={}", proto::b64("pi")), &token).as_bytes());
        assert_eq!(p.callbacks().resume_reports.len(), 1);
    }

    #[test]
    fn outer_reports_are_signed_and_clear_when_too_long() {
        let r = proto::Resume { argv: vec!["pi".into(), "--session".into(), "x".into()], cwd: Some("/w".into()), pid: 9 };
        let rep = String::from_utf8(outer_report("abcdefghijklmnopqrstuvwxyz", 77, Some(&r))).unwrap();
        assert!(rep.starts_with("\x1b]7577;pid=77:time=") && rep.contains(":argv=cGk=,") && rep.contains(":cwd=L3c=:mac="));
        let long = proto::Resume { argv: vec!["x".repeat(3000)], cwd: None, pid: 9 };
        assert!(String::from_utf8(outer_report("abcdefghijklmnopqrstuvwxyz", 77, Some(&long))).unwrap().contains(":clear=1:mac="));
    }
}
