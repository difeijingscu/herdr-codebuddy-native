#!/bin/sh
# managed by herdr; reinstalling the integration replaces this file.
# HERDR_INTEGRATION_ID=codebuddy
# HERDR_INTEGRATION_VERSION=1

[ "${1:-}" = "session" ] || exit 0
[ "${HERDR_ENV:-}" = "1" ] || exit 0
[ -n "${HERDR_PANE_ID:-}" ] || exit 0
[ -n "${HERDR_SOCKET_PATH:-}" ] || exit 0
if [ -n "${HERDR_BIN_PATH:-}" ]; then
    [ -x "$HERDR_BIN_PATH" ] || exit 0
else
    command -v herdr >/dev/null 2>&1 || exit 0
fi
command -v python3 >/dev/null 2>&1 || exit 0

python3 -c '
import json
import os
import re
import subprocess
import sys
import time

try:
    payload = json.load(sys.stdin)
    if not isinstance(payload, dict):
        raise ValueError
    # Only top-level SessionStart hooks report identity. Subagent hooks carry
    # an agent_id and must not replace the pane session.
    if payload.get("hook_event_name") != "SessionStart":
        raise ValueError
    agent_id = payload.get("agent_id")
    if agent_id is not None and agent_id != "":
        raise ValueError
    # Only the session identity is reported. Nothing else from the payload is
    # read, and a malformed id never reaches Herdr.
    session_id = payload.get("session_id")
    if not isinstance(session_id, str) or re.fullmatch(
        r"[A-Za-z0-9][A-Za-z0-9._:-]{0,127}", session_id
    ) is None:
        raise ValueError
    source = payload.get("source")
    command = os.environ.get("HERDR_BIN_PATH") or "herdr"
    args = [
        command, "pane", "report-agent-session", os.environ["HERDR_PANE_ID"],
        "--source", "herdr:codebuddy", "--agent", "codebuddy",
        "--agent-session-id", session_id, "--seq", str(time.time_ns()),
    ]
    if source in ("startup", "resume", "clear"):
        args.extend(["--session-start-source", source])
    subprocess.run(
        args,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=1,
        check=False,
    )
except Exception:
    pass
' 2>/dev/null || true
