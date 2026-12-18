#!/usr/bin/env bash
# Milestone 4 end-to-end verification (WHEP confidence monitor + TURN): see docs/milestones/M4.md W0-W16.
#
# Usage: scripts/e2e-m4.sh [list | selftest | all | fast | W1 W2 ...]   (add --browser-only/--no-browser via E2E_M4_SKIP=W12)
#   list      scenario table           selftest  QA tooling only (coturn harness + whep-client + mock WHEP server), no product needed
#   fast      everything except the heavy W10 (isolation, 6 x 120 s), W11 (CPU, ~5 min), W16 (10 min soak; E2E_M4_W16=regress runs e2e-m1/m2/m3 with WHEP_ENABLED true/false)
# Server: $E2E_SERVER_CMD / $PLAYOUT_BIN (default target/debug/playout-server). WHEP client: tests/whep-client (built here, not part of the workspace).
# Scenarios that need the real monitor SKIP with the reason until GET /monitor/status answers 200; E2E_M4_STRICT=1 turns skips into failures.
# Env: E2E_OUT, E2E_M4_SKIP=W3,W12, E2E_M4_HOLD (hold-time factor), E2E_M4_ISO_SECS (120), E2E_M4_W10_CASES=a,b,c,d,e1,e2, E2E_M4_SOAK_SECS (600), E2E_M4_W16=soak|regress,
#      CHROME_BIN, E2E_QG=0. Never run while another cargo build is running (serial rule). coturn: scripts/turn-harness.sh.
# Exit: 0 pass, 1 fail, 77 everything skipped, 2 usage/tools missing.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export E2E_OUT="${E2E_OUT:-$ROOT/target/e2e-m4}"
BIN="${PLAYOUT_BIN:-$ROOT/target/debug/playout-server}"
export WHEP_CLIENT="${WHEP_CLIENT:-$ROOT/tests/whep-client/target/debug/whep-client}"

[[ "${1:-}" == list ]] && exec python3 -I "$ROOT/tests/e2e/m4_run.py" list
for tool in srt-live-transmit ffmpeg ffprobe python3 curl lsof turnserver openssl; do
  command -v "$tool" >/dev/null || { echo "missing tool: $tool" >&2; exit 2; }
done
if [[ ! -x "$WHEP_CLIENT" ]]; then
  echo "building tests/whep-client..." >&2
  (cd "$ROOT/tests/whep-client" && cargo build) >&2 || { echo "cannot build whep-client" >&2; exit 2; }
fi
if [[ "${1:-}" == selftest ]]; then
  python3 -I "$ROOT/tests/e2e/m4_selftest.py"; rc=$?
  scripts_rc=0; "$ROOT/scripts/turn-harness.sh" stop >/dev/null 2>&1
  exit $rc
fi
if [[ -z "${E2E_SERVER_CMD:-}" && ! -x "$BIN" ]]; then
  echo "building playout-server..." >&2
  (cd "$ROOT" && cargo build -p playout-server) >&2 || { echo "SKIP: cannot build playout-server" >&2; exit 77; }
fi
export PLAYOUT_BIN="$BIN"
trap '"$ROOT/scripts/turn-harness.sh" stop >/dev/null 2>&1' EXIT
python3 -I "$ROOT/tests/e2e/m4_run.py" "$@"
