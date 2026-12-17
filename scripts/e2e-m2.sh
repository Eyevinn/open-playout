#!/usr/bin/env bash
# Milestone 2 end-to-end verification: TAMS playlist (mock gateway) -> playout-server -> MPEG-TS over SRT -> listener -> analysis.
#
# Usage: scripts/e2e-m2.sh [scenario ...]      (default: all; `scripts/e2e-m2.sh list` prints them)
# Scenarios (details + expectations: docs/e2e-m2.md, definitions: tests/e2e/m2_plan.py):
#   basic            3 items, paged listings, mid-segment in/out trims, open gateway
#   static-token     TAMS_AUTH_MODE=static, Authorization: Bearer <TAMS_API_TOKEN>
#   osc-flaky        TAMS_AUTH_MODE=osc, token service fails the first 2 mints
#   osc-revoke       osc mode, SATs revoked mid-run (401 -> re-mint -> retry once)
#   deleted-segment  one segment of item 2 deleted (object 404): stream continues with 2 s of black/silence
#   flow-404         item 2's flow does not exist: item skipped, stream continues
#   expired-url      presigned URLs expire after 4 s + first listing already expired: re-list and refetch
#   transient-500    gateway 500s on the first API calls: retry
#   mirror-failover  first get_url down, second one must be used
# For every scenario the capture goes through, in this order:
#   tests/e2e/analyze_ts.py          TS validity: sync, CC, PCR, PTS/DTS monotonic + cadence, codecs, duration
#   tests/e2e/check_m2_output.py     item order, exact trims (frame numbers), total duration within a frame, tone order,
#                                    fill where expected, PTS step across every transition, A/V alignment at transitions
#   tests/quality/quality_gate.py    ETSI TR 101 290, H.264, EBU R128, A/V sync (skip with E2E_QG=0)
#   tests/e2e/m2_plan.py verify      mock-side evidence: no credentials to presigned URLs/foreign origins, retries seen,
#                                    failover used, no secrets in the server log
#
# Server command (not wired yet at the time of writing; the lead adds the `run` subcommand):
#   $E2E_SERVER_CMD run --playlist FILE --srt-uri srt://127.0.0.1:PORT?streamid=... [env below]
#   E2E_SERVER_CMD defaults to $PLAYOUT_BIN (default target/debug/playout-server).
#   E2E_STANDIN=1 uses tests/e2e/standin_server.py instead (harness self-test, no real server involved).
# Environment given to the server: TAMS_OSC_SERVICE_ID, TAMS_ALLOW_GATEWAYS (osc), PLAYOUT_SKIP_FALLBACK, TAMS_URL, TAMS_AUTH_MODE (none|static|osc), TAMS_API_TOKEN (static),
#   OSC_ACCESS_TOKEN (osc) and TAMS_OSC_TOKEN_URL (osc: points the token service at the mock's /servicetoken).
#
# Env: E2E_OUT (default target/e2e-m2), E2E_STREAMID (e2e-m2), E2E_SRT_PARAMS (e.g. "&latency=200"), E2E_QG_ARGS,
#      E2E_QG=0, E2E_CLIP_SECS (14), E2E_PORT (SRT listener port; random otherwise), E2E_FILL_POLICY=fill|skip (what a lost
#      segment becomes: default fill = timeline preserved), E2E_TRIM_TOL_FRAMES (0), E2E_FILL_TOL_FRAMES (3),
#      E2E_TOTAL_TOL_FRAMES (1), E2E_ALLOW_LEAD_FILL_FRAMES (0).
# Exit status: 0 all selected scenarios pass, 1 failure, 77 server binary unavailable (skipped), 2 usage/tools missing.
set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT="${E2E_OUT:-$ROOT/target/e2e-m2}"
BIN="${PLAYOUT_BIN:-$ROOT/target/debug/playout-server}"
if [[ "${E2E_STANDIN:-0}" == 1 ]]; then E2E_SERVER_CMD="python3 -I $ROOT/tests/e2e/standin_server.py"; fi
SERVER_CMD="${E2E_SERVER_CMD:-$BIN}"
STREAMID="${E2E_STREAMID:-e2e-m2}"
EXTRA="${E2E_SRT_PARAMS:-}"
PLAN=(python3 -I "$ROOT/tests/e2e/m2_plan.py")
mkdir -p "$OUT"

