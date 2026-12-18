//! The wrapper: runs claude on a PTY we own, proxies the terminal, and swaps
//! claude for a ~2 MB sleep screen when the session has been idle long enough.
//!
//!   awake ──idle + guards pass──▶ SIGTERM claude ──exit──▶ asleep
//!     ▲                                                     │
//!     └── ready (SessionStart + quiet) ◀── waking ◀── input or SIGUSR2
//!
//! Input that wakes the session is held and written to claude once it is
//! ready, so nothing typed during the resume is lost.
//!
//! pi runs under the same wrapper. Its state comes from the extension in
//! pi.rs instead of Claude's hooks and screen rules, and it resumes with
//! `pi --session <file>`.
//!
//! agy (the Antigravity CLI) reports its own state over OSC 7501 on the
//! terminal we own; see agy.rs. It resumes with `agy --conversation=<id>`.

use std::hash::{Hash, Hasher};
use std::num::NonZeroU16;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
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

use crate::state::{Config, HookState, Status, now};
use crate::pi::{self, PiState};
use crate::{agy, args, compact, detect, draft, herdr, hook};

nix::ioctl_read_bad!(get_winsize, libc::TIOCGWINSZ, Winsize);
nix::ioctl_write_ptr_bad!(set_winsize, libc::TIOCSWINSZ, Winsize);

const TICK: Duration = Duration::from_millis(1000);
/// How often to check whether a resuming claude is ready.
const WAKE_POLL: Duration = Duration::from_millis(50);
/// Output must be quiet this long after SessionStart before replaying input.
const READY_QUIET: Duration = Duration::from_millis(300);
/// Show claude even though it isn't ready yet, in case it is waiting on a
/// dialog the detection rules don't know.
const REVEAL_AFTER: Duration = Duration::from_secs(8);
/// Give up on replaying held input if claude isn't ready by then.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// Screen changes closer together than this are one burst of activity.
const BURST_GAP: Duration = Duration::from_secs(5);
const KILL_GRACE: Duration = Duration::from_secs(15);
/// Keys typed this recently always keep a session awake: the agent's own
/// report of its prompt may not have caught up with them.
const RECENT_INPUT_SECS: f64 = 3.0;
/// Between replayed text and the Enter after it: Claude takes text and Enter
/// arriving together as a paste, where Enter is a newline.
const REPLAY_ENTER_GAP: Duration = Duration::from_millis(250);
/// Stop reading the terminal while this much waits for the agent.
const QUEUE_LIMIT: usize = 1 << 20;
/// How long a resumed agent has to put the draft back before it is pasted.
const DRAFT_WAIT: Duration = Duration::from_secs(8);
/// Turn off the terminal modes claude may have left on: kitty keyboard,
/// bracketed paste, mouse and focus reporting, alternate screen; show the cursor.
const RESET_MODES: &str = "\x1b[<u\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?1049l\x1b[?25h\x1b[0m";

/// Input the terminal generates on its own: focus in and out. It must not
/// count as a keystroke (or the session wakes when its pane is focused).
fn without_terminal_reports(data: &[u8]) -> Vec<u8> {
    // Replies the terminal sends on its own are not keypresses: focus in/out,
    // light/dark reports (CSI ? 997 ; n n), other CSI ? / CSI > replies
    // (DSR, DA, DECRQM, kitty keyboard flags), and OSC/DCS/APC strings
    // (color queries, XTVERSION). A theme change must not wake every session.
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let rest = &data[i..];
        if rest.starts_with(b"\x1b[I") || rest.starts_with(b"\x1b[O") {
            i += 3;
        } else if rest.len() > 2 && rest[0] == 0x1b && rest[1] == b'[' && (rest[2] == b'?' || rest[2] == b'>') {
            let end = rest[3..].iter().position(|b| (0x40..=0x7e).contains(b));
            i += end.map_or(rest.len(), |e| 3 + e + 1);
        } else if rest.len() > 1 && rest[0] == 0x1b && matches!(rest[1], b']' | b'P' | b'_') {
            let mut j = 2;
            while j < rest.len() && rest[j] != 0x07 && !rest[j..].starts_with(b"\x1b\\") {
                j += 1;
            }
            i += if j >= rest.len() { j } else if rest[j] == 0x07 { j + 1 } else { j + 2 };
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod report_tests {
    use super::without_terminal_reports as f;
    #[test]
    fn drops_reports_keeps_keys() {
        assert!(f(b"\x1b[?997;1n").is_empty());
        assert!(f(b"\x1b[?997;2n\x1b[I").is_empty());
        assert!(f(b"\x1b]11;rgb:fdfd/f6f6/e3e3\x1b\\").is_empty());
        assert!(f(b"\x1b]10;rgb:5858/6e6e/7575\x07").is_empty());
        assert!(f(b"\x1b[?1;2c\x1b[>1;10;0c").is_empty());
        assert_eq!(f(b"\x1b[?997;1na"), b"a");
        assert_eq!(f(b"\x1b[A"), b"\x1b[A");
        assert_eq!(f(b"\r"), b"\r");
        assert_eq!(f(b"\x1b"), b"\x1b");
    }
}

/// Keeps the window title claude sets (OSC 0/2) and the last state agy
/// reported (OSC 7501); vt100 reports both by callback.
#[derive(Default)]
struct TitleCb {
    title: String,
    agy: Option<agy::Report>,
}

impl vt100::Callbacks for TitleCb {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = String::from_utf8_lossy(title).into_owned();
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        if let Some(r) = agy::Report::parse(params) {
            self.agy = Some(r);
        }
    }
}

fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

fn new_parser(ws: &Winsize) -> vt100::Parser<TitleCb> {
    vt100::Parser::new_with_callbacks(nz(ws.ws_row), nz(ws.ws_col), 0, TitleCb::default())
}

/// The program the wrapper runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Pi,
    Agy,
}

impl Agent {
    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Pi => "pi",
            Agent::Agy => "agy",
        }
    }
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

struct Child {
    /// The PTY leader (our direct child).
    pid: Pid,
    /// claude itself, the leader's child; looked up once it exists.
    claude: Option<Pid>,
    master: OwnedFd,
    /// Set once we asked it to exit for hibernation.
    stopping_since: Option<Instant>,
}

struct Waking {
    since: Instant,
    starts_before: u64,
    held_input: Vec<u8>,
    /// claude's output while it starts up and the held input is replayed.
    /// Shown in one go once it is ready, instead of the startup flicker and
    /// the input being retyped.
    output: Vec<u8>,
    /// claude's screen is showing: it wanted something from the user first.
    revealed: bool,
    /// Reached its prompt: from here, exiting is the user quitting.
    ready: bool,
    /// Shown and in use past the timeout, held keys still waiting: exiting
    /// is the user quitting too.
    ready_for_exit: bool,
    /// The agent is showing something that waits on the user (login, trust).
    blocked: bool,
}

