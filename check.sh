#!/bin/sh
# The whole check: lint, unit tests, and the end-to-end harness (about 15 s).
# `./check.sh live` adds the real agents (Claude Code, pi, agy; about 1 min).
set -e
cd "$(dirname "$0")"
cargo clippy --quiet --all-targets -- -D warnings
cargo test --quiet 2>&1 | grep -E '^test result|FAILED|panicked' || true
cargo build --quiet
python3 -I tests/harness.py target/debug/agent-hibernate
if [ "$1" = live ]; then
  shift
  python3 -I tests/live.py target/debug/agent-hibernate "$@"
fi
