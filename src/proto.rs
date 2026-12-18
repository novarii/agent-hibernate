//! The two terminal protocols an agent uses to tell the terminal it runs in
//! (the wrapper's PTY) what it is doing and how to bring it back:
//!
//! - OSC 7501, Program Status: `idle`, `working`, `done`, `blocked`, `error`.
//!   Claude Code, pi and agy report it. The wrapper answers the feature query
//!   (`OSC 7501 ; ? ST`) so they do.
//! - OSC 7577, Program Resume: the command that resumes the program, signed
//!   with a token the terminal puts in `OSC7577_TOKEN`. pi reports it; any
//!   agent that does can run under `agent-hibernate wrap`.
//!
//! Specs: https://www.superlogical.com/rex/docs/build/program-status and
//! .../program-resume. Both are generic terminal protocols.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use base64::Engine;
use sha2::{Digest, Sha256};

/// The feature reply for OSC 7501: every state and kind the spec lists.
pub const STATUS_REPLY: &[u8] = b"\x1b]7501;?\x1b\\";
pub const TOKEN_ENV: &str = "OSC7577_TOKEN";
/// OSC 7501 limits from the spec: whole sequence, records per terminal, id.
const MAX_STATUS: usize = 4096;
const MAX_RECORDS: usize = 256;
const MAX_ID: usize = 128;
const MAX_SEGMENTS: usize = 8;
/// What we accept of an OSC 7577 report (the spec's minimum is 2048).
const MAX_RESUME: usize = 8192;
const MAX_ARGV: usize = 64;
const TIME_WINDOW: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

impl State {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "idle" => State::Idle,
            "working" => State::Working,
            "done" => State::Done,
            "blocked" => State::Blocked,
            "error" => State::Error,
            _ => return None,
        })
    }

    /// Waiting for the user's next instruction, with nothing in flight.
    pub fn resting(self) -> bool {
        matches!(self, State::Idle | State::Done | State::Error)
    }

    pub fn name(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Working => "working",
            State::Done => "done",
            State::Blocked => "blocked",
            State::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub state: State,
    /// With `blocked`: `permission`, `question` or `auth`.
    pub kind: String,
    pub msg: String,
}

/// What an OSC 7501 sequence asked of the terminal.
#[derive(Debug, PartialEq)]
pub enum StatusEvent {
    /// The feature query: reply with [`STATUS_REPLY`].
    Query,
    Applied,
    Ignored,
}

/// The status records an agent reported, by id (`""` is the root record),
/// with when each was last set, for evicting the oldest past the limit.
#[derive(Debug, Default)]
pub struct Statuses {
    records: BTreeMap<String, (Record, u64)>,
    serial: u64,
    /// Any report was ever applied: the agent speaks the protocol.
    seen: bool,
    /// When the records last changed, and when the root record last left
    /// rest for `working` or `blocked`: a turn starting (epoch seconds).
    pub changed_at: f64,
    pub worked_at: f64,
}

fn valid_id(id: &str) -> bool {
    id.len() <= MAX_ID
        && id.split('/').count() <= MAX_SEGMENTS
        && id.split('/').all(|s| {
            (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b))
        })
}

fn valid_value(v: &str) -> bool {
    v.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.,+/=-".contains(&b))
}

/// Standard base64 of UTF-8 text without control characters. Padding is
/// optional, but padding that is there must be right.
fn decode_text(v: &str) -> Option<String> {
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    let mode = if v.ends_with('=') { DecodePaddingMode::RequireCanonical } else { DecodePaddingMode::RequireNone };
    let engine =
        GeneralPurpose::new(&base64::alphabet::STANDARD, GeneralPurposeConfig::new().with_decode_padding_mode(mode));
    let text = String::from_utf8(engine.decode(v).ok()?).ok()?;
    (!text.chars().any(char::is_control)).then_some(text)
}

