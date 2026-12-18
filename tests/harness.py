#!/usr/bin/env python3
"""End-to-end tests: agent-hibernate wrapping tests/fake_agent.py on a real PTY.

usage: python3 -I tests/harness.py <agent-hibernate binary> [scenario...]
"""
import fcntl, json, os, pty, re, select, signal, struct, subprocess, sys, tempfile, termios, time

BIN = os.path.abspath(sys.argv[1])
FAKE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "fake_agent.py")
TMP = tempfile.mkdtemp(prefix="ah-harness-")


class Run:
    def __init__(self, extra_env=None, idle=3):
        self.log = os.path.join(TMP, f"agent-{time.time_ns()}.log")
        env = dict(os.environ, TERM="xterm-256color", AGENT_HIBERNATE_IDLE_SECS=str(idle),
                   AGENT_HIBERNATE_LOG=os.path.join(TMP, "wrapper.log"), FAKE_AGENT_LOG=self.log,
                   XDG_CONFIG_HOME=TMP)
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
        o = subprocess.run([BIN, "status", "--json"], capture_output=True, text=True).stdout
        return next((s for s in json.loads(o) if s["pid"] == self.pid), None)

    def wait_for(self, pred, secs, what):
        end = time.time() + secs
        while time.time() < end:
            self.pump(0.25)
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


def awake(s):
    return not s["asleep"]


def sleeps_and_wakes_with_keys():
    r = Run()
    s = r.wait_for(asleep, 15, "sleep")
    assert "hibernated" in r.out.decode(errors="replace")[-2000:]
    sid = r.session()
    r.send("hello there\r", 0.1)
    r.wait_for(awake, 10, "wake")
    r.pump(2)
    assert [(e[0], e[2]) for e in r.entries()] == [(sid, "hello there")], r.entries()
    r.stop()


def working_holds_it_awake():
    r = Run()
    r.pump(1.5)
    r.send("sleep 9\r")
    r.pump(6)
    s = r.status()
    assert not s["asleep"], s
    r.wait_for(lambda s: "working" in (s.get("held_by") or ""), 3, "held_by working")
    r.wait_for(asleep, 15, "sleep after the turn")
    r.stop()


def blocked_holds_it_awake():
    r = Run()
    r.pump(1.5)
    r.send("block\r")
    r.pump(6)
    s = r.status()
    assert not s["asleep"] and "waiting on you" in (s.get("held_by") or ""), s
    r.send("y")
    r.wait_for(asleep, 15, "sleep once answered")
    r.stop()


def no_reports_no_sleep():
    r = Run({"FAKE_NO_STATUS": "1"})
    r.pump(8)
    s = r.status()
    assert not s["asleep"] and "not reporting" in (s.get("held_by") or ""), s
    r.stop()


def failed_resume_keeps_keys():
    flag = os.path.join(TMP, "fail-now")
    r = Run({"FAKE_FAIL_FILE": flag})
    r.wait_for(asleep, 15, "sleep")
    sid = r.session()
    open(flag, "w").close()
    r.send("first try\r", 3)
    assert b"the resume exited (3)" in r.out, r.out[-800:]
    assert r.status()["asleep"]
    os.remove(flag)
    r.send(" again\r", 0.1)
    r.wait_for(awake, 10, "wake on the second try")
    r.pump(2)
    assert [(e[0], e[2]) for e in r.entries()] == [(sid, "first try"), (sid, " again")], r.entries()
    r.stop()


def keys_while_stopping_are_kept():
    # The agent takes 2s to exit; keys typed then go to the resumed one, once.
    r = Run({"FAKE_SLOW_EXIT": "1"})
    r.wait_for(lambda s: s.get("stopping"), 15, "stopping")
    assert open(r.log + ".events").read().startswith("stopping"), "not stopping yet"
    first_pid = open(r.log + ".events").read().split()[1]
    r.send("typed during stop\r", 0.1)
    r.wait_for(lambda s: not s["asleep"] and r.entries(), 15, "wake with the keys")
    r.pump(1)
    e = r.entries()
    assert [x[2] for x in e] == ["typed during stop"] and e[0][1] != first_pid, e
    r.stop()


def replay_stops_at_a_dialog():
    # Two lines held for the wake; the first opens a dialog. The second must
    # wait for it, not answer it.
    r = Run()
    r.wait_for(asleep, 15, "sleep")
    r.send("block\rnext\r", 0.1)
    r.wait_for(awake, 10, "wake")
    r.pump(3)
    assert r.texts() == ["block"], r.entries()
    r.send("y", 1)
    r.pump(1.5)
    assert r.texts() == ["block", "answer:'y'", "next"], r.entries()
    r.stop()


def wrapped_resume_clears():
    # The resumed agent clears its command: the old one must not be used again.
    flag = os.path.join(TMP, "clear-now")
    r = Run({"FAKE_CLEAR_FILE": flag})
    r.wait_for(asleep, 15, "sleep")
    open(flag, "w").close()
    r.send("x", 0.1)
    r.wait_for(awake, 10, "wake")
    r.pump(8)
    s = r.status()
    assert not s["asleep"] and "how to resume" in (s.get("held_by") or ""), s
    os.remove(flag)
    r.stop()


