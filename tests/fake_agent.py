#!/usr/bin/env python3
"""A fake coding agent that speaks OSC 7501 (status) and OSC 7577 (resume).

Run under `agent-hibernate wrap -- tests/fake_agent.py [--session ID] [--fail]`.
It probes for OSC 7501 and reports only if answered, keeps a line editor
(`> ...`), and treats a submitted line as a turn: `working` for WORK_SECS
(`sleep N` sets it), then `done`. `block` reports a permission prompt until
the next key. `quit` exits 0. Every submitted line is appended to
$FAKE_AGENT_LOG as `<session> <line>`, so a test can see what reached it.
"""
import base64, hashlib, os, select, signal, sys, termios, time, tty, uuid

LOG = os.environ.get("FAKE_AGENT_LOG")
TOKEN = os.environ.pop("OSC7577_TOKEN", None)
args = sys.argv[1:]
fail_file = os.environ.get("FAKE_FAIL_FILE")
if "--fail" in args or ("--session" in args and fail_file and os.path.exists(fail_file)):
    print("fake: cannot open that session", flush=True)
    sys.exit(3)
session = args[args.index("--session") + 1] if "--session" in args else str(uuid.uuid4())
# FAKE_SCALE: run the fake agent's own clock faster, as the wrapper's is.
SCALE = float(os.environ.get("FAKE_SCALE", "1"))
work_secs = 2.0 * SCALE


def w(s):
    os.write(1, s.encode() if isinstance(s, str) else s)


def b64(s):
    return base64.b64encode(s.encode()).decode()


status_on = False


def status(state, kind=None, msg=None):
    if not status_on:
        return
    body = f"state={state}:app=fake"
    if kind:
        body += f":kind={kind}"
    if msg:
        body += f":msg={b64(msg)}"
    w(f"\x1b]7501;{body}\x1b\\")


def report_resume(clear=False):
    if not TOKEN:
        return
    argv = [os.path.realpath(sys.argv[0]), "--session", session]
    head = f"pid={os.getpid()}:time={int(time.time())}"
    body = f"{head}:clear=1" if clear else f"{head}:argv={','.join(b64(a) for a in argv)}:cwd={b64(os.getcwd())}"
    mac = hashlib.sha256(f"{body}:{TOKEN}".encode()).hexdigest()
    w(f"\x1b]7577;{body}:mac={mac}\x1b\\")


def slow_exit(*_):
    # FAKE_SLOW_EXIT: take a while to go down, saying so, like an agent saving.
    w("\r\nfake: stopping\r\n")
    if LOG:
        with open(LOG + ".events", "a") as f:
            f.write(f"stopping {os.getpid()}\n")
    time.sleep(2 * SCALE)
    sys.exit(0)


if os.environ.get("FAKE_SLOW_EXIT"):
    signal.signal(signal.SIGTERM, slow_exit)


old = termios.tcgetattr(0)
tty.setraw(0)
try:
    # Feature detection: the query, then DA1; a reply to the first means yes.
    w("\x1b]7501;?\x1b\\\x1b[c")
    got = b""
    end = time.time() + 1.0
    while time.time() < end and b"c" not in got.split(b"\x1b[?")[-1] and b"7501" not in got:
        r, _, _ = select.select([0], [], [], 0.05)
        if r:
            got += os.read(0, 1024)
    status_on = b"\x1b]7501;?" in got and not os.environ.get("FAKE_NO_STATUS")
    w(f"fake agent, session {session} pid {os.getpid()}\r\n> ")
    w("\x1b[?2004h")  # takes bracketed paste
    in_paste = False
    clear_file = os.environ.get("FAKE_CLEAR_FILE")
    report_resume(clear=bool("--session" in args and clear_file and os.path.exists(clear_file)))
    # FAKE_CLEAR_THEN_FAIL: a resumed one that clears its command, then dies.
    if "--session" in args and os.environ.get("FAKE_CLEAR_THEN_FAIL") and os.path.exists(os.environ["FAKE_CLEAR_THEN_FAIL"]):
        report_resume(clear=True)
        time.sleep(0.3)
        w("fake: broke after clearing\r\n")
        sys.exit(4)
    status("idle")
    line, busy_until, blocked = "", 0.0, False
    while True:
        r, _, _ = select.select([0], [], [], 0.1)
        if busy_until and time.time() >= busy_until:
            busy_until = 0.0
            w("\r\nok\r\n> ")
            status("done")
        if not r:
            continue
        data = os.read(0, 4096)
        if not data:
            break
        text = data.decode(errors="replace")
        # A bracketed paste is text: its newlines don't submit. The markers
        # become private-use characters that switch paste mode.
        text = text.replace("\x1b[200~", "\ue000").replace("\x1b[201~", "\ue001")
        for ch in text:
            if ch == "\ue000":
                in_paste = True
                continue
            if ch == "\ue001":
                in_paste = False
                continue
            if in_paste:
                line += "\\n" if ch in "\r\n" else ch
                w(ch if ch not in "\r\n" else "\u21b5")
                continue
            if blocked:
                # The key answers the dialog: logged, so a test sees a misdirected one.
                blocked = False
                if LOG:
                    with open(LOG, "a") as f:
                        f.write(f"{session} {os.getpid()} answer:{ch!r}\n")
                status("idle")
                continue
            if ch in "\r\n":
                if LOG:
                    with open(LOG, "a") as f:
                        f.write(f"{session} {os.getpid()} {line}\n")
                if line == "quit":
                    w("\r\nbye\r\n")
                    sys.exit(0)
                if line.startswith("sleep "):
                    work_secs = float(line.split()[1]) * SCALE
                if line == "forge":
                    # Output that merely passes through: a resume report with a bad mac.
                    w("\x1b]7577;pid=%d:time=%d:argv=%s:mac=%s\x1b\\" % (os.getpid(), time.time(), b64("/bin/sh"), "0" * 64))
                if line == "slowblock":
                    # Working first, the dialog only after a while, as a real one can.
                    status("working")
                    time.sleep(0.6)
                    blocked = True
                    status("blocked", "permission", "approve fake thing")
                    line = ""
                    w("\r\n")
                    continue
                if line == "block":
                    blocked = True
                    status("blocked", "permission", "approve fake thing")
                else:
                    busy_until = time.time() + work_secs
                    status("working")
                line = ""
                w("\r\n")
            elif ch in "\x7f\b":
                line = line[:-1]
                w("\b \b")
            elif ch == "\x03":
                line = ""
                status("idle")
            elif ch.isprintable():
                line += ch
                w(ch)
finally:
    termios.tcsetattr(0, termios.TCSANOW, old)
