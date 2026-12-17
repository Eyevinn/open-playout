#!/usr/bin/env python3
"""Mock TAMS gateway (eyevinn-tams-gateway API shape, ADR 0001 s14) for Open Playout tests. Python stdlib only.

    python3 -I tests/mock_tams/mock_tams.py --config mock.json [--port N] [--port-file F] [--work-dir D]

Prints `MOCK_TAMS_READY <origin>` on stdout once it is listening. Admin/control plane (no auth, test only):
    GET  /_admin/requests   request log        GET  /_admin/stats      counters (leaks, mints, expired hits...)
    GET  /_admin/faults     current faults     POST /_admin/faults     merge JSON into the fault set ({"k": null} clears)
    POST /_admin/revoke     invalidate every SAT minted so far (next gateway call -> 401)
    POST /_admin/reset      clear faults, counters and the request log

Config (JSON):
{ "host": "127.0.0.1", "port": 0, "default_limit": 4, "max_limit": 100,
  "auth": {"mode": "none|static|osc", "api_token": "...",            # static: Authorization: Bearer <api_token>
           "pat": "...", "service_id": "tams", "sat_ttl_s": 3600,     # osc: POST /servicetoken (x-pat-jwt) -> SAT
           "accept_headers": ["authorization", "x-jwt"]},             # where a SAT is accepted
  "presign": {"ttl_s": 300, "secret": "...", "mirror": false, "reject_auth": true},
  "flows": [{"id": "<uuid>", "label": "...", "segments_dir": "dir with manifest.json (segmenter.py)"
             | "source": "clip.mp4", "segment_secs": 2, "epoch_s": 1000,
             "multi": true, "video_flow_id": "<uuid>", "audio_flow_id": "<uuid>"}],
  "faults": {...} }

Flow model. `id` is the *muxed* flow (H.264 + AAC in MPEG-TS segments): with "multi": true (default) it is a
`urn:x-nmos:format:multi` flow whose `flow_collection` lists a video and an audio member flow (members are
served by GET /flows/{id} too and list the same segments); with "multi": false it is a plain video flow
(`video/mp2t`). Timeline: the flow starts at `epoch_s` TAI seconds, segment i covers
[epoch + sum(dur), ...) exactly; `ts_offset` = segment timerange start - object_timerange start.

Faults (all switchable at runtime through POST /_admin/faults):
  flow_404: ["<id>"|"*"]               GET /flows/{id} and its segments -> 404
  flow_empty: ["<id>"|"*"]             flow exists, /segments returns []
  deleted_segments: {"<id>": [idx]}    listed, but GET of the object -> 404 NoSuchKey (retention removed it)
  unlisted_segments: {"<id>": [idx]}   missing from the listing (a hole in the timeline)
  slow_ms: N / object_slow_ms: N       delay every API / object response
  object_slow_first: {"<id>": ms}     like object_slow_flows but one-shot: only the first object request of that flow after arming (S4b)
  object_slow_flows: {"<id>": ms}      delay object responses of one flow only (S4b: the taken item's first segment arrives late)
  error_500: {"count": N, "scope": "api|objects|all"}   the next N matching requests -> 500
  token_service_fail_first: N          the next N /servicetoken calls -> 503 (flaky token service)
  token_service_slow_ms: N
  expired_urls: N | true               the next N listings (true = all) hand out already-expired presigned URLs
  truncated_listing: {"after": N, "mode": "silent|broken_next"}
        silent: the listing stops after N segments with no paging header (looks complete, is not)
        broken_next: paging headers advertise a next page which then fails with 500
  cross_origin_link: true              Link rel=next points to http://localhost:PORT (other origin) instead of 127.0.0.1
  primary_url_down: true               with presign.mirror, the first get_url returns 503 and the second works

LIVE flows (M3). A flow with a `"live"` object publishes its (pre-generated, timeline-aligned) segments in real time:
  {"id": ..., "segments_dir": "<manifest dir>", "epoch_s": 1000,
   "live": {"initial_segments": 3,       # already published when the clock starts
            "start": "boot" | "manual",  # "manual": the clock starts at POST /_admin/live/start (flow is empty until then)
            "gap_at": [idx...],          # segment indices that are never published (a hole in the timeline)
            "retention_s": null,         # segments ending more than this before the head are deleted (listing + object 404)
            "longpoll": true,            # false = ignore newer_than / wait_ms (a gateway without long-poll support)
            "max_wait_ms": 30000, "stop_after": null}}   # stop_after: stop publishing after N segments (flow closes)
  Segment i (i >= initial) is published at clock + (i - initial + 1) * segment_secs, so the head (end of the newest
  published segment) leads the start by `initial` segments and advances in real time. Listing extras:
    newer_than=<ts>   only segments with timerange.start >= ts (pass the `end` of the last segment seen)
    wait_ms=<n>       with nothing matching: hold the request until a matching segment is published or n ms passed (then `[]`)
  The flow document carries `timerange`: `[<start>_` while the flow is live, `[<start>_<end>)` once stopped.
  Admin (all take an optional {"flow": "<id>"}; default = the first live flow):
    GET  /_admin/live            state: published, head_ns, paused, stopped, gaps
    POST /_admin/live/start      start the clock (start = "manual")
    POST /_admin/live/pause      {"secs": 8}  freeze publication for 8 s wall clock; the head then stays 8 s behind (starvation)
    POST /_admin/live/gap        {"segments": 2}  the next 2 not yet published segments are never published
    POST /_admin/live/stop       stop publishing for good; the flow's timerange is closed (live that stops)
  Flow option `"report_ts_offset": false` mimics gateway 0.3.0 (ts_offset always `0:0`, no object_timerange): the
  objects carry PTS on the flow timeline (see segmenter.py --align), a PTS wrap shows up as such in the object.
  Request log entries carry `waited_ms` for held long-polls.
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import hmac
import json
import os
import re
import socket
import sys
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, quote, urlencode, urlparse

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from taitime import NS, TimeRange, fmt_range, fmt_ts, parse_ts  # noqa: E402

NS_UUID = uuid.UUID("6b3f0e0e-0a4c-4f0d-9c55-2f1f6c4f9a11")


def _b64u(b: bytes) -> str:
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode()


def _b64u_dec(s: str) -> bytes:
    return base64.urlsafe_b64decode(s + "=" * (-len(s) % 4))


class Flow:
    def __init__(self, cfg: dict, work_dir: str):
        self.cfg = cfg
        self.id = cfg["id"]
        self.label = cfg.get("label", self.id)
        self.multi = cfg.get("multi", True)
        self.video_id = cfg.get("video_flow_id") or str(uuid.uuid5(NS_UUID, self.id + "/video"))
        self.audio_id = cfg.get("audio_flow_id") or str(uuid.uuid5(NS_UUID, self.id + "/audio"))
        d = cfg.get("segments_dir")
        if not d:
            sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
            import segmenter
            d = os.path.join(work_dir, "flow_" + self.id)
            segmenter.split_clip(cfg["source"], d, float(cfg.get("segment_secs", 2)), int(cfg.get("epoch_s", 1000)))
        with open(os.path.join(d, "manifest.json")) as fh:
            self.man = json.load(fh)
        self.dir = d
        self.segments = self.man["segments"]
        if "epoch_s" in cfg and cfg.get("segments_dir") and self.man.get("aligned"):
            if int(cfg["epoch_s"]) * NS != self.man["segments"][0]["timerange_start_ns"]:
                raise ValueError(f"flow {self.id}: epoch_s {cfg['epoch_s']} != the aligned manifest's epoch (media is stamped with its timeline)")
        elif "epoch_s" in cfg and cfg.get("segments_dir"):
            # re-base the timeline on the requested epoch
            shift = int(cfg["epoch_s"]) * NS - self.man["segments"][0]["timerange_start_ns"]
            for s in self.segments:
                s["timerange_start_ns"] += shift
        for s in self.segments:
            s["object_id"] = str(uuid.uuid5(NS_UUID, f"{self.id}/{s['index']}"))
        self.ids = {self.id} | ({self.video_id, self.audio_id} if self.multi else set())
        self.report_ts_offset = bool(cfg.get("report_ts_offset", True))
        self.live = cfg.get("live")
        if self.live is not None:
            lv = {"initial_segments": 3, "start": "boot", "gap_at": [], "retention_s": None, "longpoll": True,
                  "max_wait_ms": 30000, "stop_after": None, **self.live}
            self.live = lv
            self.seg_ns = self.segments[0]["duration_ns"]
            self.gaps = set(lv["gap_at"])
            self.pauses = []          # [start, end] monotonic wall intervals
            self.t0 = time.monotonic() if lv["start"] == "boot" else None
            self.stopped_at = None    # published count at stop
            self.lock = threading.Lock()

    # ---- live clock
    def _elapsed(self, now=None):
        now = time.monotonic() if now is None else now
        if self.t0 is None:
            return None
        e = now - self.t0
        for a, b in self.pauses:
            e -= max(0.0, min(now, b) - a)
        return max(e, 0.0)

    def published_count(self, now=None):
        if self.live is None:
            return len(self.segments)
        with self.lock:
            if self.stopped_at is not None:
                return self.stopped_at
            el = self._elapsed(now)
            if el is None:
                return 0
            n = self.live["initial_segments"] + int(el / (self.seg_ns / NS))
            if self.live["stop_after"] is not None:
                n = min(n, int(self.live["stop_after"]))
            return min(n, len(self.segments))

    def visible(self, idx, now=None):
        """Is segment `idx` currently listed / fetchable?"""
        if self.live is None:
            return True
        n = self.published_count(now)
        if idx >= n or idx in self.gaps:
            return False
        r = self.live["retention_s"]
        if r is not None:
            head_end = self.segments[n - 1]["timerange_start_ns"] + self.segments[n - 1]["duration_ns"]
            s = self.segments[idx]
            if s["timerange_start_ns"] + s["duration_ns"] < head_end - int(float(r) * NS):
                return False
        return True

    def live_state(self):
        n = self.published_count()
        head = None
        if n:
            s = self.segments[n - 1]
            head = s["timerange_start_ns"] + s["duration_ns"]
        now = time.monotonic()
        with self.lock:
            paused = any(a <= now < b for a, b in self.pauses)
            stopped = self.stopped_at is not None or (self.live["stop_after"] is not None and n >= int(self.live["stop_after"]))
            started = self.t0 is not None
        return {"flow": self.id, "started": started, "published": n, "total": len(self.segments), "head_ns": head,
                "paused": paused, "stopped": stopped, "gaps": sorted(self.gaps), "segment_ns": self.seg_ns}

    def next_publish_in(self):
        """Seconds until the next segment is published (None: stopped / exhausted / not started)."""
        with self.lock:
            if self.t0 is None or self.stopped_at is not None:
                return None
        n = self.published_count()
        if n >= len(self.segments) or (self.live["stop_after"] is not None and n >= int(self.live["stop_after"])):
            return None
        now = time.monotonic()
        with self.lock:
            if any(a <= now < b for a, b in self.pauses):
                return max(max(b for a, b in self.pauses if a <= now < b) - now, 0) + 0.05
            el = self._elapsed(now)
        return max((n - self.live["initial_segments"] + 1) * self.seg_ns / NS - el, 0.0) + 0.001

    def doc(self, which: str) -> dict:
        d = self._doc(which)
        if self.live is not None:
            st = self.live_state()
            a = self.segments[0]["timerange_start_ns"]
            if st["stopped"] and st["head_ns"] is not None:
                d["timerange"] = fmt_range(a, st["head_ns"])
            else:
                d["timerange"] = f"[{fmt_ts(a)}_"
        return d

    def _doc(self, which: str) -> dict:
        m = self.man
        rate = {"numerator": m["frame_rate"][0], "denominator": m["frame_rate"][1]}
        base = {"source_id": str(uuid.uuid5(NS_UUID, which + "/source")), "generation": 0, "label": self.label,
                "description": "mock-tams test flow", "created": "2026-01-01T00:00:00Z",
                "metadata_updated": "2026-01-01T00:00:00Z", "container": "video/mp2t", "tags": {}}
        video_ep = {"frame_rate": rate, "frame_width": m["width"], "frame_height": m["height"],
                    "interlace_mode": "progressive", "bit_depth": 8,
                    "avc_parameters": {"profile": 77, "level": 31, "flags": 0}}
        audio_ep = {"sample_rate": m["audio_rate"] or 48000, "channels": m["audio_channels"] or 2, "bit_depth": 16}
        if which == self.audio_id and self.multi:
            return {**base, "id": which, "format": "urn:x-nmos:format:audio", "codec": "audio/aac",
                    "essence_parameters": audio_ep, "container_mapping": {"audio_track": {"track_index": 1, "channels": audio_ep["channels"]}}}
        if which == self.video_id and self.multi:
            return {**base, "id": which, "format": "urn:x-nmos:format:video", "codec": "video/h264",
                    "essence_parameters": video_ep}
        if self.multi:
            return {**base, "id": which, "format": "urn:x-nmos:format:multi", "codec": "video/h264+audio/aac",
                    "essence_parameters": video_ep,
                    "flow_collection": [
                        {"id": self.video_id, "role": "video", "label": self.label + " video"},
                        {"id": self.audio_id, "role": "audio", "label": self.label + " audio",
                         "container_mapping": {"audio_track": {"track_index": 1, "channels": audio_ep["channels"]}}}]}
        return {**base, "id": which, "format": "urn:x-nmos:format:video", "codec": "video/h264", "essence_parameters": video_ep}


class State:
    def __init__(self, cfg: dict, work_dir: str):
        self.cfg = cfg
        self.lock = threading.Lock()
        self.auth = {"mode": "none", "api_token": "", "pat": "", "service_id": "tams", "sat_ttl_s": 3600,
                     "accept_headers": ["authorization", "x-jwt"], **cfg.get("auth", {})}
        self.presign = {"ttl_s": 300, "secret": "mock-presign-secret", "mirror": False, "reject_auth": True, **cfg.get("presign", {})}
        self.default_limit = int(cfg.get("default_limit", 4))
        self.max_limit = int(cfg.get("max_limit", 100))
        self.flows = [Flow(f, work_dir) for f in cfg["flows"]]
        self.by_id = {i: f for f in self.flows for i in f.ids}
        self.objects = {s["object_id"]: (f, s) for f in self.flows for s in f.segments}
        self.sat_key = os.urandom(32)
        self.sat_epoch = 0  # bumped by /_admin/revoke
        self.faults = dict(cfg.get("faults", {}))
        self.log = []
        self.stats = self._zero_stats()
        self.origin = ""
        self.port = 0

    @staticmethod
    def _zero_stats():
        return {"token_mints": 0, "token_failures": 0, "gateway_401": 0, "presigned_403_expired": 0,
                "presigned_403_badsig": 0, "presigned_with_auth_header": 0, "credentials_to_foreign_origin": 0,
                "objects_served": 0, "listings": 0, "listings_by_flow": {}, "object_hits": {}}

    # ---- faults helpers
    def fault_hit(self, name, flow_id=None):
        v = self.faults.get(name)
        if v is None or v is False:
            return False
        if isinstance(v, list):
            return "*" in v or (flow_id in v)
        return bool(v)

    def take_counter(self, name, key=None):
        """Decrement a count-style fault; True if it fired. `True` means always."""
        with self.lock:
            v = self.faults.get(name)
            if key is not None and isinstance(v, dict):
                n = v.get(key, 0)
                if n is True or n == "always":
                    return True
                if n and n > 0:
                    v[key] = n - 1
                    return True
                return False
            if v is True:
                return True
            if isinstance(v, int) and not isinstance(v, bool) and v > 0:
                self.faults[name] = v - 1
                return True
        return False

    # ---- SAT (osc mode)
    def mint_sat(self, service_id: str) -> tuple[str, int]:
        now = int(time.time())
        exp = now + int(self.auth["sat_ttl_s"])
        hdr = _b64u(json.dumps({"alg": "HS256", "typ": "JWT"}).encode())
        pl = _b64u(json.dumps({"sub": "mock-user", "serviceId": service_id, "iat": now, "exp": exp,
                               "jti": uuid.uuid4().hex, "rev": self.sat_epoch}).encode())
        sig = _b64u(hmac.new(self.sat_key, f"{hdr}.{pl}".encode(), hashlib.sha256).digest())
        return f"{hdr}.{pl}.{sig}", exp

    def check_sat(self, tok: str) -> str | None:
        """None if valid, else a reason."""
        try:
            h, p, s = tok.split(".")
            good = _b64u(hmac.new(self.sat_key, f"{h}.{p}".encode(), hashlib.sha256).digest())
            if not hmac.compare_digest(s, good):
                return "bad signature"
            pl = json.loads(_b64u_dec(p))
        except Exception:
            return "malformed token"
        if pl.get("rev") != self.sat_epoch:
            return "token revoked"
        if time.time() >= pl["exp"]:
            return "token expired"
        return None

    # ---- presigned URLs
    def sign(self, path: str, expires: int) -> str:
        return _b64u(hmac.new(self.presign["secret"].encode(), f"{path}|{expires}".encode(), hashlib.sha256).digest())[:43]

    def presign_url(self, path: str, expired: bool) -> str:
        exp = int(time.time()) + (-30 if expired else int(self.presign["ttl_s"]))
        q = urlencode({"X-Expires": exp, "X-Signature": self.sign(path, exp), "X-Key-Id": "MOCKKEY"})
        return f"{self.origin}{path}?{q}"


def _flow_segments(st: State, f: Flow, tr: TimeRange | None):
    out = []
    unl = set((st.faults.get("unlisted_segments") or {}).get(f.id, []))
    for s in f.segments:
        if s["index"] in unl or not f.visible(s["index"]):
            continue
        a, b = s["timerange_start_ns"], s["timerange_start_ns"] + s["duration_ns"]
        if tr is None or tr.overlaps(a, b):
            out.append(s)
    return out


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "mock-tams/1"
    st: State

    def log_message(self, *a):  # quiet
        pass

    # ---- plumbing
    def _send(self, code, body=b"", ctype="application/json", headers=None, head=False):
        if isinstance(body, (dict, list)):
            body = json.dumps(body).encode()
        elif isinstance(body, str):
            body = body.encode()
        self._status = code
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(body)))
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.end_headers()
        if not head and self.command != "HEAD":
            self.wfile.write(body)

    def _record(self, kind):
        h = self.headers
        auth = "none"
        if h.get("Authorization"):
            auth = "authorization"
        if h.get("x-jwt"):
            auth = "x-jwt" if auth == "none" else auth + "+x-jwt"
        if h.get("x-pat-jwt"):
            auth += "+x-pat-jwt"
        ent = {"t": round(time.time(), 3), "method": self.command, "path": self.path.split("?")[0],
               "query": urlparse(self.path).query, "host": h.get("Host", ""), "auth": auth, "kind": kind,
               "status": getattr(self, "_status", None)}
        if getattr(self, "_waited", None) is not None:
            ent["waited_ms"] = self._waited
        with self.st.lock:
            self.st.log.append(ent)
            if len(self.st.log) > 20000:
                del self.st.log[:5000]
            host_ok = h.get("Host", "") in (f"127.0.0.1:{self.st.port}", f"{self.st.cfg.get('host', '127.0.0.1')}:{self.st.port}")
            if auth != "none" and kind in ("api", "token") and not host_ok:
                self.st.stats["credentials_to_foreign_origin"] += 1

    def handle_one_request(self):
        self._status = None
        self._waited = None
        super().handle_one_request()

    def do_HEAD(self):
        self.do_GET()

    def do_GET(self):
        self._dispatch()

    def do_POST(self):
        self._dispatch()

    def _body(self):
        n = int(self.headers.get("Content-Length") or 0)
        return self.rfile.read(n) if n else b""

    def _dispatch(self):
        u = urlparse(self.path)
        p = u.path
        q = {k: v[-1] for k, v in parse_qs(u.query, keep_blank_values=True).items()}
        kind = "other"
        try:
            if p.startswith("/_admin/"):
                kind = "admin"
                return self._admin(p, q)
            if p in ("/health", "/"):
                return self._send(200, {"status": "ok", "service": "mock-tams"})
            if p == "/servicetoken":
                kind = "token"
                return self._servicetoken()
            if p.startswith("/objects/") or p.startswith("/mirror/"):
                kind = "object"
                return self._object(p, q)
            kind = "api"
            return self._api(p, q)
        except (BrokenPipeError, ConnectionResetError):
            self._status = self._status or 499
        finally:
            self._record(kind)

    # ---- admin
    def _admin(self, p, q):
        st = self.st
        if p == "/_admin/requests":
            with st.lock:
                return self._send(200, list(st.log))
        if p == "/_admin/stats":
            with st.lock:
                return self._send(200, st.stats)
        if p == "/_admin/faults":
            if self.command == "POST":
                try:
                    upd = json.loads(self._body() or b"{}")
                except ValueError:
                    return self._send(400, {"message": "bad json"})
                with st.lock:
                    for k, v in upd.items():
                        if v is None:
                            st.faults.pop(k, None)
                        else:
                            st.faults[k] = v
            with st.lock:
                return self._send(200, st.faults)
        if p == "/_admin/revoke" and self.command == "POST":
            with st.lock:
                st.sat_epoch += 1
            return self._send(200, {"revoked": True})
        if p.startswith("/_admin/live"):
            return self._admin_live(p, q)
        if p == "/_admin/reset" and self.command == "POST":
            with st.lock:
                st.faults = dict(st.cfg.get("faults", {}))
                st.stats = st._zero_stats()
                st.log.clear()
            return self._send(200, {"reset": True})
        return self._send(404, {"message": "unknown admin endpoint"})

    def _admin_live(self, p, q):
        st = self.st
        try:
            body = json.loads(self._body() or b"{}") if self.command == "POST" else {}
        except ValueError:
            return self._send(400, {"message": "bad json"})
        live = [f for f in st.flows if f.live is not None]
        fid = body.get("flow") or q.get("flow")
        f = next((x for x in live if fid in (None, x.id)), None)
        if f is None:
            return self._send(404, {"message": "no such live flow"})
        sub = p[len("/_admin/live"):].strip("/")
        if sub == "" and self.command == "GET":
            return self._send(200, [x.live_state() for x in live] if not fid else f.live_state())
        if self.command != "POST":
            return self._send(405, {"message": "POST only"})
        now = time.monotonic()
        with f.lock:
            if sub == "start":
                if f.t0 is None:
                    f.t0 = now
            elif sub == "pause":
                f.pauses.append([now, now + float(body.get("secs", 8))])
            elif sub == "stop":
                pass
            elif sub != "gap":
                return self._send(404, {"message": "unknown live admin endpoint"})
        if sub == "stop":
            n = f.published_count()
            with f.lock:
                f.stopped_at = n
        elif sub == "gap":
            n = f.published_count()
            with f.lock:
                f.gaps.update(range(n, n + int(body.get("segments", 1))))
        return self._send(200, f.live_state())

    # ---- token service (osc mode)
    def _servicetoken(self):
        st = self.st
        if self.command != "POST":
            return self._send(405, {"message": "POST only"})
        body = self._body()
        if st.faults.get("token_service_slow_ms"):
            time.sleep(st.faults["token_service_slow_ms"] / 1000)
        if st.take_counter("token_service_fail_first"):
            st.stats["token_failures"] += 1
            return self._send(503, {"message": "token service unavailable (injected)"})
        hdr = self.headers.get("x-pat-jwt", "")
        pat = hdr[7:] if hdr.lower().startswith("bearer ") else hdr
        if not pat or (st.auth["pat"] and not hmac.compare_digest(pat, st.auth["pat"])):
            st.stats["token_failures"] += 1
            return self._send(401, {"message": "invalid personal access token"})
        try:
            sid = json.loads(body or b"{}").get("serviceId")
        except ValueError:
            sid = None
        if not sid:
            return self._send(400, {"message": "serviceId required"})
        tok, exp = st.mint_sat(sid)
        st.stats["token_mints"] += 1
        return self._send(200, {"token": tok, "expiry": exp})

    # ---- gateway auth
    def _gateway_auth(self) -> bool:
        st, a = self.st, self.st.auth
        mode = a["mode"]
        if mode == "none":
            return True
        h = self.headers
        why = "missing credentials"
        if mode == "static":
            v = h.get("Authorization", "")
            if v.lower().startswith("bearer ") and hmac.compare_digest(v[7:].strip(), a["api_token"]):
                return True
            why = "invalid token" if v else why
        elif mode == "osc":
            cands = []
            if "authorization" in a["accept_headers"] and h.get("Authorization"):
                cands.append(h["Authorization"])
            if "x-jwt" in a["accept_headers"] and h.get("x-jwt"):
                cands.append(h["x-jwt"])
            for c in cands:
                tok = c[7:].strip() if c.lower().startswith("bearer ") else c.strip()
                r = st.check_sat(tok)
                if r is None:
                    return True
                why = r
        with st.lock:
            st.stats["gateway_401"] += 1
        self._send(401, {"message": f"Unauthorized: {why}"}, headers={"WWW-Authenticate": 'Bearer realm="mock-tams"'})
        return False

    def _maybe_fail(self, scope):
        st = self.st
        e = st.faults.get("error_500")
        if isinstance(e, dict) and e.get("scope", "all") in (scope, "all"):
            with st.lock:
                if e.get("count", 0) > 0:
                    e["count"] -= 1
                    fire = True
                else:
                    fire = False
            if fire:
                self._send(500, {"message": "injected failure"})
                return True
        return False

    # ---- gateway API
    def _api(self, p, q):
        st = self.st
        if not self._gateway_auth():
            return
        if st.faults.get("slow_ms"):
            time.sleep(st.faults["slow_ms"] / 1000)
        if self._maybe_fail("api"):
            return
        m = re.fullmatch(r"/flows/([0-9a-fA-F-]{36})(/segments)?/?", p)
        if p in ("/service", "/flows") and self.command == "GET":
            if p == "/service":
                return self._send(200, {"type": "urn:x-tams:service:mock", "api_version": "6.0", "name": "mock-tams"})
            return self._send(200, [f.doc(f.id) for f in st.flows if not st.fault_hit("flow_404", f.id)])
        if not m:
            return self._send(404, {"message": "not found"})
        fid = m.group(1).lower()
        f = st.by_id.get(fid)
        if not f or st.fault_hit("flow_404", fid) or st.fault_hit("flow_404", f.id):
            return self._send(404, {"message": f"Flow {fid} not found"})
        if not m.group(2):
            return self._send(200, f.doc(fid))
        return self._segments(f, fid, q)

    def _segments(self, f: Flow, fid: str, q):
        st = self.st
        try:
            tr = TimeRange.parse(q["timerange"]) if q.get("timerange") else None
            limit = int(q["limit"]) if q.get("limit") else st.default_limit
            if limit < 1:
                raise ValueError("limit")
        except ValueError as e:
            return self._send(400, {"message": f"bad query: {e}"})
        limit = min(limit, st.max_limit)
        rev = q.get("reverse_order", "false").lower() == "true"
        inc_obj = q.get("include_object_timerange", "false").lower() == "true"
        with st.lock:
            st.stats["listings"] += 1
            st.stats["listings_by_flow"][f.id] = st.stats["listings_by_flow"].get(f.id, 0) + 1
        newer = None
        wait_ms = 0
        if f.live is not None and f.live["longpoll"]:
            try:
                if q.get("newer_than"):
                    newer = parse_ts(q["newer_than"])
                wait_ms = min(int(q.get("wait_ms") or 0), int(f.live["max_wait_ms"]))
            except ValueError:
                return self._send(400, {"message": "bad newer_than / wait_ms"})

        def listing():
            if st.fault_hit("flow_empty", fid) or st.fault_hit("flow_empty", f.id):
                return []
            r = _flow_segments(st, f, tr)
            return [x for x in r if x["timerange_start_ns"] >= newer] if newer is not None else r

        segs = listing()
        if not segs and wait_ms > 0:  # long-poll: hold until something newer is published (or the wait runs out)
            t_end = time.monotonic() + wait_ms / 1000
            t_in = time.monotonic()
            while not segs and time.monotonic() < t_end:
                nxt = f.next_publish_in()
                time.sleep(min(0.02 if nxt is None else max(nxt, 0.005), 0.1, max(t_end - time.monotonic(), 0)))
                segs = listing()
            self._waited = int((time.monotonic() - t_in) * 1000)
        segs.sort(key=lambda s: s["timerange_start_ns"], reverse=rev)
        tl = st.faults.get("truncated_listing")
        page = q.get("page")
        if page:
            if tl and isinstance(tl, dict) and tl.get("mode") == "broken_next" and page.endswith("-trunc"):
                return self._send(500, {"message": "paging backend failure (injected)"})
            try:
                key = int(page.split("-")[0])
            except ValueError:
                return self._send(400, {"message": "bad page key"})
            segs = [s for s in segs if (s["timerange_start_ns"] <= key if rev else s["timerange_start_ns"] >= key)]
        trunc_next = None
        if isinstance(tl, dict) and tl.get("after") is not None:
            n = int(tl["after"])
            if tl.get("mode", "silent") == "silent":
                if not page:
                    segs = segs[:n]
                    limit = max(limit, n)  # a single short page without any paging header
            elif not page and len(segs) > n:
                segs = segs[:n]
                trunc_next = f"{segs[-1]['timerange_start_ns'] + 1}-trunc"
        nxt = None
        if len(segs) > limit:
            nxt = segs[limit]["timerange_start_ns"]
            segs = segs[:limit]
        expired = st.take_counter("expired_urls")
        items = []
        for s in segs:
            a = s["timerange_start_ns"]
            e = a + s["duration_ns"]
            urls = [{"url": st.presign_url(f"/objects/{s['object_id']}", expired), "label": "mock-store", "presigned": True}]
            if st.presign["mirror"]:
                urls.append({"url": st.presign_url(f"/mirror/{s['object_id']}", expired), "label": "mock-mirror", "presigned": True})
            tso = fmt_ts(a - s["object_start_ns"]) if f.report_ts_offset else "0:0"
            it = {"object_id": s["object_id"], "timerange": fmt_range(a, e), "ts_offset": tso,
                  "last_duration": fmt_ts(s["duration_ns"]), "sample_offset": 0, "sample_count": s["frames"],
                  "key_frame_count": s["key_frames"], "get_urls": urls}
            if inc_obj and f.report_ts_offset:
                it["object_timerange"] = fmt_range(s["object_start_ns"], s["object_start_ns"] + s["duration_ns"])
            items.append(it)
        headers = {"X-Paging-Limit": str(limit)}
        key = f"{nxt}" if nxt is not None else trunc_next
        if key is not None:
            qq = {k: v for k, v in q.items() if k != "page"}
            qq["page"] = key
            qq["limit"] = str(limit)
            host = f"http://localhost:{st.port}" if st.fault_hit("cross_origin_link") else st.origin
            headers["X-Paging-NextKey"] = key
            headers["Link"] = f'<{host}/flows/{fid}/segments?{urlencode(qq)}>; rel="next"'
        return self._send(200, items, headers=headers)

    # ---- presigned object store
    def _object(self, p, q):
        st = self.st
        if self.headers.get("Authorization") or self.headers.get("x-jwt"):
            with st.lock:
                st.stats["presigned_with_auth_header"] += 1
            if st.presign["reject_auth"]:  # S3 semantics: presigned query auth + Authorization header = 400
                return self._send(400, "<Error><Code>InvalidArgument</Code><Message>Only one auth mechanism allowed</Message></Error>",
                                  "application/xml")
        try:
            exp = int(q.get("X-Expires", ""))
        except ValueError:
            return self._send(403, "<Error><Code>AccessDenied</Code><Message>missing signature</Message></Error>", "application/xml")
        if not hmac.compare_digest(q.get("X-Signature", ""), st.sign(p, exp)):
            with st.lock:
                st.stats["presigned_403_badsig"] += 1
            return self._send(403, "<Error><Code>SignatureDoesNotMatch</Code></Error>", "application/xml")
        if time.time() >= exp:
            with st.lock:
                st.stats["presigned_403_expired"] += 1
            return self._send(403, "<Error><Code>AccessDenied</Code><Message>Request has expired</Message></Error>", "application/xml")
        oid = p.rsplit("/", 1)[1]
        if st.faults.get("object_slow_ms"):
            time.sleep(st.faults["object_slow_ms"] / 1000)
        ent0 = st.objects.get(oid)
        slow = (st.faults.get("object_slow_flows") or {}).get(ent0[0].id) if ent0 else None
        if slow:
            time.sleep(float(slow) / 1000)
        once = (st.faults.get("object_slow_first") or {}) if ent0 else {}
        if ent0 and once.get(ent0[0].id):
            with st.lock:
                ms = once.pop(ent0[0].id, None)  # one-shot: only the first object request of the flow after arming
            if ms:
                time.sleep(float(ms) / 1000)
        if p.startswith("/objects/") and st.presign["mirror"] and st.fault_hit("primary_url_down"):
            return self._send(503, "<Error><Code>ServiceUnavailable</Code></Error>", "application/xml")
        if self._maybe_fail("objects"):
            return
        ent = st.objects.get(oid)
        if not ent:
            return self._send(404, "<Error><Code>NoSuchKey</Code></Error>", "application/xml")
        f, s = ent
        if not f.visible(s["index"]):
            return self._send(404, "<Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message></Error>",
                              "application/xml")
        if s["index"] in (st.faults.get("deleted_segments") or {}).get(f.id, []):
            return self._send(404, "<Error><Code>NoSuchKey</Code><Message>The specified key does not exist.</Message></Error>",
                              "application/xml")
        with open(os.path.join(f.dir, s["file"]), "rb") as fh:
            data = fh.read()
        with st.lock:
            st.stats["objects_served"] += 1
            st.stats["object_hits"][oid] = st.stats["object_hits"].get(oid, 0) + 1
        total = len(data)
        hdrs = {"Accept-Ranges": "bytes", "ETag": '"' + hashlib.md5(data).hexdigest() + '"', "Cache-Control": "private"}
        rng = self.headers.get("Range")
        if rng:
            m = re.fullmatch(r"bytes=(\d*)-(\d*)", rng.strip())
            if m and (m.group(1) or m.group(2)):
                if m.group(1):
                    a = int(m.group(1))
                    b = int(m.group(2)) if m.group(2) else total - 1
                else:
                    n = int(m.group(2))
                    a, b = max(0, total - n), total - 1
                b = min(b, total - 1)
                if a >= total or a > b:
                    return self._send(416, b"", "video/mp2t", {**hdrs, "Content-Range": f"bytes */{total}"})
                hdrs["Content-Range"] = f"bytes {a}-{b}/{total}"
                return self._send(206, data[a:b + 1], "video/mp2t", hdrs)
        return self._send(200, data, "video/mp2t", hdrs)


class MockTams:
    """Embeddable server: `with MockTams(cfg) as m: m.origin`."""

    def __init__(self, cfg: dict, work_dir: str):
        self.st = State(cfg, work_dir)
        h = type("H", (Handler,), {"st": self.st})
        host, port = cfg.get("host", "127.0.0.1"), int(cfg.get("port", 0))
        self.httpd = ThreadingHTTPServer((host, port), h)
        self.httpd.daemon_threads = True
        self.port = self.httpd.server_address[1]
        self.st.port = self.port
        self.origin = f"http://{host}:{self.port}"
        self.st.origin = self.origin
        self.thread = None

    def start(self):
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()
        return self

    def stop(self):
        self.httpd.shutdown()
        self.httpd.server_close()

    def __enter__(self):
        return self.start()

    def __exit__(self, *a):
        self.stop()


def main(argv=None):
    ap = argparse.ArgumentParser(description="Mock TAMS gateway", formatter_class=argparse.RawDescriptionHelpFormatter,
                                 epilog=__doc__)
    ap.add_argument("--config", required=True)
    ap.add_argument("--host")
    ap.add_argument("--port", type=int)
    ap.add_argument("--port-file", help="write the chosen port here once listening")
    ap.add_argument("--work-dir", default=None, help="where clips configured via `source` are segmented")
    a = ap.parse_args(argv)
    with open(a.config) as fh:
        cfg = json.load(fh)
    if a.host:
        cfg["host"] = a.host
    if a.port is not None:
        cfg["port"] = a.port
    wd = a.work_dir or os.path.join(os.path.dirname(os.path.abspath(a.config)), "mock_work")
    m = MockTams(cfg, wd)
    if a.port_file:
        with open(a.port_file, "w") as fh:
            fh.write(str(m.port))
    print(f"MOCK_TAMS_READY {m.origin}", flush=True)
    try:
        m.httpd.serve_forever()
    except KeyboardInterrupt:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
