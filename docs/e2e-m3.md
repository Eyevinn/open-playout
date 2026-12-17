# M3 end-to-end harness (S1-S15)

Spec: `docs/milestones/M3.md` (agent-team repo). Run: `scripts/e2e-m3.sh [list|all|fast|selftest|S1 S2 ...]`.

## Pieces
| File | Purpose |
|---|---|
| `tests/mock_tams/mock_tams.py` | Mock gateway + **live flows**: `live` flow option, real-time segment publication, `newer_than`/`wait_ms` long-poll (`longpoll:false` = ignored), `gap_at`, `retention_s`, `stop_after`, admin `/_admin/live[/start\|pause\|gap\|stop]`, `object_slow_flows`, `report_ts_offset:false` (gateway 0.3.0: ts_offset 0:0). Request log has `waited_ms`. |
| `tests/mock_tams/segmenter.py --align` | Timeline-aligned objects: PTS of every object = its flow-timeline position (ts_offset 0, mod 2^33); epoch 95440 s wraps PTS inside an object (S13). |
| `tests/e2e/make_m3_clip.py` | ffmpeg-only barcode clip (frame counter + clip id, per-item tone), up to 2621 s. |
| `tests/e2e/m3_lib.py` | media table (A,B,C,D,X,LIVE,WRAP,SOAKLIVE), mock config, playlist/item builders, **control-API client** (revision/If-Match, `Resp.code`, take/cut, edit-op builders), `Timeline` (wall <-> timeline via `/status.timeline_origin_unix_ns`, RFC 3339 for hard-timed items). |
| `tests/e2e/check_m3_output.py` | Frame-accurate checkers (tolerance 1 frame): order, item start/length/first frame number, counter continuity, PTS cadence, black+silence fills, tones. |
| `tests/e2e/check_scte35.py` | Cues in the TS vs the playlist: PID/CUEI, CRC, fields, exact splice PTS (0 ticks) on an IDR, 5-8 s pre-roll, cancel, absent ids, past-dated, independent tsduck (`tstables`) cross-decode. |
| `tests/e2e/scte35_fixture.py` | Independent SCTE-35 builder + TS injector (test fixtures / negative tests). |
| `tests/e2e/recorder.py` | SRT capture with arrival times (stall check, default max gap 200 ms). |
| `tests/e2e/m3_run.py` | Scenario runner (S1..S15). `standin_control.py`: read-only fake control API around the M2 server (harness bring-up only). |
| `tests/quality/thresholds-m3.toml` | QG thresholds with `scte35.require = true` (used when the capture has a 0x86 PID). |
| `tests/e2e/m3_selftest.py`, `tests/mock_tams/selftest.py` | Self-tests (`scripts/e2e-m3.sh selftest`). |

## Skip semantics (exit 77 style)
A scenario is SKIPPED ("not implemented yet") when: control API does not answer `GET /status` with `timeline_origin_unix_ns`; `/version`
has a `features` list lacking the needed feature (`control`, `hardtime`, `live`, `scte35`); `E2E_M3_FEATURES` is set and lacks it; the
server rejects the playlist with an "unbounded/open-ended/unsupported" error; or the capture has no SCTE-35 PID. `E2E_M3_STRICT=1`
turns all of these into FAIL. Exit: 0 pass, 1 fail, 77 all skipped, 2 usage.

## Scenario status (server features at the time of writing)
Runnable now without the new server: mock/harness self-tests, S13 media path (fails: 33-bit wrap not handled yet, expected), S15 (M2 9/9).
Everything else needs the control API (M3a) / live (M3b) / SCTE-35 (M3c) and is written against C4.
`S14` soak: `E2E_M3_SOAK_SECS=3600` for the nightly (SOAKLIVE clip is 2400 s; the 16-bit counter wraps at 2621 s); replay check via `PLAYOUT_REPLAY_BIN`.

## Assumptions about C4 (not pinned down in M3.md; adjust the client in one place, `m3_lib.Control`)
- PATCH body = flattened `EditRequest` (`{"op":"replace_item","item_id":..,"item":{..},"take":true}`), `If-Match` header `"<rev>"` (quoted).
- `POST /take` and `/cut` 202 body has `expected_at_ns` (timeline ns) also under `effects[0]` for PATCH; `/events` entries carry the same key.
- `/events` is a JSON array (or `{"events":[..]}`); event kinds are matched by normalised text (`CutTo`+`HardTime`, `FillStarted`, `LiveStarved`+`behind_ns`, `take_timeout`, `CueCancel`, `CueMissed`, `late`).
- Capture start = timeline 0 (checks anchor on the first item's first frame, so a lead-in does not matter).
- Server exits 0 after the last item (as in M2).

## S14 replay hook (`PLAYOUT_REPLAY_BIN`) design note
After the soak the harness saves `/events` as `events.json` and, when `PLAYOUT_REPLAY_BIN` is set, runs
`$PLAYOUT_REPLAY_BIN replay <dir>/events.json`. Contract: the command rebuilds a fresh `Scheduler` from the recorded
`(config, playlist, [(now_ns, Event)])` log, re-feeds it, and exits 0 iff the decisions are identical to the recorded ones
(non-zero + a diff on stderr otherwise). The server therefore has to expose the input log (config, start playlist, every
`now_ns`+Event), not only the decision-level `/events`; suggested: `GET /events?since=0&log=input` or a `PLAYOUT_EVENT_LOG=<file>`
NDJSON dump, plus a `replay` subcommand (or a core test binary). Until then the check reports SKIPPED.

## Harness notes from the first real runs
- Hard-timed scenarios anchor on A's actual start (`item_started.at_ns`, ~0.5 s after timeline 0): fill length = 10 s - that offset.
- Cold takes return `expected_at_ns: null`; the harness uses the later `item_started` event (C4 detail 2).
- QG `scte35.cancel` / `scte35.null_interval` (config `null_interval_ms`) now exist in `tests/quality/qg/scte35.py`.
