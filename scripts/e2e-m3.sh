#!/usr/bin/env bash
# Milestone 3 end-to-end verification (live playlist edits, live TAMS flows, SCTE-35): see docs/milestones/M3.md S1-S15 and docs/e2e-m3.md.
#
# Usage: scripts/e2e-m3.sh [list | all | fast | S1 S2 ...]
#   list   scenario table      fast  everything except the heavy S14 (soak, 10 min) and S15 (M2/M1 regression)
#   all    S1..S15 (default)   S7b   S7 against a gateway without long-poll;  S7e  live_edge start;  S10a/S10b  cue re-derivation;  S12b  startup warning
# Harness self-tests only (no server needed): scripts/e2e-m3.sh selftest   (mock live flows + output/SCTE-35 checkers + control client)
#
# Server: $E2E_SERVER_CMD (default $PLAYOUT_BIN, default target/debug/playout-server), started as
#   <server> run --playlist FILE --srt-uri srt://127.0.0.1:PORT?streamid=e2e-m3     with HTTP_PORT, TAMS_URL, TAMS_AUTH_MODE, [TAMS_API_TOKEN, CONTROL_API_TOKEN]
# Scenarios that need server features that do not exist yet report SKIP (not implemented yet); the exit status is 77 when everything was skipped.
# Env: see tests/e2e/m3_run.py (E2E_OUT, E2E_M3_FEATURES, E2E_M3_STRICT, E2E_M3_SKIP, E2E_M3_SOAK_SECS, E2E_M3_CUT_RUNS, E2E_M3_SERVER_ENV, E2E_QG=0 ...).
# Exit status: 0 all run scenarios pass, 1 failure, 77 skipped (server binary unavailable / nothing implemented), 2 usage or tools missing.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export E2E_OUT="${E2E_OUT:-$ROOT/target/e2e-m3}"
BIN="${PLAYOUT_BIN:-$ROOT/target/debug/playout-server}"

if [[ "${1:-}" == selftest ]]; then
  python3 -I "$ROOT/tests/mock_tams/selftest.py" || exit 1
  python3 -I "$ROOT/tests/e2e/m3_selftest.py" || exit 1
  exit 0
fi
if [[ "${1:-}" == list ]]; then exec python3 -I "$ROOT/tests/e2e/m3_run.py" list; fi
for tool in srt-live-transmit ffmpeg ffprobe python3 curl lsof; do
  command -v "$tool" >/dev/null || { echo "missing tool: $tool" >&2; exit 2; }
done
command -v tstables >/dev/null || echo "note: tsduck (tstables) not installed: the independent SCTE-35 cross-decode will be SKIPPED" >&2
if [[ -z "${E2E_SERVER_CMD:-}" && ! -x "$BIN" ]]; then
  echo "building playout-server..." >&2
  (cd "$ROOT" && cargo build -p playout-server) >&2 || { echo "SKIP: cannot build playout-server" >&2; exit 77; }
fi
export PLAYOUT_BIN="$BIN"
exec python3 -I "$ROOT/tests/e2e/m3_run.py" "$@"
