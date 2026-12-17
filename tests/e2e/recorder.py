#!/usr/bin/env python3
"""Stdin -> file recorder that also logs arrival times (for the "SRT never stalls" check).

    srt-live-transmit ... file://con | python3 -I recorder.py OUT.ts OUT.times

OUT.times: one `monotonic_seconds cumulative_bytes` line per read (reads are 1316-byte SRT payload multiples at most).
`max_gap(times_file, start_after_bytes=0)` -> longest gap between consecutive reads after the first data (seconds).
"""
import os
import sys
import time


def max_gap(path, skip_first=0.0):
    ts = [float(line.split()[0]) for line in open(path) if line.strip()]
    if len(ts) < 2:
        return 0.0, 0.0
    t0 = ts[0] + skip_first
    ts = [t for t in ts if t >= t0][:-1]  # the last read is the end-of-stream drain (srt-live-transmit flushes the tail late)
    gaps = [(b - a, a - ts[0]) for a, b in zip(ts, ts[1:])]
    return (max(gaps) if gaps else (0.0, 0.0))


def main():
    out, times = sys.argv[1], sys.argv[2]
    total = 0
    with open(out, "wb") as fo, open(times, "w") as ft:
        fd = sys.stdin.fileno()
        while True:
            b = os.read(fd, 65536)
            if not b:
                break
            fo.write(b)
            fo.flush()
            total += len(b)
            ft.write(f"{time.monotonic():.4f} {total}\n")
            ft.flush()


if __name__ == "__main__":
    main()
