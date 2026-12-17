#!/usr/bin/env python3
"""Self-test of the mock TAMS gateway against the contract it promises (ADR 0001 s14). Stdlib + ffmpeg.

    python3 -I tests/mock_tams/selftest.py [--keep DIR]

Starts the mock in-process on ephemeral ports with a tiny generated clip (10 s, 320x180, 1 s GOP, 2 s segments) and checks:
flow documents, segment listing (timerange filter, limit, reverse_order, paging via X-Paging-NextKey + Link,
include_object_timerange, exact-ns TAI strings, ts_offset arithmetic), presigned URLs (no auth needed, Range support, content
type, expiry, tamper), auth modes (static, osc incl. flaky token service, expired SAT, revoked SAT, x-jwt, PAT rejected at
the gateway) and every fault switch. Exit 0 when all pass.
"""
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from urllib.parse import parse_qs, urlparse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from mock_tams import MockTams  # noqa: E402
from taitime import NS, TimeRange, fmt_range, fmt_ts, parse_ts  # noqa: E402

FID = "11111111-1111-4111-8111-111111111111"
FID_PLAIN = "22222222-2222-4222-8222-222222222222"
FAILS = []
N = 0


def check(name, cond, detail=""):
    global N
    N += 1
    if not cond:
        FAILS.append(name)
    print(f"[{'PASS' if cond else 'FAIL'}] {name}" + (f"  ({detail})" if detail and not cond else ""))
    return cond


def http(method, url, headers=None, body=None):
    req = urllib.request.Request(url, data=body, method=method, headers=headers or {})
    try:
        with urllib.request.urlopen(req, timeout=10) as r:
            return r.status, r.headers, r.read()
    except urllib.error.HTTPError as e:
        return e.code, e.headers, e.read()


def jget(url, headers=None):
    st, h, b = http("GET", url, headers)
    try:
        return st, h, json.loads(b) if b else None
    except ValueError:
        return st, h, None


def admin(m, path, obj=None):
    return http("POST", m.origin + path, {"Content-Type": "application/json"}, json.dumps(obj or {}).encode())


def make_clip(path):
    subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x180:r=25",
                    "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-t", "10", "-c:v", "libx264", "-profile:v", "main",
                    "-g", "25", "-keyint_min", "25", "-sc_threshold", "0", "-bf", "0", "-pix_fmt", "yuv420p", "-c:a", "aac", "-ac", "2", path],
                   check=True)


