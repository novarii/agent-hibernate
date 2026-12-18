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
const MAX_BODY: usize = 8192;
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
            // agy before the spec settled on `error`.
            "error" | "failed" => State::Error,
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

/// The status records an agent reported, by id (`""` is the root record).
#[derive(Debug, Default)]
pub struct Statuses {
    records: BTreeMap<String, Record>,
    /// Any report was ever applied: the agent speaks the protocol.
    seen: bool,
    /// When the last report was applied (epoch seconds).
    pub changed_at: f64,
}

fn valid_id(id: &str) -> bool {
    id.split('/').all(|s| (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.+-".contains(&b)))
}

fn valid_value(v: &str) -> bool {
    v.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.,+/=-".contains(&b))
}

/// Standard base64 of UTF-8 text without control characters; padding optional.
fn decode_text(v: &str) -> Option<String> {
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new().with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    let text = String::from_utf8(engine.decode(v).ok()?).ok()?;
    (!text.chars().any(char::is_control)).then_some(text)
}

impl Statuses {
    /// Apply the body of one sequence (what follows `7501;`).
    pub fn apply(&mut self, body: &[u8]) -> StatusEvent {
        if body.len() > MAX_BODY {
            return StatusEvent::Ignored;
        }
        let Ok(body) = std::str::from_utf8(body) else { return StatusEvent::Ignored };
        if body.trim() == "?" {
            return StatusEvent::Query;
        }
        let mut pairs: HashMap<&str, &str> = HashMap::new();
        for pair in body.split(':') {
            // A malformed pair is skipped; the rest still counts.
            let Some((k, v)) = pair.split_once('=') else { continue };
            let (k, v) = (k.trim(), v.trim());
            if k.is_empty() || !k.bytes().all(|b| b.is_ascii_lowercase()) || !valid_value(v) {
                continue;
            }
            pairs.insert(k, v); // the last value wins
        }
        let id = pairs.get("id").copied().unwrap_or("");
        if !id.is_empty() && !valid_id(id) {
            return StatusEvent::Ignored;
        }
        let Some(state) = pairs.get("state").copied() else { return StatusEvent::Ignored };
        let text = |k: &str| match pairs.get(k) {
            None => Some(String::new()),
            Some(v) => decode_text(v),
        };
        // Bad base64 or a control character discards the whole report.
        let Some(msg) = text("msg") else { return StatusEvent::Ignored };
        if text("title").is_none() {
            return StatusEvent::Ignored;
        }
        let before = self.records.clone();
        if state == "clear" {
            if id.is_empty() {
                self.records.clear();
            } else {
                let below = format!("{id}/");
                self.records.retain(|k, _| k != id && !k.starts_with(&below));
            }
        } else {
            let Some(state) = State::parse(state) else { return StatusEvent::Ignored };
            let kind = if state == State::Blocked { pairs.get("kind").copied().unwrap_or("").to_string() } else { String::new() };
            self.records.insert(id.to_string(), Record { state, kind, msg });
        }
        self.seen = true;
        // A repeated report is not news: only a change counts as use.
        if self.records != before {
            self.changed_at = crate::state::now();
        }
        StatusEvent::Applied
    }

    pub fn root(&self) -> Option<&Record> {
        self.records.get("")
    }

    pub fn blocked(&self) -> bool {
        self.records.values().any(|r| r.state == State::Blocked)
    }

    /// Every record rests, and there is a root record to say so.
    pub fn resting(&self) -> bool {
        self.root().is_some() && self.records.values().all(|r| r.state.resting())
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
            .chain(self.records.iter().map(|(k, v)| (k.as_str(), v)))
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
}

/// A fresh token: 32 characters of `[A-Za-z0-9_-]` (192 bits) from the OS.
fn new_token() -> String {
    const SET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
    let mut bytes = [0u8; 32];
    let ok = std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes)).is_ok();
    assert!(ok, "no /dev/urandom for the OSC 7577 token");
    bytes.iter().map(|b| SET[(*b & 63) as usize] as char).collect()
}

impl Default for ResumeState {
    fn default() -> Self {
        Self { token: new_token(), last_time: HashMap::new(), record: None }
    }
}

impl ResumeState {
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Apply the body of one sequence (what follows `7577;`). `owner_ok`
    /// says whether a pid may own a record here (the agent itself).
    pub fn apply(&mut self, body: &[u8], now: i64, owner_ok: impl Fn(u32) -> bool) -> ResumeEvent {
        if body.len() > MAX_BODY {
            return ResumeEvent::Ignored;
        }
        let Ok(body) = std::str::from_utf8(body) else { return ResumeEvent::Ignored };
        let Some((signed, mac)) = body.rsplit_once(":mac=") else { return ResumeEvent::Ignored };
        if mac.len() != 64 || !mac.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            return ResumeEvent::Ignored;
        }
        let want = Sha256::digest(format!("{signed}:{}", self.token).as_bytes());
        let want: String = want.iter().map(|b| format!("{b:02x}")).collect();
        // Compared in full, without an early exit.
        if want.bytes().zip(mac.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) != 0 {
            return ResumeEvent::Ignored;
        }
        let mut pairs: HashMap<&str, &str> = HashMap::new();
        let mut malformed = false;
        for pair in signed.split(':') {
            match pair.split_once('=') {
                Some((k, v)) if !k.is_empty() && k.bytes().all(|b| b.is_ascii_lowercase()) && valid_value(v) => {
                    malformed |= pairs.insert(k, v).is_some(); // a repeated key
                }
                _ => malformed = true,
            }
        }
        let number = |k: &str| pairs.get(k).filter(|v| !v.starts_with('0') && v.bytes().all(|b| b.is_ascii_digit())).and_then(|v| v.parse::<i64>().ok());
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
        let reject = |s: &mut Self, why| {
            if s.record.as_ref().is_some_and(|r| r.pid == pid) {
                s.record = None;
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
        if !owner_ok(pid) {
            return reject(self, "pid is not the agent");
        }
        self.last_time.insert(pid, time);
        match (pairs.get("argv"), pairs.get("clear")) {
            (None, Some(&"1")) => {
                if self.record.as_ref().is_some_and(|r| r.pid == pid) {
                    self.record = None;
                }
                ResumeEvent::Cleared
            }
            (Some(argv), None) => {
                let Some(argv) = argv.split(',').map(decode_text).collect::<Option<Vec<String>>>() else {
                    return reject(self, "bad argv");
                };
                let first = argv.first().map(String::as_str).unwrap_or("");
                let bare = !first.is_empty() && !first.contains('/') && !first.starts_with('-');
                if !(bare || first.starts_with('/')) || argv.len() > 256 {
                    return reject(self, "bad program");
                }
                let cwd = match pairs.get("cwd") {
                    None => None,
                    Some(v) => match decode_text(v).filter(|p| p.starts_with('/')) {
                        Some(p) => Some(PathBuf::from(p)),
                        None => return reject(self, "bad cwd"),
                    },
                };
                self.record = Some(Resume { argv, cwd, pid });
                ResumeEvent::Recorded
            }
            _ => reject(self, "needs exactly one of argv and clear"),
        }
    }
}

/// Sign a report body with a token, as a program does (the fake agent, tests).
pub fn sign(body: &str, token: &str) -> String {
    let mac = Sha256::digest(format!("{body}:{token}").as_bytes());
    let mac: String = mac.iter().map(|b| format!("{b:02x}")).collect();
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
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
        for bad in ["state=sleeping", "kind=permission", "state=working:id=a//b", "state=working:msg=a", "state=working:msg=Cg=="] {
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
        assert_eq!(report(&mut r, &format!("pid=7:time=1001:argv={}", b64("sh")), 1010), ResumeEvent::Rejected("pid is not the agent"));
        assert!(r.record.is_some());
        // A bad report from the owner drops its record.
        assert_eq!(report(&mut r, &format!("pid=42:time=1002:argv={}", b64("./rel")), 1010), ResumeEvent::Rejected("bad program"));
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
        assert!(matches!(report(&mut r, &format!("pid=42:time=1000:time=1000:argv={}", b64("sh")), 1000), ResumeEvent::Rejected(_)));
        assert!(matches!(report(&mut r, &format!("pid=42:time=1001:need=env:argv={}", b64("sh")), 1000), ResumeEvent::Rejected(_)));
    }
}
