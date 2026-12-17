# Milestone 2 end-to-end tests (TAMS playlist -> SRT)

`scripts/e2e-m2.sh` runs the server against a **mock TAMS gateway**, captures the MPEG-TS over SRT and verifies
transport validity, broadcast quality, item order and timing. Everything is Python stdlib plus ffmpeg, GStreamer
(clip generation only) and `srt-live-transmit`.

## Run

```bash
scripts/e2e-m2.sh                       # all scenarios against $PLAYOUT_BIN (default target/debug/playout-server)
scripts/e2e-m2.sh basic osc-flaky       # selected scenarios;  scripts/e2e-m2.sh list  prints them
E2E_STANDIN=1 scripts/e2e-m2.sh         # harness self-test with the stand-in server (no real server involved)
python3 -I tests/mock_tams/selftest.py  # mock gateway contract self-test (73 checks, ~10 s)
```

The script calls `$E2E_SERVER_CMD run --playlist FILE --srt-uri srt://127.0.0.1:PORT?streamid=e2e-m2` (E2E_SERVER_CMD defaults
to `$PLAYOUT_BIN`) with these env vars: `TAMS_URL`, `TAMS_AUTH_MODE` (`none|static|osc`), `TAMS_API_TOKEN` (static),
`OSC_ACCESS_TOKEN` (osc, a fake PAT) and `TAMS_OSC_TOKEN_URL` (osc, the mock's `/servicetoken`; the real client must
accept a plain-http token URL when this override is set). The server must exit 0 after the last item. Exit status of the
script: 0 pass, 1 failure, 77 server binary unavailable, 2 usage/tools missing. Output per scenario in `$E2E_OUT/<scenario>/`
(default `target/e2e-m2`): `capture.ts`, `server.log`, `mock.log`, `playlist.json`, `expect.json`, `analyze.txt`, `order.txt|json`,
`quality.{json,txt,md}`, `verify.txt`, `mock_stats.json` (full request log of the mock).

Knobs: `E2E_QG=0` (skip the quality gate), `E2E_QG_ARGS`, `E2E_SRT_PARAMS`, `E2E_FILL_POLICY=fill|skip`,
`E2E_TRIM_TOL_FRAMES` (0), `E2E_FILL_TOL_FRAMES` (3), `E2E_TOTAL_TOL_FRAMES` (1), `E2E_ALLOW_LEAD_FILL_FRAMES` (0),
`E2E_CLIP_SECS` (14), `E2E_PORT`.

## What is checked, per scenario

1. `tests/e2e/analyze_ts.py`: sync bytes, TEI, **CC errors**, **PCR** interval/monotonic, PTS/DTS monotonic, video/audio **cadence**
   (a gap or overlap at a transition shows up here), codecs, 1280x720@25, duration = sum of trimmed items +/- 0.5 s.
2. `tests/e2e/check_m2_output.py` (the item order / timing check). The test clips carry a machine-readable barcode in the
   top-left corner (frame number, clip id, marker bit) and a per-clip tone (440/660/880 Hz), see `tests/e2e/make_m2_clip.py`.
   Decoded from the capture it proves:
   * `frames.total` the number of video frames equals the sum of the trimmed items (+/- 1 frame, `E2E_TOTAL_TOL_FRAMES`);
   * `frames.order` clip ids appear in playlist order and each item starts/ends on exactly the requested frame
     (trims are mid-segment on purpose; exact by default, `E2E_TRIM_TOL_FRAMES`), no repeat or skipped frame inside an item;
   * `frames.fill` fill (black, marker-less frames) appears only where a segment is unavailable and has the expected length;
   * `video.pts` PTS advances by exactly 40 ms across the whole stream including every transition;
   * `audio.tones` tone sequence equals the playlist order; `audio.av_sync` each tone change lands within 80 ms of the
     matching video change.
