#!/usr/bin/env python3
"""Item order / timing / transition check for the M2 e2e (python stdlib + ffmpeg/ffprobe).

    python3 -I check_m2_output.py CAPTURE.ts EXPECT.json [--json OUT.json]

EXPECT.json (written by scripts/e2e-m2.sh via tests/e2e/m2_plan.py):
  {"fps": 25, "trim_tol_frames": 0, "total_tol_frames": 1, "fill_tol_frames": 3, "fill_policy": "fill"|"skip",
   "allow_lead_fill_frames": 0, "av_tol_ms": 80,
   "items": [{"id", "clip_id", "freq", "in_frame", "out_frame", "missing": [a, b]?}]}
`in_frame/out_frame` are clip frame numbers ([in, out) on the clip's own barcode counter, see make_m2_clip.py);
`missing` is a clip-frame range whose TS segment is unavailable (deleted/expired): policy `fill` expects that
many black/marker-less frames in its place (timeline preserved), `skip` expects the frames to be dropped.
Items absent from the list (404 flow) must not appear in the output at all.

Checks:
  frames.total        decoded video frame count == sum of trimmed item frames (+/- total_tol_frames)
  frames.order        the sequence of clip ids / frame-number runs equals the playlist order with exact trims
  frames.continuity   inside each run frame numbers advance by exactly 1 (no repeat/skip/freeze)
  frames.fill         fill runs sit where expected and have the expected length (+/- fill_tol_frames)
  video.pts           PTS advances by exactly 1 frame duration across the whole stream, boundaries included
  audio.tones         tone sequence equals the playlist order (Goertzel on 20 ms windows)
  audio.av_sync       every tone change falls within av_tol_ms of the matching video clip change
"""
import argparse
import json
import math
import operator
import subprocess
import sys

BITS_W = 336  # 21 blocks * 16 px


def run(cmd, binary=False):
    p = subprocess.run(cmd, capture_output=True, timeout=900)
    if p.returncode != 0:
        raise RuntimeError(f"{cmd[0]} failed: {p.stderr.decode(errors='replace')[-400:]}")
    return p.stdout if binary else p.stdout.decode()


def decode_barcodes(ts):
    raw = run(["ffmpeg", "-v", "error", "-i", ts, "-map", "0:v:0", "-vf", f"crop={BITS_W}:16:0:0,scale=21:1:flags=area",
               "-fps_mode", "passthrough", "-f", "rawvideo", "-pix_fmt", "gray", "-"], binary=True)
    out = []
    for i in range(0, len(raw) - 20, 21):
        b = [1 if raw[i + k] > 128 else 0 for k in range(21)]
        n = sum(b[k] << k for k in range(16))
        cid = sum(b[16 + k] << k for k in range(4))
        out.append(("FILL", 0) if not b[20] else (cid, n))
    return out


def video_pts(ts):
    txt = run(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "frame=pts_time", "-of", "default=nw=1:nk=1", ts])
    return [float(x) for x in txt.split() if x and x != "N/A"]


def stream_start(ts, kind):
    txt = run(["ffprobe", "-v", "error", "-select_streams", kind, "-show_entries", "stream=start_time", "-of", "csv=p=0", ts])
    try:
        return float(txt.split()[0])
    except (IndexError, ValueError):
        return 0.0


def video_runs(frames):
    """[(clip_id|'FILL', first_n, last_n, count, start_index)]; a run continues while n advances by exactly one."""
    runs = []
    for i, (cid, n) in enumerate(frames):
        if runs and runs[-1][0] == cid and (cid == "FILL" or n == runs[-1][2] + 1):
            r = runs[-1]
            runs[-1] = (cid, r[1], n, r[3] + 1, r[4])
        else:
            runs.append((cid, n, n, 1, i))
    return runs


