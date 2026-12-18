#!/usr/bin/env bash
# coturn test harness for the M4 WHEP/TURN work (docs/ARCHITECTURE.md, QA item 1). Test-only: loopback, throwaway CA, random secrets.
#
# Usage:
#   scripts/turn-harness.sh start [PROFILE] [--udp-port N] [--tcp-port N] [--tls-port N] [--min-port N] [--max-port N] [--secret S (REST profiles: test-chosen secret, e.g. a sentinel)]
#   scripts/turn-harness.sh env      [-q]    print `export ...` lines for the running instance (secrets included: eval it, do not log it)
#   scripts/turn-harness.sh status           running? ports, profile, dir
#   scripts/turn-harness.sh log [N]          tail the coturn log (default 40 lines)
#   scripts/turn-harness.sh allocations      count TCP/TLS allocations seen in the log (client side) -- used by W2/W3 assertions
#   scripts/turn-harness.sh udp-check PID    fail if PID owns a UDP socket bound to a non-loopback address (W2 "no UDP" proof)
#   scripts/turn-harness.sh stop             stop coturn and remove the temp dir (CA key, cert, secrets)
#   scripts/turn-harness.sh restart-ca       replace the server cert by one signed by a NEW unrelated CA (wrong-CA scenario, W3); CA file in env changes only for WRONG_CA_FILE
#
# Profiles (what coturn listens on for CLIENTS; relay endpoints are always UDP sockets on 127.0.0.1 INSIDE coturn, so client<->coturn is TCP/TLS only):
#   tcp-rest    plain TCP :3478 only,  TURN REST (use-auth-secret)         [default; S1, W2, W4]
#   tls-rest    TLS only :5349,        TURN REST                           [S0b, W3]
#   both-rest   TCP :3478 + TLS :5349, TURN REST
#   tcp-static  plain TCP only,        static long-term user               [W2 with WHEP_TURN_USERNAME/CREDENTIAL]
#   tls-static  TLS only,              static long-term user
#   both-static TCP + TLS,             static long-term user
#   udp-rest    UDP only :3478 (--udp-port N overrides), TURN REST          [WHEP_TURN_ALLOW_UDP test; like the OSC uTURN block]
#   udp-static  UDP only,              static long-term user
# Only the udp-* profiles enable a UDP client listener; no profile enables DTLS (--no-dtls). Everything binds to 127.0.0.1.
#
# Output of `env` (all values random per run, nothing is committed; state lives in a 0700 temp dir):
#   TURN_HARNESS_DIR TURN_HARNESS_PROFILE TURN_HARNESS_PID TURN_HOST(127.0.0.1) TURN_TCP_PORT TURN_TLS_PORT(or empty) TURN_REALM
#   TURN_CA_FILE        PEM of the throwaway CA that signed the server cert (use as WHEP_TURN_CA_FILE / --turns-ca)
#   TURN_WRONG_CA_FILE  PEM of an unrelated CA (must be rejected: W3 negative case)
#   TURN_URL_UDP        turn:127.0.0.1:3478?transport=udp (udp-* profiles)
#   TURN_URL_TCP        turn:127.0.0.1:3478?transport=tcp      TURN_URL_TLS  turns:127.0.0.1:5349?transport=tcp   (only the ones the profile serves)
#   rest profiles:   TURN_SECRET (-> WHEP_TURN_SECRET), TURN_USER_LABEL=playout
#   static profiles: TURN_USERNAME, TURN_CREDENTIAL (-> WHEP_TURN_USERNAME / WHEP_TURN_CREDENTIAL)
# Server cert: CN=localhost, SAN DNS:localhost,DNS:playout.test,IP:127.0.0.1 (so turns:127.0.0.1 and turns:localhost both verify).
# Exit: 0 ok, 1 failure/assertion, 2 usage/tools missing.
set -uo pipefail
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STATE_PTR="$ROOT/target/turn-harness.state"   # one line: path of the temp dir (under target/, git-ignored; the dir itself is in $TMPDIR)
REALM=playout.test
HOST=127.0.0.1

die() { echo "turn-harness: $*" >&2; exit "${2:-1}"; }
need() { for t in "$@"; do command -v "$t" >/dev/null || die "missing tool: $t" 2; done; }
dir_of() { [[ -f "$STATE_PTR" ]] && cat "$STATE_PTR" || true; }
alive() { local d; d="$(dir_of)"; [[ -n "$d" && -f "$d/pid" ]] && kill -0 "$(cat "$d/pid")" 2>/dev/null; }
rand() { openssl rand -hex "${1:-16}"; }