impl Statuses {
    /// Apply the body of one sequence (what follows `7501;`).
    pub fn apply(&mut self, body: &[u8]) -> StatusEvent {
        // The whole sequence: `ESC ] 7501 ;`, the body, `ESC \`.
        if body.len() + 9 > MAX_STATUS {
            return StatusEvent::Ignored;
        }
        let Ok(body) = std::str::from_utf8(body) else { return StatusEvent::Ignored };
        if body.trim() == "?" {
            return StatusEvent::Query;
        }
        let mut pairs: HashMap<&str, &str> = HashMap::new();
        let mut id = None;
        for pair in body.split(':') {
            let Some((k, v)) = pair.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            if k == "id" {
                id = Some(v); // checked below: a bad id never falls back to the root
            }
            // A key or value past its limit discards the report.
            let limit = match k {
                "msg" => 2732,
                "title" => 256,
                "app" => 32,
                "id" => MAX_ID,
                _ => MAX_STATUS, // unknown keys: only the overall limit
            };
            if k.len() > 16 || v.len() > limit {
                return StatusEvent::Ignored;
            }
            // A malformed pair is skipped; the rest still counts.
            if k.is_empty() || !k.bytes().all(|b| b.is_ascii_lowercase()) || !valid_value(v) {
                continue;
            }
            pairs.insert(k, v); // the last value wins
        }
        let id = match id {
            None => "",
            Some(id) if valid_id(id) => id,
            Some(_) => return StatusEvent::Ignored,
        };
        let Some(state) = pairs.get("state").copied() else { return StatusEvent::Ignored };
        let text = |k: &str| match pairs.get(k) {
            None => Some(String::new()),
            Some(v) => decode_text(v),
        };
        // Bad base64, a control character or too long discards the whole report.
        let Some(msg) = text("msg").filter(|m| m.len() <= 2048) else { return StatusEvent::Ignored };
        if text("title").is_none_or(|t| t.len() > 192) {
            return StatusEvent::Ignored;
        }
        let changed = if state == "clear" {
            let before = self.records.len();
            if id.is_empty() {
                self.records.clear();
            } else {
                let below = format!("{id}/");
                self.records.retain(|k, _| k != id && !k.starts_with(&below));
            }
            self.records.len() != before
        } else {
            let Some(state) = State::parse(state) else { return StatusEvent::Ignored };
            let kind = match pairs.get("kind").copied() {
                Some(k @ ("permission" | "question" | "auth")) if state == State::Blocked => k.to_string(),
                _ => String::new(),
            };
            // The root leaving rest: a turn began, so what was typed was sent.
            // A worker's progress, or a turn that goes on, says nothing of that.
            if id.is_empty() && !state.resting() && self.root().is_none_or(|r| r.state.resting()) {
                self.worked_at = crate::state::now();
            }
            let record = Record { state, kind, msg };
            self.serial += 1;
            let changed = self.records.get(id).is_none_or(|(r, _)| *r != record);
            self.records.insert(id.to_string(), (record, self.serial));
            // The least recently set goes, the root too: without one, no rest.
            if self.records.len() > MAX_RECORDS
                && let Some(oldest) = self.records.iter().min_by_key(|(_, (_, n))| *n).map(|(k, _)| k.clone())
            {
                self.records.remove(&oldest);
            }
            changed
        };
        self.seen = true;
        // A repeated report is not news: only a change counts as use.
        if changed {
            self.changed_at = crate::state::now();
        }
        StatusEvent::Applied
    }

    /// A full reset (RIS) removes every record.
    pub fn reset(&mut self) {
        self.records.clear();
    }

    pub fn root(&self) -> Option<&Record> {
        self.records.get("").map(|(r, _)| r)
    }

    pub fn blocked(&self) -> bool {
        self.records.values().any(|(r, _)| r.state == State::Blocked)
    }

    /// Every record rests, and there is a root record to say so.
    pub fn resting(&self) -> bool {
        self.root().is_some() && self.records.values().all(|(r, _)| r.state.resting())
    }

    /// Why the agent is not at rest by its own report; `None` when it is.
    /// No report at all is not rest: the session stays awake.
    pub fn held_by(&self, name: &str) -> Option<String> {
        if !self.seen {
            return Some(format!("{name} is not reporting its state (OSC 7501)"));
        }
        let Some(root) = self.root() else {
            return Some(format!("{name} has not reported its state yet"));
        };
        let (id, r) = std::iter::once(("", root))
            .chain(self.records.iter().map(|(k, (v, _))| (k.as_str(), v)))
            .find(|(_, r)| !r.state.resting())?;
        let what = if id.is_empty() { name.to_string() } else { format!("{name} ({id})") };
        Some(match (r.state, r.kind.as_str()) {
            (State::Blocked, "") => format!("{what} waiting on you"),
            (State::Blocked, k) => format!("{what} waiting on you ({k})"),
            (s, _) if r.msg.is_empty() => format!("{what} {}", s.name()),
            (s, _) => format!("{what} {}: {}", s.name(), r.msg.chars().take(60).collect::<String>()),
        })
    }
}