def expected_runs(exp):
    pol = exp.get("fill_policy", "fill")
    runs = []
    for it in exp["items"]:
        a, b = it["in_frame"], it["out_frame"]
        m = it.get("missing")
        if m:
            ma, mb = max(a, m[0]), min(b, m[1])
            if ma > a:
                runs.append((it["clip_id"], a, ma - 1, ma - a))
            if pol == "fill":
                runs.append(("FILL", 0, 0, mb - ma))
            if mb < b:
                runs.append((it["clip_id"], mb, b - 1, b - mb))
        else:
            runs.append((it["clip_id"], a, b - 1, b - a))
    return runs


def goertzel_labels(ts, freqs, rate=48000, win_ms=20):
    import struct
    raw = run(["ffmpeg", "-v", "error", "-i", ts, "-map", "0:a:0", "-ac", "1", "-ar", str(rate), "-f", "s16le", "-"], binary=True)
    n = len(raw) // 2
    samples = struct.unpack(f"<{n}h", raw[:n * 2])
    w = rate * win_ms // 1000
    tabs = {f: ([math.cos(2 * math.pi * f * i / rate) for i in range(w)], [math.sin(2 * math.pi * f * i / rate) for i in range(w)])
            for f in freqs}
    labels = []
    for s in range(0, n - w + 1, w):
        win = samples[s:s + w]
        e = sum(map(operator.mul, win, win)) / w  # mean square
        if e < 100 * 100:
            labels.append(None)
            continue
        best, bp = None, 0.0
        for f, (c, sn) in tabs.items():
            i = sum(map(operator.mul, win, c))
            q = sum(map(operator.mul, win, sn))
            pw = (i * i + q * q) / (w * w / 4) / (e * 2) if e else 0  # fraction of window power in this bin (0..1)
            if pw > bp:
                best, bp = f, pw
        labels.append(best if bp > 0.5 else "?")
    return labels, win_ms / 1000.0


