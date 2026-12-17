#!/usr/bin/env python3
"""Split a clip (e.g. from scripts/gen-test-clip.sh) into keyframe-aligned MPEG-TS segments.

    python3 -I segmenter.py CLIP.mp4 OUTDIR [--secs 2] [--epoch 1000] [--align]

Writes OUTDIR/seg_0000.ts ... and OUTDIR/manifest.json:
  {"epoch_ns", "frame_rate": [25,1], "width", "height", "has_audio", "audio_rate", "audio_channels",
   "segments": [{"file", "index", "timerange_start_ns", "duration_ns", "object_start_ns",
                 "frames", "bytes", "key_frames"}]}
`object_start_ns` is the first video PTS inside the segment file (its own timestamps, as a TAMS
`object_timerange`); `timerange_start_ns` is the position on the flow's TAI timeline, which starts at
`--epoch` seconds. The difference is the TAMS `ts_offset`. Segment durations come from the video frame
count (exact multiples of the frame duration), cut with `-c copy` on keyframes, so with a clip whose
GOP divides `--secs` every segment is exactly `secs` long.
With `--align` (`align=True`) the objects are *timeline-aligned* like the real gateway 0.3.0 requires: the first video PTS of
every object equals its position on the flow timeline (`epoch` + elapsed, 90 kHz, modulo 2^33 as in any TS), so
ts_offset is 0. An epoch near 95440 s (2^33 / 90000 = 95443.7 s) makes the PTS wrap inside an object (S13); the
manifest then carries `aligned: true` and `object_start_ns` is the wrapped value. Verified per object after muxing.
Needs ffmpeg + ffprobe. Importable: `split_clip(src, outdir, secs=2.0, epoch_s=1000) -> manifest dict`.
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys
from fractions import Fraction

NS = 1_000_000_000


def _run(cmd, **kw):
    return subprocess.run(cmd, check=True, capture_output=True, text=True, timeout=600, **kw)


def _probe_streams(path):
    out = _run(["ffprobe", "-v", "error", "-show_entries",
                "stream=index,codec_type,codec_name,width,height,r_frame_rate,sample_rate,channels",
                "-of", "json", path]).stdout
    return json.loads(out)["streams"]


def _video_packets(path):
    out = _run(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts,flags",
                "-of", "json", path]).stdout
    return json.loads(out)["packets"]


WRAP = 1 << 33


def split_clip(src: str, outdir: str, secs: float = 2.0, epoch_s: int = 1000, align: bool = False) -> dict:
    for t in ("ffmpeg", "ffprobe"):
        if not shutil.which(t):
            raise RuntimeError(f"{t} not found")
    os.makedirs(outdir, exist_ok=True)
    for f in os.listdir(outdir):
        if f.startswith("seg_") or f == "manifest.json":
            os.remove(os.path.join(outdir, f))
    streams = _probe_streams(src)
    v = next(s for s in streams if s["codec_type"] == "video")
    a = next((s for s in streams if s["codec_type"] == "audio"), None)
    if v["codec_name"] != "h264":
        raise RuntimeError(f"source video must be H.264 (got {v['codec_name']}): the segmenter copies, it does not transcode")
    rate = Fraction(v["r_frame_rate"])
    _run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", src, "-map", "0:v:0"] + (["-map", "0:a:0"] if a else []) +
         ["-c", "copy", "-f", "segment", "-segment_time", str(secs), "-segment_format", "mpegts",
          "-segment_list_type", "flat", "-reset_timestamps", "0"] +
         (["-muxdelay", "0", "-muxpreload", "0", "-output_ts_offset", str(epoch_s)] if align else []) +
         [os.path.join(outdir, "seg_%04d.ts")])
    files = sorted(f for f in os.listdir(outdir) if f.startswith("seg_") and f.endswith(".ts"))
    segs, pos = [], epoch_s * NS
    frame_ns = Fraction(NS) / rate
    for i, f in enumerate(files):
        p = os.path.join(outdir, f)
        pk = _video_packets(p)
        if not pk:
            raise RuntimeError(f"{f}: no video packets")
        pts = [int(x["pts"]) for x in pk if x.get("pts") not in (None, "N/A")]
        # pts are in 1/90000 s ticks for MPEG-TS
        first = min(pts)
        dur_ns = int(frame_ns * len(pk))
        if align:
            want = (pos * 9 // 100000) % WRAP  # 90 kHz ticks of the timeline position (exact for frame-multiple durations)
            got = int(pk[0]["pts"])
            if ((got - want + WRAP // 2) % WRAP) - WRAP // 2 != 0:
                raise RuntimeError(f"{f}: first video PTS {got} != timeline {want} (mod 2^33); cannot align")
            first = want
        segs.append({"file": f, "index": i, "timerange_start_ns": pos, "duration_ns": dur_ns,
                     "object_start_ns": first * NS // 90000, "frames": len(pk), "bytes": os.path.getsize(p),
                     "key_frames": sum(1 for x in pk if "K" in x.get("flags", ""))})
        pos += dur_ns
    man = {"epoch_ns": epoch_s * NS, "frame_rate": [rate.numerator, rate.denominator], "width": v["width"],
           "height": v["height"], "has_audio": a is not None, "audio_rate": int(a["sample_rate"]) if a else None,
           "audio_channels": int(a["channels"]) if a else None, "aligned": align, "source": os.path.abspath(src), "segments": segs}
    with open(os.path.join(outdir, "manifest.json"), "w") as fh:
        json.dump(man, fh, indent=1)
    return man


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("clip")
    ap.add_argument("outdir")
    ap.add_argument("--secs", type=float, default=2.0)
    ap.add_argument("--epoch", type=int, default=1000, help="TAI epoch (seconds) of the flow's first frame")
    ap.add_argument("--align", action="store_true", help="stamp PTS = timeline position (ts_offset 0, gateway 0.3.0 style)")
    a = ap.parse_args(argv)
    m = split_clip(a.clip, a.outdir, a.secs, a.epoch, a.align)
    print(f"{len(m['segments'])} segments, {sum(s['duration_ns'] for s in m['segments']) / NS:.3f}s, "
          f"timeline [{a.epoch}:0 ...) in {a.outdir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