3. `tests/quality/quality_gate.py` (TR 101 290, H.264, R128, A/V drift...). Not given `--reference` (the output is a trimmed concatenation).
4. `tests/e2e/m2_plan.py verify`: evidence from the mock's side: **no `Authorization`/`x-jwt` ever sent to a presigned URL**
   (the mock answers 400 like S3 and counts it), **no credentials to another origin** (the mock's `cross_origin_link` fault and
   Host tracking), PAT only to the token service, retries/failover/refresh actually observed, and **no credentials (API token, PAT,
   any JWT) in the server log** (done criterion "no secrets in logs"; signed presigned URLs in the log only WARN).

Clips: 3 x 14 s, 1280x720@25 H.264 Main (1 s GOP) / AAC 48 kHz stereo at -23 LUFS, split into 2 s keyframe-aligned TS segments
(7 per flow) with TAI epochs 1000 s / 5000 s / 9000 s. Playlist trims (clip frames, 25 fps): item 1 `[26,187)`, item 2 `[55,175)`,
item 3 `[10,160)` = 431 frames = 17.24 s; every in/out is mid-segment and TAI timeranges are exact ns (`[1001:40000000_1007:480000000)`).
The mock lists 3 segments per page, so every item is fetched over several pages.

## Scenarios and what they expect of the server

| Scenario | Setup | Expected result |
|---|---|---|
| `basic` | open gateway, 3 items | exact order/trims/duration, gate PASS |
| `static-token` | `Authorization: Bearer <API_TOKEN>` required | same output; no 401 storm; presigned fetch without credentials |
| `osc-flaky` | PAT -> `/servicetoken`, first 2 calls 503 | same output; SAT minted after retries; SAT sent as `Authorization: Bearer` |
| `osc-revoke` | all SATs revoked at t=9 s | same output; 401 -> drop SAT -> re-mint -> retry once (WARN only if the server never talked to the gateway after t=9 s, i.e. resolved everything up front) |
| `deleted-segment` | object of segment 2 of item 2's flow answers 404 (listing intact) | stream continues; **50 frames (2 s) of black + silence replace the lost span, timeline preserved**, item 3 starts exactly on time; server exits 0 |
| `flow-404` | 4 items, item 2's flow unknown to the gateway | item 2 skipped (not on air, no fill), items 1, 3, 4 play back to back; exit 0 |
| `expired-url` | presign ttl 4 s; first listing hands out already-expired URLs | identical output to `basic`: the server re-lists and refetches; WARN if the mock saw no expired-URL 403 |
| `transient-500` | first 2 gateway API calls answer 500 | identical output to `basic` (retry with backoff) |
| `mirror-failover` | 2 `get_urls` per segment, the first 503 | identical output to `basic`, objects served from the second URL |

Expectation on a lost segment is a policy decision: the default (`fill`, timeline preserved) follows ADR 0001 s2 (black + silence on clip failure,
the stream never stops, later items stay on schedule). If the pipeline decides to drop the span instead, run with `E2E_FILL_POLICY=skip`
(then frames of the lost segment are absent and the total shrinks by 50 frames) and record the decision in the ADR.

### Expected with the real server

| Scenario | Expectation | Basis |
|---|---|---|
| basic, static-token, osc-flaky | **must pass** (M2 done criteria; token retry 5 x 0.8 s, SAT caching in ADR s14) | M2.md, ADR s14 |
| flow-404, mirror-failover, deleted-segment, osc-revoke | **expected to pass**; the specs name these behaviours (404 = gone, failover across `get_urls`, fill on failure, 401 retry once) | M2.md WS1/WS2, ADR s2, s14 |
| expired-url, transient-500 | **at risk**: ADR s4 says "URL refresh on expiry" and s14 "any other failure = unknown (retry)", but no workstream spells out re-listing for expired objects or retry/backoff on 5xx; a failure here is a finding for tams-client / pipeline, not a harness bug | ADR s4, s14 |

## Validation of the harness (stand-in server)

