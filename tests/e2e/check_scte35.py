#!/usr/bin/env python3
"""SCTE-35 e2e checker: compares the splice_info_sections in a capture with the cues expected from the playlist.

    python3 -I check_scte35.py CAPTURE.ts EXPECT.json [--json OUT.json]

EXPECT.json:
 {"pid": 500, "fps": 25, "preroll_min_s": 5.0, "preroll_max_s": 8.0, "min_preroll_s": 4.0, "splice_tol_ticks": 0,
  "cues": [{"id": "A-out", "event_id": 100, "command": "splice_insert", "out_of_network": true, "duration_s": 15.0,
            "auto_return": true, "at": {"clip_id": 1, "anchor": "item_end", "offset_ms": -10000},
            "idr": true, "late": false},
           {"id": "B-in", "event_id": 100, "command": "splice_insert", "out_of_network": false,
            "at": {"clip_id": 2, "anchor": "item_start", "offset_ms": 0}},
           {"id": "ts-start", "event_id": 7, "command": "time_signal", "segmentation_type_id": 52, "upid": "urn:x:y",
            "at": {...}}],
  "cancelled": [{"event_id": 100, "before": {"clip_id": 1, "anchor": "item_end", "offset_ms": -10000}}],   # S10b
                (or {"event_id": 400, "before_t_s": 30.0} when the item was taken away: stream seconds of the original splice point)
  "absent_event_ids": [300],                                                                                 # S10a
  "allow_extra": false}
`at` locates the splice point in the *output*: the barcode of the captured video identifies item runs, the splice frame is
`run start (+ run length for item_end) + offset_ms / 40 ms`; its PTS is the expected splice_time (+ pts_adjustment, exact in 90 kHz
ticks, tolerance `splice_tol_ticks`). That video access unit must be an IDR with SPS/PPS (`idr`).

Checks (stable ids): scte35.pid (PMT stream_type 0x86 + CUEI), scte35.crc, scte35.structure, and per cue `cue.<id>.found|pts|fields|idr|preroll`,
plus scte35.cancel.<event_id>, scte35.absent.<event_id>, scte35.unexpected (sections not in `cues`/`cancelled`), scte35.tsduck
(independent decode with tstables: same events/pts; SKIPPED without tsduck), scte35.pastdated (no section arrives after its splice point).
Pre-roll = delivery time of the section vs delivery time (PCR clock) of the splice frame's first packet; the PTS-domain figure is reported too.
"""
from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
sys.path.insert(0, os.path.join(HERE, "..", "quality"))
from qg import scte35 as qs  # noqa: E402
from qg import tsparse  # noqa: E402
from qg.video import extract_aus  # noqa: E402

WRAP = 1 << 33


def parse_descriptors(data: bytes):
    """Segmentation descriptors of a splice_info_section with their UPID bytes (qg's parser skips the UPID content)."""
    out = []
    try:
        clen = ((data[11] & 0xF) << 8) | data[12]
        p = 14 + clen
        dll = (data[p] << 8) | data[p + 1]
        p += 2
        end = p + dll
        while p < end:
            tag, ln = data[p], data[p + 1]
            b = data[p + 2:p + 2 + ln]
            if tag == 0x02 and b[:4] == b"CUEI":
                q = 4
                ev = int.from_bytes(b[q:q + 4], "big")
                q += 4
                cancel = bool(b[q] & 0x80)
                q += 1
                d = {"event_id": ev, "cancel": cancel}
                if not cancel:
                    flags = b[q]
                    q += 1
                    prog, dflag, restricted = flags >> 7, (flags >> 6) & 1, (flags >> 5) & 1
                    if not prog:
                        q += 1 + 2 * b[q]
                    if dflag:
                        d["duration_ticks"] = int.from_bytes(b[q:q + 5], "big")
                        q += 5
                    d["upid_type"] = b[q]
                    ul = b[q + 1]
                    d["upid"] = b[q + 2:q + 2 + ul]
                    q += 2 + ul
                    d["type_id"] = b[q]
                out.append(d)
            p += 2 + ln
    except IndexError:
        pass
    return out