pub struct Session {
    agent: Agent,
    real: PathBuf,
    args: Vec<String>,
    exe: String,
    me: u32,
    cwd: PathBuf,
    track_timers: bool,
    orig_termios: Termios,
    parser: vt100::Parser<TitleCb>,
    child: Option<Child>,
    waking: Option<Waking>,
    asleep: bool,
    last_activity: Instant,
    /// `last_activity` before the latest burst of screen changes, and when
    /// the screen last changed.
    prev_activity: Instant,
    last_change: Instant,
    /// The compaction (its PreCompact time) already accounted for.
    compact_seen: f64,
    last_output: Instant,
    screen_hash: u64,
    /// When the user last typed; compared with the last submitted prompt to
    /// tell whether text may be sitting unsent in the prompt box.
    last_input_at: f64,
    status: Status,
    cfg: Config,
    /// While asleep: when to compact the conversation, the compaction
    /// running now (with its lock), and when it finished.
    compact_plan: Option<compact::Plan>,
    compactor: Option<(std::process::Child, std::fs::File)>,
    compacted_at: Option<f64>,
    /// The permission mode to wake in, read when it went to sleep.
    resume_mode: Option<String>,
    /// pi: the session file and working directory to resume, read when it
    /// went to sleep, and the last activity the extension reported.
    pi_resume: Option<(String, PathBuf)>,
    pi_seen_event: f64,
    /// agy: the conversation and permission mode to resume, read when it
    /// went to sleep; the conversation's title; when the open conversation
    /// was last looked up.
    agy_resume: Option<(String, Option<String>)>,
    agy_title: Option<(String, String)>,
    agy_checked: Option<Instant>,
    agy_title_at: Option<Instant>,
    /// Unsent text the prompt held when the session went to sleep: shown on
    /// the sleep screen and put back on wake.
    draft: Option<String>,
    /// Keys typed, or a wake asked for, while the agent was exiting to sleep.
    stopping_input: Vec<u8>,
    wake_when_down: bool,
    /// After a resume that failed: what was typed for it, kept for the next
    /// try; how many failed in a row; Ctrl+C presses on the sleep screen.
    retry_input: Vec<u8>,
    /// Keys for the agent it hasn't taken yet: written as it reads, so a
    /// large paste can't stall the loop while the agent is busy writing.
    to_agent: Vec<u8>,
    /// Held keys being replayed after a wake: each Enter is sent on its own,
    /// a moment after the text before it (see `replay`).
    replay_queue: std::collections::VecDeque<Vec<u8>>,
    replay_next_at: Option<Instant>,
    quit: bool,
    failed_wakes: u32,
    ctrl_c_at: Option<Instant>,
}

static TERMIOS: std::sync::OnceLock<libc::termios> = std::sync::OnceLock::new();

/// Put the outer terminal back as it was: for a panic, which aborts.
fn restore_terminal() {
    out(RESET_MODES.as_bytes());
    if let Some(t) = TERMIOS.get() {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, t) };
    }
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

/// Background Bash/Monitor commands run as `bash -c source
/// .../shell-snapshots/...` under claude; MCP servers do not. `None` when
/// the process list can't be read.
pub(crate) fn has_tool_processes(pid: Pid) -> Option<bool> {
    // -ww: never cut the command line to the terminal width (Linux procps).
    let o = Command::new("ps").args(["-ww", "-A", "-o", "ppid=,args="]).output().ok().filter(|o| o.status.success())?;
    Some(String::from_utf8_lossy(&o.stdout).lines().any(|l| {
        let mut it = l.split_whitespace();
        it.next() == Some(&pid.to_string()) && l.contains("shell-snapshots")
    }))
}

impl Session {
    pub fn new(agent: Agent, real: PathBuf, args: Vec<String>) -> Result<Self> {
        let ws = winsize();
        let exe = std::env::current_exe()?.canonicalize()?.to_string_lossy().into_owned();
        let me = std::process::id();
        let cwd = std::env::current_dir().unwrap_or_default();
        Ok(Self {
            track_timers: agent == Agent::Claude && !args::has_own_settings(&args),
            agent,
            real,
            args,
            exe,
            me,
            orig_termios: termios::tcgetattr(stdin()).context("stdin is not a terminal")?,
            parser: new_parser(&ws),
            child: None,
            waking: None,
            asleep: false,
            last_activity: Instant::now(),
            prev_activity: Instant::now(),
            last_change: Instant::now(),
            compact_seen: 0.0,
            last_output: Instant::now(),
            screen_hash: 0,
            last_input_at: 0.0,
            status: Status {
                pid: me,
                agent: agent.name().into(),
                cwd: cwd.to_string_lossy().into_owned(),
                since: now(),
                herdr_pane: herdr::pane(),
                started: crate::state::process_started(me).unwrap_or_else(now),
                ..Default::default()
            },
            cwd,
            cfg: Config::load(),
            compact_plan: None,
            compactor: None,
            compacted_at: None,
            resume_mode: None,
            pi_resume: None,
            pi_seen_event: 0.0,
            agy_resume: None,
            agy_title: None,
            agy_checked: None,
            agy_title_at: None,
            draft: None,
            stopping_input: vec![],
            wake_when_down: false,
            retry_input: vec![],
            to_agent: vec![],
            replay_queue: Default::default(),
            replay_next_at: None,
            quit: false,
            failed_wakes: 0,
            ctrl_c_at: None,
        })
    }

    fn pi_state(&self) -> PiState {
        PiState::load(&PiState::path(self.me))
    }

    fn hooks(&self) -> HookState {
        HookState::load(&HookState::path(self.me))
    }

    fn raw_mode(&self) {
        let mut raw = self.orig_termios.clone();
        termios::cfmakeraw(&mut raw);
        let _ = termios::tcsetattr(stdin(), SetArg::TCSANOW, &raw);
    }

    fn cooked_mode(&self) {
        let _ = termios::tcsetattr(stdin(), SetArg::TCSANOW, &self.orig_termios);
    }

