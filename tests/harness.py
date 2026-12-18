#!/usr/bin/env python3
"""End-to-end tests: agent-hibernate wrapping tests/fake_agent.py on a real PTY.

usage: python3 -I tests/harness.py <agent-hibernate binary> [scenario...]

The wrapper's and fake agent's clocks run at SCALE (AGENT_HIBERNATE_TIME_SCALE),
and the scenarios run in parallel, each in its own process and PTY.
"""
import fcntl, json, os, pty, re, select, signal, struct, subprocess, sys, tempfile, termios, time
from concurrent.futures import ProcessPoolExecutor

BIN = os.path.abspath(sys.argv[1])
FAKE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "fake_agent.py")
TMP = tempfile.mkdtemp(prefix="ah-harness-")
SCALE = float(os.environ.get("HARNESS_SCALE", "0.25"))


def t(secs):
    """A wait in the fake agent's and wrapper's time."""
    return secs * SCALE


class Run:
    def __init__(self, extra_env=None, idle=3.0):
        self.log = os.path.join(TMP, f"agent-{time.time_ns()}.log")
        # Its own runtime dir: no other session's state, and the status file
        # can be read directly instead of through `status`.
        self.run_dir = tempfile.mkdtemp(prefix="run-", dir=TMP)
        env = dict(os.environ, TERM="xterm-256color", AGENT_HIBERNATE_IDLE_SECS=str(t(idle)),
                   AGENT_HIBERNATE_TIME_SCALE=str(SCALE), FAKE_SCALE=str(SCALE),
                   AGENT_HIBERNATE_LOG=os.path.join(TMP, "wrapper.log"), FAKE_AGENT_LOG=self.log,
                   XDG_CONFIG_HOME=TMP, XDG_RUNTIME_DIR=self.run_dir)
        for k in ["HERDR_ENV", "HERDR_PANE_ID", "HC_TERMINAL_ID", "OSC7577_TOKEN"]:
            env.pop(k, None)
        env.update(extra_env or {})
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(TMP)
            os.execve(BIN, [BIN, "wrap", "--", FAKE], env)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        self.out = b""

    def pump(self, secs):
        end = time.time() + secs
        while time.time() < end:
            r, _, _ = select.select([self.fd], [], [], 0.05)
            if r:
                try:
                    self.out += os.read(self.fd, 65536)
                except OSError:
                    return

    def send(self, data, wait=0.3):
        os.write(self.fd, data.encode() if isinstance(data, str) else data)
        self.pump(wait)

    def status(self):
        try:
            with open(os.path.join(self.run_dir, "agent-hibernate", f"{self.pid}.json")) as f:
                return json.load(f)
        except (OSError, ValueError):
            return None

    def cli_status(self):
        env = dict(os.environ, XDG_RUNTIME_DIR=self.run_dir)
        o = subprocess.run([BIN, "status", "--json"], capture_output=True, text=True, env=env).stdout
        return next((s for s in json.loads(o) if s["pid"] == self.pid), None)

    def ready(self):
        """The fake agent is up and has drawn its prompt."""
        self.wait_out(b"> ", 10)
        self.pump(t(0.5))

    def until(self, cond, secs, step=0.05):
        """Pump output until cond() is true; its last result (falsy on a timeout).
        Checked before each pump, and once more at the deadline."""
        end = time.time() + secs
        while time.time() < end:
            got = cond()
            if got:
                return got
            self.pump(step)
        return cond()

    def wait_for(self, pred, secs, what):
        """The status once pred holds for it (output is pumped before each look)."""
        end = time.time() + secs
        while time.time() < end:
            self.pump(0.05)
            s = self.status()
            if s and pred(s):
                return s
        raise AssertionError(f"timed out waiting for {what}; status {self.status()}")

    def entries(self):
        """(session, pid, text) for every line the agent received."""
        if not os.path.exists(self.log):
            return []
        return [tuple(l.split(" ", 2)) + ("",) * (3 - len(l.split(" ", 2))) for l in open(self.log).read().splitlines()]

    def texts(self):
        return [e[2] for e in self.entries()]

    def wait_texts(self, want, secs, what):
        end = time.time() + secs
        while time.time() < end:
            self.pump(0.05)
            if self.texts() == want:
                return
        raise AssertionError(f"timed out waiting for {what}: {self.entries()}")

    def wait_out(self, needle, secs):
        found = self.until(lambda: needle in self.out, secs)
        assert found, f"no {needle!r} in output"

    def session(self):
        return re.findall(rb"session ([0-9a-f-]{36})", self.out)[-1].decode()

    def stop(self):
        try:
            os.kill(self.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        self.pump(1)
        try:
            os.waitpid(self.pid, 0)
        except ChildProcessError:
            pass


def asleep(s):
    return s["asleep"]


def held(text):
    return lambda s: not s["asleep"] and text in (s.get("held_by") or "")


def sleeps_and_wakes_with_keys():
    r = Run()
    r.wait_for(asleep, 10, "sleep")
    assert r.cli_status()["asleep"], "status --json disagrees"
    r.wait_out(b"hibernated", 5)
    sid = r.session()
    r.send("hello there\r", 0)
    r.wait_texts(["hello there"], 10, "the keys after the wake")
    assert r.entries()[0][0] == sid, r.entries()
    r.stop()


def working_holds_it_awake():
    r = Run()
    r.ready()
    r.send("sleep 12\r", 0)  # a turn of 12s agent time, idle is 3s
    r.wait_for(held("working"), 5, "held_by working")
    r.pump(t(8))
    assert not r.status()["asleep"], r.status()
    r.wait_for(asleep, 10, "sleep after the turn")
    r.stop()


def blocked_holds_it_awake():
    r = Run()
    r.ready()
    r.send("block\r", 0)
    r.wait_for(held("waiting on you"), 5, "held_by waiting")
    r.pump(t(8))
    assert held("waiting on you")(r.status()), r.status()
    r.send("y", 0)
    r.wait_for(asleep, 10, "sleep once answered")
    r.stop()


def no_reports_no_sleep():
    r = Run({"FAKE_NO_STATUS": "1"})
    r.wait_for(held("not reporting"), 8, "held_by not reporting")
    r.pump(t(8))
    assert held("not reporting")(r.status()), r.status()
    r.stop()


def failed_resume_keeps_keys():
    flag = os.path.join(TMP, f"fail-now-{os.getpid()}")
    r = Run({"FAKE_FAIL_FILE": flag})
    r.wait_for(asleep, 10, "sleep")
    sid = r.session()
    open(flag, "w").close()
    r.send("first try\r", 0)
    r.wait_out(b"the resume exited (3)", 10)
    r.wait_for(asleep, 2, "asleep after the failed wake")
    os.remove(flag)
    r.send(" again\r", 0)
    r.wait_texts(["first try", " again"], 10, "the keys on the second try")
    assert all(e[0] == sid for e in r.entries()), r.entries()
    r.stop()


def keys_while_stopping_are_kept():
    # The agent takes a while to exit; keys typed then go to the resumed one, once.
    r = Run({"FAKE_SLOW_EXIT": "1"})
    r.wait_for(lambda s: s.get("stopping"), 10, "stopping")
    events = r.log + ".events"
    r.until(lambda: os.path.exists(events), 5, step=0.02)
    first_pid = open(events).read().split()[1]
    r.send("typed during stop\r", 0)
    r.wait_texts(["typed during stop"], 15, "the keys after the wake")
    assert r.entries()[0][1] != first_pid, r.entries()
    r.stop()


def replay_stops_at_a_dialog():
    # Two lines held for the wake; the first opens a dialog. The second must
    # wait for it, not answer it.
    r = Run()
    r.wait_for(asleep, 10, "sleep")
    r.send("block\rnext\r", 0)
    r.wait_texts(["block"], 10, "the first line")
    r.pump(1)
    assert r.texts() == ["block"], r.entries()
    r.send("y", 0)
    r.wait_texts(["block", "answer:'y'", "next"], 5, "the answer, then the next line")
    r.stop()


def wrapped_resume_clears():
    # The resumed agent clears its command: the old one must not be used again.
    flag = os.path.join(TMP, f"clear-now-{os.getpid()}")
    r = Run({"FAKE_CLEAR_FILE": flag})
    r.wait_for(asleep, 10, "sleep")
    open(flag, "w").close()
    r.send("x", 0)
    r.wait_for(held("how to resume"), 15, "held: no resume command")
    os.remove(flag)
    r.stop()


def typing_without_enter_holds_wrapped():
    r = Run()
    r.ready()
    r.send("half typed", 0)
    r.wait_for(held("typed since"), 8, "held_by typed")
    r.pump(t(8))
    assert held("typed since")(r.status()), r.status()
    r.stop()


def half_typed_after_wake_holds():
    # Woken with a submitted line and a half-typed one: the turn for the first
    # must not count as sending the second.
    r = Run()
    r.wait_for(asleep, 10, "sleep")
    r.send("first\rhalf typed", 0)
    r.wait_texts(["first"], 10, "the first line")
    r.wait_for(held("typed since"), 10, "held_by typed")
    r.pump(t(8))
    assert held("typed since")(r.status()) and r.texts() == ["first"], (r.status(), r.entries())
    r.stop()


def clear_then_fail_keeps_retry():
    # A resumed agent clears its command and exits: still asleep, keys kept,
    # and the next try uses the original command.
    flag = os.path.join(TMP, f"clear-fail-{os.getpid()}")
    r = Run({"FAKE_CLEAR_THEN_FAIL": flag})
    r.wait_for(asleep, 10, "sleep")
    sid = r.session()
    open(flag, "w").close()
    r.send("kept\r", 0)
    r.wait_out(b"the resume exited (4)", 10)
    r.wait_for(asleep, 2, "asleep after the failed wake")
    os.remove(flag)
    r.send(" ", 0)
    r.wait_texts(["kept"], 10, "the kept keys on retry")
    assert r.entries()[0][0] == sid, r.entries()
    r.stop()


def replay_waits_for_a_slow_dialog():
    # The dialog opens only after a while: the next held line still waits.
    r = Run()
    r.wait_for(asleep, 10, "sleep")
    r.send("slowblock\rnext\r", 0)
    r.wait_texts(["slowblock"], 10, "the first line")
    r.pump(1.5)
    assert r.texts() == ["slowblock"], r.entries()
    r.send("y", 0)
    r.wait_texts(["slowblock", "answer:'y'", "next"], 5, "the answer, then the next line")
    r.stop()


def paste_wakes_as_one_paste():
    # A multi-line paste that wakes it arrives as one paste, not one prompt per line.
    r = Run()
    r.wait_for(asleep, 10, "sleep")
    r.wait_out(b"\x1b[?2004h", 2)  # the sleep screen asks for bracketed paste
    r.send("\x1b[200~line one\rline two\x1b[201~\r", 0)
    r.wait_texts(["line one\\nline two"], 10, "one submitted paste")
    r.stop()


def replies_dont_wake():
    r = Run()
    r.wait_for(asleep, 10, "sleep")
    r.send("\x1b[I\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[?997;1n", 1)
    assert r.status()["asleep"], r.status()
    r.stop()


def reports_to_the_outer_terminal():
    import base64, hashlib
    token = "outer-token-abcdefghijklmnopqrstuvwxyz"
    r = Run({"OSC7577_TOKEN": token})
    # The agent's own report passes through too, signed with the wrapper's
    # token, which the outer terminal ignores. The wrapper's is signed with the outer one.
    pat = rb"\x1b\]7577;(pid=(\d+):time=\d+:argv=([^:]*)(?::cwd=[^:]*)?):mac=([0-9a-f]{64})"
    ours, end = [], time.time() + 10
    while not ours and time.time() < end:
        r.pump(0.05)
        ours = [m for m in re.finditer(pat, r.out) if hashlib.sha256(m.group(1) + b":" + token.encode()).hexdigest().encode() == m.group(4)]
    assert len(ours) == 1, f"{len(ours)} reports signed with the outer token"
    m = ours[0]
    assert int(m.group(2)) == r.pid, (m.group(2), r.pid)
    argv = [base64.b64decode(a).decode() for a in m.group(3).split(b",")]
    # Back under the wrapper.
    assert argv[0] == os.path.realpath(BIN) and argv[1:3] == ["wrap", "--"] and argv[3] == os.path.realpath(FAKE), argv
    # The agent got our token, not the outer one.
    assert token.encode() not in r.out, "token leaked"
    r.send("quit\r", 0)
    cleared = r.until(lambda: re.search(rb"\x1b\]7577;pid=\d+:time=\d+:clear=1:mac=", r.out), 5)
    assert cleared, "no clear on quit"
    r.stop()


def forged_resume_is_ignored():
    # The agent's own output carries a report with a bad mac (as `cat` of a
    # file would): it must change nothing, and the wake uses the real command.
    r = Run()
    r.ready()
    sid = r.session()
    r.send("forge\r", 0)
    r.wait_for(asleep, 10, "sleep")
    r.send("after\r", 0)
    r.wait_texts(["forge", "after"], 10, "the keys after the wake")
    assert r.entries()[-1][0] == sid, r.entries()
    log = open(os.path.join(TMP, "wrapper.log")).read()
    assert "/bin/sh" not in log and "L2Jpbi9zaA" not in log
    r.stop()


SCENARIOS = [sleeps_and_wakes_with_keys, working_holds_it_awake, blocked_holds_it_awake, no_reports_no_sleep,
             failed_resume_keeps_keys, keys_while_stopping_are_kept, replay_stops_at_a_dialog,
             wrapped_resume_clears, typing_without_enter_holds_wrapped, half_typed_after_wake_holds,
             clear_then_fail_keeps_retry, replay_waits_for_a_slow_dialog, paste_wakes_as_one_paste, replies_dont_wake,
             reports_to_the_outer_terminal, forged_resume_is_ignored]


def run_one(name):
    sc = next(s for s in SCENARIOS if s.__name__ == name)
    start = time.time()
    try:
        sc()
        return name, None, time.time() - start
    except Exception as e:
        return name, f"{type(e).__name__}: {e}", time.time() - start


if __name__ == "__main__":
    import multiprocessing
    pick = sys.argv[2:]
    names = [s.__name__ for s in SCENARIOS if not pick or s.__name__ in pick]
    start = time.time()
    jobs = int(os.environ.get("HARNESS_JOBS", "8"))
    with ProcessPoolExecutor(max_workers=jobs, mp_context=multiprocessing.get_context("fork")) as pool:
        results = list(pool.map(run_one, names))
    failed = 0
    for name, err, secs in results:
        if err:
            failed += 1
            print(f"FAIL {name} ({secs:.1f}s): {err}")
        else:
            print(f"ok   {name} ({secs:.1f}s)")
    print(f"{len(results) - failed}/{len(results)} passed in {time.time() - start:.1f}s; logs in {TMP}")
    sys.exit(1 if failed else 0)
