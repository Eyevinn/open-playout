#!/usr/bin/env python3
"""Machine-identifiable M3 test clip (ffmpeg only): 1280x720@25 H.264 Main / AAC 48 kHz stereo, 1 s GOP, no B frames.

    python3 -I make_m3_clip.py OUT.mp4 --id 1 --secs 60 --freq 440 [--first-frame 0] [--fast]

Same barcode as make_m2_clip.py (decoded by check_m2_output.decode_barcodes): top-left 21 blocks of 16 px,
blocks 0..15 = frame counter (LSB first), 16..19 = clip id (1..15), block 20 = white marker. The counter is the
frame's position in the clip (+ --first-frame), so every frame on air is identifiable (item identity, no
repeat/skip) and a *live* flow made from one long clip has a strictly increasing counter. The audio is a sine at
--freq (-23 LUFS-ish), the per-item tone calibrated to -23 LUFS. A 16-bit counter wraps after 2621 s: longer clips are rejected.
`--fast` uses ultrafast + CRF for long (soak) clips; the default matches make_m2_clip (veryfast, 3 Mbit/s).
"""
import argparse
import subprocess
import sys

BAR_W = 21 * 16


def tone_volume(freq, target=-23.0):
    """ffmpeg `volume` factor that makes a sine at `freq` measure `target` LUFS integrated (K-weighting makes it frequency dependent)."""
    import re
    r = subprocess.run(["ffmpeg", "-hide_banner", "-nostats", "-f", "lavfi", "-i", f"sine=frequency={freq}:sample_rate=48000", "-t", "8",
                        "-af", "ebur128", "-f", "null", "-"], capture_output=True, text=True)
    m = re.findall(r"I:\s+(-?[\d.]+) LUFS", r.stderr)
    return 10 ** ((target - float(m[-1])) / 20) if m else 0.86


def make(out, clip_id, secs, freq, first_frame=0, fast=False, size="1280x720"):
    if not 1 <= clip_id <= 15:
        raise ValueError("--id must be 1..15")
    if first_frame + secs * 25 > 65535:
        raise ValueError("frame counter would exceed 16 bits")
    off = int(first_frame)
    vf = [f"drawbox=x=0:y=0:w={BAR_W}:h=16:color=black:t=fill"]
    for k in range(16):
        vf.append(f"drawbox=x={16 * k}:y=0:w=16:h=16:color=white:t=fill:enable='gt(bitand(n+{off},{1 << k}),0)'")
    for k in range(4):
        if clip_id & (1 << k):
            vf.append(f"drawbox=x={16 * (16 + k)}:y=0:w=16:h=16:color=white:t=fill")
    vf.append(f"drawbox=x={16 * 20}:y=0:w=16:h=16:color=white:t=fill")
    enc = ["-preset", "ultrafast", "-crf", "28", "-maxrate", "3000k", "-bufsize", "3000k"] if fast else ["-preset", "veryfast", "-b:v", "3000k"]
    subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y",
                    "-f", "lavfi", "-i", f"testsrc2=s={size}:r=25",
                    "-f", "lavfi", "-i", f"sine=frequency={freq}:sample_rate=48000",
                    "-t", str(secs), "-vf", ",".join(vf), "-af", f"volume={tone_volume(freq):.4f}", "-ac", "2",
                    "-c:v", "libx264", *enc, "-profile:v", "main", "-g", "25", "-keyint_min", "25", "-sc_threshold", "0",
                    "-bf", "0", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "128k", out], check=True)


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("out")
    ap.add_argument("--id", type=int, required=True)
    ap.add_argument("--secs", type=int, default=60)
    ap.add_argument("--freq", type=int, default=440)
    ap.add_argument("--first-frame", type=int, default=0)
    ap.add_argument("--fast", action="store_true")
    a = ap.parse_args(argv)
    make(a.out, a.id, a.secs, a.freq, a.first_frame, a.fast)
    print(f"wrote {a.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
