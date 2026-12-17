"""Thin TSDuck wrappers (tsanalyze / tsp / tstables). Everything degrades to SKIPPED when missing."""
from __future__ import annotations

import json
import re
import shutil
import subprocess

TOOLS = ("tsanalyze", "tsp", "tstables")


def available():
    """QG_NO_TSDUCK=1 forces the degraded path (used by the self-test)."""
    import os
    if os.environ.get("QG_NO_TSDUCK") == "1":
        return False
    return all(shutil.which(t) for t in TOOLS)


def version():
    try:
        r = subprocess.run(["tsanalyze", "--version"], capture_output=True, text=True, timeout=20)
        return (r.stderr or r.stdout).strip().splitlines()[0]
    except Exception:  # noqa: BLE001
        return None


def _run(cmd, timeout=600):
    return subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)


def analyze_json(path):
    r = _run(["tsanalyze", "--json", path])
    try:
        return json.loads(r.stdout)
    except ValueError:
        return None


def error_analysis(path):
    """Returns (list of 'SCOPE:...: message' lines, declared error count)."""
    r = _run(["tsanalyze", "--error-analysis", path])
    text = (r.stdout or "") + (r.stderr or "")
    lines = [ln.strip() for ln in text.splitlines()
             if re.match(r"^(TS|PID|SERVICE|TABLE|PES|SCTE)\S*:", ln.strip())]
    m = re.search(r"Error count:\s*(\d+)", text)
    return lines, (int(m.group(1)) if m else None)


def continuity(path):
    """tsp -P continuity: every reported discontinuity is a log line."""
    r = _run(["tsp", "-I", "file", path, "-P", "continuity", "-O", "drop"])
    errs = [ln for ln in (r.stderr + r.stdout).splitlines() if "continuity" in ln.lower() and "error" not in ln.lower().split("continuity")[0][-3:] or "expected" in ln.lower()]
    errs = [ln for ln in errs if ln.strip()]
    return errs


def pcrverify(path, jitter_units=13.5, bitrate=None):
    cmd = ["tsp", "-I", "file", path, "-P", "pcrverify", "-a", "-j", str(max(1, int(round(jitter_units))))]
    if bitrate:
        cmd += ["-b", str(int(bitrate))]
    cmd += ["-O", "drop"]
    r = _run(cmd)
    txt = r.stderr + r.stdout
    m = re.search(r"(\d+) PCR OK, (\d+) with jitter > (\d+)", txt)
    um = re.search(r"(\d+) unchecked", txt)
    if not m:
        return None
    return {"ok": int(m.group(1)), "jitter_violations": int(m.group(2)), "unchecked": int(um.group(1)) if um else 0,
            "lines": [ln for ln in txt.splitlines() if "jitter" in ln.lower()][:5]}


def tables(path, pids, invalid=False):
    """Section log of tstables for the given PIDs: returns list of log lines."""
    cmd = ["tstables"]
    for p in pids:
        cmd += ["--pid", str(p)]
    cmd += ["--all-sections", "--log"]
    if invalid:
        cmd += ["--invalid-sections"]
    cmd += [path]
    r = _run(cmd)
    return [ln for ln in (r.stdout + r.stderr).splitlines() if ln.strip()]
