#!/usr/bin/env python3
"""Offline checker for a whep-client JSON report (M4 W1/W2/W3 pass criteria). Used by e2e-m4.sh selftest and usable on archived reports.

    python3 -I check_m4_output.py REPORT.json [--relay tcp|tls|none] [--min-secs 10] [--size 640x360] [--max-connect-ms 3000] [--max-latency-ms 1500]

Prints `[PASS|FAIL] id: detail` lines; exit 0 when all pass, 1 otherwise. Latency is only checked when the report has latency samples (client run with --epoch-ms).
"""
import argparse
import json
import sys


def check(rep, relay="none", min_s=10, size="640x360", max_connect=3000, max_lat=1500, fps=15):
    out = []

    def emit(i, ok, d):
        out.append((i, bool(ok), d))

    v, a, po, pr = rep.get("video", {}), rep.get("audio", {}), rep.get("post", {}), rep.get("selected_pair") or {}
    emit("post.201", po.get("status") == 201 and str(po.get("location", "")).startswith("/whep/") and str(po.get("content_type", "")).startswith("application/sdp"), f"{po.get('status')} {po.get('location')}")
    emit("answer.codecs", po.get("answer_has_h264") and po.get("answer_has_opus") and po.get("answer_directions", []).count("a=sendonly") >= 2, f"h264={po.get('answer_has_h264')} opus={po.get('answer_has_opus')}")
    emit("connected", rep.get("connected_ms") is not None and rep["connected_ms"] <= max_connect, f"{rep.get('connected_ms')} ms (<= {max_connect})")
    emit("video.size", f"{v.get('width')}x{v.get('height')}" == size, f"{v.get('width')}x{v.get('height')}")
    emit("video.frames", v.get("frames", 0) >= min_s * fps * 0.9, f"{v.get('frames')} frames")
    emit("video.counter", v.get("counter_regressions", 1) == 0 and v.get("counter_repeats", 1) == 0 and v.get("max_counter_step", 99) <= 4 and v.get("decoded_barcodes", 0) >= 0.95 * max(v.get("frames", 1), 1),
         f"regressions={v.get('counter_regressions')} repeats={v.get('counter_repeats')} step<={v.get('max_counter_step')} decoded={v.get('decoded_barcodes')}/{v.get('frames')}")
    emit("audio.rms", a.get("rms_dbfs", -200) > -60, f"{a.get('rms_dbfs'):.1f} dBFS" if isinstance(a.get("rms_dbfs"), (int, float)) else "no audio")
    lat = (v.get("latency_ms") or {})
    if lat.get("n"):
        emit("latency.p95", lat["p95"] is not None and lat["p95"] <= max_lat, f"p95 {lat['p95']} ms")
    if relay != "none":
        cands = [x.split("/")[0] for x in rep.get("local_candidate_types", [])] + po.get("answer_candidate_types", []) + (rep.get("offer") or {}).get("candidate_types", [])
        emit("candidates.relay_only", cands and all(c == "relay" for c in cands), f"{sorted(set(cands))}")
        emit("pair.relay", pr.get("local_type") == "relay" and pr.get("remote_type") == "relay", f"{pr.get('local_type')}/{pr.get('remote_type')}")
        emit("pair.protocol", pr.get("local_relay_protocol_inferred") == relay, f"{pr.get('local_relay_protocol_inferred')} (expect {relay})")
    emit("errors.none", not rep.get("errors"), str(rep.get("errors")))
    return out


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("report")
    ap.add_argument("--relay", default="none")
    ap.add_argument("--min-secs", type=float, default=10)
    ap.add_argument("--size", default="640x360")
    ap.add_argument("--max-connect-ms", type=int, default=3000)
    ap.add_argument("--max-latency-ms", type=int, default=1500)
    a = ap.parse_args()
    res = check(json.load(open(a.report)), a.relay, a.min_secs, a.size, a.max_connect_ms, a.max_latency_ms)
    for i, ok, d in res:
        print(f"[{'PASS' if ok else 'FAIL'}] {i}: {d}")
    return 0 if all(ok for _, ok, _ in res) else 1


if __name__ == "__main__":
    sys.exit(main())
