<div align="center">

# agent-hibernate

### Your idle coding agents are eating your RAM. This puts them to sleep.

[![ci](https://github.com/novarii/agent-hibernate/actions/workflows/ci.yml/badge.svg)](https://github.com/novarii/agent-hibernate/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
![Linux | macOS](https://img.shields.io/badge/Linux%20%7C%20macOS-555)

**~300 MB → 2 MB per idle session** · **wakes on your next keystroke** · **nothing you typed is lost**

[Install](#install) · [When a session sleeps](#when-a-session-sleeps) · [Commands](#commands) · [How it works](#how-it-works) · [Limitations](#limitations)

<a href="assets/demo.mp4?v=2"><img src="assets/demo.gif?v=2" alt="50 forgotten Claude Code tabs eat 15.6 GB of RAM until agent-hibernate puts them to sleep and gives it back" width="760"></a>

<sub>Click for the full video with sound.</sub>

</div>

---

An idle Claude Code session holds about 300 MB of RAM. So does one you left
open a week ago. agent-hibernate stops idle sessions and resumes them the
moment you press a key. A sleeping session uses 2 MB.

Supports [Claude Code](https://claude.com/claude-code), [pi](https://pi.dev),
[agy](https://antigravity.google) (the Antigravity CLI), and any program that
speaks the two terminal protocols below, on Linux and macOS.

**Beta.** It is used daily on a few machines, but it stops and restarts your
agents, so expect rough edges. If a wake goes wrong, your conversation is
still saved by the agent itself; `claude --resume` (or `pi --session`, `agy
--conversation`) brings it back by hand. Please report what you hit.

```
  💤  hibernated — Fix flaky auth test

  session 36c15390-577f-4ced-97db-20dfc9db7735
  asleep since Oct 24 09:12 · freed 312 MB

  press any key to resume
```

## Install

```sh
cargo install --git https://github.com/novarii/agent-hibernate
agent-hibernate install --write-rc
```

This puts `claude`, `pi` and `agy` shims (for whichever you have installed)
ahead of the real binaries on your PATH. Open a new shell and use them as
before. Non-interactive runs like `claude -p` go straight to the real binary.

Sessions that were already running aren't covered until they restart.

## When a session sleeps

After 30 minutes idle, and only once the agent itself reports that it is at
rest. A session stays awake while:

- the agent reports it is working (a tool call, background shell or subagent
  included), or waiting on you (a permission prompt, a login)
- the agent hasn't reported its state at all
- a `/loop` or cron job is pending, or remote control is on
- a Claude Code picker or dialog covers the prompt

Text you typed but didn't send doesn't keep it awake. It's shown on the sleep
screen and put back in the prompt on wake.

Waking resumes the same conversation with your original flags and the
permission mode you last switched to, in about a second (as long as the
agent takes to start).

## Commands

```
$ agent-hibernate status
     PID  AGENT  STATE    FOR    MEMORY  HELD BY          TITLE
 3727942  claude asleep  2h14m     2 MB                   Fix flaky auth test
 3729120  claude held      41m   318 MB  cron e3946f1b    Nightly report loop
 3731877  claude awake      3m   296 MB                   Refactor billing
 3733410  pi     asleep    52m     2 MB                   Port the parser to Rust
```

```
agent-hibernate wrap -- <program>    any program that speaks both protocols
agent-hibernate sleep <pid|id|all>   hibernate now
agent-hibernate wake  <pid|id|all>   resume without switching tabs
agent-hibernate status --watch       live view
agent-hibernate migrate [--dry-run]  legacy herdr TUI: move running agents under the wrapper
agent-hibernate config               show settings
agent-hibernate uninstall
```

## Configure

`~/.config/agent-hibernate/config.toml`, re-read by running sessions:

```toml
idle_minutes = 30
exclude_dirs = ["~/work/always-on"]
compact_while_asleep = true   # run Claude's idle compaction for sleeping sessions
sleep_with_draft = true       # false: unsent text keeps a session awake
```

## How it works

The shim runs the agent on a pseudo-terminal it owns and passes everything
through. To sleep, it stops the agent and draws the sleep screen. On your
first keystroke it starts the agent again on the saved session and replays
what you typed.

The agent tells it what it is doing. Claude Code, pi and agy all report their
state over [OSC 7501](https://www.superlogical.com/rex/docs/build/program-status)
(idle, working, waiting on you) to a terminal that answers the query, which
the wrapper does. pi also reports how to resume itself over
[OSC 7577](https://www.superlogical.com/rex/docs/build/program-resume), and
the wrapper uses that command. These are generic terminal protocols from
[Rex](https://www.superlogical.com/rex). A program that speaks both runs under
`agent-hibernate wrap` with no other support.

The protocols don't cover everything, so each agent adds a little, without
touching your settings:

- **Claude Code**: hooks passed with `--settings` (scheduled `/loop` and cron
  jobs, the session id) and a small mod loaded with `--plugin-dir` that saves
  and restores the prompt.
- **pi**: an extension loaded with `-e` (the draft, queued messages).
- **agy**: its open conversation and the prompt, read off the screen.

Running inside a terminal that takes OSC 7577 itself, such as Rex, the wrapper
reports each session's resume command to it, so a restored terminal brings the
sessions back under the wrapper.

If Claude Code has idle compaction turned on, it compacts a large conversation
just before the prompt cache expires. A sleeping session can't do that, so
agent-hibernate runs `claude -p --resume <id> /compact` at the same point,
using Claude's own thresholds.

In [Herdr](https://herdr.dev), sessions show up as agents as usual. A
sleeping one is labelled `hibernated=1` on its terminal, which a Herdr mod can
read to show it as asleep, and `hc send` to it wakes it and delivers the
message. The older `herdr` TUI has a plugin (`herdr plugin install
novarii/agent-hibernate`) and `agent-hibernate migrate`; neither is needed
with herdr-core.

## Limitations

- Sessions started with your own `--settings` flag never sleep.
- A sleeping session can't be reached: other agents can't see it and pushed
  messages don't arrive.
- Waking restarts MCP servers, so any state they hold in memory is lost.
- `SessionStart` and `SessionEnd` hooks run on every wake and sleep.
- If a wake fails (say the agent rejects a flag), the session stays asleep,
  shows the error and keeps what you typed. Press a key to retry, or Ctrl+C
  twice to quit.
- pi's and agy's built-in pickers (`/model`, `/resume`) report idle and
  don't hold a session awake. Closing one loses nothing.
- Status reports (OSC 7501) carry no signature, so text an agent prints from
  elsewhere (a file it shows, a remote shell) could claim it is idle. Claude,
  pi and agy have their own checks on top; a program under `wrap` has only
  its reports.
- If a resumed agent isn't back at its prompt within 30 seconds, what you
  typed for it is printed above it rather than sent.

## Development

`./check.sh` runs the lint, unit tests and an end-to-end harness against a
fake agent (about 15 seconds). `./check.sh live` adds real Claude Code, pi and
agy sessions run side by side, which needs them installed and logged in.

## Upgrading from claude-hibernate

Run `agent-hibernate install` once. It copies your config, repoints the old
shims so your existing PATH line keeps working, and sees sessions still running
under the old binary. Keep the old `claude-hibernate` binary until those
sessions have woken or exited.

With the legacy herdr TUI plugin, replace it: `herdr plugin uninstall novarii.claude-hibernate`,
then install the new one as above.

---

Not affiliated with Anthropic, Google or Superlogical. MIT licensed. `migrate`
uses herdr's [agent-detection rules](https://github.com/herdrdev/herdr)
(Apache-2.0); see [NOTICE](NOTICE).
