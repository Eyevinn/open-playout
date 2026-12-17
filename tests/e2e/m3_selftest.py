#!/usr/bin/env python3
"""Self-test of the M3 harness pieces that do not need the new server: output checkers on a synthetic capture (known timeline,
fill span, injected SCTE-35 sections incl. negative fixtures) and the control-API client against a fake control API.

    python3 -I tests/e2e/m3_selftest.py [--keep DIR]
"""
import json
import os
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import check_m3_output as m3  # noqa: E402
import m3_lib  # noqa: E402
import make_m3_clip  # noqa: E402
import scte35_fixture as fx  # noqa: E402

FAILS, N = [], 0


def check(name, cond, detail=""):
    global N
    N += 1
    if not cond:
        FAILS.append(name)
    print(f"[{'PASS' if cond else 'FAIL'}] {name}" + (f"  ({detail})" if detail and not cond else ""))


def run_evaluate(cap, exp):
    out = {}
    m3.evaluate(cap, exp, lambda i, ok, d: out.__setitem__(i, (ok, d)))
    return out


def synth(tmp):
    a, b = os.path.join(tmp, "a.mp4"), os.path.join(tmp, "b.mp4")
    make_m3_clip.make(a, 1, 14, 440)
    make_m3_clip.make(b, 2, 14, 523)
    ts = os.path.join(tmp, "cap.ts")
    fc = ("[0:v]trim=start_frame=0:end_frame=250,setpts=PTS-STARTPTS[v0];color=black:s=1280x720:r=25:d=2,format=yuv420p[v1];"
          "[1:v]trim=start_frame=75:end_frame=225,setpts=PTS-STARTPTS[v2];[v0][v1][v2]concat=n=3:v=1:a=0[v];"
          "[0:a]atrim=0:10,asetpts=PTS-STARTPTS[a0];anullsrc=r=48000:cl=stereo:d=2[a1];[1:a]atrim=3:9,asetpts=PTS-STARTPTS[a2];"
          "[a0][a1][a2]concat=n=3:v=0:a=1[a]")
    subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-i", a, "-i", b, "-filter_complex", fc, "-map", "[v]", "-map", "[a]",
                    "-c:v", "libx264", "-preset", "veryfast", "-profile:v", "main", "-g", "25", "-keyint_min", "25", "-sc_threshold", "0", "-bf", "0",
                    "-pix_fmt", "yuv420p", "-c:a", "aac", "-ar", "48000", "-b:a", "128k", "-muxdelay", "0", "-f", "mpegts", ts], check=True)
    return ts


