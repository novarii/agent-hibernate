//! The bytes between the terminal, the wrapper and the agent: telling typed
//! keys from the terminal's replies, stripping queries from output, cutting
//! held keys into replay steps, and turning both into plain text.

/// Enter as a terminal sends it: CR, or kitty-protocol CSI 13 u.
pub const ENTERS: &[&[u8]] = &[b"\r", b"\x1b[13u", b"\x1b[13;1u"];

/// Split what the terminal sent into what it generates on its own (focus
/// in/out, replies to queries: CSI ? and CSI > reports, cursor position and
/// status reports, OSC/DCS/APC strings) and the keys the user typed. Replies
/// go to the agent that asked; only keys count as use or wake a sleeping
/// session (a theme change must not wake every session). A sequence cut off
/// at the end comes back as the third part, to finish with the next read.
pub fn split_input(data: &[u8]) -> (Vec<u8>, Vec<u8>, Vec<u8>) {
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
                let Some(n) = csi_len(rest) else {
                    return (replies, keys, rest.to_vec());
                };
                let (params, fin) = (&rest[2..n - 1], rest[n - 1]);
                let reply = rest.starts_with(b"\x1b[I") || rest.starts_with(b"\x1b[O")
                    || params.first().is_some_and(|b| *b == b'?' || *b == b'>')
                    // Cursor position (CSI row;col R) and status (CSI 0 n);
                    // a key with modifiers is CSI 1;mod R (F3), never CSI n;m R
                    // with a row other than 1.
                    || (fin == b'R' && !is_modified_f3(params))
                    || (fin == b'n' && !params.is_empty());
                if !reply {
                    keys.extend_from_slice(&rest[..n]);
                    i += n;
                    continue;
                }
                n
            }
            b']' | b'P' | b'_' => match string_len(rest) {
                Some((_, n)) => n,
                None => return (replies, keys, rest.to_vec()),
            },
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

/// The length of the CSI sequence at the start of `rest` (`ESC [`), to its
/// final byte; `None` while it is cut off.
fn csi_len(rest: &[u8]) -> Option<usize> {
    rest[2..].iter().position(|b| (0x40..=0x7e).contains(b)).map(|end| 3 + end)
}

/// The OSC/DCS/APC string at the start of `rest`: where its body ends, and
/// its length with the terminator (BEL or ST); `None` while it is cut off.
fn string_len(rest: &[u8]) -> Option<(usize, usize)> {
    let mut j = 2;
    while j < rest.len() && rest[j] != 0x07 && !rest[j..].starts_with(b"\x1b\\") {
        j += 1;
    }
    (j < rest.len()).then(|| (j, if rest[j] == 0x07 { j + 1 } else { j + 2 }))
}

/// `CSI 1;<mod> R` with a modifier of 2 to 16 is F3 with Shift, Ctrl or Alt;
/// any other `CSI <row>;<col> R` is a cursor position report.
fn is_modified_f3(params: &[u8]) -> bool {
    params
        .strip_prefix(b"1;")
        .and_then(|m| std::str::from_utf8(m).ok())
        .and_then(|m| m.parse::<u8>().ok())
        .is_some_and(|m| (2..=16).contains(&m))
}

/// The agent's output without its OSC 7501 query, which the wrapper answers.
pub fn strip_status_query(data: &[u8]) -> std::borrow::Cow<'_, [u8]> {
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
pub fn strip_queries(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let rest = &data[i..];
        if rest.starts_with(b"\x1b[")
            && let Some(n) = csi_len(rest)
        {
            let (params, fin) = (&rest[2..n - 1], rest[n - 1]);
            if matches!(fin, b'c' | b'n') || (fin == b'u' && params == b"?") || (fin == b'p' && params.ends_with(b"$"))
            {
                i += n;
                continue;
            }
        } else if rest.starts_with(b"\x1b]")
            && let Some((body_end, n)) = string_len(rest)
            && rest[2..body_end].ends_with(b"?")
        {
            i += n;
            continue;
        }
        out.push(rest[0]);
        i += 1;
    }
    out
}

/// Typed keys as replay chunks: text, then each Enter on its own. A
/// bracketed paste stays whole, newlines and all: it is one paste, never
/// several submitted lines.
pub fn replay_chunks(data: &[u8]) -> Vec<Vec<u8>> {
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

/// Terminal output as plain text: escape sequences removed.
pub fn strip_escapes(s: &str) -> String {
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
pub fn printable(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

/// Held keystrokes as text for the resume screen: printable characters,
/// Enter as ⏎, backspace applied, escape sequences (arrows and the like) dropped.
pub fn typed_preview(data: &[u8]) -> String {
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
    fn replay_splits_enters() {
        assert_eq!(
            replay_chunks(b"hi\rthere\x1b[13u"),
            vec![b"hi".to_vec(), b"\r".to_vec(), b"there".to_vec(), b"\x1b[13u".to_vec()]
        );
        assert_eq!(replay_chunks(b"abc"), vec![b"abc".to_vec()]);
        // A paste is one chunk, its newlines included.
        assert_eq!(
            replay_chunks(b"\x1b[200~a\rb\x1b[201~\r"),
            vec![b"\x1b[200~a\rb\x1b[201~".to_vec(), b"\r".to_vec()]
        );
    }

    #[test]
    fn previews_typed_input() {
        assert_eq!(typed_preview(b"fix the testx\x7f\r"), "fix the test ⏎");
        assert_eq!(typed_preview(b"hi\x1b[Dthere\x1b[13u"), "hithere ⏎");
        assert_eq!(typed_preview(b"\x1b[A"), "");
    }

    #[test]
    fn strips_escapes() {
        assert_eq!(strip_escapes("\x1b[31merror:\x1b[0m bad flag\r\n\x1b]0;t\x07ok"), "error: bad flag\nok");
    }
}
