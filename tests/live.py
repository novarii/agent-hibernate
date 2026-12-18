#!/usr/bin/env python3
"""Live check against the real agents (Claude Code, pi, agy), all at once.

usage: python3 -I tests/live.py <agent-hibernate binary> [claude] [pi] [agy]

Each agent: start it under the wrapper, run one short turn, leave a typed but
unsent draft, wait for it to sleep, check the sleep screen shows the draft,
wake it with a key, and check it comes back at its prompt with the draft and
the key. Waits on events (the status file, the wrapper log), never on fixed
sleeps. Needs the agents installed and logged in; a turn costs one tiny call.
"""
import fcntl, json, os, pty, re, select, signal, struct, sys, tempfile, termios, time
from concurrent.futures import ThreadPoolExecutor

BIN = os.path.abspath(sys.argv[1])
TMP = tempfile.mkdtemp(prefix="ah-live-")
CWD = os.environ.get("LIVE_CWD", os.path.expanduser("~/Workspace"))
IDLE = 6
ARGS = {"claude": ["run", "--model", "haiku"], "pi": ["pi"], "agy": ["agy"]}


class Live:
    def __init__(self, agent):
        self.agent = agent
        self.run_dir = tempfile.mkdtemp(prefix=f"{agent}-", dir=TMP)
        self.log = os.path.join(self.run_dir, "wrapper.log")
        env = dict(os.environ, TERM="xterm-256color", AGENT_HIBERNATE_IDLE_SECS=str(IDLE),
                   AGENT_HIBERNATE_LOG=self.log, XDG_RUNTIME_DIR=self.run_dir)
        for k in ["HERDR_ENV", "HERDR_PANE_ID", "HC_TERMINAL_ID", "OSC7577_TOKEN"]:
            env.pop(k, None)
        self.pid, self.fd = pty.fork()
        if self.pid == 0:
            os.chdir(CWD)
            os.execve(BIN, [BIN] + ARGS[agent], env)
        fcntl.ioctl(self.fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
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

    def send(self, data):
        os.write(self.fd, data.encode())

    def status(self):
        try:
            with open(os.path.join(self.run_dir, "agent-hibernate", f"{self.pid}.json")) as f:
                return json.load(f)
        except (OSError, ValueError):
            return {}

    def logged(self):
        try:
            return open(self.log).read()
        except OSError:
            return ""

    def until(self, pred, secs, what):
        end = time.time() + secs
        while time.time() < end:
            self.pump(0.1)
            if pred():
                return
        raise AssertionError(f"{what} (status {self.status()})")

    def stop(self):
        try:
            os.kill(self.pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        self.pump(2)
        try:
            os.waitpid(self.pid, 0)
        except ChildProcessError:
            pass


def check(agent):
    start = time.time()
    r = Live(agent)
    try:
        r.until(lambda: (r.status().get("held_by") or "").startswith(("idle", "typing")) or r.status().get("child_pid"), 30, "never started")
        r.pump(4)  # its first screen and reports
        r.send("reply with just ok")
        r.pump(0.6)
        r.send("\r")
        # The turn: working, then back at rest.
        r.until(lambda: "working" in (r.status().get("held_by") or "") or r.status().get("since", 0) > start + 3, 60, "turn never started")
        r.pump(3)
        r.send("hello draft")
        r.until(lambda: r.status().get("asleep"), 90, "never went to sleep")
        tail = r.out[-4000:].decode("utf-8", "replace")
        assert "hibernated" in tail and "hello draft" in tail, "sleep screen without the draft"
        r.send("X")
        r.until(lambda: "ready after" in r.logged(), 40, "never ready after the wake")
        r.until(lambda: not r.status().get("asleep"), 5, "status still asleep")
        r.pump(2)
        log = r.logged()
        assert "draft put back" in log or "pasting it" in log, "draft not restored"
        ready = re.findall(r"ready after ([\d.]+)s", log)[-1]
        return agent, None, f"woke in {ready}s, total {time.time() - start:.0f}s"
    except Exception as e:
        # What it showed, for a look afterwards.
        screen = os.path.join(r.run_dir, "screen.txt")
        with open(screen, "wb") as f:
            f.write(r.out[-20000:])
        return agent, str(e), f"total {time.time() - start:.0f}s; log {r.log}; screen {screen}"
    finally:
        r.stop()


if __name__ == "__main__":
    agents = sys.argv[2:] or ["claude", "pi", "agy"]
    with ThreadPoolExecutor(len(agents)) as pool:
        results = list(pool.map(check, agents))
    failed = 0
    for agent, err, info in results:
        failed += bool(err)
        print(f"{'FAIL' if err else 'ok  '} {agent}: {err or ''} {info}")
    sys.exit(1 if failed else 0)