def main():
    keep = sys.argv[sys.argv.index("--keep") + 1] if "--keep" in sys.argv else None
    tmp = keep or tempfile.mkdtemp(prefix="m3_selftest_")
    os.makedirs(tmp, exist_ok=True)
    ts = synth(tmp)
    cap = m3.load(ts)
    print(f"synthetic capture: {len(cap.frames)} frames, runs {[(r[0], r[1], r[2], r[3]) for r in cap.runs]}")
    exp = {"fps": 25, "tol_frames": 1, "items": [
        {"id": "A", "clip_id": 1, "freq": 440, "start_s": 0.0, "frames": 250, "first_n": 0},
        {"id": "B", "clip_id": 2, "freq": 523, "start_s": 12.0, "frames": 150, "first_n": 75}],
        "fills": [{"id": "gap", "start_s": 10.0, "frames": 50}]}
    r = run_evaluate(cap, exp)
    check("order/timing checker: all checks PASS on a known capture", all(v[0] for v in r.values()), str({k: v for k, v in r.items() if not v[0]}))
    check("checker: expectations cover start/length/first_n/fill/tones/pts", {"order.sequence", "item.A.start", "item.B.length", "item.B.first_n", "fill.gap",
                                                                                "audio.tones", "video.pts", "counter.continuity"} <= set(r))
    bad = json.loads(json.dumps(exp))
    bad["items"][1]["start_s"] = 12.08  # 2 frames late
    check("checker: boundary 2 frames off -> FAIL (tolerance is 1 frame)", not run_evaluate(cap, bad)["item.B.start"][0])
    bad["items"][1]["start_s"] = 12.04
    check("checker: boundary 1 frame off -> PASS", run_evaluate(cap, bad)["item.B.start"][0])
    bad = json.loads(json.dumps(exp))
    bad["items"].reverse()
    check("checker: wrong order -> FAIL", not run_evaluate(cap, bad)["order.sequence"][0])
    bad = json.loads(json.dumps(exp))
    bad["items"][1]["first_n"] = 80
    check("checker: wrong trim (first frame number) -> FAIL", not run_evaluate(cap, bad)["item.B.first_n"][0])
    bad = json.loads(json.dumps(exp))
    bad["fills"][0]["frames"] = 20
    check("checker: wrong fill length -> FAIL", not run_evaluate(cap, bad)["fill.gap"][0])
    bad = json.loads(json.dumps(exp))
    bad["forbid_fill"] = True
    check("checker: forbid_fill detects the fill", not run_evaluate(cap, bad)["fill.none"][0])

    # ---- SCTE-35
    tick = lambda i: round(cap.pts[i] * 90000)  # noqa: E731
    good = [
        (0.3, fx.build_splice_insert(100, tick(150), out=True, duration_ticks=15 * 90000, auto_return=True)),
        (5.6, fx.build_splice_insert(100, tick(300), out=False)),
        (7.0, fx.build_time_signal(7, tick(350), 0x34, "urn:test:break")),
        (0.5, fx.build_splice_insert(200, tick(175), out=True)),
        (1.0, fx.build_cancel(200)),
    ]
    p = os.path.join(tmp, "cap35.ts")
    fx.inject(ts, p, 500, good)
    ex = {"pid": 500, "fps": 25, "cues": [
        {"id": "A-out", "event_id": 100, "command": "splice_insert", "out_of_network": True, "duration_s": 15.0, "auto_return": True,
         "at": {"clip_id": 1, "anchor": "item_end", "offset_ms": -4000}},
        {"id": "B-in", "event_id": 100, "command": "splice_insert", "out_of_network": False, "at": {"clip_id": 2, "anchor": "item_start", "offset_ms": 0}},
        {"id": "ts", "event_id": 7, "command": "time_signal", "segmentation_type_id": 0x34, "upid": "urn:test:break",
         "at": {"clip_id": 2, "anchor": "item_start", "offset_ms": 2000}}],
        "cancelled": [{"event_id": 200, "before": {"clip_id": 1, "anchor": "item_end", "offset_ms": -3000}}], "absent_event_ids": [300]}
    exp_p = os.path.join(tmp, "ex35.json")
    json.dump(ex, open(exp_p, "w"))

    def scte(path, e):
        json.dump(e, open(exp_p, "w"))
        o = subprocess.run([sys.executable, "-I", os.path.join(HERE, "check_scte35.py"), path, exp_p, "--json", os.path.join(tmp, "s.json")],
                           capture_output=True, text=True)
        return {c["id"]: c for c in json.load(open(os.path.join(tmp, "s.json")))["checks"]}, o

    r, o = scte(p, ex)
    fails = {k: v["detail"] for k, v in r.items() if v["status"] == "FAIL"}
    check("scte35 checker: correct cues (splice_insert out/in, time_signal+UPID, cancel) all PASS", not fails and "cue.A-out.pts" in r, str(fails))
    check("scte35 checker: tsduck cross-decode agrees", r.get("scte35.tsduck", {}).get("status") in ("PASS", "SKIPPED"), r.get("scte35.tsduck", {}).get("detail", ""))
    # negatives
    def neg(name, sections, key, mutate=None):
        q = os.path.join(tmp, "neg.ts")
        fx.inject(ts, q, 500, sections)
        e = json.loads(json.dumps(ex))
        if mutate:
            mutate(e)
        rr, _ = scte(q, e)
        check(f"scte35 checker negative: {name} -> {key} FAIL", rr.get(key, {}).get("status") == "FAIL", str(rr.get(key)))
    neg("splice pts 1 tick off", [(0.3, fx.build_splice_insert(100, tick(150) + 1, out=True, duration_ticks=15 * 90000, auto_return=True))], "cue.A-out.pts",
        lambda e: e.update(cues=e["cues"][:1], cancelled=[], absent_event_ids=[]))
    neg("splice on a non-IDR frame", [(0.3, fx.build_splice_insert(100, tick(151), out=True, duration_ticks=15 * 90000, auto_return=True))], "cue.A-out.idr",
        lambda e: (e.update(cues=e["cues"][:1], cancelled=[], absent_event_ids=[]), e["cues"][0]["at"].update(offset_ms=-3960)))
    neg("cue only 2 s ahead", [(4.0, fx.build_splice_insert(100, tick(150), out=True, duration_ticks=15 * 90000, auto_return=True))], "cue.A-out.preroll",
        lambda e: e.update(cues=e["cues"][:1], cancelled=[], absent_event_ids=[]))
    neg("out_of_network=0 where 1 expected", [(0.3, fx.build_splice_insert(100, tick(150), out=False, duration_ticks=15 * 90000, auto_return=True))], "cue.A-out.fields",
        lambda e: e.update(cues=e["cues"][:1], cancelled=[], absent_event_ids=[]))
    neg("break_duration 14 s", [(0.3, fx.build_splice_insert(100, tick(150), out=True, duration_ticks=14 * 90000, auto_return=True))], "cue.A-out.fields",
        lambda e: e.update(cues=e["cues"][:1], cancelled=[], absent_event_ids=[]))
    neg("event 300 present", [(0.3, fx.build_splice_insert(300, tick(150), out=True))], "scte35.absent.300",
        lambda e: e.update(cues=[], cancelled=[]))
    neg("no cancel for event 200", [(0.5, fx.build_splice_insert(200, tick(175), out=True))], "scte35.cancel.200",
        lambda e: e.update(cues=[], absent_event_ids=[]))
    q = os.path.join(tmp, "nocrc.ts")
    bad_sec = bytearray(good[0][1])
    bad_sec[-1] ^= 0xFF
    fx.inject(ts, q, 500, [(0.3, bytes(bad_sec))])
    rr, _ = scte(q, {"pid": 500, "cues": []})
    check("scte35 checker negative: corrupted CRC -> scte35.crc FAIL", rr["scte35.crc"]["status"] == "FAIL")
    rr, _ = scte(ts, {"pid": 500, "cues": []})
    check("scte35 checker negative: capture without SCTE-35 -> scte35.pid FAIL", rr["scte35.pid"]["status"] == "FAIL")

    # ---- control client against a fake C4 server
    state = {"rev": 1, "items": ["A", "B"]}

    class H(BaseHTTPRequestHandler):
        def log_message(self, *a): pass

        def _j(self, code, obj, hdr=None):
            b = json.dumps(obj).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b)))
            for k, v in (hdr or {}).items():
                self.send_header(k, v)
            self.end_headers()
            self.wfile.write(b)

        def do_GET(self):
            if self.path == "/playlist":
                return self._j(200, {"revision": state["rev"], "items": state["items"]}, {"ETag": f'"{state["rev"]}"'})
            if self.path == "/status":
                return self._j(200, {"timeline_origin_unix_ns": 1_700_000_000 * 10**9})
            self._j(404, {})

        def do_PATCH(self):
            n = int(self.headers.get("Content-Length") or 0)
            body = json.loads(self.rfile.read(n))
            im = self.headers.get("If-Match")
            if im is None:
                return self._j(428, {"code": "precondition_required"})
            if im.strip('"') != str(state["rev"]):
                return self._j(409, {"code": "revision_conflict", "current_revision": state["rev"]})
            state["rev"] += 1
            self._j(200, {"revision": state["rev"], "echo": body}, {"ETag": f'"{state["rev"]}"'})

    srv = ThreadingHTTPServer(("127.0.0.1", 0), H)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    c = m3_lib.Control(f"http://127.0.0.1:{srv.server_address[1]}")
    g = c.get_playlist()
    check("control client: GET /playlist -> status, json, etag", g.status == 200 and g.etag == "1" and g.json["revision"] == 1)
    r1 = c.patch(c.replace_item("B", {"id": "D"}), if_match=1, take=True)
    check("control client: PATCH with quoted If-Match, op body + take flattened", r1.status == 200 and r1.json["echo"] == {"op": "replace_item", "item_id": "B", "item": {"id": "D"}, "take": True})
    r2 = c.patch(c.remove("A"), if_match=1)
    check("control client: 409 -> .code/.json current_revision", r2.status == 409 and r2.code == "revision_conflict" and r2.json["current_revision"] == 2)
    check("control client: no If-Match -> 428", c.patch(c.remove("A")).status == 428)
    check("control client: connection refused -> status 0 (never raises)", m3_lib.Control("http://127.0.0.1:1").status().status == 0)
    tl = m3_lib.Timeline(c)
    check("timeline: sync from /status, rfc3339 of timeline time", tl.sync(2) and tl.rfc3339(30) == "2023-11-14T22:13:50.000000000Z", tl.rfc3339(30) if tl.origin_ns else "")
    srv.shutdown()
    print(f"\n{N - len(FAILS)}/{N} checks passed")
    if FAILS:
        print("FAILED:", *FAILS, sep="\n  - ")
    return 1 if FAILS else 0


if __name__ == "__main__":
    sys.exit(main())
