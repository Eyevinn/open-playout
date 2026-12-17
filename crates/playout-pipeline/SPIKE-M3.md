# M3 Phase 0 spike: SCTE-35 injection and forced IDR (pipeline side)

Environment: GStreamer 1.28.7 (Homebrew), gstreamer-rs 0.23, rustc 1.87, tsduck (`tstables`, `tsp -P splicemonitor`),
`tests/quality/quality_gate.py`. Spike code: `examples/spike_m3.rs` (all experiments, writes a TS file),
`tests/spike_scte35.rs` (regression test of the recommended mechanism, no external tools).
The graph mirrors `program.rs` (x264 CBR zerolatency, bframes=0, scenecut=0, mpegtsmux CBR, alignment 7) but is fed by
live videotestsrc/audiotestsrc re-stamped onto the 40 ms grid, as the engine does. `ProgramPipeline` exposes no
element handles, so the real `play` path was not driven; the integration sketch below is what to add to `program.rs`.

## 1. SCTE-35 into mpegtsmux

### What works
* `mpegtsmux scte-35-pid=<pid> scte-35-null-interval=<ticks>`. The PMT then automatically gets `stream_type 0x86` on that
  PID and a program-level registration descriptor `CUEI` (verified with `tstables`; QG `scte35.present`/`registration` PASS).
* A section is injected as a downstream serialized event named `scte-sit` (field `section` = `GstMpegtsSection`) on a
  **mux sink pad** (use the video pad; the event is ordered with the buffers). The event is created by libgstmpegts:
  `gst_event_new_mpegts_section()` (returns the `scte-sit` event for SCTE sections). `gstreamer-mpegts` 0.23 has no safe
  binding for this, so use `gstreamer-mpegts-sys` (FFI, `gst_mpegts_initialize()` once):

  ```rust
  let p = g_malloc(bytes.len()) as *mut u8; copy(bytes -> p);            // ownership passes to the section
  let section = gst_mpegts_section_new(scte_pid, p, bytes.len());        // table_id 0xFC -> section_type SCTE_SIT
  let ev: gst::Event = from_glib_full(gst_event_new_mpegts_section(section));
  video_mux_sink_pad.send_event(ev);
  ```
* **Hand-built bytes (the planned `playout-core::scte35::encode_section`) work unchanged.** The muxer parses them, adds its
  own PTS offset to `pts_adjustment` and recomputes the CRC. Contract to use:
  `pts_adjustment = 0` and `pts_time = timeline_ns * 90000 / 1e9` (program running time, no offset, mod 2^33). In the TS the
  section then carries `pts_adjustment = 324_000_000` (3600 s: tsmux starts its output PTS at 1 h) and the unchanged
  `pts_time`; `pts_time + pts_adjustment` equals the splice frame's PES PTS exactly (QG `scte35.splice_time` PASS,
  tsduck `splicemonitor` reports pre-roll 3004 ms for a cue sent 3000 ms ahead). A non-zero pts_adjustment in the
  input is added to (verified), so encode 0. Splicing devices must add adjustment; standard behaviour.
* Alternative (not recommended): the libgstmpegts SIT builders (`gst_mpegts_scte_splice_out_new/in_new/cancel_new`, or
  `gst_mpegts_scte_sit_new` for time_signal with `is_running_time=TRUE`) take splice time in running time and the mux
  converts to PTS (adjustment 0, splice_time = 3606.12 s for 6.12 s). It also requests a keyframe itself, but see pitfalls.

### Pitfalls (all measured)
1. **One pending section per mux aggregate cycle (one video frame).** Sections arriving closer together overwrite each
   other, silently. 6 sections sent 0/5/20/40 ms apart: 1/2/4/6 delivered. The pipeline must serialise: queue and send at
   most one section per video frame (>= 40 ms apart; use a small safety margin, e.g. 1 per 2 frames).
2. Only the **video sink pad event ordering** matters; the section is written to the TS 3-12 ms after the event reaches the
   mux (next aggregate buffer), well inside any pre-roll.
3. The mux does **not** request a keyframe for raw-byte sections. With the SIT builders it requests one for splice_insert only
   (not for time_signal), also for splice_immediate and for a **cancel** (spurious IDR), plus one at `splice + duration`
   ("end of break"). Hence we force IDRs ourselves (section 2) and send raw bytes: deterministic, one IDR per
   scheduler `ForceIdr` decision.
4. `scte-35-null-interval` is in **90 kHz ticks** (verified: 90000 -> 1 splice_null/s, 270000 -> every 3 s). The property
   **default is 27_000_000 (300 s)**, not off: a null section every 5 min unless set. Set it explicitly: `0` disables,
   else `SCTE35_NULL_INTERVAL_MS * 90`. A null interval does not disturb CBR/PCR (QG `--only ts`: 53 PASS, 0 FAIL).
5. PTS offset 3600 s is the muxer's (output PTS = running time + 1 h). Everything downstream (QG, splicemonitor)
   consumes `pts_time + pts_adjustment`, so never put the offset into `pts_time` yourself (doubling it gives 2 h; observed).
   33-bit wrap: the offset plus >~25 h uptime wraps PTS; encode `pts_time` mod 2^33 and let the QG `_wrapfix` handle it
   (not exercised in the spike).