def typing_without_enter_holds_wrapped():
    r = Run()
    r.pump(1.5)
    r.send("half typed", 0.1)
    r.pump(7)
    s = r.status()
    assert not s["asleep"] and "typed since" in (s.get("held_by") or ""), s
    r.stop()


def half_typed_after_wake_holds():
    # Woken with a submitted line and a half-typed one: the turn for the first
    # must not count as sending the second.
    r = Run()
    r.wait_for(asleep, 15, "sleep")
    r.send("first\rhalf typed", 0.1)
    r.wait_for(awake, 10, "wake")
    r.pump(9)
    s = r.status()
    assert not s["asleep"] and "typed since" in (s.get("held_by") or ""), s
    assert r.texts() == ["first"], r.entries()
    r.stop()


def clear_then_fail_keeps_retry():
    # A resumed agent clears its command and exits: still asleep, keys kept,
    # and the next try uses the original command.
    flag = os.path.join(TMP, "clear-fail")
    r = Run({"FAKE_CLEAR_THEN_FAIL": flag})
    r.wait_for(asleep, 15, "sleep")
    sid = r.session()
    open(flag, "w").close()
    r.send("kept\r", 3)
    s = r.status()
    assert s and s["asleep"], s
    os.remove(flag)
    r.send(" ", 0.1)
    r.wait_for(awake, 10, "wake on retry")
    r.pump(2)
    assert [(e[0], e[2]) for e in r.entries()] == [(sid, "kept")], r.entries()
    r.stop()


def replies_dont_wake():
    r = Run()
    r.wait_for(asleep, 15, "sleep")
    r.send("\x1b[I\x1b]11;rgb:0000/0000/0000\x1b\\\x1b[?997;1n", 2)
    assert r.status()["asleep"]
    r.stop()


def reports_to_the_outer_terminal():
    token = "outer-token-abcdefghijklmnopqrstuvwxyz"
    r = Run({"OSC7577_TOKEN": token})
    r.pump(4)
    import base64, hashlib
    # The agent's own report passes through too, signed with the wrapper's
    # token, which the outer terminal ignores. The wrapper's is signed with the outer one.
    reports = re.finditer(rb"\x1b\]7577;(pid=(\d+):time=\d+:argv=([^:]*)(?::cwd=[^:]*)?):mac=([0-9a-f]{64})", r.out)
    ours = [m for m in reports if hashlib.sha256(m.group(1) + b":" + token.encode()).hexdigest().encode() == m.group(4)]
    assert len(ours) == 1, f"{len(ours)} reports signed with the outer token"
    m = ours[0]
    assert int(m.group(2)) == r.pid, (m.group(2), r.pid)
    argv = [base64.b64decode(a).decode() for a in m.group(3).split(b",")]
    # Back under the wrapper.
    assert argv[0] == os.path.realpath(BIN) and argv[1:3] == ["wrap", "--"] and argv[3] == os.path.realpath(FAKE), argv
    # The agent got our token, not the outer one.
    assert token.encode() not in r.out, "token leaked"
    r.send("quit\r", 1.5)
    assert re.search(rb"\x1b\]7577;pid=\d+:time=\d+:clear=1:mac=", r.out), "no clear on quit"
    r.stop()


def forged_resume_is_ignored():
    # The agent's own output carries a report with a bad mac (as `cat` of a
    # file would): it must change nothing, and the wake uses the real command.
    r = Run()
    r.pump(1.5)
    sid = r.session()
    r.send("forge\r", 2.5)
    r.wait_for(asleep, 15, "sleep")
    r.send("after\r", 0.1)
    r.wait_for(awake, 10, "wake")
    r.pump(2)
    assert r.entries()[-1][0] == sid and r.texts()[-1] == "after", r.entries()
    log = open(os.path.join(TMP, "wrapper.log")).read()
    assert "/bin/sh" not in log and "L2Jpbi9zaA" not in log
    r.stop()


SCENARIOS = [sleeps_and_wakes_with_keys, working_holds_it_awake, blocked_holds_it_awake, no_reports_no_sleep,
             failed_resume_keeps_keys, keys_while_stopping_are_kept, replay_stops_at_a_dialog,
             wrapped_resume_clears, typing_without_enter_holds_wrapped, half_typed_after_wake_holds,
             clear_then_fail_keeps_retry, replies_dont_wake,
             reports_to_the_outer_terminal, forged_resume_is_ignored]

if __name__ == "__main__":
    pick = sys.argv[2:]
    failed = 0
    for sc in SCENARIOS:
        if pick and sc.__name__ not in pick:
            continue
        t = time.time()
        try:
            sc()
            print(f"ok   {sc.__name__} ({time.time() - t:.1f}s)")
        except Exception as e:
            failed += 1
            print(f"FAIL {sc.__name__}: {e}")
    print(f"logs in {TMP}")
    sys.exit(1 if failed else 0)
