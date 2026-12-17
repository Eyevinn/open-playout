#!/usr/bin/env python3
"""Frame-accurate order / timing checkers for the M3 e2e (stdlib + ffmpeg/ffprobe).

    python3 -I check_m3_output.py CAPTURE.ts EXPECT.json [--json OUT.json]

EXPECT.json:
  {"fps": 25, "tol_frames": 1, "anchor": "first_item"|"capture", "fill_luma_max": 20, "fill_rms_db_max": -80,
   "items": [{"id", "clip_id", "freq", "start_s", "frames", "first_n", "tol_frames"?, "allow_split"?}],
   "fills": [{"id", "start_s", "frames", "tol_frames"?}],           # black + silence spans (underrun, starvation, take timeout)
   "forbid_fill": true|false}
`start_s` is timeline time (program start = 0). With anchor `first_item` (default) the first expected item's observed
first frame defines the time origin, so a lead-in/connect delay of the capture does not matter; with `capture` the first
captured frame is timeline 0. Items identify themselves through the barcode (make_m3_clip.py: clip id + frame counter).

Checks (ids are stable; the harness greps them):
  order.sequence     the non-fill runs, in capture order, are exactly the expected clip ids (items skipped by take/hard time are absent)
  item.<id>.start    first frame within tol_frames of start_s (boundary == PTS of the item's first frame)
  item.<id>.length   frame count within tol_frames of `frames`
  item.<id>.first_n  first barcode frame number == expected (trim / content check) when given
  counter.continuity inside every run the counter advances by exactly 1; no clip is split in two runs (repeat/skip/freeze)
  video.pts          PTS strictly 1 frame apart over the whole capture (transitions included)
  fill.<id>          the span is black (mean luma < fill_luma_max) and silent (RMS < fill_rms_db_max dBFS) and ~`frames` long
  fill.none          (forbid_fill) no fill frames at all
  fill.some          (min_fill_frames) at least that many fill frames (starvation / take timeout)
  audio.tones        tone sequence equals the item order (Goertzel)
Importable: `load(ts)`, `item_boundaries(cap)`, `luma_per_frame(ts)`, `audio_rms_db(ts, t0, t1)` for scenario code.
"""
from __future__ import annotations

import argparse
import json
import math
import os
import struct
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import check_m2_output as m2  # noqa: E402  (barcode decoder, tone detection, ffprobe helpers)


class Cap:
    def __init__(self, ts, fps=25):
        self.ts, self.fps = ts, fps
        self.fd = 1.0 / fps
        self.frames = m2.decode_barcodes(ts)
        self.pts = m2.video_pts(ts)
        self.runs = m2.video_runs(self.frames)  # (cid|'FILL', first_n, last_n, count, start_index)
        self._luma = None

    def t(self, i):
        """Seconds since the first captured frame."""
        return self.pts[i] - self.pts[0]

    def clip_runs(self, cid):
        return [r for r in self.runs if r[0] == cid]

    def fill_runs(self):
        return [r for r in self.runs if r[0] == "FILL"]


def load(ts, fps=25) -> Cap:
    return Cap(ts, fps)


def item_boundaries(cap: Cap):
    """[(clip_id, first_pts_seconds_from_capture_start, frames)] for every non-fill run in order."""
    return [(r[0], cap.t(r[4]), r[3]) for r in cap.runs if r[0] != "FILL"]


def luma_per_frame(ts):
    raw = m2.run(["ffmpeg", "-v", "error", "-i", ts, "-map", "0:v:0", "-vf", "scale=16:9:flags=area", "-fps_mode", "passthrough",
                  "-f", "rawvideo", "-pix_fmt", "gray", "-"], binary=True)
    n = 16 * 9
    return [sum(raw[i:i + n]) / n for i in range(0, len(raw) - n + 1, n)]


def audio_rms_db(ts, t0, t1, v0=None):
    """RMS (dBFS) of the audio between video-pts-domain seconds t0..t1."""
    a0 = m2.stream_start(ts, "a:0")
    raw = m2.run(["ffmpeg", "-v", "error", "-i", ts, "-map", "0:a:0", "-ac", "1", "-ar", "48000", "-f", "s16le", "-"], binary=True)
    n = len(raw) // 2
    s = struct.unpack(f"<{n}h", raw[:n * 2])
    i0, i1 = max(int((t0 - a0) * 48000), 0), min(int((t1 - a0) * 48000), n)
    if i1 <= i0:
        return None
    ms = sum(x * x for x in s[i0:i1]) / (i1 - i0)
    return -200.0 if ms == 0 else 10 * math.log10(ms / 32768 ** 2)