def main():
    keep = sys.argv[sys.argv.index("--keep") + 1] if "--keep" in sys.argv else None
    tmp = keep or tempfile.mkdtemp(prefix="mock_tams_selftest_")
    os.makedirs(tmp, exist_ok=True)
    clip = os.path.join(tmp, "clip.mp4")
    make_clip(clip)
    flows = [{"id": FID, "source": clip, "segment_secs": 2, "epoch_s": 1000, "label": "multi"},
             {"id": FID_PLAIN, "source": clip, "segment_secs": 2, "epoch_s": 7, "multi": False}]
    base = {"default_limit": 2, "flows": flows}

    # ------------------------------------------------------------------ contract (open gateway)
    with MockTams({**base, "presign": {"ttl_s": 300, "mirror": True}}, tmp) as m:
        o = m.origin
        st, _, f = jget(f"{o}/flows/{FID}")
        check("flow: 200 multi flow", st == 200 and f["format"] == "urn:x-nmos:format:multi" and f["container"] == "video/mp2t")
        ep = f["essence_parameters"]
        check("flow: essence_parameters frame_rate/width/height", ep["frame_rate"] == {"numerator": 25, "denominator": 1} and ep["frame_width"] == 320 and ep["frame_height"] == 180)
        coll = {c["role"]: c for c in f["flow_collection"]}
        check("flow: flow_collection video+audio members", set(coll) == {"video", "audio"} and coll["audio"]["container_mapping"]["audio_track"]["channels"] == 2)
        st, _, a = jget(f"{o}/flows/{coll['audio']['id']}")
        check("flow: audio member served (sample_rate/channels)", st == 200 and a["format"].endswith("audio") and a["essence_parameters"]["sample_rate"] == 48000)
        st, _, p = jget(f"{o}/flows/{FID_PLAIN}")
        check("flow: plain video flow has no collection", st == 200 and p["format"].endswith("video") and "flow_collection" not in p and p["codec"] == "video/h264")
        st, _, _ = jget(f"{o}/flows/99999999-9999-4999-8999-999999999999")
        check("flow: unknown id -> 404", st == 404)

        # full listing by paging
        url, pages, got, link_ok = f"{o}/flows/{FID}/segments?include_object_timerange=true", 0, [], True
        while url:
            st, h, items = jget(url)
            pages += 1
            got += items
            nk = h.get("X-Paging-NextKey")
            lk = re.search(r'<([^>]+)>;\s*rel="next"', h.get("Link", ""))
            link_ok &= (nk is None) == (lk is None)
            url = lk.group(1) if lk else None
            check_first = pages == 1
            if check_first:
                check("segments: limit default 2 honoured, X-Paging-Limit", len(items) == 2 and h["X-Paging-Limit"] == "2")
        check("segments: paging via Link rel=next walks all pages", pages == 3 and len(got) == 5, f"pages={pages} n={len(got)}")
        check("segments: X-Paging-NextKey present iff Link next", link_ok)
        check("segments: no duplicates, ordered", [g["object_id"] for g in got] == sorted(set(g["object_id"] for g in got), key=[g["object_id"] for g in got].index)
              and [parse_ts(g["timerange"][1:-1].split("_")[0]) for g in got] == sorted(parse_ts(g["timerange"][1:-1].split("_")[0]) for g in got))
        # exact TAI strings and contiguity
        tl, contiguous, ts_ok, fmt_ok = 1000 * NS, True, True, True
        for g in got:
            m1 = re.fullmatch(r"\[(\d+:\d+)_(\d+:\d+)\)", g["timerange"])
            fmt_ok &= bool(m1)
            a_, b_ = parse_ts(m1.group(1)), parse_ts(m1.group(2))
            contiguous &= a_ == tl
            tl = b_
            oa, ob = (parse_ts(x) for x in g["object_timerange"][1:-1].split("_"))
            ts_ok &= (a_ - oa == parse_ts(g["ts_offset"])) and (ob - oa == b_ - a_)
        check("segments: timerange text `[sec:ns_sec:ns)` and exact ns contiguity from the epoch", fmt_ok and contiguous and tl == 1010 * NS, f"end={fmt_ts(tl)}")
        check("segments: ts_offset == timerange.start - object_timerange.start", ts_ok)
        check("segments: object_timerange only with include_object_timerange", "object_timerange" not in jget(f"{o}/flows/{FID}/segments")[2][0])
        check("segments: get_urls presigned with expiry + signature", all(
            {"X-Expires", "X-Signature"} <= set(parse_qs(urlparse(g["get_urls"][0]["url"]).query)) for g in got) and len(got[0]["get_urls"]) == 2)
        # timerange filter
        flt = jget(f"{o}/flows/{FID}/segments?timerange=" + "[1003:0_1005:0)" + "&limit=10")[2]
        check("timerange: [1003:0_1005:0) -> segments 1002..1004 and 1004..1006", [g["timerange"] for g in flt] == [fmt_range(1002 * NS, 1004 * NS), fmt_range(1004 * NS, 1006 * NS)], str([g["timerange"] for g in flt]))
        flt = jget(f"{o}/flows/{FID}/segments?timerange=[1004:0_1006:0)&limit=10")[2]
        check("timerange: exclusive end/segment edge exact ([1004:0_1006:0) -> exactly one)", len(flt) == 1 and flt[0]["timerange"].startswith("[1004:0_"))
        flt = jget(f"{o}/flows/{FID}/segments?timerange=[1003:999999999_1004:1)&limit=10")[2]
        check("timerange: 1 ns overlap counts (ns precision)", len(flt) == 2)
        flt = jget(f"{o}/flows/{FID}/segments?timerange=[1004:0_&limit=10")
        check("timerange: bad range -> 400", flt[0] == 400)
        flt = jget(f"{o}/flows/{FID}/segments?timerange=(1008:0_)&limit=10")[2]
        check("timerange: open end", len(flt) == 1 and flt[0]["timerange"].startswith("[1008:0_"))
        # reverse + limit
        r = jget(f"{o}/flows/{FID}/segments?reverse_order=true&limit=2")
        starts = [parse_ts(g["timerange"][1:-1].split("_")[0]) for g in r[2]]
        check("reverse_order: newest first, limit 2", starts == [1008 * NS, 1006 * NS] and "X-Paging-NextKey" in r[1])
        nxt = re.search(r'<([^>]+)>', r[1]["Link"]).group(1)
        starts2 = [parse_ts(g["timerange"][1:-1].split("_")[0]) for g in jget(nxt)[2]]
        check("reverse_order: page 2 continues backwards", starts2 == [1004 * NS, 1002 * NS], str(starts2))
        # presigned object
        u = got[1]["get_urls"][0]["url"]
        st, h, b = http("GET", u)
        check("object: GET without credentials -> 200 video/mp2t", st == 200 and h["Content-Type"] == "video/mp2t" and len(b) > 188 and b[0] == 0x47 and len(b) % 188 == 0, f"{st} {h.get('Content-Type')}")
        check("object: Accept-Ranges + MPEG-TS sync bytes every 188", h.get("Accept-Ranges") == "bytes" and all(b[i] == 0x47 for i in range(0, len(b), 188)))
        st, h, b2 = http("GET", u, {"Range": "bytes=188-375"})
        check("object: Range bytes=188-375 -> 206 + Content-Range", st == 206 and b2 == b[188:376] and h["Content-Range"] == f"bytes 188-375/{len(b)}")
        st, h, b2 = http("GET", u, {"Range": "bytes=-376"})
        check("object: suffix range", st == 206 and b2 == b[-376:])
        st, h, b2 = http("GET", u, {"Range": f"bytes={len(b) - 188}-"})
        check("object: open-ended range", st == 206 and b2 == b[-188:])
        st, _, _ = http("GET", u, {"Range": f"bytes={len(b) + 10}-"})
        check("object: unsatisfiable range -> 416", st == 416)
        st, h, b2 = http("HEAD", u)
        check("object: HEAD -> 200, length, no body", st == 200 and int(h["Content-Length"]) == len(b) and b2 == b"")
        st, _, _ = http("GET", u.replace("X-Signature=", "X-Signature=x"))
        check("object: tampered signature -> 403", st == 403)
        st, _, _ = http("GET", u.split("?")[0])
        check("object: missing signature -> 403", st == 403)
        st, _, _ = http("GET", u, {"Authorization": "Bearer something"})
        check("object: Authorization on a presigned URL -> 400 (S3 semantics, credentials must not be sent)", st == 400)
        check("stats: leak counter saw the Authorization header", jget(o + "/_admin/stats")[2]["presigned_with_auth_header"] == 1)

        # ------------------------------------------------------------ faults
        admin(m, "/_admin/faults", {"flow_404": [FID]})
        check("fault flow_404: flow and segments 404", jget(f"{o}/flows/{FID}")[0] == 404 and jget(f"{o}/flows/{FID}/segments")[0] == 404)
        admin(m, "/_admin/faults", {"flow_404": None, "flow_empty": [FID]})
        st, _, items = jget(f"{o}/flows/{FID}/segments")
        check("fault flow_empty: 200 with []", st == 200 and items == [] and jget(f"{o}/flows/{FID}")[0] == 200)
        admin(m, "/_admin/faults", {"flow_empty": None, "deleted_segments": {FID: [1]}})
        items = jget(f"{o}/flows/{FID}/segments?limit=10")[2]
        check("fault deleted_segments: still listed", len(items) == 5)
        check("fault deleted_segments: object 404 (NoSuchKey), others fine",
              http("GET", items[1]["get_urls"][0]["url"])[0] == 404 and http("GET", items[0]["get_urls"][0]["url"])[0] == 200)
        admin(m, "/_admin/faults", {"deleted_segments": None, "unlisted_segments": {FID: [2]}})
        items = jget(f"{o}/flows/{FID}/segments?limit=10")[2]
        check("fault unlisted_segments: hole in the timeline", len(items) == 4 and not any(g["timerange"].startswith("[1004:0_") for g in items))
        admin(m, "/_admin/faults", {"unlisted_segments": None, "error_500": {"count": 2, "scope": "api"}})
        codes = [jget(f"{o}/flows/{FID}")[0] for _ in range(3)]
        check("fault error_500 (count 2): 500, 500, 200", codes == [500, 500, 200], str(codes))
        admin(m, "/_admin/faults", {"error_500": {"count": 1, "scope": "objects"}})
        u = jget(f"{o}/flows/{FID}/segments")[2][0]["get_urls"][0]["url"]
        codes = [http("GET", u)[0] for _ in range(2)]
        check("fault error_500 scope=objects", codes == [500, 200], str(codes))
        admin(m, "/_admin/faults", {"error_500": None, "slow_ms": 400})
        t0 = time.time()
        jget(f"{o}/flows/{FID}")
        check("fault slow_ms: API delayed", time.time() - t0 >= 0.38)
        admin(m, "/_admin/faults", {"slow_ms": None, "object_slow_ms": 400})
        t0 = time.time()
        http("GET", u)
        check("fault object_slow_ms: object delayed", time.time() - t0 >= 0.38)
        admin(m, "/_admin/faults", {"object_slow_ms": None, "truncated_listing": {"after": 3, "mode": "silent"}})
        r = jget(f"{o}/flows/{FID}/segments")
        check("fault truncated_listing silent: 3 of 5 segments, no paging header (looks complete)", len(r[2]) == 3 and "X-Paging-NextKey" not in r[1])
        admin(m, "/_admin/faults", {"truncated_listing": {"after": 2, "mode": "broken_next"}})
        r = jget(f"{o}/flows/{FID}/segments")
        nxt = re.search(r'<([^>]+)>', r[1]["Link"]).group(1)
        check("fault truncated_listing broken_next: next page fails with 500", len(r[2]) == 2 and jget(nxt)[0] == 500)
        admin(m, "/_admin/faults", {"truncated_listing": None, "cross_origin_link": True})
        r = jget(f"{o}/flows/{FID}/segments")
        check("fault cross_origin_link: Link host differs from the origin", "localhost:" in r[1]["Link"] and "127.0.0.1" not in r[1]["Link"])
        admin(m, "/_admin/faults", {"cross_origin_link": None, "expired_urls": 1})
        items = jget(f"{o}/flows/{FID}/segments")[2]
        st, _, body = http("GET", items[0]["get_urls"][0]["url"])
        check("fault expired_urls (1): first listing hands out expired URLs (403 Request has expired)", st == 403 and b"expired" in body)
        items = jget(f"{o}/flows/{FID}/segments")[2]
        check("fault expired_urls: the re-listing is fresh again", http("GET", items[0]["get_urls"][0]["url"])[0] == 200)
        admin(m, "/_admin/faults", {"expired_urls": None, "primary_url_down": True})
        urls = jget(f"{o}/flows/{FID}/segments")[2][0]["get_urls"]
        check("fault primary_url_down: first url 503, mirror serves", http("GET", urls[0]["url"])[0] == 503 and http("GET", urls[1]["url"])[0] == 200)
        reqs = jget(o + "/_admin/requests")[2]
        check("admin: request log records auth kind per request", any(r["kind"] == "object" for r in reqs) and any(r["path"].startswith("/flows/") for r in reqs))
        admin(m, "/_admin/reset")
        check("admin: reset clears faults", jget(o + "/_admin/faults")[2] == {})

    # ------------------------------------------------------------------ static auth
    with MockTams({**base, "auth": {"mode": "static", "api_token": "s3cret-token"}}, tmp) as m:
        o = m.origin
        check("static: no Authorization -> 401 + WWW-Authenticate", jget(f"{o}/flows/{FID}")[0] == 401 and "Bearer" in http("GET", f"{o}/flows/{FID}")[1].get("WWW-Authenticate", ""))
        check("static: wrong token -> 401", jget(f"{o}/flows/{FID}", {"Authorization": "Bearer nope"})[0] == 401)
        check("static: x-jwt not accepted in static mode", jget(f"{o}/flows/{FID}", {"x-jwt": "s3cret-token"})[0] == 401)
        check("static: Authorization: Bearer <API_TOKEN> -> 200", jget(f"{o}/flows/{FID}", {"Authorization": "Bearer s3cret-token"})[0] == 200)
        check("static: segments need the token too", jget(f"{o}/flows/{FID}/segments")[0] == 401)
        st, _, items = jget(f"{o}/flows/{FID}/segments", {"Authorization": "Bearer s3cret-token"})
        check("static: presigned object fetch needs NO token", st == 200 and http("GET", items[0]["get_urls"][0]["url"])[0] == 200)

    # ------------------------------------------------------------------ osc auth
    cfg = {**base, "auth": {"mode": "osc", "pat": "pat-123", "service_id": "tams", "sat_ttl_s": 2}, "presign": {"ttl_s": 2},
           "faults": {"token_service_fail_first": 2}}
    with MockTams(cfg, tmp) as m:
        o = m.origin
        tok = lambda pat="pat-123", sid="tams": http("POST", o + "/servicetoken", {"x-pat-jwt": f"Bearer {pat}", "Content-Type": "application/json"}, json.dumps({"serviceId": sid}).encode())  # noqa: E731
        check("osc: token service flaky (first 2 calls 503)", [tok()[0], tok()[0]] == [503, 503])
        st, _, b = tok()
        d = json.loads(b)
        check("osc: POST /servicetoken with x-pat-jwt -> {token, expiry}", st == 200 and d["token"].count(".") == 2 and d["expiry"] > time.time(), b[:80])
        check("osc: bad PAT -> 401", tok("wrong")[0] == 401)
        check("osc: missing serviceId -> 400", http("POST", o + "/servicetoken", {"x-pat-jwt": "Bearer pat-123"}, b"{}")[0] == 400)
        sat = d["token"]
        check("osc: gateway without token -> 401", jget(f"{o}/flows/{FID}")[0] == 401)
        check("osc: SAT as Authorization: Bearer -> 200", jget(f"{o}/flows/{FID}", {"Authorization": f"Bearer {sat}"})[0] == 200)
        check("osc: SAT as x-jwt (bare and Bearer) -> 200", jget(f"{o}/flows/{FID}", {"x-jwt": sat})[0] == 200 and jget(f"{o}/flows/{FID}", {"x-jwt": f"Bearer {sat}"})[0] == 200)
        check("osc: the PAT itself is not valid at the gateway", jget(f"{o}/flows/{FID}", {"Authorization": "Bearer pat-123"})[0] == 401 and jget(f"{o}/flows/{FID}", {"x-pat-jwt": "Bearer pat-123"})[0] == 401)
        check("osc: tampered SAT -> 401", jget(f"{o}/flows/{FID}", {"Authorization": f"Bearer {sat[:-3]}abc"})[0] == 401)
        # presigned URL expiry (ttl 2 s), then SAT expiry (2 s)
        items = jget(f"{o}/flows/{FID}/segments", {"Authorization": f"Bearer {sat}"})[2]
        u = items[0]["get_urls"][0]["url"]
        check("osc: presigned URL valid before expiry", http("GET", u)[0] == 200)
        time.sleep(2.3)
        st, _, body = http("GET", u)
        check("presign: URL expires after ttl (403 AccessDenied 'expired')", st == 403 and b"expired" in body)
        check("osc: SAT expires after sat_ttl_s -> 401 'token expired'", jget(f"{o}/flows/{FID}", {"Authorization": f"Bearer {sat}"})[0] == 401)
        d = json.loads(tok()[2])
        check("osc: re-mint works", jget(f"{o}/flows/{FID}", {"Authorization": f"Bearer {d['token']}"})[0] == 200)
        admin(m, "/_admin/revoke")
        check("osc: /_admin/revoke invalidates minted SATs -> 401", jget(f"{o}/flows/{FID}", {"Authorization": f"Bearer {d['token']}"})[0] == 401)
        stats = jget(o + "/_admin/stats")[2]
        check("stats: mints/failures counted", stats["token_mints"] == 2 and stats["token_failures"] == 3 and stats["gateway_401"] >= 5, str(stats))
        # credentials to a foreign origin are flagged
        http("GET", f"http://localhost:{m.port}/flows/{FID}", {"Authorization": "Bearer x"})
        check("stats: credentialed request on another origin (Host) flagged", jget(o + "/_admin/stats")[2]["credentials_to_foreign_origin"] == 1)
        admin(m, "/_admin/faults", {"token_service_fail_first": None, "token_service_slow_ms": 300})
        t0 = time.time()
        tok()
        check("fault token_service_slow_ms", time.time() - t0 >= 0.28)


    # ------------------------------------------------------------------ live flows (M3)
    import segmenter
    from taitime import fmt_ts as _fts
    lclip = os.path.join(tmp, "live_clip.mp4")
    subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x180:r=25",
                    "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-t", "24", "-c:v", "libx264", "-profile:v", "main",
                    "-g", "25", "-keyint_min", "25", "-sc_threshold", "0", "-bf", "0", "-pix_fmt", "yuv420p", "-c:a", "aac", "-ac", "2", lclip], check=True)
    ldir, wdir = os.path.join(tmp, "live_al"), os.path.join(tmp, "live_wrap")
    man = segmenter.split_clip(lclip, ldir, 1.0, 1000, align=True)
    segmenter.split_clip(lclip, wdir, 1.0, 95440, align=True)
    check("aligned: manifest aligned, object_start == timeline start, wrap epoch verified",
          man["aligned"] and all(x["object_start_ns"] == x["timerange_start_ns"] for x in man["segments"]))
    L, LW, LP, LR, LN = ("aaaaaaaa-0000-4000-8000-00000000000%d" % i for i in range(1, 6))
    lcfg = {"default_limit": 50, "flows": [
        {"id": L, "segments_dir": ldir, "epoch_s": 1000, "multi": False,
         "live": {"initial_segments": 2, "start": "manual"}},
        {"id": LW, "segments_dir": wdir, "epoch_s": 95440, "multi": False, "report_ts_offset": False,
         "live": {"initial_segments": 6}},
        {"id": LR, "segments_dir": ldir, "epoch_s": 1000, "multi": False, "live": {"initial_segments": 8, "retention_s": 3}},
        {"id": LN, "segments_dir": ldir, "epoch_s": 1000, "multi": False, "live": {"initial_segments": 2, "longpoll": False}},
        {"id": LP, "segments_dir": ldir, "epoch_s": 1000, "multi": False, "live": {"initial_segments": 2, "gap_at": [3], "stop_after": 6}}]}
    with MockTams(lcfg, tmp) as m:
        o = m.origin
        seg = lambda fid, q="": jget(f"{o}/flows/{fid}/segments?limit=100{q}")  # noqa: E731
        ends = lambda items: [parse_ts(i["timerange"][1:-1].split("_")[1]) for i in items]  # noqa: E731
        check("live: manual start -> empty before POST /_admin/live/start", seg(L)[2] == [])
        st, _, doc = jget(f"{o}/flows/{L}")
        check("live: flow doc timerange is open-ended `[start_`", st == 200 and doc["timerange"] == "[1000:0_", str(doc.get("timerange")))
        admin(m, "/_admin/live/start", {"flow": L})
        items = seg(L)[2]
        check("live: initial_segments visible right after start", len(items) == 2 and ends(items)[-1] == 1002 * NS)
        check("live: ts_offset 0:0 on timeline-aligned objects", all(i["ts_offset"] == "0:0" for i in items))
        u = items[0]["get_urls"][0]["url"]
        b = http("GET", u)[2]
        pts = subprocess.run(["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts", "-of", "csv=p=0", "-"],
                             input=b, capture_output=True).stdout.split()
        check("live: object PTS == flow timeline (1000 s * 90 kHz)", pts and int(pts[0].decode().strip(",")) == 90_000_000, str(pts[:1]))
        # real-time growth + long-poll
        t0 = time.time()
        newer = _fts(ends(items)[-1])
        st, h, got = jget(f"{o}/flows/{L}/segments?limit=100&newer_than={newer}&wait_ms=5000")
        dt = time.time() - t0
        check("long-poll: newer_than+wait_ms held until the next segment (<= 1 s cadence), returns exactly it",
              st == 200 and len(got) == 1 and got[0]["timerange"].startswith("[1002:0_") and dt < 1.5, f"{len(got)} dt={dt:.2f}")
        log = jget(o + "/_admin/requests")[2]
        check("long-poll: request log carries waited_ms and the query", any("newer_than" in r["query"] and r.get("waited_ms") is not None for r in log))
        nxt = _fts(ends(got)[-1])
        admin(m, "/_admin/live/pause", {"flow": L, "secs": 1.5})
        t0 = time.time()
        got = jget(f"{o}/flows/{L}/segments?limit=100&newer_than={nxt}&wait_ms=400")[2]
        check("long-poll: nothing new within wait_ms -> [] after ~wait_ms", got == [] and 0.35 < time.time() - t0 < 1.0, f"dt={time.time() - t0:.2f}")
        check("live: pause reported in admin state", jget(o + "/_admin/live?flow=" + L)[2]["paused"] is True)
        time.sleep(1.2)
        got = jget(f"{o}/flows/{L}/segments?limit=100&newer_than={nxt}&wait_ms=3000")[2]
        check("live: after the pause publication resumes where it stopped (head stays behind: no burst)", len(got) == 1, str(len(got)))
        # stop
        n = len(seg(L)[2])
        admin(m, "/_admin/live/stop", {"flow": L})
        time.sleep(1.3)
        st, _, doc = jget(f"{o}/flows/{L}")
        check("live stop: no new segments, flow timerange closed", len(seg(L)[2]) == n and re.fullmatch(r"\[1000:0_\d+:\d+\)", doc["timerange"]) is not None, str(doc["timerange"]))
        check("live stop: long-poll returns [] at once-ish after stop", jget(f"{o}/flows/{L}/segments?newer_than={_fts(1000 * NS + n * NS)}&wait_ms=300")[2] == [])
        # unpublished object 404
        f_ = m.st.by_id[LW]
        un = f_.segments[f_.published_count() + 2]
        check("live: unpublished object -> 404 NoSuchKey", http("GET", m.st.presign_url(f"/objects/{un['object_id']}", False))[0] == 404)
        # wrap flow: gateway-0.3.0 reporting
        wi = jget(f"{o}/flows/{LW}/segments?limit=100&include_object_timerange=true")[2]
        check("wrap flow: ts_offset 0:0 and no object_timerange (report_ts_offset=false); PTS wraps inside the object stream",
              all(i["ts_offset"] == "0:0" and "object_timerange" not in i for i in wi) and len(wi) >= 6)
        # retention
        time.sleep(1.1)
        ri = seg(LR)[2]
        first_end = ends(ri)[0]
        head = ends(ri)[-1]
        check("retention: segments older than retention_s are not listed", head - first_end <= 3 * NS + NS and len(ri) < 11, f"{len(ri)} listed")
        gone = m.st.by_id[LR].segments[0]
        check("retention: removed object -> 404", http("GET", m.st.presign_url(f"/objects/{gone['object_id']}", False))[0] == 404)
        # no long-poll support: newer_than/wait_ms ignored (full listing, immediately)
        t0 = time.time()
        got = jget(f"{o}/flows/{LN}/segments?limit=100&newer_than={_fts(1010 * NS)}&wait_ms=3000")[2]
        check("longpoll=false: newer_than/wait_ms ignored (returns the plain listing at once)", len(got) >= 2 and time.time() - t0 < 0.5)
        # gap + stop_after
        time.sleep(4.5)
        gi = seg(LP)[2]
        idx = [(parse_ts(i["timerange"][1:-1].split("_")[0]) - 1000 * NS) // NS for i in gi]
        check("gap_at: segment 3 never published (hole), stop_after=6 closes the flow", 3 not in idx and idx == [0, 1, 2, 4, 5], str(idx))
        check("stop_after: flow doc timerange closed", jget(f"{o}/flows/{LP}")[2]["timerange"].endswith(")"))
        admin(m, "/_admin/live/gap", {"flow": L, "segments": 1})
        check("admin /_admin/live/gap accepted", jget(o + "/_admin/live?flow=" + L)[0] == 200)

    # ------------------------------------------------------------------ CLI
    cfgp = os.path.join(tmp, "cli.json")
    json.dump({"host": "127.0.0.1", "port": 0, "flows": flows[:1], "auth": {"mode": "none"}}, open(cfgp, "w"))
    p = subprocess.Popen([sys.executable, "-I", os.path.join(os.path.dirname(os.path.abspath(__file__)), "mock_tams.py"), "--config", cfgp],
                         stdout=subprocess.PIPE, text=True)
    try:
        line = p.stdout.readline().strip()
        ok = line.startswith("MOCK_TAMS_READY http://127.0.0.1:")
        check("cli: prints MOCK_TAMS_READY <origin> and serves", ok and jget(line.split()[1] + f"/flows/{FID}")[0] == 200, line)
    finally:
        p.terminate()
        p.wait(5)

    if not keep:
        shutil.rmtree(tmp, ignore_errors=True)
    print(f"\n{N - len(FAILS)}/{N} checks passed")
    if FAILS:
        print("FAILED:", *FAILS, sep="\n  - ")
    return 1 if FAILS else 0


if __name__ == "__main__":
    sys.exit(main())