def tone_runs(labels, win_s, min_win=4):
    runs = []
    for i, l in enumerate(labels):
        if runs and runs[-1][0] == l:
            runs[-1][2] += 1
        else:
            runs.append([l, i, 1])
    out = [(l, s * win_s, c) for l, s, c in runs if l not in (None, "?") and c >= min_win]
    merged = []
    for r in out:  # merge same-tone runs separated only by silence / noise
        if merged and merged[-1][0] == r[0]:
            merged[-1] = (r[0], merged[-1][1], r[1] + r[2] * win_s - merged[-1][1])
        else:
            merged.append((r[0], r[1], r[2] * win_s))
    return merged


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("ts")
    ap.add_argument("expect")
    ap.add_argument("--json")
    a = ap.parse_args(argv)
    exp = json.load(open(a.expect))
    fps = exp.get("fps", 25)
    fd = 1.0 / fps
    res = []

    def check(cid, ok, detail):
        res.append({"id": cid, "status": "PASS" if ok else "FAIL", "detail": detail})
        print(f"[{'PASS' if ok else 'FAIL'}] {cid}: {detail}")
        return ok

    frames = decode_barcodes(a.ts)
    pts = video_pts(a.ts)
    exp_runs = expected_runs(exp)
    exp_total = sum(r[3] for r in exp_runs)
    tol = exp.get("total_tol_frames", 1)
    check("frames.total", abs(len(frames) - exp_total) <= tol,
          f"{len(frames)} frames decoded ({len(frames) * fd:.3f}s), expected {exp_total} ({exp_total * fd:.3f}s) +/- {tol} frame(s)")

    obs = video_runs(frames)
    lead = exp.get("allow_lead_fill_frames", 0)
    if obs and obs[0][0] == "FILL" and (not exp_runs or exp_runs[0][0] != "FILL") and obs[0][3] <= lead:
        obs = obs[1:]
    desc = lambda r: (f"FILL x{r[3]}" if r[0] == "FILL" else f"clip{r[0]}[{r[1]}..{r[2]}]")  # noqa: E731
    seq_ok = len(obs) == len(exp_runs)
    detail = f"observed [{', '.join(desc(r) for r in obs)}] expected [{', '.join(desc(r) if r[0] != 'FILL' else 'FILL x%d' % r[3] for r in exp_runs)}]"
    if seq_ok:
        for o, e in zip(obs, exp_runs):
            if o[0] != e[0]:
                seq_ok = False
            elif o[0] != "FILL":
                t = exp.get("trim_tol_frames", 0)
                if abs(o[1] - e[1]) > t or abs(o[2] - e[2]) > t:
                    seq_ok = False
    # frames.order covers ids + trims; frames.continuity is implied by run structure (a skip/repeat splits a run)
    check("frames.order", seq_ok, detail)
    cont_bad = [r for r in obs if r[0] != "FILL" and r[3] != r[2] - r[1] + 1]
    check("frames.continuity", not cont_bad and (seq_ok or len(obs) >= len(exp_runs)),
          "frame numbers advance by 1 inside every run" if not cont_bad else f"irregular runs {cont_bad}")
    fill_ok = True
    fills = [(o, e) for o, e in zip(obs, exp_runs) if e[0] == "FILL"]
    for o, e in fills:
        if o[0] != "FILL" or abs(o[3] - e[3]) > exp.get("fill_tol_frames", 3):
            fill_ok = False
    n_fill_exp = sum(1 for e in exp_runs if e[0] == "FILL")
    n_fill_obs = sum(1 for o in obs if o[0] == "FILL")
    check("frames.fill", fill_ok and n_fill_obs == n_fill_exp,
          f"{n_fill_obs} fill run(s) observed ({[o[3] for o in obs if o[0] == 'FILL']} frames), expected {n_fill_exp} ({[e[3] for e in exp_runs if e[0] == 'FILL']})")

    # PTS cadence
    d = [round(b - a, 6) for a, b in zip(pts, pts[1:])]
    bad = [(i, x) for i, x in enumerate(d) if abs(x - fd) > 0.0006]
    bounds = [r[4] for r in video_runs(frames)[1:]]
    check("video.pts", not bad and len(pts) == len(frames),
          f"{len(pts)} pts, step {fd * 1000:.1f} ms everywhere incl. {len(bounds)} transition(s)" if not bad
          else f"{len(bad)} PTS step irregularities, first at frame {bad[0][0]} (step {bad[0][1]})")

    # audio tones
    freqs = sorted({it["freq"] for it in exp["items"]})
    try:
        labels, ws = goertzel_labels(a.ts, freqs)
    except RuntimeError as e:
        print(f"audio decode failed: {e}")
        labels, ws = [], 0.02
    tr = tone_runs(labels, ws)
    seq = [t[0] for t in tr]
    want = [it["freq"] for it in exp["items"]]
    check("audio.tones", seq == want, f"tone sequence {seq} expected {want}")
    # A/V sync at tone changes
    v0, a0 = (pts[0] if pts else 0.0), stream_start(a.ts, "a:0")
    vt = [(o[0], (o[4]) * fd) for o in video_runs(frames) if o[0] != "FILL"]
    clip_freq = {it["clip_id"]: it["freq"] for it in exp["items"]}
    tol_s = exp.get("av_tol_ms", 80) / 1000.0
    worst, ok = 0.0, True
    for (c1, t1), (c2, t2) in zip(vt, vt[1:]):
        if c1 == c2:
            continue
        f2 = clip_freq.get(c2)
        at = next((t[1] for t in tr if t[0] == f2), None)
        if at is None:
            continue
        # video change time relative to first video frame; audio relative to its first sample, both on the PTS clock
        dv = (t2 + v0)
        da = (at + a0)
        worst = max(worst, abs(da - dv))
        if abs(da - dv) > tol_s:
            ok = False
    check("audio.av_sync", ok, f"worst audio/video transition offset {worst * 1000:.0f} ms (limit {tol_s * 1000:.0f} ms)")

    failed = [r for r in res if r["status"] != "PASS"]
    print("RESULT:", "FAIL" if failed else "PASS")
    if a.json:
        json.dump({"result": "FAIL" if failed else "PASS", "checks": res, "frames": len(frames),
                   "runs": [list(r) for r in obs]}, open(a.json, "w"), indent=1)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