def tsduck_events(path, pid):
    if not shutil.which("tstables"):
        return None
    r = subprocess.run(["tstables", "--pid", str(pid), "--json-output", "-", path], capture_output=True, text=True, timeout=300)
    try:
        tables = json.loads(r.stdout)
    except ValueError:
        return None
    ev = []
    for t in tables if isinstance(tables, list) else []:
        for n in (t.get("#nodes", []) if isinstance(t, dict) else []):
            if isinstance(n, dict) and n.get("#name") in ("splice_insert", "time_signal"):
                ev.append({"cmd": n["#name"], "event_id": n.get("splice_event_id"), "pts": n.get("pts_time"),
                           "cancel": n.get("splice_event_cancel"), "adj": t.get("pts_adjustment", 0)})
    return ev


def locate(cap, at, fps):
    """Frame index in the capture of an `at` spec (None if outside)."""
    runs = [r for r in cap.runs if r[0] == at["clip_id"]]
    if not runs:
        return None
    r = runs[0]
    base = r[4] + (sum(x[3] for x in runs) if at["anchor"] == "item_end" else 0)
    i = base + int(round(at.get("offset_ms", 0) / (1000.0 / fps)))
    return i if 0 <= i < len(cap.pts) else None


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("ts")
    ap.add_argument("expect")
    ap.add_argument("--json")
    a = ap.parse_args(argv)
    exp = json.load(open(a.expect))
    fps = exp.get("fps", 25)
    res = []

    def emit(cid, ok, detail, skipped=False):
        st = "SKIPPED" if skipped else ("PASS" if ok else "FAIL")
        res.append({"id": cid, "status": st, "detail": detail})
        print(f"[{st}] {cid}: {detail}")

    import check_m3_output as m3
    cap = m3.load(a.ts, fps)
    ts = tsparse.parse(a.ts)
    pids = ts.scte35_pids()
    pid = exp.get("pid", 500)
    pmt = next(iter(ts.pmts.values()), {"streams": {}})
    # CUEI may sit in the ES-info loop or at program level (SCTE 35 s.8.1 allows both; mpegtsmux writes it at program level).
    desc = pmt["streams"].get(pid, (None, b""))[1] + pmt.get("prog_desc", b"")
    emit("scte35.pid", pid in pids and b"CUEI" in desc,
         f"PID {pid} stream_type 0x86 in PMT, CUEI registration descriptor {'present' if b'CUEI' in desc else 'MISSING'}" if pid in pids
         else f"no stream_type 0x86 PID {pid} in the PMT (found {pids})")
    secs = ts.sections.get(pid, [])
    bad_crc = [s for s in secs if s.crc_ok is False]
    emit("scte35.crc", bool(secs) and not bad_crc, f"{len(secs)} sections, {len(bad_crc)} with bad CRC")
    parsed = [(s, qs.parse_section(s.data)) for s in secs]
    struct_bad = [p["errors"][0] for _, p in parsed if p["errors"]]
    emit("scte35.structure", not struct_bad, "; ".join(struct_bad[:3]) or f"{len(parsed)} sections parse cleanly")
    aus, _ = extract_aus(ts, ts.video_pid())
    au_by_pts = {a_["pts"] % WRAP: a_ for a_ in aus}
    vp = [round(t * 90000) % WRAP for t in cap.pts]

    # flatten sections -> events
    evs = []
    for s, p in parsed:
        ds = parse_descriptors(s.data)
        for e in p["events"]:
            pts = None if e.get("pts_time") is None else (e["pts_time"] + p["pts_adjustment"]) % WRAP
            evs.append({"cmd": p["command"], "event_id": e.get("event_id") if e.get("event_id") is not None else (ds[0]["event_id"] if ds else None),
                        "cancel": bool(e.get("cancel")) or any(d.get("cancel") for d in ds), "pts": pts, "e": e, "desc": ds,
                        "arrival": ts.t(s.pkt) - ts.t(0)})
    used = set()
    tol = exp.get("splice_tol_ticks", 0)
    for cue in exp.get("cues", []):
        cid = f"cue.{cue['id']}"
        idx = locate(cap, cue["at"], fps)
        if idx is None:
            emit(f"{cid}.found", False, f"splice point {cue['at']} is outside the capture / item not found")
            continue
        want_pts = vp[idx]
        cands = [k for k, e in enumerate(evs) if e["event_id"] == cue["event_id"] and e["cmd"] == cue["command"] and not e["cancel"]
                 and e["pts"] is not None and abs(((e["pts"] - want_pts + WRAP // 2) % WRAP) - WRAP // 2) <= max(tol, 90000 * 2)]
        if not cands:
            emit(f"{cid}.found", False, f"no {cue['command']} with event_id {cue['event_id']} near the expected splice PTS {want_pts} "
                 f"(sections: {[(e['cmd'], e['event_id'], e['pts']) for e in evs][:6]})")
            continue
        k = min(cands, key=lambda k: evs[k]["arrival"])  # first copy
        used.update(c for c in cands)
        e = evs[k]
        d_ticks = ((e["pts"] - want_pts + WRAP // 2) % WRAP) - WRAP // 2
        emit(f"{cid}.found", True, f"{cue['command']} event {cue['event_id']} found ({len(cands)} copies)")
        emit(f"{cid}.pts", abs(d_ticks) <= tol, f"splice pts+adjustment {e['pts']} vs PTS of frame {idx} {want_pts}: {d_ticks:+d} ticks (tol {tol})")
        fields = []
        ev = e["e"]
        if cue["command"] == "splice_insert":
            if "out_of_network" in cue and ev.get("out_of_network") != cue["out_of_network"]:
                fields.append(f"out_of_network {ev.get('out_of_network')} != {cue['out_of_network']}")
            if cue.get("duration_s") is not None:
                dur = ev.get("duration")
                if dur is None or abs(dur - round(cue["duration_s"] * 90000)) > 1:
                    fields.append(f"break_duration {dur} ticks != {round(cue['duration_s'] * 90000)} (+-1)")
            if cue.get("auto_return") is not None and ev.get("auto_return", False) != cue["auto_return"]:
                fields.append(f"auto_return {ev.get('auto_return')} != {cue['auto_return']}")
        else:
            ds = [d for d in e["desc"] if not d.get("cancel")]
            if not ds:
                fields.append("no segmentation_descriptor")
            else:
                dd = ds[0]
                if "segmentation_type_id" in cue and dd.get("type_id") != cue["segmentation_type_id"]:
                    fields.append(f"segmentation_type_id {dd.get('type_id')} != {cue['segmentation_type_id']}")
                if cue.get("upid") is not None and (dd.get("upid_type") != 0x0F or dd.get("upid") != cue["upid"].encode()):
                    fields.append(f"UPID type/value {dd.get('upid_type')}/{dd.get('upid')!r} != 0x0F/{cue['upid']!r}")
                if cue.get("event_id") is not None and dd.get("event_id") != cue["event_id"]:
                    fields.append(f"segmentation_event_id {dd.get('event_id')} != {cue['event_id']}")
        emit(f"{cid}.fields", not fields, "; ".join(fields) or "command fields match the playlist cue")
        if cue.get("idr", True):
            au = au_by_pts.get(want_pts)
            ok = bool(au and au["idr"] and au["has_sps"] and au["has_pps"])
            emit(f"{cid}.idr", ok, f"access unit at the splice point: {'IDR with SPS/PPS' if ok else 'missing, non-IDR or without SPS/PPS'}")
        au = au_by_pts.get(want_pts)
        if au is not None:
            delivered = ts.t(au["pkt"]) - ts.t(0)
            pre = delivered - e["arrival"]
            lo, hi = exp.get("preroll_min_s", 5.0), exp.get("preroll_max_s", 8.0)
            ok = lo <= pre <= hi and pre >= exp.get("min_preroll_s", 4.0)
            if cue.get("late"):
                ok = pre >= 1.0
            emit(f"{cid}.preroll", ok, f"section delivered {pre:.2f}s before the splice frame (window {lo:g}..{hi:g}s{', late cue: >= 1 s' if cue.get('late') else ''})")
    for c in exp.get("cancelled", []):
        cs = [e for e in evs if e["event_id"] == c["event_id"] and e["cancel"]]
        idx = locate(cap, c["before"], fps) if c.get("before") else None
        ok = bool(cs)
        detail = f"{len(cs)} cancel section(s) for event {c['event_id']}"
        if cs and idx is not None:
            sp = cap.t(idx)  # capture time of the splice point vs delivery time of the cancel
            au = au_by_pts.get(vp[idx])
            if au is not None:
                lead = (ts.t(au["pkt"]) - ts.t(0)) - cs[0]["arrival"]
                ok = lead > 0
                detail += f", first {lead:.2f}s before the original splice point is delivered"
        if cs and c.get("before_t_s") is not None:  # original splice point no longer in the output (taken away): stream time since first PCR
            ok = cs[0]["arrival"] < c["before_t_s"]
            detail += f", delivered at {cs[0]['arrival']:.2f}s, original splice point at {c['before_t_s']:.2f}s"
        emit(f"scte35.cancel.{c['event_id']}", ok, detail)
    for eid in exp.get("absent_event_ids", []):
        n = sum(1 for e in evs if e["event_id"] == eid)
        emit(f"scte35.absent.{eid}", n == 0, f"{n} section(s) for event {eid} (must be 0)")
    if not exp.get("allow_extra", True):
        known = {c["event_id"] for c in exp.get("cues", [])} | {c["event_id"] for c in exp.get("cancelled", [])}
        extra = sorted({e["event_id"] for e in evs if e["event_id"] not in known})
        emit("scte35.unexpected", not extra, f"unexpected event ids {extra}" if extra else "no unexpected events")
    # never past-dated: every timed section must arrive before its splice frame is delivered
    late = []
    for e in evs:
        if e["pts"] is None or e["cancel"]:
            continue
        au = au_by_pts.get(e["pts"])
        if au is not None and (ts.t(au["pkt"]) - ts.t(0)) < e["arrival"]:
            late.append((e["event_id"], round(e["arrival"], 2)))
    emit("scte35.pastdated", not late, "no section arrives after its splice frame" if not late else f"past-dated sections {late[:4]}")
    # independent decode
    td = tsduck_events(a.ts, pid)
    if td is None:
        emit("scte35.tsduck", True, "tstables not available", skipped=True)
    else:
        key = lambda x: tuple(-1 if v is None else v for v in x)  # noqa: E731
        mine = sorted(((e["cmd"], e["event_id"] if e["cmd"] == "splice_insert" else None, e["pts"], bool(e["cancel"])) for e in evs), key=key)
        theirs = sorted(((t["cmd"], t["event_id"] if t["cmd"] == "splice_insert" else None,
                          None if t["pts"] is None else (t["pts"] + t["adj"]) % WRAP, bool(t["cancel"])) for t in td), key=key)
        norm = lambda L: L  # noqa: E731
        emit("scte35.tsduck", norm(mine) == norm(theirs),
             f"tstables decodes the same {len(theirs)} command(s)" if norm(mine) == norm(theirs) else f"mine {mine[:3]} vs tsduck {theirs[:3]}")
    failed = [r for r in res if r["status"] == "FAIL"]
    print("RESULT:", "FAIL" if failed else "PASS")
    if a.json:
        json.dump({"result": "FAIL" if failed else "PASS", "checks": res}, open(a.json, "w"), indent=1)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