if [[ "${1:-}" == list ]]; then "${PLAN[@]}" list; exit 0; fi
for tool in srt-live-transmit gst-launch-1.0 ffmpeg ffprobe python3 curl; do
  command -v "$tool" >/dev/null || { echo "missing tool: $tool" >&2; exit 2; }
done
if [[ -z "${E2E_SERVER_CMD:-}" && ! -x "$BIN" ]]; then
  echo "building playout-server..." >&2
  (cd "$ROOT" && cargo build -p playout-server) >&2 || { echo "SKIP: cannot build playout-server" >&2; exit 77; }
fi

PIDS=()
cleanup() { for p in "${PIDS[@]:-}"; do [[ -n "$p" ]] && kill "$p" 2>/dev/null; done; }
trap cleanup EXIT

free_port() {
  if [[ -n "${E2E_PORT:-}" ]]; then echo "$E2E_PORT"; return; fi
  local p
  for _ in $(seq 1 50); do
    p=$((20000 + RANDOM % 10000))
    lsof -nP -iUDP:"$p" >/dev/null 2>&1 || { echo "$p"; return; }
  done
  echo "no free port" >&2; return 1
}

wait_pid() { # PID TIMEOUT_SECS -> 0 if exited in time (sets WAIT_RC)
  local pid=$1 t=$2 i=0
  while kill -0 "$pid" 2>/dev/null; do ((i++ >= t * 10)) && return 1; sleep 0.1; done
  wait "$pid" 2>/dev/null; WAIT_RC=$?
  return 0
}

FAILS=()
WARNS=()
CUR=""
fail() { echo "  SCENARIO FAIL: $*"; FAILS+=("$CUR: $*"); }

echo "== preparing media (3 barcode clips, 2 s TS segments) in $OUT/media"
CLIP_SECS="${E2E_CLIP_SECS:-14}"
"${PLAN[@]}" media "$OUT/media" --secs "$CLIP_SECS" >"$OUT/media.log" 2>&1 || { cat "$OUT/media.log" >&2; echo "media generation failed" >&2; exit 2; }

