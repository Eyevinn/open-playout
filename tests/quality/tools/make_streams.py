"""Golden (known-conformant) and deliberately broken test streams, built with ffmpeg/libx264.

The golden stream is encoded to satisfy every default threshold in thresholds.toml
(H.264 High@3.1, nal-hrd CBR 4 Mbit/s, 140 ms VBV (560 kbit), GOP 50, BT.709 limited range VUI, AAC-LC 48k stereo
128k at -23 LUFS, PAT/PMT every 100 ms, PCR every 20 ms on a 4.8 Mbit/s CBR mux).
"""
from __future__ import annotations

import shutil
import subprocess

X264_DEFAULT = "nal-hrd=cbr:force-cfr=1:aud=1:colorprim=bt709:transfer=bt709:colormatrix=bt709:range=tv"


def build(dst, secs=16, *, source="testsrc2=size={size}:rate={fps}", fps="25", size="1280x720", profile="high", level="3.1",
          bitrate="4000k", maxrate="4000k", bufsize="560k", bframes=0, gop=50, x264_params=X264_DEFAULT,
          color_flags=True, pix_fmt="yuv420p", audio_filter="volume=-1.2dB", ar=48000, ac=2, abitrate="128k",
          a_offset=0.0, muxrate=4800000, pcr_period=20, pat_period=0.1, extra_video=(), vf=None, video_bsf=None):
    ff = shutil.which("ffmpeg")
    if not ff:
        raise RuntimeError("ffmpeg missing")
    cmd = [ff, "-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", source.format(size=size, fps=fps)]
    if a_offset:
        cmd += ["-itsoffset", str(a_offset)]
    cmd += ["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-t", str(secs)]
    cmd += ["-c:v", "libx264", "-preset", "veryfast", "-profile:v", profile, "-b:v", bitrate]
    if level:
        cmd += ["-level", level]
    if maxrate:
        cmd += ["-minrate", maxrate, "-maxrate", maxrate]
    if bufsize:
        cmd += ["-bufsize", bufsize]
    cmd += ["-bf", str(bframes), "-g", str(gop), "-keyint_min", str(gop), "-sc_threshold", "0", "-pix_fmt", pix_fmt]
    if x264_params:
        cmd += ["-x264-params", x264_params]
    if color_flags:
        cmd += ["-color_primaries", "bt709", "-color_trc", "bt709", "-colorspace", "bt709", "-color_range", "tv"]
    if vf:
        cmd += ["-vf", vf]
    if video_bsf:
        cmd += ["-bsf:v", video_bsf]
    cmd += list(extra_video)
    if audio_filter:
        cmd += ["-af", audio_filter]
    cmd += ["-c:a", "aac", "-b:a", abitrate, "-ar", str(ar), "-ac", str(ac)]
    cmd += ["-f", "mpegts", "-muxrate", str(muxrate), "-pat_period", str(pat_period), "-pcr_period", str(pcr_period),
            "-mpegts_flags", "+resend_headers+pat_pmt_at_frames", dst]
    subprocess.run(cmd, check=True, timeout=600)
    return dst