cmd_start() {
  need turnserver openssl lsof
  local fixed_secret="" profile=tcp-rest udp_port=3478 tcp_port=3478 tls_port=5349 minp=49160 maxp=49200
  if [[ $# -gt 0 && "$1" != --* ]]; then profile="$1"; shift; fi
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --tcp-port) tcp_port="$2"; shift 2;; --udp-port) udp_port="$2"; shift 2;; --tls-port) tls_port="$2"; shift 2;;
      --min-port) minp="$2"; shift 2;; --max-port) maxp="$2"; shift 2;; --secret) fixed_secret="$2"; shift 2;;
      *) die "unknown option $1" 2;;
    esac
  done
  local transports auth
  case "$profile" in
    tcp-rest) transports=tcp; auth=rest;; tls-rest) transports=tls; auth=rest;; both-rest) transports=both; auth=rest;;
    udp-rest) transports=udp; auth=rest;; udp-static) transports=udp; auth=static;;
    tcp-static) transports=tcp; auth=static;; tls-static) transports=tls; auth=static;; both-static) transports=both; auth=static;;
    *) die "unknown profile '$profile' (tcp-rest|tls-rest|both-rest|tcp-static|tls-static|both-static|udp-rest|udp-static)" 2;;
  esac
  if alive; then die "already running (dir $(dir_of)); run 'stop' first"; fi
  mkdir -p "$ROOT/target"
  local d; d="$(mktemp -d "${TMPDIR:-/tmp}/playout-turn.XXXXXX")" || die "mktemp failed"
  chmod 700 "$d"

  # --- throwaway CA + server cert (never leaves $d) ---
  ( cd "$d" && umask 077
    openssl req -x509 -newkey rsa:2048 -nodes -keyout ca.key -out ca.pem -days 2 -subj "/CN=playout-test-ca" >/dev/null 2>&1 &&
    openssl req -x509 -newkey rsa:2048 -nodes -keyout wrong-ca.key -out wrong-ca.pem -days 2 -subj "/CN=playout-wrong-ca" >/dev/null 2>&1 &&
    openssl req -newkey rsa:2048 -nodes -keyout server.key -out server.csr -subj "/CN=localhost" >/dev/null 2>&1 &&
    printf 'basicConstraints=CA:FALSE\nkeyUsage=digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\nsubjectAltName=DNS:localhost,DNS:%s,IP:127.0.0.1\n' "$REALM" > ext.cnf &&
    openssl x509 -req -in server.csr -CA ca.pem -CAkey ca.key -CAcreateserial -out server.pem -days 2 -extfile ext.cnf >/dev/null 2>&1 ) \
    || { rm -rf "$d"; die "certificate generation failed"; }

  # --- credentials: random per run ---
  local secret="" user="" cred=""
  local args=(--no-dtls --no-cli --listening-ip="$HOST" --relay-ip="$HOST" --realm="$REALM" --allow-loopback-peers
              --min-port="$minp" --max-port="$maxp" --fingerprint --no-multicast-peers --pidfile="$d/pid" --log-file="$d/coturn.log"
              --simple-log --no-stdout-log --verbose --total-quota=200 --user-quota=100 --stale-nonce=600
              --cert="$d/server.pem" --pkey="$d/server.key")
  if [[ $auth == rest ]]; then
    secret="${fixed_secret:-$(rand 20)}"
    args+=(--use-auth-secret --static-auth-secret="$secret")
  else
    user="u$(rand 4)"; cred="$(rand 16)"
    args+=(--lt-cred-mech --user="$user:$cred")
  fi
  [[ $transports != udp ]] && args+=(--no-udp)
  case "$transports" in
    udp)  args+=(--listening-port="$udp_port" --no-tcp --no-tls);;
    tcp)  args+=(--listening-port="$tcp_port" --no-tls);;
    tls)  args+=(--no-tcp --tls-listening-port="$tls_port");;
    both) args+=(--listening-port="$tcp_port" --tls-listening-port="$tls_port");;
  esac
  # coturn reads --static-auth-secret from argv; on a shared host use a config file instead (0600) so it is not visible in `ps`.
  local conf="$d/turnserver.conf"; : > "$conf"; chmod 600 "$conf"
  local a; for a in "${args[@]}"; do echo "${a#--}" >> "$conf"; done
  # 'key' lines without value are flags; "no-udp" etc. are valid in the file. 'pidfile=' etc too.
  turnserver -c "$conf" >"$d/stdout.log" 2>&1 &
  local pid=$!
  echo "$pid" > "$d/pid.launch"
  echo "$d" > "$STATE_PTR"
  # wait for the listeners
  local i ok=0
  for i in $(seq 1 50); do
    kill -0 "$pid" 2>/dev/null || break
    local up=1
    if [[ $transports == udp ]]; then lsof -nP -iUDP:"$udp_port" >/dev/null 2>&1 || up=0
    else
      [[ $transports != tls ]] && { lsof -nP -iTCP:"$tcp_port" -sTCP:LISTEN >/dev/null 2>&1 || up=0; }
      [[ $transports != tcp ]] && { lsof -nP -iTCP:"$tls_port" -sTCP:LISTEN >/dev/null 2>&1 || up=0; }
    fi
    [[ $up == 1 ]] && { ok=1; break; }
    sleep 0.1
  done
  if [[ $ok != 1 ]]; then
    echo "turn-harness: coturn did not come up; last log lines:" >&2; tail -20 "$d/coturn.log" "$d/stdout.log" >&2 2>/dev/null
    kill "$pid" 2>/dev/null; rm -rf "$d"; rm -f "$STATE_PTR"; exit 1
  fi
  echo "$pid" > "$d/pid"   # coturn may have daemonised its own pidfile; ours is authoritative
  {
    echo "TURN_HARNESS_DIR=$d"
    echo "TURN_HARNESS_PROFILE=$profile"
    echo "TURN_TRANSPORTS=$transports"
    echo "TURN_HARNESS_PID=$pid"
    echo "TURN_HOST=$HOST"
    echo "TURN_UDP_PORT=$([[ $transports == udp ]] && echo "$udp_port")"
    echo "TURN_TCP_PORT=$([[ $transports != tls && $transports != udp ]] && echo "$tcp_port")"
    echo "TURN_TLS_PORT=$([[ $transports != tcp && $transports != udp ]] && echo "$tls_port")"
    echo "TURN_REALM=$REALM"
    echo "TURN_CA_FILE=$d/ca.pem"
    echo "TURN_WRONG_CA_FILE=$d/wrong-ca.pem"
    [[ $transports == udp ]] && echo "TURN_URL_UDP=turn:$HOST:$udp_port?transport=udp"
    [[ $transports != tls && $transports != udp ]] && echo "TURN_URL_TCP=turn:$HOST:$tcp_port?transport=tcp"
    [[ $transports != tcp && $transports != udp ]] && echo "TURN_URL_TLS=turns:$HOST:$tls_port?transport=tcp"
    if [[ $auth == rest ]]; then echo "TURN_SECRET=$secret"; echo "TURN_USER_LABEL=playout"; else echo "TURN_USERNAME=$user"; echo "TURN_CREDENTIAL=$cred"; fi
    true
  } > "$d/env"
  chmod 600 "$d/env"
  echo "turn-harness: started profile=$profile pid=$pid dir=$d (tcp=${tcp_port} tls=${tls_port}; client listeners: $transports; relay UDP ${minp}-${maxp} on $HOST inside coturn)"
}

