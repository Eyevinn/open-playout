# Open Playout as a Liivo/OSC block

Image: `ghcr.io/eyevinn/open-playout:<version>` (built by `.github/workflows/ci.yml` on `v*` tags).
Catalog metadata: `catalog/service.json`. Design rules: ADR 0001 section 10.

- Non-root (uid 10001), stateless (nothing persisted; `/tmp` only holds the fetched playlist and the GStreamer registry).
- One HTTP port (`HTTP_PORT`, default 8080): control API, WHEP (`/whep`), viewer (`/monitor`), `GET /health`
  (liveness), `GET /ready` (503 until the pipeline runs), `GET /version`, `GET /openapi.json`.
- **No UDP is published.** SRT is caller mode (outbound, towards `eyevinn-srt-splice`); the WebRTC monitor is
  relay-only over TCP/TLS TURN.
- Docker `HEALTHCHECK` = `GET /ready` on `$HTTP_PORT`.
- Secrets: pass sensitive options as `{{secrets.NAME}}` references; the platform resolves them before start.
  The entrypoint refuses to start if a literal `{{secrets.` is still present (reports the variable name only).
  The server never logs secret values (`hide_env_values`, redacted `Debug`); the smoke test greps the logs for sentinels.
- Suggested resources: 1 vCPU+ and 1024 MiB (two x264 encoders + decoders; srt-splice uses 512 MiB). Not yet measured with real media.

## Environment variables

Sensitive = pass as `{{secrets.NAME}}`. All variables are read by the server itself (clap `env`); the entrypoint
only validates, sets block defaults for the two `PLAYOUT_ALLOW_EMPTY`/`PLAYOUT_IDLE_AFTER_END` rows and `WHEP_ICE_TRANSPORT_POLICY`.

### Output and playlist

| Variable | Default | Sensitive | Meaning |
|---|---|---|---|
| `PLAYOUT_SRT_URI` | none, **required** | **yes** (may carry `passphrase=`) | `srt://HOST:PORT?streamid=ID[&passphrase=..&latency=..]`, caller mode only |
| `PLAYOUT_PLAYLIST_URL` | none | no (value never logged) | Initial playlist JSON fetched at start (20 s timeout, 3 tries) |
| `PLAYOUT_PLAYLIST_JSON` | none | no (value never logged) | Inline initial playlist JSON. Precedence: `--playlist` file > JSON > URL. Optional in the block: none = empty start |
| `PLAYOUT_ALLOW_EMPTY` | `true` (entrypoint; server default off) | no | Start without a playlist: black/silence until `PUT /playlist` |
| `PLAYOUT_IDLE_AFTER_END` | `true` (entrypoint; server default off) | no | With `loop:false`, idle in black after the last item instead of exiting |
| `PLAYOUT_FORMAT` | `1280x720@25` | no | program format `WxH@FPS` (audio 48 kHz stereo) |
| `PLAYOUT_VIDEO_BITRATE_KBPS` | `4000` | no | program video CBR kbit/s |
| `PLAYOUT_AUDIO_BITRATE_KBPS` | `128` | no | program audio kbit/s |
| `PLAYOUT_RESOLVE_AHEAD_S` | `10` | no | pre-roll the next item this many seconds ahead |
| `PLAYOUT_SKIP_FALLBACK` | `2` | no | Seconds of black/silence for an item that cannot be resolved (0 = none) |

### HTTP, control API, scheduler

| Variable | Default | Sensitive | Meaning |
|---|---|---|---|
| `HTTP_PORT` | `8080` | no | HTTP port |
| `CONTROL_ADDR` | `0.0.0.0` | no | Bind address (owner decision: 0.0.0.0) |
| `CONTROL_API_TOKEN` | unset (no auth, startup warning) | **yes** | Bearer token for control routes and `/whep` |
| `PLAYOUT_FROZEN_HORIZON_MS` | `10000` | no | Items inside this horizon cannot be edited without a take |
| `PLAYOUT_WINDOW_AHEAD_MS` | `20000` | no | Live-item resolve window |
| `PLAYOUT_LIVE_DELAY_MS` | `6000` | no | Live start position is head minus this |
| `PLAYOUT_TAKE_TIMEOUT_MS` | `3000` | no | Take waits this long for first frame, then black |
| `PLAYOUT_HARD_TIME_OVERRUN` | `cut` | no | `cut`, `extend` or `skip_next` |
| `PLAYOUT_EVENT_LOG` | unset | no | Write final playlist and events to this file at exit (QA; needs a writable path) |
| `SCTE35_ENABLED` | `true` | no | Inject SCTE-35 from the playlist |
| `SCTE35_PID` | `500` | no | SCTE-35 PID |
| `SCTE35_PREROLL_MS` | `6000` | no | 5000..=8000 and below the frozen horizon |
| `SCTE35_NULL_INTERVAL_MS` | `2000` | no | `splice_null` heartbeat (0 = none) |