run_scenario() {
  local name=$1 d="$OUT/$1" ts srt_port
  rm -rf "$d"; mkdir -p "$d"; ts="$d/capture.ts"
  "${PLAN[@]}" plan "$name" "$OUT/media" "$d" || { fail "plan"; return; }
  # shellcheck disable=SC1091
  source "$d/scenario.env"
  echo "  $DESC"
  # 1. mock gateway
  python3 -I "$ROOT/tests/mock_tams/mock_tams.py" --config "$d/mock.json" >"$d/mock.log" 2>&1 &
  local mpid=$!; PIDS+=("$mpid")
  for _ in $(seq 1 100); do grep -q MOCK_TAMS_READY "$d/mock.log" 2>/dev/null && break; kill -0 "$mpid" 2>/dev/null || break; sleep 0.1; done
  grep -q MOCK_TAMS_READY "$d/mock.log" || { fail "mock TAMS did not start: $(tail -n 3 "$d/mock.log")"; return; }
  # 2. SRT listener (the capture)
  srt_port=$(free_port) || { fail "no port"; return; }
  srt-live-transmit -a:no -to:180 -tm:1 -q "srt://:$srt_port?mode=listener&latency=120" "file://con" >"$ts" 2>"$d/recv.log" &
  local rpid=$!; PIDS+=("$rpid")
  for _ in $(seq 1 50); do lsof -nP -iUDP:"$srt_port" >/dev/null 2>&1 && break; sleep 0.1; done
  # 3. server
  local envs=("TAMS_URL=$ORIGIN" "TAMS_AUTH_MODE=$AUTH_MODE")
  [[ -n "$API_TOKEN" ]] && envs+=("TAMS_API_TOKEN=$API_TOKEN")
  [[ -n "$PAT" ]] && envs+=("OSC_ACCESS_TOKEN=$PAT" "TAMS_OSC_TOKEN_URL=$TOKEN_URL" "TAMS_OSC_SERVICE_ID=eyevinn-tams-gateway" "TAMS_ALLOW_GATEWAYS=$ORIGIN")
  # a skipped item is not covered with fill in these scenarios (unreachable media is covered per segment)
  envs+=("PLAYOUT_SKIP_FALLBACK=0")
  # shellcheck disable=SC2086
  env -u TAMS_API_TOKEN -u OSC_ACCESS_TOKEN -u TAMS_OSC_TOKEN_URL -u TAMS_OSC_SERVICE_ID -u TAMS_ALLOW_GATEWAYS -u PLAYOUT_SKIP_FALLBACK "${envs[@]}" $SERVER_CMD run --playlist "$d/playlist.json" \
    --srt-uri "srt://127.0.0.1:$srt_port?streamid=$STREAMID$EXTRA" >"$d/server.log" 2>&1 &
  local spid=$!; PIDS+=("$spid")
  if [[ -n "$MIDRUN" ]]; then
    ( sleep "${MIDRUN#*@}"; curl -s -X POST "$ORIGIN/_admin/${MIDRUN%@*}" >/dev/null ) &
    PIDS+=("$!")
  fi
  local limit=$(python3 -c "print(int(float('$EXPECT_SECS')*2+60))")
  if ! wait_pid "$spid" "$limit"; then fail "server did not exit within ${limit}s after the last item"; kill "$spid" 2>/dev/null
  else [[ $WAIT_RC -eq 0 ]] || fail "server exit code $WAIT_RC at end of playlist (expected 0)"; fi
  wait_pid "$rpid" 15 || { kill "$rpid" 2>/dev/null; wait "$rpid" 2>/dev/null; }
  if grep -qiE "panicked at|stack backtrace" "$d/server.log"; then fail "server panicked (see $d/server.log)"; fi
  if [[ ! -s "$ts" ]]; then fail "no data received (server log tail: $(tail -n 3 "$d/server.log" | tr '\n' ' '))"
  else
    echo "  captured $(wc -c <"$ts") bytes"
    # 4. analyses
    python3 -I "$ROOT/tests/e2e/analyze_ts.py" "$ts" --format 1280x720@25 --expect-duration "$EXPECT_SECS" --duration-tol 0.5 >"$d/analyze.txt" 2>&1
    local rc=$?
    if ((rc == 0)); then echo "  analyze_ts: PASS"; else fail "analyze_ts rc=$rc ($d/analyze.txt)"; grep -E "FAIL|RESULT|  - " "$d/analyze.txt" | head -12 | sed 's/^/    /'; fi
    python3 -I "$ROOT/tests/e2e/check_m2_output.py" "$ts" "$d/expect.json" --json "$d/order.json" >"$d/order.txt" 2>&1
    rc=$?
    sed 's/^/    /' "$d/order.txt"
    ((rc == 0)) || fail "item order/timing check ($d/order.txt)"
    if [[ "${E2E_QG:-1}" != 0 ]]; then
      # shellcheck disable=SC2086
      python3 -I "$ROOT/tests/quality/quality_gate.py" "$ts" --json "$d/quality.json" --text "$d/quality.txt" \
        --markdown "$d/quality.md" --quiet ${E2E_QG_ARGS:-}
      rc=$?
      grep -E "^\[(FAIL|SKIPPED|WARN)|^RESULT" "$d/quality.txt" | sed 's/^/    /'
      if ((rc != 0)); then fail "quality gate FAILED ($d/quality.txt)"; else echo "  quality gate: PASS"; fi
    fi
  fi
  # 5. mock-side evidence
  "${PLAN[@]}" verify "$name" "$d" "$d/server.log" | tee "$d/verify.txt" | sed 's/^/    /'
  grep -q '^\[FAIL\]' "$d/verify.txt" && fail "mock-side verification ($d/verify.txt)"
  grep '^\[WARN\]' "$d/verify.txt" | while read -r l; do echo "  note: $l"; done
  kill "$mpid" 2>/dev/null; wait "$mpid" 2>/dev/null
}

SCEN=("$@"); [[ ${#SCEN[@]} -eq 0 || "${SCEN[0]}" == all ]] && SCEN=(basic static-token osc-flaky osc-revoke deleted-segment flow-404 expired-url transient-500 mirror-failover)
for s in "${SCEN[@]}"; do
  CUR=$s
  echo "== scenario: $s"
  "${PLAN[@]}" list | grep -q "^$s	" || { echo "unknown scenario $s" >&2; exit 2; }
  run_scenario "$s"
done

echo
if ((${#FAILS[@]})); then
  echo "E2E M2: FAIL"; printf '  - %s\n' "${FAILS[@]}"; exit 1
fi
echo "E2E M2: PASS (${SCEN[*]})"
