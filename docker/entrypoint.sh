#!/bin/sh
# Block entrypoint: validates the environment, sets block defaults and execs `playout-server run`.
# Never prints environment values: secrets must not reach the logs. No `set -x`.
set -eu

die() { echo "entrypoint: $*" >&2; exit 2; }

# Platform {{secrets.NAME}} references are resolved by the platform before start. A literal template
# reaching us means the secret was not found; refuse to run with it (names only, never values).
for v in $(env | sed -n 's/^\([A-Za-z_][A-Za-z0-9_]*\)=.*{{ *secrets\..*/\1/p'); do
  die "$v still contains an unresolved {{secrets.*}} reference"
done

# Pass-through for `--help`, `--version` and explicit subcommands (smoke tests, debugging).
case "${1:-}" in
  --help|-h|--version|-V|play|run|help) exec /usr/local/bin/playout-server "$@" ;;
esac

[ -n "${PLAYOUT_SRT_URI:-}" ] || die "PLAYOUT_SRT_URI is required (srt://HOST:PORT?streamid=ID, caller mode)"

# Stateless block defaults: start empty (black until PUT /playlist) and idle instead of exiting when a
# non-looping playlist ends.
export PLAYOUT_ALLOW_EMPTY="${PLAYOUT_ALLOW_EMPTY:-true}"
export PLAYOUT_IDLE_AFTER_END="${PLAYOUT_IDLE_AFTER_END:-true}"

# Block default: WebRTC monitor is relay-only (no UDP exposed). Relay needs TURN, so only select it
# when TURN URLs are configured; an explicit WHEP_ICE_TRANSPORT_POLICY always wins.
if [ -z "${WHEP_ICE_TRANSPORT_POLICY:-}" ] && [ -n "${WHEP_TURN_URLS:-}" ]; then
  export WHEP_ICE_TRANSPORT_POLICY=relay
fi
if [ -z "${WHEP_TURN_URLS:-}" ] && [ "${WHEP_ENABLED:-true}" != "false" ]; then
  echo "entrypoint: warning: WHEP_TURN_URLS not set; WebRTC monitor will not be reachable through a UDP-less ingress" >&2
fi

# All settings are read from the environment by the server itself; SIGTERM is handled there.
exec /usr/local/bin/playout-server run