/// A resume command an agent reported over OSC 7577.
#[derive(Debug, Clone, PartialEq)]
pub struct Resume {
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub pid: u32,
}

#[derive(Debug, PartialEq)]
pub enum ResumeEvent {
    Recorded,
    Cleared,
    /// Verified but refused: the owner's record is dropped.
    Rejected(&'static str),
    /// Not verified (wrong mac, stale time, cut short): no effect at all.
    Ignored,
}

/// One PTY's side of OSC 7577: the token it gave the agent and the record it holds.
pub struct ResumeState {
    token: String,
    last_time: HashMap<u32, i64>,
    pub record: Option<Resume>,
    /// The agent itself has reported (a command, a clear, or a refused
    /// report that dropped its record): `record` is its word, not a default.
    pub reported: bool,
}

static OUTER_TOKEN: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Take the token of the terminal we run in out of the environment, before
/// any thread or child starts: nothing we start may report to it but us.
pub fn take_outer_token() {
    let token = std::env::var(TOKEN_ENV).ok().filter(|t| {
        (22..=64).contains(&t.len()) && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    });
    // SAFETY: called first thing in main, while single-threaded.
    unsafe { std::env::remove_var(TOKEN_ENV) };
    let _ = OUTER_TOKEN.set(token);
}

/// The outer terminal's token, if it gave us one.
pub fn outer_token() -> Option<String> {
    OUTER_TOKEN.get().cloned().flatten()
}

/// A fresh token: 32 characters of `[A-Za-z0-9_-]` (192 bits) from the OS.
fn new_token() -> String {
    const SET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
    let mut bytes = [0u8; 32];
    let ok =
        std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes)).is_ok();
    assert!(ok, "no /dev/urandom for the OSC 7577 token");
    bytes.iter().map(|b| SET[(*b & 63) as usize] as char).collect()
}

impl Default for ResumeState {
    fn default() -> Self {
        Self { token: new_token(), last_time: HashMap::new(), record: None, reported: false }
    }
}

impl ResumeState {
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Whether a body carries a valid mac for this terminal's token: checked
    /// before anything else, and before a report is kept to apply.
    pub fn verified(&self, body: &[u8]) -> bool {
        self.signed_part(body).is_some()
    }

    /// The body without its mac, if the mac is valid for this token.
    fn signed_part<'a>(&self, body: &'a [u8]) -> Option<&'a str> {
        if body.len() > MAX_RESUME {
            return None;
        }
        let (signed, mac) = std::str::from_utf8(body).ok()?.rsplit_once(":mac=")?;
        if mac.len() != 64 || !mac.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return None;
        }
        let want = hex_mac(signed, &self.token);
        // Compared in full, without an early exit.
        (want.bytes().zip(mac.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0).then_some(signed)
    }

    /// Apply the body of one sequence (what follows `7577;`). `owner_ok`
    /// says whether a pid may own a record here (the agent itself).
    pub fn apply(&mut self, body: &[u8], now: i64, owner_ok: impl Fn(u32) -> bool) -> ResumeEvent {
        let Some(signed) = self.signed_part(body) else { return ResumeEvent::Ignored };
        let mut pairs: HashMap<&str, &str> = HashMap::new();
        let mut malformed = false;
        for pair in signed.split(':') {
            match pair.split_once('=') {
                Some((k, v)) if !k.is_empty() && k.bytes().all(|b| b.is_ascii_lowercase()) && valid_value(v) => {
                    // A repeated key, `mac` included, is malformed.
                    malformed |= pairs.insert(k, v).is_some() || k == "mac";
                }
                _ => malformed = true,
            }
        }
        let number = |k: &str| {
            pairs
                .get(k)
                .filter(|v| !v.starts_with('0') && v.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|v| v.parse::<i64>().ok())
        };
        let Some(time) = number("time") else { return ResumeEvent::Ignored };
        if (time - now).abs() > TIME_WINDOW {
            return ResumeEvent::Ignored;
        }
        let Some(pid) = number("pid").and_then(|p| u32::try_from(p).ok()) else {
            return ResumeEvent::Rejected("no usable pid"); // no owner: nothing to remove
        };
        if self.last_time.get(&pid).is_some_and(|t| time < *t) {
            return ResumeEvent::Ignored; // older than one already accepted
        }
        // Verified: an older report can't come back after this one, even if
        // this one is refused.
        let owner = owner_ok(pid);
        if owner {
            self.last_time.insert(pid, time);
        }
        let reject = |s: &mut Self, why| {
            // The agent's command changed to one we can't take: it has none.
            if owner {
                s.record = None;
                s.reported = true;
            }
            ResumeEvent::Rejected(why)
        };
        if malformed {
            return reject(self, "malformed");
        }
        if let Some(need) = pairs.get("need")
            && need.split(',').any(|k| !matches!(k, "pid" | "time" | "mac" | "argv" | "cwd" | "clear" | "need"))
        {
            return reject(self, "needs a key this terminal lacks");
        }
        if !owner {
            return reject(self, "pid is not the agent");
        }
        self.reported = true;
        let cwd = match pairs.get("cwd") {
            None => None,
            Some(v) => match decode_text(v).filter(|p| p.starts_with('/')) {
                Some(p) => Some(PathBuf::from(p)),
                None => return reject(self, "bad cwd"),
            },
        };
        match (pairs.get("argv"), pairs.get("clear")) {
            (None, Some(&"1")) => {
                self.record = None;
                ResumeEvent::Cleared
            }
            (Some(argv), None) => {
                let Some(argv) = argv.split(',').map(decode_text).collect::<Option<Vec<String>>>() else {
                    return reject(self, "bad argv");
                };
                if !program_ok(&argv) || argv.len() > MAX_ARGV {
                    return reject(self, "bad program");
                }
                self.record = Some(Resume { argv, cwd, pid });
                ResumeEvent::Recorded
            }
            _ => reject(self, "needs exactly one of argv and clear"),
        }
    }
}

