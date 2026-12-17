#!/usr/bin/env python3
"""Open Playout broadcast-distribution quality gate.

Analyses a captured MPEG-TS (H.264 + AAC) against distribution standards:
  * ETSI TR 101 290 priority 1/2/3 (own parser + TSDuck cross-check)
  * H.264 conformance: profile/level limits, SPS/VUI, GOP/IDR, CBR HRD/VBV
  * audio: EBU R128 / BS.1770 loudness, AAC parameters, A/V sync + drift (EBU R37)
  * SCTE-35 (M2 readiness): sections, CRC, splice time, pre-roll, IDR at splice point

Usage: quality_gate.py FILE.ts [--config thresholds.toml] [--json out.json] [--text out.txt]
                              [--markdown out.md] [--reference clip.mp4] [--strict]
                              [--only ts,video,audio,scte35] [--set section.key=value ...]
Exit status: 0 gate passed (PASS or PASS_DEGRADED), 1 at least one FAIL (or SKIPPED with --strict),
             2 usage / unreadable input.
"""
import argparse
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from qg import config as qcfg, report as qrep, tsparse  # noqa: E402


def parse_set(items):
    out = {}
    for it in items or []:
        k, _, v = it.partition("=")
        if not _:
            raise SystemExit(f"--set expects section.key=value, got {it!r}")
        try:
            val = int(v)
        except ValueError:
            try:
                val = float(v)
            except ValueError:
                val = {"true": True, "false": False}.get(v.lower(), v)
        out[k] = val
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("file")
    ap.add_argument("--config")
    ap.add_argument("--json")
    ap.add_argument("--text")
    ap.add_argument("--markdown")
    ap.add_argument("--reference", help="source media the stream was produced from (loudness transparency check)")
    ap.add_argument("--strict", action="store_true", default=os.environ.get("QG_STRICT") == "1",
                    help="SKIPPED checks (missing tools) fail the gate (env QG_STRICT=1)")
    ap.add_argument("--only", default="ts,video,audio,scte35")
    ap.add_argument("--set", action="append", help="override a threshold, e.g. --set audio.target_lufs=-24")
    ap.add_argument("--waivers", help="TOML file: [waivers] check_id = \"reason (finding ref)\"; waived FAIL/WARN are shown as WAIVED")
    ap.add_argument("--quiet", action="store_true")
    a = ap.parse_args(argv)
    if not os.path.isfile(a.file):
        print(f"cannot read {a.file}", file=sys.stderr)
        return 2
    cfg = qcfg.load(a.config, parse_set(a.set))
    rep = qrep.Report(os.path.abspath(a.file), cfg.path)
    only = set(a.only.split(","))
    ts = tsparse.parse(a.file)
    rep.meta["file_bytes"] = ts.size

    from qg import tr101290
    if "ts" in only:
        from qg import baseline
        baseline.check(a.file, cfg, rep)
        tr101290.check_ts(ts, cfg, rep)
        tr101290.check_tsduck(a.file, ts, cfg, rep)
    if "video" in only:
        from qg import video
        video.check(ts, cfg, rep, a.file)
    if "audio" in only:
        from qg import audio
        audio.check(ts, cfg, rep, a.file, a.reference)
    if "scte35" in only:
        from qg import scte35
        scte35.check(ts, cfg, rep)
    if a.waivers:
        import tomllib
        with open(a.waivers, "rb") as f:
            rep.apply_waivers(tomllib.load(f).get("waivers", {}))
    rep.dump(a.json, a.text, a.markdown, a.strict)
    if not a.quiet:
        print(rep.to_text(a.strict))
    return rep.exit_code(a.strict)


if __name__ == "__main__":
    sys.exit(main())