`tests/e2e/standin_server.py` implements `run --playlist --srt-uri` with its own mini TAMS client (auth modes, 401/5xx retry,
paging, presigned fetch without credentials, URL failover and refresh, hole/deleted-segment fill) and composes the program with
ffmpeg (exact trim on object time, black+silence fill, one continuous x264 CBR GOP-50 encode, real-time paced, srt-live-transmit
caller). It is a **test fixture, not a model of the product**: it downloads every segment before going on air, so it does not
prove timing-dependent behaviour such as URL expiry while playing. With it all nine scenarios pass (see the QA report); the checker
was also run against deliberately wrong expectations/captures (trim off by one frame, swapped items, missing frames, dropped
audio, wrong fill policy) and fails each for the right check.

## Mock TAMS gateway

`tests/mock_tams/`: `mock_tams.py` (server and CLI), `taitime.py` (exact-ns TAI timestamps/timeranges), `segmenter.py`
(clip -> 2 s keyframe-aligned MPEG-TS, `manifest.json`), `selftest.py`. Start it by hand:

```bash
python3 -I tests/mock_tams/segmenter.py clip.mp4 /tmp/flow1 --secs 2 --epoch 1000      # clip from scripts/gen-test-clip.sh
cat > /tmp/mock.json <<'JSON'
{"port": 8099, "default_limit": 3,
 "auth": {"mode": "static", "api_token": "dev-token"},
 "presign": {"ttl_s": 300},
 "flows": [{"id": "11111111-1111-4111-8111-111111111111", "segments_dir": "/tmp/flow1", "epoch_s": 1000}]}
JSON
python3 -I tests/mock_tams/mock_tams.py --config /tmp/mock.json
curl -H 'Authorization: Bearer dev-token' 'http://127.0.0.1:8099/flows/11111111-1111-4111-8111-111111111111/segments?limit=2&include_object_timerange=true'
curl -X POST localhost:8099/_admin/faults -d '{"deleted_segments": {"1111...": [2]}}'   # switch faults at runtime
```

API shape (ADR s14): `GET /flows/{id}` (`essence_parameters.frame_rate/frame_width/frame_height`, `codec`, `container: video/mp2t`;
`urn:x-nmos:format:multi` with `flow_collection` video+audio members, audio member `essence_parameters.sample_rate/channels`
and `container_mapping.audio_track`), `GET /flows/{id}/segments` (`timerange`, `limit`, `reverse_order`, `page`,
`include_object_timerange`; `X-Paging-Limit`, `X-Paging-NextKey` and `Link: <...>; rel="next"`; items with `object_id`, `timerange`,
`ts_offset`, `object_timerange`, `get_urls[]`), presigned objects under `/objects/<id>?X-Expires=..&X-Signature=..` with
`Content-Type: video/mp2t`, `Range`/`HEAD`, expiry (`presign.ttl_s`), no credentials accepted. Auth: `none`, `static`, `osc`
(`POST /servicetoken`, header `x-pat-jwt`, body `{"serviceId"}` -> `{token, expiry}` with expiry in epoch **seconds**; the SAT is an
HS256 JWT accepted as `Authorization: Bearer` and as `x-jwt`, bare or `Bearer`; `auth.accept_headers` restricts that to test the
header fallback). 401 on missing/invalid/expired/revoked tokens. Fault switches and admin endpoints are listed in the header of `mock_tams.py`.

Assumptions made where the spec was not available locally (to be confirmed against a real gateway, see ADR s14 "QA must verify"):
the `container_mapping.audio_track` payload shape, `expiry` units of the token service, `page` as the query name of the paging key,
S3-style XML errors (403 expired, 404 NoSuchKey, 400 for presigned + Authorization), and that member flows of a multi flow list
the same muxed segments. Not implemented: live-edge long-poll (`newer_than`/`wait_ms`, optional per M2.md), POST/PUT write APIs.

## CI

Suggested job (needs ffmpeg, GStreamer with x264/textoverlay, `srt-live-transmit`; TSDuck for strict gate runs):

```yaml
- run: python3 -I tests/mock_tams/selftest.py
- run: QG_STRICT=1 scripts/e2e-m2.sh      # with a built playout-server that has the `run` subcommand
```