    fn spawn(&mut self, claude_args: &[String], cwd: Option<&std::path::Path>) -> Result<()> {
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
        match self.agent {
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
            Agent::Agy => {}
        }
        argv.extend_from_slice(claude_args);
        // A report is this process's: never one left by the one before.
        let _ = std::fs::remove_file(draft::out_path(self.me));
        if self.child.is_none() && !self.asleep && self.waking.is_none() {
            // First start: nothing a dead wrapper with this PID left counts.
            crate::state::cleanup(self.me);
        }
        let slave = pty.slave;
        // A leader process owns the PTY session and runs claude beneath it;
        // see leader.rs for why claude cannot lead the session itself.
        let mut cmd = Command::new(&self.exe);
        cmd.arg("__pty-leader")
            .arg(&self.real)
            .args(&argv)
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave.try_clone()?)
            .env("AGENT_HIBERNATE_PID", self.me.to_string())
            .env("AGENT_HIBERNATE_ARG0", self.agent.name());
        if self.agent == Agent::Pi {
            cmd.env(pi::STATE_ENV, PiState::path(self.me));
            // The draft is only for the session it came from.
            match &self.status.session_id {
                Some(id) if self.asleep || self.waking.is_some() => cmd.env(pi::EXPECT_ENV, id),
                _ => cmd.env_remove(pi::EXPECT_ENV),
            };
        }
        if self.agent == Agent::Agy {
            // Report state on our terminal without probing the outer one.
            cmd.env(agy::OSC_ENV, "on");
        }
        cmd.env(draft::OUT_ENV, draft::out_path(self.me)).env_remove(draft::IN_ENV);
        if draft::in_path(self.me).exists() {
            cmd.env(draft::IN_ENV, draft::in_path(self.me));
        }
        if let Some(dir) = cwd.filter(|d| d.is_dir()) {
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
        let child = crate::retry::spawn_now(&mut cmd).with_context(|| format!("starting {}", self.real.display()))?;
        self.to_agent.clear();
        self.replay_queue.clear();
        drop(slave);
        nix::fcntl::fcntl(pty.master.as_raw_fd(), nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK))?;
        self.parser = new_parser(&ws);
        self.child = Some(Child { pid: Pid::from_raw(child.id() as i32), claude: None, master: pty.master, stopping_since: None });
        self.status.child_pid = None;
        Ok(())
    }

    pub fn run(mut self) -> Result<i32> {
        anyhow::ensure!(crate::state::runtime_ok(), "no private runtime directory to keep session state in");
        let signals = Signals::install()?;
        if self.agent == Agent::Claude {
            detect::refresh_in_background();
        }
        let _ = TERMIOS.set(libc::termios::from(self.orig_termios.clone()));
        let default_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_terminal();
            default_hook(info);
        }));
        self.raw_mode();
        let first_args = self.args.clone();
        if let Err(e) = self.spawn(&first_args, None) {
            self.cooked_mode();
            return Err(e);
        }
        let code = self.event_loop(&signals);
        out(RESET_MODES.as_bytes());
        self.cooked_mode();
        crate::state::cleanup(self.me);
        Ok(code)
    }

    fn event_loop(&mut self, signals: &Signals) -> i32 {
        let mut buf = vec![0u8; 64 * 1024];
        let mut last_tick = Instant::now();
        loop {
            let master_fd = self.child.as_ref().map(|c| c.master.as_raw_fd());
            // A full queue for the agent: stop reading the terminal until it drains.
            let queued = self.to_agent.len() + self.replay_queue.iter().map(Vec::len).sum::<usize>()
                + self.waking.as_ref().map_or(0, |w| w.held_input.len()) + self.stopping_input.len();
            // Only while an agent is there to take it; asleep, a key must always wake it.
            let stdin_flags = if queued > QUEUE_LIMIT && self.child.is_some() { PollFlags::empty() } else { PollFlags::POLLIN };
            let mut fds = vec![
                PollFd::new(stdin(), stdin_flags),
                PollFd::new(signals.pipe.as_fd(), PollFlags::POLLIN),
            ];
            if let Some(fd) = master_fd {
                let mut flags = PollFlags::POLLIN;
                if !self.to_agent.is_empty() {
                    flags |= PollFlags::POLLOUT;
                }
                fds.push(PollFd::new(unsafe { BorrowedFd::borrow_raw(fd) }, flags));
            }
            let fast = self.waking.as_ref().is_some_and(|w| !w.revealed || w.since.elapsed() < READY_TIMEOUT) || !self.replay_queue.is_empty();
            let timeout = if fast { WAKE_POLL } else { Duration::from_millis(250) };
            let _ = poll(&mut fds, PollTimeout::from(timeout.as_millis() as u16));
            let ready = |i: usize| fds.get(i).and_then(|f| f.revents()).is_some_and(|r| !r.is_empty());
            let writable = fds.get(2).and_then(|f| f.revents()).is_some_and(|r| r.contains(PollFlags::POLLOUT));
            let (stdin_ready, sig_ready, master_ready) = (ready(0), ready(1), ready(2));
            drop(fds);
            if writable {
                self.flush_to_agent();
            }
            if !self.replay_queue.is_empty() {
                self.step_replay();
            }

            if sig_ready {
                signals.drain();
            }
            if master_ready {
                self.pump_output(&mut buf);
            }
            if stdin_ready {
                match nix::unistd::read(0, &mut buf) {
                    Ok(0) | Err(Errno::EIO) => return self.shutdown(Signal::SIGHUP),
                    Ok(n) => self.on_input(&buf[..n]),
                    Err(_) => {}
                }
            }
            if take(&signals.winch) {
                self.resize();
            }
            if take(&signals.term) {
                return self.shutdown(Signal::SIGTERM);
            }
            if take(&signals.chld)
                && let Some(code) = self.reap() {
                    return code;
                }
            if self.quit {
                return 130;
            }
            if take(&signals.wake_now) {
                if self.asleep {
                    let held = std::mem::take(&mut self.retry_input);
                    self.wake(held);
                } else if self.child.as_ref().is_some_and(|c| c.stopping_since.is_some()) {
                    self.wake_when_down = true;
                }
            }
            if take(&signals.sleep_now) {
                self.try_hibernate(true);
            }
            if self.waking.is_some() {
                self.check_ready();
            }
            if last_tick.elapsed() >= TICK {
                last_tick = Instant::now();
                self.tick();
            }
        }
    }

    fn pump_output(&mut self, buf: &mut [u8]) {
        let Some(child) = &self.child else { return };
        let (fd, stopping) = (child.master.as_raw_fd(), child.stopping_since.is_some());
        loop {
            match nix::unistd::read(fd, buf) {
                Ok(0) | Err(_) => return, // EAGAIN, or EIO once claude exits
                Ok(n) => {
                    self.last_output = Instant::now();
                    if stopping {
                        continue; // claude's goodbye text; the sleep screen replaces it
                    }
                    self.parser.process(&buf[..n]);
                    match &mut self.waking {
                        Some(w) if !w.revealed => w.output.extend_from_slice(&buf[..n]),
                        _ => out(&buf[..n]),
                    }
                }
            }
        }
    }

    /// Stop holding claude's output back: clear the resume screen and show
    /// everything claude drew since it started.
    fn reveal(&mut self) {
        if let Some(w) = &mut self.waking
            && !w.revealed {
                w.revealed = true;
                out(b"\x1b[2J\x1b[H");
                out(&std::mem::take(&mut w.output));
                herdr::mark_awake(self.agent.name());
            }
    }

    fn on_input(&mut self, data: &[u8]) {
        if self.asleep {
            let keys = without_terminal_reports(data);
            if keys.is_empty() {
                return;
            }
            if self.failed_wakes > 0 && keys == b"\x03" {
                // After a failed resume, Ctrl+C twice leaves.
                if self.ctrl_c_at.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
                    self.quit = true;
                    return;
                }
                self.ctrl_c_at = Some(Instant::now());
                out(b"\r\n  press Ctrl+C again to quit (the conversation is saved)\r\n");
                return;
            }
            let mut held = std::mem::take(&mut self.retry_input);
            held.extend_from_slice(&keys);
            self.wake(held);
        } else if let Some(w) = &mut self.waking
            && !w.ready {
            // Held until the agent is at its prompt, even once its screen is
            // shown: a key there would go to whatever it shows first.
            if w.revealed && (w.held_input.is_empty() || w.blocked) {
                // A dialog it shows before the prompt (login, trust) gets the
                // keys; held ones wait for the prompt, which is where they were
                // typed for.
                self.to_agent.extend_from_slice(data);
                self.flush_to_agent();
                self.last_input_at = now();
                return;
            }
            w.held_input.extend_from_slice(data);
            self.draw_waking_screen();
        } else if let Some(child) = &self.child {
            if child.stopping_since.is_none() {
                if self.replay_queue.is_empty() {
                    self.to_agent.extend_from_slice(data);
                } else {
                    self.replay_queue.push_back(data.to_vec()); // after the replay, in order
                }
                self.step_replay();
                self.last_activity = Instant::now();
                self.last_input_at = now();
            } else {
                // Going to sleep: keep the keys; they wake it once it's down.
                self.stopping_input.extend_from_slice(&without_terminal_reports(data));
            }
        }
    }

    /// Write what the agent will take now; the rest waits for POLLOUT.
    fn flush_to_agent(&mut self) {
        let Some(c) = &self.child else {
            self.to_agent.clear();
            return;
        };
        let fd = unsafe { BorrowedFd::borrow_raw(c.master.as_raw_fd()) };
        while !self.to_agent.is_empty() {
            match nix::unistd::write(fd, &self.to_agent) {
                Ok(n) => {
                    self.to_agent.drain(..n);
                }
                Err(Errno::EINTR) => {}
                Err(Errno::EAGAIN) => return,
                Err(_) => {
                    self.to_agent.clear();
                    return;
                }
            }
        }
    }

    fn resize(&mut self) {
        let ws = winsize();
        self.parser.screen_mut().set_size(nz(ws.ws_row), nz(ws.ws_col));
        if let Some(c) = &self.child {
            unsafe {
                let _ = set_winsize(c.master.as_raw_fd(), &ws);
            }
        } else if self.asleep {
            self.draw_sleep_screen();
        }
    }

    /// Returns the exit code when the session is over.
    fn reap(&mut self) -> Option<i32> {
        let child = self.child.as_ref()?;
        let status = waitpid(child.pid, Some(WaitPidFlag::WNOHANG | WaitPidFlag::WUNTRACED)).ok()?;
        match status {
            WaitStatus::Stopped(..) => {
                self.suspend();
                None
            }
            WaitStatus::Exited(_, code) => self.child_gone(code),
            WaitStatus::Signaled(_, sig, _) => self.child_gone(128 + sig as i32),
            _ => None,
        }
    }

    fn child_gone(&mut self, code: i32) -> Option<i32> {
        let mut buf = vec![0u8; 64 * 1024];
        self.pump_output(&mut buf); // flush claude's last words to the terminal
        let hibernating = self.child.as_ref().is_some_and(|c| c.stopping_since.is_some());
        // Exited while resuming, before it was ever ready: the resume failed
        // (a flag it rejects, a conversation it can't open, a crash). Stay
        // asleep with what was typed, show why, and let a key try again.
        let failed_wake = self.waking.as_ref().filter(|w| !w.ready && !w.ready_for_exit).map(|w| (w.held_input.clone(), w.output.clone()));
        // Keys the agent never took: kept for the next wake.
        let mut untaken = std::mem::take(&mut self.to_agent);
        untaken.extend(self.replay_queue.drain(..).flatten());
        self.replay_next_at = None;
        if hibernating && failed_wake.is_none() {
            untaken.extend_from_slice(&self.stopping_input);
            self.stopping_input = untaken;
        }
        self.waking = None;
        self.child = None;
        self.status.child_pid = None;
        if let Some((held, output)) = failed_wake {
            self.failed_wakes += 1;
            log(&format!("resume exited with {code} before it was ready (attempt {})", self.failed_wakes));
            self.asleep = true;
            self.status.asleep = true;
            self.retry_input = held;
            self.draw_sleep_screen();
            let why = String::from_utf8_lossy(&output);
            let why: Vec<String> = strip_escapes(&why).lines().map(str::trim).filter(|l| !l.is_empty()).map(printable).collect();
            let mut msg = format!("\r\n  the resume exited ({code}) before it was ready");
            for l in why.iter().rev().take(4).rev() {
                msg.push_str(&format!("\r\n  │ {}", l.chars().take(winsize().ws_col.saturating_sub(6) as usize).collect::<String>()));
            }
            msg.push_str("\r\n  press a key to try again, Ctrl+C twice to quit\r\n");
            out(msg.as_bytes());
            self.status.save();
            return None;
        }
        self.reveal();
        if !hibernating {
            return Some(code); // the user quit claude
        }
        self.asleep = true;
        self.status.asleep = true;
        self.status.since = now();
        self.compacted_at = None;
        let id = self.status.session_id.clone().unwrap_or_default();
        if self.agent == Agent::Pi && self.cfg.sleep_with_draft {
            self.draft = self.last_draft().or(self.draft.take());
        }
        if let Some(d) = &self.draft {
            log(&format!("asleep with a draft of {} chars", d.len()));
        }
        if self.agent == Agent::Claude {
            self.resume_mode = crate::state::transcript_path(&id).and_then(|t| crate::state::last_permission_mode(&t, &id));
            self.compact_plan = compact::plan(&id, &self.cwd);
            if let Some(p) = &self.compact_plan {
                log(&format!("will compact {} tokens in {:.0}s", p.tokens, p.at - now()));
            }
        }
        self.draw_sleep_screen();
        herdr::mark_asleep(self.agent.name());
        self.status.save();
        let keys = std::mem::take(&mut self.stopping_input);
        let asked = std::mem::take(&mut self.wake_when_down);
        if !keys.is_empty() || asked {
            self.wake(keys);
        }
        None
    }

    /// Claude handled Ctrl+Z and stopped, so the PTY leader stopped. Stop too
    /// so the shell gets the terminal back; on `fg`, resume claude.
    fn suspend(&mut self) {
        self.cooked_mode();
        let _ = kill(Pid::from_raw(0), Signal::SIGSTOP); // our process group
        // Continued by `fg`.
        self.raw_mode();
        self.last_activity = Instant::now();
        self.resize();
        if let Some(c) = &self.child {
            let _ = kill(c.pid, Signal::SIGCONT);
            // Nudge a full redraw: claude repaints on a size change.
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
        let Some(pid) = self.child.as_ref().map(|c| c.pid) else { return 128 + sig as i32 };
        self.reveal();
        let _ = kill(pid, sig);
        let mut buf = vec![0u8; 64 * 1024];
        let deadline = Instant::now() + KILL_GRACE;
        while Instant::now() < deadline {
            // Pass claude's cleanup output through so it can restore the terminal.
            self.pump_output(&mut buf);
            match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) => std::thread::sleep(Duration::from_millis(50)),
                _ => {
                    self.pump_output(&mut buf);
                    return 128 + sig as i32;
                }
            }
        }
        if let Some(agent) = self.child.as_ref().and_then(|c| c.claude).or_else(|| child_of(pid)) {
            let _ = kill(Pid::from_raw(-agent.as_raw()), Signal::SIGKILL);
        }
        let _ = kill(pid, Signal::SIGKILL);
        let _ = waitpid(pid, None);
        128 + sig as i32
    }

    /// The visible screen as plain text, the input herdr's rules expect.
    fn screen_text(&self) -> String {
        let s = self.parser.screen();
        s.rows(0, s.size().1.get()).map(|r| r.trim_end().to_string()).collect::<Vec<_>>().join("\n")
    }

    fn detect(&self) -> detect::Detection {
        detect::claude().detect(&self.screen_text(), &self.parser.callbacks().title)
    }

    fn title(&self) -> String {
        if self.agent == Agent::Agy {
            let id = self.status.session_id.clone().unwrap_or_default();
            return match &self.agy_title {
                Some((tid, t)) if *tid == id => t.clone(),
                _ => id,
            };
        }
        if self.agent == Agent::Pi {
            let t = self.pi_state().title.unwrap_or_default();
            return if t.is_empty() { self.status.session_id.clone().unwrap_or_default() } else { t };
        }
        let t = self.parser.callbacks().title.trim();
        // Drop claude's status glyph (spinner, ✳) before the session title.
        let t = t.trim_start_matches(|c: char| !c.is_alphanumeric()).trim();
        if t.is_empty() { self.status.session_id.clone().unwrap_or_default() } else { t.to_string() }
    }

    /// While resuming: once claude is ready, replay the held input, then
    /// show the result.
    fn check_ready(&mut self) {
        let Some(w) = &self.waking else { return };
        let (elapsed, starts_before) = (w.since.elapsed(), w.starts_before);
        if self.last_output.elapsed() < READY_QUIET && elapsed < READY_TIMEOUT {
            return;
        }
        if elapsed >= READY_TIMEOUT && self.waking.as_ref().is_some_and(|w| w.revealed) && self.last_output.elapsed() < READY_QUIET {
            return; // shown and still drawing
        }
        let (ready, state) = match self.agent {
            Agent::Claude => {
                let hooks = self.hooks();
                let started = !self.track_timers || hooks.session_starts > starts_before;
                // On the conversation it was asked to resume.
                let same = self.claude_session_id(&hooks).is_none_or(|id| self.status.session_id.as_deref() == Some(id.as_str()));
                // Ready once claude has drawn its prompt box and is not busy. An
                // empty screen also classifies as idle, so the box is required.
                let text = self.screen_text();
                let state = self.detect().state;
                (started && same && state == detect::State::Idle && at_prompt(&text), state)
            }
            Agent::Pi => {
                // The state file was cleared before the resume: a session_start
                // in it is the new pi's, and pi has drawn its editor once quiet.
                let st = self.pi_state();
                let state = if st.dialogs > 0 { detect::State::Blocked } else { detect::State::Unknown };
                // On the session it was asked to resume, not a fresh one.
                let same = self.pi_resume.as_ref().is_none_or(|(f, _)| st.session_file.as_deref() == Some(f.as_str()))
                    && (self.status.session_id.is_none() || st.session_id == self.status.session_id);
                (st.starts > 0 && same && !st.busy && st.dialogs == 0, state)
            }
            Agent::Agy => {
                // The report was cleared before the resume: ready once agy
                // reports idle and its prompt box is drawn.
                let r = self.parser.callbacks().agy.clone().unwrap_or_default();
                let state = if r.state == "blocked" { detect::State::Blocked } else { detect::State::Unknown };
                let pid = self.child.as_ref().and_then(|c| c.claude).map(|p| p.as_raw() as u32);
                let want = self.agy_resume.as_ref().map(|(id, _)| id.clone());
                let same = pid.is_some_and(|p| agy::open_conversations(p).as_slice() == want.as_slice());
                (r.idle() && same && agy::prompt(self.parser.screen()).is_some(), state)
            }
        };
        if ready && self.draft.is_some() {
            // The draft goes back before any held key, so those land after it.
            match self.draft_restored() {
                None if elapsed < DRAFT_WAIT => return,
                Some(true) => log("draft put back"),
                _ => {
                    // The mod or extension couldn't: paste it, newlines as
                    // newlines (bracketed paste), never as Enter.
                    log("draft not put back by the agent; pasting it");
                    let bracketed = self.parser.screen().bracketed_paste();
                    if let Some(d) = &self.draft {
                        let paste = draft::paste(d, bracketed);
                        self.replay_queue.push_back(paste);
                    }
                }
            }
            self.draft = None;
            let _ = std::fs::remove_file(draft::in_path(self.me));
        }
        if ready {
            if let Some(w) = &mut self.waking {
                w.ready = true;
            }
            log(&format!("ready after {:.2}s", elapsed.as_secs_f64()));
            let held = std::mem::take(&mut self.waking.as_mut().unwrap().held_input);
            if !held.is_empty() {
                self.replay(&held);
                self.last_input_at = now();
            } else {
                self.step_replay(); // a pasted draft
            }
            self.finish_waking();
            return;
        }
        if let Some(w) = &mut self.waking {
            w.blocked = state == detect::State::Blocked;
        }
        // A login, trust or other dialog came up first: show it and pass keys
        // through. The held input waits for the prompt box.
        if state == detect::State::Blocked || elapsed >= REVEAL_AFTER {
            if !self.waking.as_ref().is_some_and(|w| w.revealed) {
                log(&format!("revealed after {:.2}s: {} is {state:?}", elapsed.as_secs_f64(), self.agent.name()));
            }
            self.reveal();
        }
        // Never type held keys into whatever is on screen now: they wait
        // until its prompt is up. Past the timeout the agent is on screen and
        // in use; with nothing held, the wake is simply over.
        if elapsed >= READY_TIMEOUT && !self.waking.as_ref().is_some_and(|w| w.blocked) {
            // Up and on screen, but not at the prompt it resumed (another
            // conversation, a screen the rules don't know): it is awake, and
            // its own checks take over. Held keys are never typed into it;
            // they are put in the agent's view as text, not submitted.
            let held = self.waking.as_mut().map(|w| std::mem::take(&mut w.held_input)).unwrap_or_default();
            let text = typed_preview(&held).replace(" ⏎ ", " ");
            if !text.trim().is_empty() {
                log(&format!("not ready by the timeout; held keys left unsent: {text:?}"));
                herdr::notify("agent-hibernate", &format!("not sent after the wake: {text}"));
            }
            if self.draft.take().is_some() {
                log(&format!("not ready by the timeout; the draft is left in {}", draft::in_path(self.me).display()));
            }
            self.finish_waking();
        }
    }

    fn finish_waking(&mut self) {
        self.reveal();
        self.waking = None;
        self.failed_wakes = 0;
        self.retry_input.clear();
        self.last_activity = Instant::now();
    }

    fn tick(&mut self) {
        if self.waking.is_some() {
            if let Some(c) = &mut self.child
                && c.claude.is_none()
            {
                c.claude = child_of(c.pid);
            }
            return;
        }
        if let Some(c) = &mut self.child
            && let Some(since) = c.stopping_since {
                if since.elapsed() >= KILL_GRACE {
                    // The agent runs in its own process group under the leader.
                    if let Some(agent) = c.claude {
                        let _ = kill(Pid::from_raw(-agent.as_raw()), Signal::SIGKILL);
                    }
                    let _ = kill(c.pid, Signal::SIGKILL);
                }
                return;
            }
        if self.asleep {
            self.tick_asleep();
            return;
        }
        if self.child.is_none() {
            return;
        }
        if let Some(c) = &mut self.child
            && c.claude.is_none()
        {
            c.claude = child_of(c.pid);
            self.status.child_pid = c.claude.map(|p| p.as_raw() as u32);
        }
        if self.agent == Agent::Pi {
            self.tick_pi();
            return;
        }
        if self.agent == Agent::Agy {
            self.tick_agy();
            return;
        }

        // Claude compacting the conversation on its own, as it does to an
        // idle session before the prompt cache expires, is housekeeping, not
        // use: its screen changes don't restart the idle clock. Undo a bump
        // from its first frames if they were drawn before the hook ran.
        let hooks = self.hooks();
        let compacting = hooks.compacting(now());
        if hooks.compact_started > self.compact_seen {
            self.compact_seen = hooks.compact_started;
            let ago = Duration::from_secs_f64((now() - hooks.compact_started).max(0.0));
            let started = Instant::now().checked_sub(ago).unwrap_or_else(Instant::now);
            if self.last_input_at < hooks.compact_started && self.last_activity + BURST_GAP > started {
                self.last_activity = self.prev_activity.min(self.last_activity);
            }
        }
        let mut h = std::collections::hash_map::DefaultHasher::new();
        // The footer under the prompt box (status line, notices) redraws on
        // its own; only the conversation and the prompt count as activity.
        detect::through_prompt_box(&self.parser.screen().contents()).hash(&mut h);
        let hash = h.finish();
        if hash != self.screen_hash {
            self.screen_hash = hash;
            if !compacting {
                if self.last_change.elapsed() >= BURST_GAP {
                    self.prev_activity = self.last_activity;
                }
                self.last_activity = self.last_activity.max(self.last_output);
            }
            self.last_change = Instant::now();
            self.status.held_by = None; // re-evaluated once idle again
        }
        if let Some(id) = self.claude_session_id(&hooks) {
            self.status.session_id = Some(id);
        }
        self.status.title = self.title();
        self.cfg = Config::load();
        let idle = self.last_activity.elapsed().as_secs_f64();
        if idle >= self.cfg.idle_minutes * 60.0 {
            self.try_hibernate(false);
        }
        self.status.since = now() - idle;
        self.status.save();
    }

    /// The conversation this claude shows: Claude's own record for the
    /// process (which follows the agents panel switching conversations
    /// without a SessionStart), else the last SessionStart hook.
    fn claude_session_id(&self, hooks: &HookState) -> Option<String> {
        self.child
            .as_ref()
            .and_then(|c| c.claude)
            .and_then(|p| crate::state::claude_registry(p.as_raw() as u32))
            .and_then(|r| r["sessionId"].as_str().map(str::to_string))
            .or_else(|| hooks.session_id.clone())
    }

    /// Whether a Claude draft keeps the session awake, and why.
    fn claude_draft_hold(&self) -> Option<String> {
        let held = Some("unsent text in the prompt".to_string());
        if !self.cfg.sleep_with_draft {
            return held;
        }
        let Some(report) = draft::ClaudeReport::load(&draft::out_path(self.me)) else {
            return held; // the mod isn't reporting (an older Claude, mods off)
        };
        if report.at / 1000.0 < self.last_input_at {
            return Some("typing".into()); // keys the mod hasn't seen yet
        }
        draft::unrestorable(&report.text).map(|why| format!("unsent text in the prompt ({why})"))
    }

    /// The draft as last reported: read just before stopping the agent
    /// (which held_by checked is newer than the last key), and for pi again
    /// once it exited, from its shutdown report.
    fn last_draft(&self) -> Option<String> {
        let text = match self.agent {
            Agent::Claude => draft::ClaudeReport::load(&draft::out_path(self.me))?.text,
            Agent::Pi => self.pi_state().draft_text,
            Agent::Agy => match agy::prompt(self.parser.screen())? {
                agy::Prompt::Draft(t) => t,
                _ => return None,
            },
        };
        (!text.trim().is_empty()).then_some(text)
    }

    /// While waking with a draft: put back yet, or given up on (and pasted).
    fn draft_restored(&self) -> Option<bool> {
        let restored = match self.agent {
            Agent::Claude => draft::ClaudeReport::load(&draft::out_path(self.me)).map_or(0.0, |r| r.restored),
            Agent::Pi => self.pi_state().draft_restored,
            Agent::Agy => -1.0, // agy has no way to put it back: paste it
        };
        (restored != 0.0).then_some(restored > 0.0)
    }

    /// agy's idle clock runs from the last key typed and the last time it
    /// reported working over OSC 7501.
    /// Screen redraws (spinners, the footer) are not use.
    fn tick_agy(&mut self) {
        // Working is use; waiting on the user is not, but holds it awake
        // (agy_held_by), so `status` shows why.
        let report = self.parser.callbacks().agy.clone().unwrap_or_default();
        if report.state == "working" {
            self.last_activity = Instant::now();
            // Includes waiting on its background tasks and subagents.
            self.status.held_by = Some("agy working".into());
        } else if self.status.held_by.as_deref() == Some("agy working") {
            self.status.held_by = None; // re-evaluated once idle long enough
        }
        // The conversation agy shows follows /resume and /new; look it up
        // now and then, and fetch the title of a new one.
        let every = if self.status.session_id.is_none() { Duration::ZERO } else { Duration::from_secs(30) };
        let stale = self.agy_checked.is_none_or(|t| t.elapsed() >= every);
        if let Some(pid) = self.child.as_ref().and_then(|c| c.claude)
            && stale
        {
            self.agy_checked = Some(Instant::now());
            if let [id] = agy::open_conversations(pid.as_raw() as u32).as_slice() {
                // agy names a conversation a little after it starts; asking
                // runs a second agy, so not more than every few minutes.
                let changed = self.status.session_id.as_deref() != Some(id);
                let untitled = self.agy_title.as_ref().is_none_or(|(t, _)| t != id);
                let due = self.agy_title_at.is_none_or(|t| t.elapsed() >= Duration::from_secs(300));
                if changed || (untitled && due) {
                    self.agy_title_at = Some(Instant::now());
                    let t = agy::title(&self.real, id).unwrap_or_default();
                    self.agy_title = (!t.is_empty()).then(|| (id.clone(), t));
                }
                self.status.session_id = Some(id.clone());
            }
        }
        self.status.title = self.title();
        self.cfg = Config::load();
        let idle = self.last_activity.elapsed().as_secs_f64();
        if idle >= self.cfg.idle_minutes * 60.0 {
            self.try_hibernate(false);
        }
        self.status.since = now() - idle;
        self.status.save();
    }

    /// Why agy must stay awake, from its reports, process tree and screen.
    fn agy_held_by(&self) -> Option<String> {
        let Some(pid) = self.child.as_ref().and_then(|c| c.claude).map(|p| p.as_raw() as u32) else {
            return Some("agy not started yet".into());
        };
        let report = self.parser.callbacks().agy.clone();
        let Some(report) = report else {
            return Some("agy has not reported its state (needs agy 1.4+)".into());
        };
        if !report.idle() {
            return Some(match (report.state.as_str(), report.kind.as_str()) {
                ("blocked", "") => "agy waiting on you".into(),
                ("blocked", k) => format!("agy waiting on you ({k})"),
                (s, _) => format!("agy {s}"),
            });
        }
        if agy::remote_control(&self.args) {
            return Some("Remote Control is on".into());
        }
        let ids = agy::open_conversations(pid);
        match ids.as_slice() {
            [] => return Some("no saved conversation yet".into()),
            [id] if self.status.session_id.as_deref() != Some(id) => return Some("conversation changed; re-checking".into()),
            [_] => {}
            _ => return Some("several conversations open".into()),
        }
        if let Some(w) = agy::tool_processes(pid).first() {
            return Some(format!("running {w}"));
        }
        match agy::prompt(self.parser.screen()) {
            None => return Some("agy dialog or picker open".into()),
            Some(agy::Prompt::Unknown) => return Some("unrecognized text in the prompt".into()),
            Some(agy::Prompt::Draft(_)) if !self.cfg.sleep_with_draft => return Some("unsent text in the prompt".into()),
            _ => {}
        }
        if agy::mode(self.parser.screen()).is_none() {
            return Some("permission mode not shown".into());
        }
        None
    }

    /// pi's idle clock runs from the last key typed and the last thing the
    /// extension reported (a prompt, a run ending, compaction), not from the
    /// screen: pi's footer and prompt-cache refreshes are not use.
    fn tick_pi(&mut self) {
        let st = self.pi_state();
        if st.last_event > self.pi_seen_event {
            self.pi_seen_event = st.last_event;
            let ago = Duration::from_secs_f64((now() - st.last_event).max(0.0));
            let at = Instant::now().checked_sub(ago).unwrap_or_else(Instant::now);
            self.last_activity = self.last_activity.max(at);
            self.status.held_by = None; // re-evaluated once idle again
        }
        if st.busy || st.compacting || st.dialogs > 0 {
            self.last_activity = Instant::now();
        }
        if st.session_id.is_some() {
            self.status.session_id = st.session_id.clone();
        }
        self.status.title = self.title();
        self.cfg = Config::load();
        let idle = self.last_activity.elapsed().as_secs_f64();
        if idle >= self.cfg.idle_minutes * 60.0 {
            self.try_hibernate(false);
        }
        self.status.since = now() - idle;
        self.status.save();
    }

    /// Why the session cannot sleep right now, if anything.
    fn held_by(&self) -> Option<String> {
        if !self.cfg.enabled {
            return Some("disabled in config".into());
        }
        if self.cfg.excludes(&self.cwd) {
            return Some("excluded directory".into());
        }
        // Keys just typed, or still queued, may not have reached the agent's
        // own report yet.
        if !self.to_agent.is_empty() || !self.replay_queue.is_empty() || now() - self.last_input_at < RECENT_INPUT_SECS {
            return Some("typing".into());
        }
        // Not yet known which process is the agent: none of its checks can run.
        let Some(agent_pid) = self.child.as_ref().and_then(|c| c.claude) else {
            return Some(format!("{} not started yet", self.agent.name()));
        };
        if self.agent == Agent::Agy {
            return self.agy_held_by();
        }
        if self.agent == Agent::Pi {
            let st = self.pi_state();
            // A report from before the last key can't vouch for the editor.
            if st.polled_at < self.last_input_at {
                return Some("typing".into());
            }
            if let Some(why) = st.held_by(self.cfg.sleep_with_draft) {
                return Some(why);
            }
            return None;
        }
        if !self.track_timers {
            return Some("--settings passed; cannot track timers".into());
        }
        let hooks = self.hooks();
        // The hooks report timers and compaction; without them those can't be seen.
        if hooks.session_starts == 0 {
            return Some("hooks not reporting".into());
        }
        let Some(id) = self.claude_session_id(&hooks) else {
            return Some("no session id yet".into());
        };
        let id = id.as_str();
        // What a wake resumes must be what is on screen now.
        if self.status.session_id.as_deref() != Some(id) {
            return Some("conversation changed; re-checking".into());
        }
        // Resuming needs the saved conversation; a session can also switch to
        // another one (Claude's agents panel) without a new SessionStart.
        if crate::state::transcript_path(id).is_none() {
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
        if crate::state::claude_registry(agent_pid.as_raw() as u32)
            .is_some_and(|r| r["bridgeSessionId"].is_string())
        {
            return Some("Remote Control is on".into());
        }
        let d = self.detect();
        if d.state != detect::State::Idle {
            let state = format!("{:?}", d.state).to_lowercase();
            return Some(match d.rule {
                Some(rule) => format!("claude {state} ({rule})"),
                None => format!("claude {state}"),
            });
        }
        // An unknown screen also reads as idle: only sleep with the prompt
        // box in view, not under a dialog or panel the rules don't know.
        let text = self.screen_text();
        let Some(body) = detect::prompt_box_body(&text).filter(|_| at_prompt(&text)) else {
            return Some("no prompt box on screen".into());
        };
        // Unless the prompt box is visibly empty, assume a draft is waiting.
        // With the mod's report of the box, newer than the last key, the
        // draft sleeps and comes back with the session.
        if !detect::prompt_is_empty(body) || self.last_input_at > hooks.last_submit {
            let report_empty = draft::ClaudeReport::load(&draft::out_path(self.me))
                .is_some_and(|r| r.at / 1000.0 >= self.last_input_at && r.text.trim().is_empty());
            if !report_empty && let Some(why) = self.claude_draft_hold() {
                return Some(why);
            }
        }
        match has_tool_processes(agent_pid) {
            Some(false) => None,
            Some(true) => Some("background shell".into()),
            None => Some("could not list processes".into()),
        }
    }

    /// While asleep, compact the conversation when Claude would have, had it
    /// stayed open: one headless `/compact` before the prompt cache expires.
    fn tick_asleep(&mut self) {
        if let Some((child, _)) = &mut self.compactor {
            let Ok(Some(exit)) = child.try_wait() else { return };
            log(&format!("compaction finished: {exit}"));
            self.compactor = None; // releases the lock
            self.status.held_by = None;
            if exit.success() {
                self.compacted_at = Some(now());
                self.draw_sleep_screen();
            }
            self.status.save();
            return;
        }
        let Some(plan) = &self.compact_plan else { return };
        let t = now();
        if t < plan.at {
            return;
        }
        self.cfg = Config::load();
        if t > plan.deadline || !self.cfg.compact_while_asleep {
            self.compact_plan = None;
            return;
        }
        let Some(id) = self.status.session_id.clone() else { return };
        // Opened in another terminal meanwhile: it is that claude's to
        // compact. Or it was used there and closed: plan again.
        if crate::state::session_open_elsewhere(&id, None) {
            log("not compacting: the session is open elsewhere");
            self.compact_plan = None;
            return;
        }
        let cwd = match compact::plan(&id, &self.cwd) {
            Some(fresh) if fresh.at <= t => fresh.cwd,
            fresh => {
                self.compact_plan = fresh;
                return;
            }
        };
        // Another session may hold the lock; try again next tick.
        if let Some(running) = compact::start(&self.real, &args::resume_args(&self.args), &id, &cwd) {
            log("compacting");
            self.compactor = Some(running);
            self.compact_plan = None;
            self.status.held_by = Some("compacting".into());
            self.status.save();
        }
    }

    /// Waking or exiting: a compaction still running is abandoned. Claude
    /// writes the compacted conversation only once it has the summary.
    fn stop_compacting(&mut self) {
        let Some((mut child, _lock)) = self.compactor.take() else { return };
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
        if self.asleep || self.waking.is_some() {
            return;
        }
        let Some(child) = &self.child else { return };
        if child.stopping_since.is_some() {
            return;
        }
        self.status.held_by = self.held_by();
        if let Some(why) = &self.status.held_by
            && forced
        {
            log(&format!("sleep refused: {why}"));
        }
        if self.status.held_by.is_some() {
            if forced {
                self.status.refused = Some((now(), self.status.held_by.clone().unwrap_or_default()));
                self.status.save();
            }
            return;
        }
        let pid = child.pid;
        self.status.freed_kb = rss_kb(pid) + child.claude.map(rss_kb).unwrap_or(0);
        self.draft = if self.cfg.sleep_with_draft { self.last_draft() } else { None };
        if self.agent == Agent::Agy {
            let id = self.status.session_id.clone().unwrap_or_default();
            if self.agy_title.as_ref().is_none_or(|(t, _)| *t != id)
                && let Some(t) = agy::title(&self.real, &id)
            {
                self.agy_title = Some((id.clone(), t));
            }
            self.agy_resume = Some((id, agy::mode(self.parser.screen())));
        }
        if self.agent == Agent::Pi {
            let st = self.pi_state();
            let cwd = st.cwd.map(PathBuf::from).unwrap_or_else(|| self.cwd.clone());
            self.pi_resume = st.session_file.map(|f| (f, cwd));
            self.status.session_id = st.session_id.or(self.status.session_id.take());
        }
        self.status.title = self.title();
        // The steps above take time (agy's title, process lists): look again.
        self.pump_output(&mut vec![0u8; 64 * 1024]);
        if let Some(why) = self.held_by() {
            log(&format!("sleep called off: {why}"));
            self.status.held_by = Some(why);
            self.draft = None;
            return;
        }
        if let Some(c) = &mut self.child {
            c.stopping_since = Some(Instant::now());
        }
        let _ = kill(pid, Signal::SIGTERM);
    }

    /// Write input held during a resume. Claude reads text and Enter arriving
    /// in one chunk as a paste, where Enter is a newline rather than submit, so
    /// each Enter goes in its own write after a pause, as if typed.
    ///
    /// Before each Enter, look at the screen: if the text went into Claude's
    /// agents panel instead of the prompt (keyboard focus can sit on the panel
    /// with nothing on screen showing it), Enter would start a background agent
    /// task. Close the panel and drop the rest rather than submit there.
    fn replay(&mut self, data: &[u8]) {
        let (mut start, mut i) = (0, 0);
        while i < data.len() {
            let Some(enter) = ENTERS.iter().find(|e| data[i..].starts_with(e)) else {
                i += 1;
                continue;
            };
            if start < i {
                self.replay_queue.push_back(data[start..i].to_vec());
            }
            self.replay_queue.push_back(enter.to_vec());
            i += enter.len();
            start = i;
        }
        if start < data.len() {
            self.replay_queue.push_back(data[start..].to_vec());
        }
        self.step_replay();
    }

    /// Feed the replay to the agent without blocking: text goes on the write
    /// queue at once; an Enter waits until the text before it was taken and
    /// a moment has passed, then (Claude) checks focus isn't on the agents
    /// panel, where Enter would start a background task instead.
    fn step_replay(&mut self) {
        while let Some(front) = self.replay_queue.front() {
            if !ENTERS.contains(&front.as_slice()) {
                let chunk = self.replay_queue.pop_front().unwrap_or_default();
                self.to_agent.extend_from_slice(&chunk);
                self.replay_next_at = Some(Instant::now() + REPLAY_ENTER_GAP);
                continue;
            }
            if !self.to_agent.is_empty() || self.replay_next_at.is_some_and(|t| Instant::now() < t) {
                break; // after the text is in and has been drawn
            }
            if self.agent == Agent::Claude && agents_panel_open(&self.screen_text()) {
                // Close it; keep the rest as text to see, never submitted there.
                self.to_agent.extend_from_slice(b"\x1b");
                let rest: Vec<u8> = self.replay_queue.drain(..).filter(|c| !ENTERS.contains(&c.as_slice())).flatten().collect();
                self.to_agent.extend_from_slice(&rest);
                break;
            }
            let enter = self.replay_queue.pop_front().unwrap_or_default();
            self.to_agent.extend_from_slice(&enter);
            self.replay_next_at = Some(Instant::now() + REPLAY_ENTER_GAP);
        }
        self.flush_to_agent();
    }

    fn draw_sleep_screen(&self) {
        let title = &printable(&self.status.title);
        let mut s = String::new();
        // Undo the modes claude left on: kitty keyboard, bracketed paste,
        // mouse reporting, alternate screen; then show the cursor and clear.
        s.push_str(RESET_MODES);
        s.push_str("\x1b[2J\x1b[H");
        s.push_str(&format!("\x1b]0;💤 {title}\x07"));
        let since = chrono_like(self.status.since);
        let freed = if self.status.freed_kb > 0 { format!(" · freed {} MB", self.status.freed_kb / 1024) } else { String::new() };
        let cols = winsize().ws_col as usize;
        for line in [
            String::new(),
            format!("  💤  hibernated — {title}"),
            String::new(),
            format!("  session {}", self.status.session_id.as_deref().unwrap_or("?")),
            format!("  asleep since {since}{freed}"),
            self.compacted_at.map(|t| format!("  compacted at {}, before the prompt cache expired", chrono_like(t))).unwrap_or_default(),
            String::new(),
        ]
        .into_iter()
        .chain(self.draft.as_deref().map(|d| {
            let mut lines = vec!["  unsent draft, back in the prompt on wake:".to_string()];
            lines.extend(draft::preview(d, cols, 8));
            lines.push(String::new());
            lines
        }).unwrap_or_default())
        .chain(["  press any key to resume".to_string()])
        {
            s.extend(line.chars().take(cols));
            s.push_str("\r\n");
        }
        out(s.as_bytes());
    }

    /// Shown while claude resumes, with what has been typed so far so the
    /// keys visibly land somewhere.
    ///
    /// Herdr reads Claude's state off the screen: a braille spinner title
    /// and a `✻ …` status line count as working, so `herdr agent prompt
    /// --wait` sees activity while the session resumes.
    fn draw_waking_screen(&self) {
        let cols = winsize().ws_col as usize;
        let held = self.waking.as_ref().map(|w| typed_preview(&w.held_input)).unwrap_or_default();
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

    fn wake(&mut self, held_input: Vec<u8>) {
        let Some(id) = self.status.session_id.clone() else { return };
        if (self.agent == Agent::Pi && self.pi_resume.is_none()) || (self.agent == Agent::Agy && self.agy_resume.is_none()) {
            return;
        }
        log(&format!("wake input {:?}", String::from_utf8_lossy(&held_input)));
        self.stop_compacting();
        self.compact_plan = None;
        self.asleep = false;
        self.status.asleep = false;
        self.status.freed_kb = 0;
        let hooks = self.hooks();
        let starts_before = hooks.session_starts;
        let (argv, cwd) = match self.agent {
            Agent::Claude => {
                let mut argv = args::for_resume(&self.args, self.resume_mode.as_deref(), &hooks.added_dirs);
                argv.push("--resume".into());
                // Started in a worktree (--worktree): resume there, not in the repo.
                let worktree = self.args.iter().any(|a| a == "-w" || a == "--worktree" || a.starts_with("--worktree="));
                let cwd = worktree.then(|| crate::state::transcript_path(&id).and_then(|t| compact::last_cwd(&t))).flatten();
                argv.push(id);
                (argv, cwd)
            }
            Agent::Pi => {
                let Some((file, cwd)) = self.pi_resume.clone() else { return };
                // The next session_start in it is the resumed pi's.
                let _ = std::fs::remove_file(PiState::path(self.me));
                let mut argv = pi::resume_args(&self.args);
                argv.push("--session".into());
                argv.push(file);
                (argv, Some(cwd))
            }
            Agent::Agy => {
                let Some((id, mode)) = self.agy_resume.clone() else { return };
                // The next report is the resumed agy's.
                self.parser.callbacks_mut().agy = None;
                self.agy_checked = None;
                let mut argv = agy::resume_args(&self.args, mode.as_deref());
                argv.push(format!("--conversation={id}"));
                (argv, None)
            }
        };
        match &self.draft {
            Some(d) => draft::write_in(self.me, d),
            None => {
                let _ = std::fs::remove_file(draft::in_path(self.me));
            }
        }
        log(&format!("resume with {argv:?}"));
        self.waking = Some(Waking { since: Instant::now(), starts_before, held_input, output: vec![], revealed: false, ready: false, ready_for_exit: false, blocked: false });
        self.draw_waking_screen();
        if let Err(e) = self.spawn(&argv, cwd.as_deref()) {
            if let Some(w) = self.waking.take() {
                self.retry_input = w.held_input;
            }
            self.failed_wakes += 1;
            log(&format!("resume could not start: {e:#}"));
            self.asleep = true;
            self.status.asleep = true;
            self.draw_sleep_screen();
            out(format!("\r\n  could not resume: {}\r\n  press a key to try again, Ctrl+C twice to quit\r\n", printable(&format!("{e:#}"))).as_bytes());
            self.status.save();
            return;
        }
        self.status.since = now();
        self.status.save();
    }
}

/// Claude's own prompt is what is on screen: its box with the `❯` input
/// line, and not the agents panel, which draws a similar box.
fn at_prompt(screen: &str) -> bool {
    !agents_panel_open(screen)
        && detect::prompt_box_body(screen).is_some_and(|b| b.lines().next().is_some_and(|l| l.trim_start().starts_with('❯')))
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

/// Enter as a terminal sends it: CR, or kitty-protocol CSI 13 u.
const ENTERS: &[&[u8]] = &[b"\r", b"\x1b[13u", b"\x1b[13;1u"];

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

    #[test]
    fn focus_reports_are_not_keystrokes() {
        assert!(without_terminal_reports(b"\x1b[I").is_empty());
        assert!(without_terminal_reports(b"\x1b[O\x1b[I").is_empty());
        assert_eq!(without_terminal_reports(b"\x1b[Ifix"), b"fix");
        assert_eq!(without_terminal_reports(b"\x1b[A"), b"\x1b[A"); // arrow keys still wake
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
}
