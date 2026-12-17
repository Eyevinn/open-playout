#!/usr/bin/env python3
"""Make a machine-identifiable e2e test clip: 1280x720@25 H.264 Main / AAC 48 kHz stereo, 1 s GOP.

    python3 -I make_m2_clip.py OUT.mp4 --id 1 --secs 12 --freq 660 --pattern red --label "CLIP 1 660Hz"

Base clip: scripts/gen-test-clip.sh (GStreamer; solid colour `--pattern`, burned-in `--label` and the
buffer-count timecode, sine tone `--freq` at -23 LUFS). It is then re-encoded once with ffmpeg to stamp a
frame barcode in the top-left corner (16 px blocks, aligned to the macroblock grid so it survives H.264):
  blocks 0..15  frame index (LSB first)   blocks 16..19 clip id (1..15)   block 20 always white (marker)
`check_m2_output.py` decodes it from the captured TS to prove item order, exact trims and fill frames
(a black fill frame has marker 0). Audio is stream-copied, so the tone is the clip's identity on the audio side.
"""
import argparse
import os
import subprocess
import sys

BAR_W = 21 * 16
VOLUME = {440: 0.0771, 523: 0.0771, 660: 0.0771, 880: 0.0771}


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("out")
    ap.add_argument("--id", type=int, required=True)
    ap.add_argument("--secs", type=int, default=12)
    ap.add_argument("--freq", type=int, default=440)
    ap.add_argument("--pattern", default="smpte")
    ap.add_argument("--label", default="")
    a = ap.parse_args(argv)
    if not 1 <= a.id <= 15:
        ap.error("--id must be 1..15")
    root = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", ".."))
    base = a.out + ".base.mp4"
    env = dict(os.environ, PATTERN=a.pattern, LABEL=a.label or f"CLIP {a.id} {a.freq}Hz", VOLUME=str(VOLUME.get(a.freq, 0.0771)))
    subprocess.run([os.path.join(root, "scripts", "gen-test-clip.sh"), base, str(a.secs), str(a.freq)], check=True,
                   env=env, stdout=subprocess.DEVNULL)
    vf = [f"drawbox=x=0:y=0:w={BAR_W}:h=16:color=black:t=fill"]
    for k in range(16):
        vf.append(f"drawbox=x={16 * k}:y=0:w=16:h=16:color=white:t=fill:enable='gt(bitand(n,{1 << k}),0)'")
    for k in range(4):
        if a.id & (1 << k):
            vf.append(f"drawbox=x={16 * (16 + k)}:y=0:w=16:h=16:color=white:t=fill")
    vf.append(f"drawbox=x={16 * 20}:y=0:w=16:h=16:color=white:t=fill")
    subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", base, "-vf", ",".join(vf),
                    "-c:v", "libx264", "-preset", "veryfast", "-profile:v", "main", "-b:v", "3000k", "-g", "25",
                    "-keyint_min", "25", "-sc_threshold", "0", "-bf", "0", "-pix_fmt", "yuv420p", "-c:a", "copy",
                    "-movflags", "-faststart", a.out], check=True)
    os.remove(base)
    print(f"wrote {a.out}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
