# agent-hibernate

[![ci](https://github.com/novarii/agent-hibernate/actions/workflows/ci.yml/badge.svg)](https://github.com/novarii/agent-hibernate/actions/workflows/ci.yml)
[![license: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

An idle Claude Code session holds about 300 MB of RAM. So does one you left
open a week ago. agent-hibernate stops idle sessions and resumes them the
moment you press a key. A sleeping session uses 2 MB.

Supports [Claude Code](https://claude.com/claude-code), [pi](https://pi.dev)
and [agy](https://antigravity.google) (the Antigravity CLI) on Linux and macOS.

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

Sessions that were already running aren't covered until they restart. Inside
[herdr](https://herdr.dev), `agent-hibernate migrate` moves them over in place.

## When a session sleeps

After 30 minutes with no input or output, unless something would be lost. A
session stays awake while:

- the agent is working, or a tool call, background shell or subagent is running
- a permission prompt or other dialog is open
- a `/loop` or cron job is pending, or remote control is on

Text you typed but didn't send doesn't keep it awake. It's shown on the sleep
screen and put back in the prompt on wake.

Waking resumes the same conversation with your original flags and the
permission mode you last switched to. It takes about as long as
`claude --resume`, 2–3 seconds.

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
agent-hibernate sleep <pid|id|all>   hibernate now
agent-hibernate wake  <pid|id|all>   resume without switching tabs
agent-hibernate status --watch       live view
agent-hibernate migrate [--dry-run]  herdr: move running agents under the wrapper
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

Each agent gets its own way to report state, and none of them touch your
settings:

- **Claude Code**: hooks passed with `--settings`, a small mod loaded with
  `--plugin-dir` that saves and restores the prompt, and herdr's
  [agent-detection rules](https://github.com/herdrdev/herdr) for reading the
  screen.
- **pi**: an extension loaded with `-e`.
- **agy**: its built-in OSC 7501 status reports.

If Claude Code has idle compaction turned on, it compacts a large conversation
just before the prompt cache expires. A sleeping session can't do that, so
agent-hibernate runs `claude -p --resume <id> /compact` at the same point,
using Claude's own thresholds.

In herdr, sleeping agents keep their name, show a 💤 label and wake on
`herdr agent prompt`. herdr users can install it as a plugin instead
(needs `cargo`): `herdr plugin install novarii/agent-hibernate`, then run
**Set up the agent-hibernate shim** once.

## Limitations

- Sessions started with your own `--settings` flag never sleep.
- A sleeping session can't be reached: other agents can't see it and pushed
  messages don't arrive.
- Waking restarts MCP servers, so any state they hold in memory is lost.
- `SessionStart` and `SessionEnd` hooks run on every wake and sleep.
- A Claude Code dialog that the detection rules don't know yet can look idle
  until the rules update (they refresh daily). Your typed input is still kept.
- If a wake fails (say the agent rejects a flag), the session stays asleep,
  shows the error and keeps what you typed. Press a key to retry, or Ctrl+C
  twice to quit.
- pi's built-in pickers (`/model`, `/resume`) don't hold a session awake.
  Closing one loses nothing.

## Upgrading from claude-hibernate

Run `agent-hibernate install` once. It copies your config, repoints the old
shims so your existing PATH line keeps working, and sees sessions still running
under the old binary. Keep the old `claude-hibernate` binary until those
sessions have woken or exited.

With the herdr plugin, replace it: `herdr plugin uninstall novarii.claude-hibernate`,
then install the new one as above.

---

Not affiliated with Anthropic or Google. MIT licensed. Bundles herdr's
detection rules (Apache-2.0); see [NOTICE](NOTICE).