def evaluate(cap: Cap, exp: dict, emit):
    """Run all checks; emit(id, ok, detail)."""
    fps = exp.get("fps", cap.fps)
    fd = 1.0 / fps
    tol_d = exp.get("tol_frames", 1)
    items = exp.get("items", [])
    obs_clip_runs = [r for r in cap.runs if r[0] != "FILL"]
    want = [it["clip_id"] for it in items]
    got = [r[0] for r in obs_clip_runs]
    # a clip may legitimately appear as several runs only with allow_split
    split_ok = {it["clip_id"] for it in items if it.get("allow_split")}
    collapsed = []
    for c in got:
        if collapsed and collapsed[-1] == c and c in split_ok:
            continue
        collapsed.append(c)
    emit("order.sequence", collapsed == want, f"observed clips {collapsed} expected {want}")
    # time origin
    first = next((it for it in items if any(r[0] == it["clip_id"] for r in obs_clip_runs)), None)
    origin_obs, origin_exp = 0.0, 0.0
    if first and exp.get("anchor", "first_item") == "first_item":
        r0 = next(r for r in obs_clip_runs if r[0] == first["clip_id"])
        origin_obs, origin_exp = cap.t(r0[4]), first["start_s"]
    for it in items:
        runs = [r for r in obs_clip_runs if r[0] == it["clip_id"]]
        tol = it.get("tol_frames", tol_d)
        if not runs:
            emit(f"item.{it['id']}.start", False, "item not found in the output")
            continue
        r = runs[0]
        t_obs = cap.t(r[4]) - origin_obs + origin_exp
        d = (t_obs - it["start_s"]) / fd
        emit(f"item.{it['id']}.start", abs(d) <= tol + 1e-6,
             f"first frame at {t_obs:.3f}s, expected {it['start_s']:.3f}s ({d:+.2f} frames, tol {tol})")
        if it.get("frames") is not None:
            n = sum(x[3] for x in runs)
            emit(f"item.{it['id']}.length", abs(n - it["frames"]) <= tol, f"{n} frames, expected {it['frames']} (tol {tol})")
        if it.get("first_n") is not None:
            emit(f"item.{it['id']}.first_n", abs(r[1] - it["first_n"]) <= it.get("first_n_tol", 0), f"first frame number {r[1]}, expected {it['first_n']}")
    # continuity: clip split in several runs / irregular runs
    bad = []
    seen = {}
    for r in obs_clip_runs:
        if r[3] != r[2] - r[1] + 1:
            bad.append(f"clip{r[0]}[{r[1]}..{r[2]}] has {r[3]} frames")
        seen[r[0]] = seen.get(r[0], 0) + 1
    bad += [f"clip{c} split into {n} runs (repeat/skip/freeze)" for c, n in seen.items() if n > 1 and c not in split_ok]
    emit("counter.continuity", not bad, "frame counter advances by 1 inside every run" if not bad else "; ".join(bad[:4]))
    # PTS cadence
    d = [round(b - a, 6) for a, b in zip(cap.pts, cap.pts[1:])]
    badp = [(i, x) for i, x in enumerate(d) if abs(x - fd) > 0.0006]
    emit("video.pts", not badp and len(cap.pts) == len(cap.frames),
         f"{len(cap.pts)} frames, constant {fd * 1000:.0f} ms step incl. {max(len(cap.runs) - 1, 0)} transition(s)" if not badp
         else f"{len(badp)} PTS step irregularities, first at frame {badp[0][0]} (step {badp[0][1]})")
    # fills
    fills = cap.fill_runs()
    if exp.get("forbid_fill"):
        emit("fill.none", not fills, f"{sum(f[3] for f in fills)} fill frame(s) in {len(fills)} run(s)" if fills else "no fill frames")
    if exp.get("min_fill_frames") is not None:
        n = sum(f[3] for f in fills)
        emit("fill.some", n >= exp["min_fill_frames"], f"{n} fill frames, expected at least {exp['min_fill_frames']}")
    ex_fills = exp.get("fills", [])
    if ex_fills:
        luma = luma_per_frame(cap.ts) if cap._luma is None else cap._luma
        for fx in ex_fills:
            tol = fx.get("tol_frames", tol_d)
            t_exp = fx["start_s"]
            cand = [r for r in fills if abs((cap.t(r[4]) - origin_obs + origin_exp) - t_exp) <= max(1.0, tol * fd)]
            if not cand:
                emit(f"fill.{fx['id']}", False, f"no fill run near {t_exp:.2f}s (observed {[(round(cap.t(r[4]), 2), r[3]) for r in fills]})")
                continue
            r = max(cand, key=lambda x: x[3])
            i0, i1 = r[4], r[4] + r[3]
            ml = sum(luma[i0:i1]) / max(i1 - i0, 1)
            m0, m1 = cap.pts[i0] + 0.1, cap.pts[min(i1, len(cap.pts) - 1)] - 0.1
            rms = audio_rms_db(cap.ts, m0, m1) if m1 > m0 else None
            ok = (abs(r[3] - fx["frames"]) <= tol and ml < exp.get("fill_luma_max", 20)
                  and (rms is None or rms < exp.get("fill_rms_db_max", -80)))
            emit(f"fill.{fx['id']}", ok, f"{r[3]} frames (expected {fx['frames']} +-{tol}), mean luma {ml:.1f}, audio RMS "
                 f"{'n/a' if rms is None else f'{rms:.1f} dBFS'}")
    # tones
    freqs = sorted({it["freq"] for it in items})
    if freqs:
        try:
            labels, ws = m2.goertzel_labels(cap.ts, freqs)
            seq = [t[0] for t in m2.tone_runs(labels, ws)]
            emit("audio.tones", seq == [it["freq"] for it in items], f"tone sequence {seq} expected {[it['freq'] for it in items]}")
        except RuntimeError as e:
            emit("audio.tones", False, f"audio decode failed: {e}")


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("ts")
    ap.add_argument("expect")
    ap.add_argument("--json")
    a = ap.parse_args(argv)
    exp = json.load(open(a.expect))
    res = []

    def emit(cid, ok, detail):
        res.append({"id": cid, "status": "PASS" if ok else "FAIL", "detail": detail})
        print(f"[{'PASS' if ok else 'FAIL'}] {cid}: {detail}")

    cap = load(a.ts, exp.get("fps", 25))
    evaluate(cap, exp, emit)
    failed = [r for r in res if r["status"] != "PASS"]
    print("RESULT:", "FAIL" if failed else "PASS")
    if a.json:
        json.dump({"result": "FAIL" if failed else "PASS", "checks": res, "frames": len(cap.frames),
                   "runs": [list(r) for r in cap.runs]}, open(a.json, "w"), indent=1)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