cmd_env() {
  alive || die "not running (start it first)"
  local d; d="$(dir_of)"
  [[ "${1:-}" == -q ]] && { cat "$d/env"; return; }
  sed -E 's/^([A-Z_]+)=(.*)$/export \1=\x27\2\x27/' "$d/env"
}

cmd_status() {
  if alive; then local d; d="$(dir_of)"; echo "running pid=$(cat "$d/pid") dir=$d"; grep -E '^TURN_(HARNESS_PROFILE|TCP_PORT|TLS_PORT|URL_)' "$d/env"; else echo "not running"; return 1; fi
}

cmd_log() { alive || die "not running"; tail -n "${1:-40}" "$(dir_of)/coturn.log"; }

# Count client-side allocations per transport in the coturn log. coturn logs lines like
#   "... session 001000000000000001: realm <playout.test> user <...>: incoming packet ALLOCATE processed, success"
#   "... session ...: new, realm=<...>, username=<...>, lifetime=600, cipher=..., method=TLS/TCP"   (verbose)
cmd_allocations() {
  alive || die "not running"
  local d log; d="$(dir_of)"; log="$d/coturn.log"
  local tcp_port tls_port udp_port succ authe sess_tcp=0 sess_tls=0 sess_udp=0
  tcp_port="$(grep '^TURN_TCP_PORT=' "$d/env" | cut -d= -f2)"; tls_port="$(grep '^TURN_TLS_PORT=' "$d/env" | cut -d= -f2)"
  udp_port="$(grep '^TURN_UDP_PORT=' "$d/env" | cut -d= -f2)"
  # UDP client sockets are not logged with the local port; one "allocation new" line per allocation
  [[ -n "$udp_port" ]] && sess_udp="$(grep -c 'allocation new' "$log" 2>/dev/null || true)"
  succ="$(grep -c 'ALLOCATE processed, success' "$log" 2>/dev/null || true)"
  authe="$(grep -cE 'user <[^>]+>: incoming packet .* error (401|438)' "$log" 2>/dev/null || true)"
  # one "allocation new" line per allocation, carrying the session id; the transport is the local port of that session's "closed"/"new" line
  [[ -n "$tcp_port" ]] && sess_tcp="$(grep -E 'session [0-9]+' "$log" | grep -E "local 127.0.0.1:$tcp_port," | grep -oE 'session [0-9]+' | sort -u | wc -l | tr -d ' ')"
  [[ -n "$tls_port" ]] && sess_tls="$(grep -E 'session [0-9]+' "$log" | grep -E "local 127.0.0.1:$tls_port," | grep -oE 'session [0-9]+' | sort -u | wc -l | tr -d ' ')"
  echo "allocate_success=${succ:-0} allocate_auth_errors=${authe:-0}  (401/438 for an identified user = bad/expired credential) sessions_on_tcp_port=${sess_tcp} sessions_on_tls_port=${sess_tls} sessions_on_udp_port=${sess_udp}"
}