/// Whether a command fits OSC 7577: no control characters, a bare name or
/// absolute path first, an absolute directory, within the argument limit.
pub fn reportable(r: &Resume) -> bool {
    let text = |s: &str| !s.chars().any(char::is_control);
    program_ok(&r.argv)
        && r.argv.len() <= MAX_ARGV
        && r.argv.iter().all(|a| text(a))
        && r.cwd.as_ref().is_none_or(|c| c.is_absolute() && text(&c.to_string_lossy()))
}

/// A command's program: a bare name or an absolute path.
fn program_ok(argv: &[String]) -> bool {
    let first = argv.first().map(String::as_str).unwrap_or("");
    let bare = !first.is_empty() && !first.contains('/') && !first.starts_with('-');
    bare || first.starts_with('/')
}

fn hex_mac(body: &str, token: &str) -> String {
    Sha256::digest(format!("{body}:{token}").as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// Sign a report body with a token, as a program does (the fake agent, tests).
pub fn sign(body: &str, token: &str) -> String {
    format!("\x1b]7577;{body}:mac={}\x1b\\", hex_mac(body, token))
}

pub fn b64(s: &str) -> String {
    base64::engine::general_purpose::STANDARD.encode(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(s: &mut Statuses, body: &str) -> StatusEvent {
        s.apply(body.as_bytes())
    }

    #[test]
    fn status_records() {
        let mut s = Statuses::default();
        assert!(s.held_by("x").unwrap().contains("not reporting"));
        assert_eq!(st(&mut s, "?"), StatusEvent::Query);
        assert_eq!(st(&mut s, "state=idle:app=claude-code"), StatusEvent::Applied);
        assert!(s.resting() && s.held_by("x").is_none());
        st(&mut s, &format!("state=working:app=claude-code:msg={}", b64("1 shell still running")));
        assert_eq!(s.held_by("claude").as_deref(), Some("claude working: 1 shell still running"));
        st(&mut s, "state=blocked:kind=permission");
        assert_eq!(s.held_by("claude").as_deref(), Some("claude waiting on you (permission)"));
        assert!(s.blocked());
        // Clear removes every record: no report is not rest.
        st(&mut s, "state=clear");
        assert!(!s.resting() && s.held_by("x").is_some());
        st(&mut s, "state=done");
        assert!(s.resting());
    }

    #[test]
    fn records_are_capped() {
        let mut s = Statuses::default();
        st(&mut s, "state=idle");
        for i in 0..300 {
            st(&mut s, &format!("state=done:id=t{i}"));
        }
        assert!(s.records.len() <= MAX_RECORDS);
        s.reset();
        assert!(s.root().is_none());
    }

    #[test]
    fn child_records_hold_too() {
        let mut s = Statuses::default();
        st(&mut s, "state=idle");
        st(&mut s, "state=working:id=build/test");
        assert_eq!(s.held_by("pi").as_deref(), Some("pi (build/test) working"));
        st(&mut s, "state=clear:id=build");
        assert!(s.resting());
    }

    #[test]
    fn bad_reports_change_nothing() {
        let mut s = Statuses::default();
        st(&mut s, "state=idle");
        let long_title = format!("state=idle:title={}", b64(&"x".repeat(200)));
        for bad in [
            "state=sleeping",
            "kind=permission",
            "state=working:id=a//b",
            "state=working:msg=a",
            "state=working:msg=Cg==",
            "state=idle:id=",
            "state=clear:id=",
            "state=idle:id=bad!",
            "state=failed",
            "state=working:msg=YQ=",
            long_title.as_str(),
            "state=idle:averyveryverylongkey=1",
        ] {
            assert_eq!(st(&mut s, bad), StatusEvent::Ignored, "{bad}");
        }
        assert!(s.resting());
        // A malformed pair is skipped, the report still applies.
        assert_eq!(st(&mut s, "junk:state=working"), StatusEvent::Applied);
        assert!(!s.resting());
    }

    fn report(r: &mut ResumeState, body: &str, now: i64) -> ResumeEvent {
        let signed = sign(body, &r.token.clone());
        let inner = signed.trim_start_matches("\x1b]7577;").trim_end_matches("\x1b\\");
        r.apply(inner.as_bytes(), now, |p| p == 42)
    }

    #[test]
    fn resume_records() {
        let mut r = ResumeState::default();
        assert!(r.token().len() >= 22);
        let argv = [b64("pi"), b64("--session"), b64("abc")].join(",");
        let ok = format!("pid=42:time=1000:argv={argv}:cwd={}", b64("/home/u"));
        assert_eq!(report(&mut r, &ok, 1010), ResumeEvent::Recorded);
        let rec = r.record.clone().unwrap();
        assert_eq!(rec.argv, ["pi", "--session", "abc"]);
        assert_eq!(rec.cwd, Some(PathBuf::from("/home/u")));
        // Stale, from the future, or older than the last: ignored.
        assert_eq!(report(&mut r, "pid=42:time=900:clear=1", 1010), ResumeEvent::Ignored);
        assert_eq!(report(&mut r, "pid=42:time=999:clear=1", 1010), ResumeEvent::Ignored);
        assert!(r.record.is_some());
        // Another process can't own a record; a refused report drops nothing of the agent's.
        assert_eq!(
            report(&mut r, &format!("pid=7:time=1001:argv={}", b64("sh")), 1010),
            ResumeEvent::Rejected("pid is not the agent")
        );
        assert!(r.record.is_some());
        // A bad report from the owner drops its record.
        assert_eq!(
            report(&mut r, &format!("pid=42:time=1002:argv={}", b64("./rel")), 1010),
            ResumeEvent::Rejected("bad program")
        );
        assert!(r.record.is_none());
        assert_eq!(report(&mut r, &ok.replace("1000", "1003"), 1010), ResumeEvent::Recorded);
        assert_eq!(report(&mut r, "pid=42:time=1004:clear=1", 1010), ResumeEvent::Cleared);
        assert!(r.record.is_none());
    }

    #[test]
    fn resume_needs_the_token() {
        let mut r = ResumeState::default();
        let forged = sign(&format!("pid=42:time=1000:argv={}", b64("sh")), "not-the-token-at-all-1234");
        let inner = forged.trim_start_matches("\x1b]7577;").trim_end_matches("\x1b\\");
        assert_eq!(r.apply(inner.as_bytes(), 1000, |_| true), ResumeEvent::Ignored);
        assert_eq!(r.apply(b"pid=42:time=1000:argv=c2g=", 1000, |_| true), ResumeEvent::Ignored);
        assert!(r.record.is_none());
        // Strict: a repeated key or an unknown needed key is refused.
        assert!(matches!(
            report(&mut r, &format!("pid=42:time=1000:time=1000:argv={}", b64("sh")), 1000),
            ResumeEvent::Rejected(_)
        ));
        assert!(matches!(
            report(&mut r, &format!("pid=42:time=1001:need=env:argv={}", b64("sh")), 1000),
            ResumeEvent::Rejected(_)
        ));
        assert!(matches!(
            report(&mut r, &format!("pid=42:time=1002:mac={}:argv={}", "0".repeat(64), b64("sh")), 1000),
            ResumeEvent::Rejected(_)
        ));
        // After a refused report, an older one can't come back.
        assert_eq!(report(&mut r, &format!("pid=42:time=1001:argv={}", b64("sh")), 1000), ResumeEvent::Ignored);
    }
}