### TAMS access

| Variable | Default | Sensitive | Meaning |
|---|---|---|---|
| `TAMS_AUTH_MODE` | unset (none) | no | `static`, `osc` or `none` |
| `TAMS_API_TOKEN` | unset | **yes** | Static bearer token |
| `OSC_ACCESS_TOKEN` | unset | **yes** | OSC personal access token, exchanged for a short-lived SAT |
| `TAMS_URL` | unset | no | Comma list of gateway origins the static token may be sent to (token is refused for other origins) |
| `TAMS_AUTH_HEADER` | unset | no | `authorization`, `xjwt` or `both` |
| `TAMS_OSC_SERVICE_ID` | derived from gateway host | no | OSC service id the SAT is scoped to |
| `TAMS_OSC_TOKEN_URL` | unset | no | Override token service URL (tests) |
| `TAMS_ALLOW_GATEWAYS` | unset | no | Extra origins a SAT may go to (private gateways/tests) |
| `PLAYOUT_LIVE_POLL_MS` | `500` | no | Live flow poll interval, 10..=60000 |

### WebRTC confidence monitor (WHEP)

| Variable | Default | Sensitive | Meaning |
|---|---|---|---|
| `WHEP_ENABLED` | `true` | no | Enable the monitor |
| `WHEP_ICE_TRANSPORT_POLICY` | `relay` if `WHEP_TURN_URLS` is set (entrypoint), else `all` | no | `relay` requires TURN URLs (startup error otherwise) |
| `WHEP_TURN_URLS` | unset | no | `turn:h:3478?transport=tcp`, `turns:h:5349?transport=tcp` (comma list) |
| `WHEP_TURN_USERNAME` | unset | no | Static TURN user |
| `WHEP_TURN_CREDENTIAL` | unset | **yes** | Static TURN password |
| `WHEP_TURN_SECRET` | unset | **yes** | TURN REST shared secret (wins over static creds) |
| `WHEP_TURN_CRED_TTL_S` | `3600` | no | REST credential lifetime |
| `WHEP_TURN_USER_LABEL` | `playout` | no | REST username label |
| `WHEP_TURN_CA_FILE` | unset | no | Extra PEM CA for `turns:` (needs a mounted file) |
| `WHEP_STUN_URLS` | unset | no | `stun:` URLs (UDP; useless in relay-only) |
| `WHEP_MAX_VIEWERS` | `4` | no | 1..=50 |
| `WHEP_VIDEO_SIZE` / `WHEP_VIDEO_FPS` / `WHEP_VIDEO_KBPS` / `WHEP_AUDIO_KBPS` / `WHEP_KEYINT_S` | `640x360` / `15` / `800` / `64` / `2` | no | Monitor encode settings |
| `WHEP_CORS_ORIGINS` | `*` | no | Comma list |
| `WHEP_CONNECT_TIMEOUT_MS` / `WHEP_GATHER_TIMEOUT_MS` / `WHEP_IDLE_TIMEOUT_MS` | `20000` / `4000` / `10000` | no | Session timeouts |

### Tuning and diagnostics

| Variable | Default | Meaning |
|---|---|---|
| `PLAYOUT_QP_MIN` | `20` | x264 minimum QP |
| `PLAYOUT_VBV_BUF_MS` | `140` | x264 VBV buffer |
| `RUST_LOG` | `info` | Log filter (stderr) |
| `GST_DEBUG` | unset | GStreamer debug (may be verbose, no secrets expected) |

Test-only, not for blocks: `WHEP_ICE_LOOPBACK`, `PLAYOUT_MONITOR_FAULT`.

## Build and smoke

```sh
docker build -t open-playout:dev .
docker run --rm open-playout:dev --version
docker run -d -p 8080:8080 -e PLAYOUT_SRT_URI='srt://HOST:PORT?streamid=x' \
  -e PLAYOUT_PLAYLIST_JSON="$(cat examples/playlist.json)" open-playout:dev
curl -i localhost:8080/ready
```

Public paths (reachable without the OSC gate) are left to the catalog entry; the recommendation is
`^/monitor,^/health,^/ready,^/version` and keeping the control API and `/whep` behind the gate or `CONTROL_API_TOKEN`.