# W2: the playout process must not own a UDP socket bound to a non-loopback address. Also reports any UDP socket at all.
cmd_udp_check() {
  local pid="${1:-}"; [[ -n "$pid" ]] || die "usage: udp-check PID" 2
  need lsof
  local out; out="$(lsof -nP -a -p "$pid" -iUDP 2>/dev/null | tail -n +2)"
  local bad=0 line
  while IFS= read -r line; do
    [[ -z "$line" ]] && continue
    # NAME column is the last field, e.g. "*:5353", "127.0.0.1:50000", "192.168.1.5:4000", "[::1]:123"
    local name; name="$(awk '{print $(NF)}' <<<"$line")"
    case "$name" in 127.0.0.1:*|\[::1\]:*|localhost:*) ;; *) echo "NON-LOOPBACK UDP: $line"; bad=1;; esac
  done <<<"$out"
  [[ -n "$out" ]] && echo "udp sockets of pid $pid:" && echo "$out"
  [[ $bad == 0 ]] && echo "udp-check: OK (no UDP socket on a non-loopback address)"
  return $bad
}

cmd_restart_ca() {  # re-issue the server cert from the "wrong" CA and swap it in (coturn reloads certs on SIGUSR2? it does not: restart).
  alive || die "not running"
  local d; d="$(dir_of)"
  ( cd "$d" && umask 077 && openssl x509 -req -in server.csr -CA wrong-ca.pem -CAkey wrong-ca.key -CAcreateserial -out server.pem -days 2 -extfile ext.cnf >/dev/null 2>&1 ) || die "re-sign failed"
  local profile; profile="$(grep '^TURN_HARNESS_PROFILE=' "$d/env" | cut -d= -f2)"
  echo "turn-harness: server cert now signed by the wrong CA; restart coturn with 'stop' + 'start $profile' is NOT needed for the usual W3 negative (use TURN_WRONG_CA_FILE as the client trust anchor instead)" >&2
}

cmd_stop() {
  local d; d="$(dir_of)"
  [[ -n "$d" ]] || { echo "turn-harness: nothing to stop"; return 0; }
  if [[ -f "$d/pid" ]]; then
    local pid; pid="$(cat "$d/pid")"
    kill "$pid" 2>/dev/null
    for _ in $(seq 1 30); do kill -0 "$pid" 2>/dev/null || break; sleep 0.1; done
    kill -9 "$pid" 2>/dev/null || true
  fi
  case "$d" in */playout-turn.*) rm -rf "$d";; *) echo "turn-harness: refusing to rm unexpected dir $d" >&2;; esac
  rm -f "$STATE_PTR"
  echo "turn-harness: stopped"
}

sub="${1:-}"; shift || true
case "$sub" in
  start) cmd_start "$@";; env) cmd_env "$@";; status) cmd_status;; log) cmd_log "$@";;
  allocations) cmd_allocations;; udp-check) cmd_udp_check "$@";; stop) cmd_stop;; restart-ca) cmd_restart_ca;;
  ""|-h|--help|help) sed -n '2,34p' "${BASH_SOURCE[0]}"; exit 0;;
  *) die "unknown subcommand '$sub'" 2;;
esac
