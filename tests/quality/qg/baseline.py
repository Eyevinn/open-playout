"""Runs the pre-existing tests/e2e/analyze_ts.py (stdlib-only M1 harness checks) and imports its PASS/FAIL lines.

This is the floor that always runs, with or without TSDuck/ffprobe-heavy checks."""
from __future__ import annotations

import os
import re
import subprocess
import sys

S = "Baseline (tests/e2e/analyze_ts.py)"
SCRIPT = os.path.join(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))), "e2e", "analyze_ts.py")


def check(path, cfg, rep):
    if not os.path.isfile(SCRIPT):
        rep.skip("base.analyze_ts", S, "analyze_ts.py baseline", f"SKIPPED: {SCRIPT} not found")
        return
    v = cfg.video
    cmd = [sys.executable, "-I", SCRIPT, path, "--format", f"{v.width}x{v.height}@{v.fps_num / v.fps_den:g}",
           "--pcr-max", f"{cfg.ts.pcr_discontinuity_max_ms / 1000:g}", "--max-gop", f"{v.max_idr_interval_s:g}"]
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=900)
    n = 0
    for ln in r.stdout.splitlines():
        m = re.match(r"\[(PASS|FAIL)\] (.*)", ln)
        if not m:
            continue
        n += 1
        name, _, detail = m.group(2).partition(" - ")
        rep.check("base." + re.sub(r"[^a-z0-9]+", "_", name.lower())[:48].strip("_"), S, name, m.group(1) == "PASS", detail, engine="analyze_ts.py")
    if n == 0:
        rep.check("base.analyze_ts", S, "analyze_ts.py ran", False, (r.stderr or r.stdout)[-300:])