6. Section size: short sections fit one TS packet; larger (time_signal with segmentation descriptor + UPID) spanning
   packets was not exercised here (QG structure checks passed for splice_insert, time_signal and cancel built by the SIT API).
7. Over SRT caller (`srtsink streamid=... wait-for-connection=false`) into an `srtsrc` listener, sections, PMT and
   timing arrive identically (tested, `splicemonitor` pre-roll 3004 ms).

## 2. Forced IDR at an exact frame (x264enc)

Mechanism: `GstVideoEncoder` honours force-key-unit requests carrying a running time; the first frame with
`running_time >= requested` becomes an IDR (with SPS/PPS because `all_headers=true`; h264parse `config-interval=-1`
keeps them in-band). Send the request **upstream into the encoder src pad** before the frame enters the encoder:

```rust
let ev = gst_video::UpstreamForceKeyUnitEvent::builder()
    .running_time(ClockTime::from_nseconds(splice_frame_pts_ns)).all_headers(true).build();
venc.static_pad("src").unwrap().send_event(ev);   // returns true
```
A *downstream* force-key-unit event into the encoder sink pad behaves identically. The timeline offset equals running
time in this design (appsrc `do_timestamp=false`, PTS = running time), so the splice time can be used directly.
The forced IDR **resets the GOP counter** (x264 key-int-max): natural IDRs then fall at splice+50 frames, 2 s later.

Measured (frames of error = IDR frame index - target frame index; 8 targets per run, 25 fps):

| request running time relative to target frame PTS | IDR error |
|---|---|
| exactly the PTS (0 ns), -1 ns, -20 ms, -39 ms (anywhere in (prev PTS, PTS]) | **0 frames** (all 6 trials, both event directions) |
| +1 ns, +20 ms (after the frame PTS) | +1 frame (next frame) |

Lead time (request sent N ms before the frame is pushed): 3000, 500, 100, 20, 5, 0 ms -> 0 frames. Late request:
-30 ms -> +1, -60 -> +1/+2, -100 -> +3, -200 -> +5, -400 -> +10 frames (frames already encoded cannot be turned
into an IDR). **Rule: the request must be issued before the target frame is pushed to the encoder; quantise to the
exact frame PTS (the scheduler already does).** With the scheduler's pre-roll (5-8 s) there is ample lead. The mux-driven
variant (SIT builders) gave the same 0-frame accuracy for splice_insert.

## 3. Recommended design (for M3)

* `ProgramPipeline::inject_scte35(section: Vec<u8>)`: wraps bytes as above and sends the `scte-sit` event on the video mux sink
  pad. The ProgramPipeline keeps the pad handle (`vmux_pad`) and a small FIFO drained by a thread (or the engine's
  per-frame push) so that **sections leave at most one per frame**. Requires `scte-35-pid`/`scte-35-null-interval`
  set on the mux when `Scte35Out` is configured (no PID configured = feature off, no PMT entry).
* `ProgramPipeline::request_idr(timeline_ns)`: the upstream force-key-unit on `venc`'s src pad. Call it when the scheduler
  emits `ForceIdr`/`Cue` (at `send_by_ns`, i.e. pre-roll ahead) and also at every item start with cues. Keep one outstanding
  request per splice point (counts are not needed).
* Encode in core with `pts_adjustment = 0`, `pts_time = timeline_ns*90000/1e9 mod 2^33`. The `splice_time` is the PES PTS of the
  IDR frame; no offset knowledge is needed in core or pipeline.
* Restart behaviour: after a supervised pipeline restart the running time restarts at 0 (see `epoch()`), cues with timeline
  times from the previous epoch must be dropped/re-derived by the driver.
* Keep gstreamer-mpegts-sys (v1_20 not needed for the raw path) as a regular dependency of playout-pipeline.

## 4. M3 spec changes suggested
* `scte35::encode_section` doc: `splice_pts_90k` is program running time in 90 kHz, `pts_adjustment` must be 0 (the muxer adds
  its +1 h PTS offset to the adjustment).
* `SCTE35_NULL_INTERVAL_MS`: converted to 90 kHz ticks (x90); default 0 must be set explicitly (GStreamer default is 300 s).
* Add a min spacing rule: the cue dispatcher emits <= 1 section per frame; the scheduler may produce several cues in
  the same frame (splice_out + time_signal): the pipeline queues them.
* ForceIdr must be delivered before the frame is encoded; `CueMissed`/late handling: a late ForceIdr costs frames
  (about 1 per 40 ms of lateness), so the QG `idr_at_splice` check would fail; log it.
* After an IDR-forced splice, natural GOP cadence is shifted (not a bug): QG GOP checks must allow a short GOP.
* Cancel needs no IDR (only raw path guarantees this).

## 5. Reproducing
```
cargo run -p playout-pipeline --example spike_m3 -- scte out.ts raw 0 0      # raw bytes; sit = libgstmpegts SIT API
cargo run -p playout-pipeline --example spike_m3 -- idr  out.ts fku-up 500   # fku-up | fku-down | mux ; lead ms (may be negative)
cargo run -p playout-pipeline --example spike_m3 -- burst out.ts 20          # section coalescing
tstables --pid 500 out.ts ; tsp -I file out.ts -P splicemonitor -a -O drop
python3 tests/quality/quality_gate.py out.ts --only scte35 --set scte35.require=true --set scte35.min_preroll_s=2.5
cargo test -p playout-pipeline --test spike_scte35
```
