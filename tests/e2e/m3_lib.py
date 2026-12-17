"""Shared helpers for the M3 e2e harness (stdlib only): media/flow definitions, mock config builder, playlist item
builders, the control-API client (C4 in docs/milestones/M3.md) and a timeline clock.

Nothing here needs the new server features; the client is written against the C4 contract and checked in
`m3_selftest.py` against a tiny in-process fake control API.
"""
from __future__ import annotations

import json
import os
import subprocess
import sys
import time
import urllib.error
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "mock_tams"))
from taitime import NS, fmt_ts  # noqa: E402

FPS = 25
FRAME_NS = NS // FPS
FRAME_S = 1.0 / FPS
API_TOKEN = "e2e-m3-static-api-token-0001"      # TAMS token (test value)
CONTROL_TOKEN = "e2e-m3-control-token-0001"     # CONTROL_API_TOKEN (test value)
GHOST = "99999999-9999-4999-8999-999999999999"

# name -> clip id (barcode), tone, length, flow timeline epoch (s), flow uuid. Epochs are 4000 s apart (no overlap).
MEDIA = {
    "A": dict(id=1, freq=440, secs=60, epoch=1000, flow="a1111111-1111-4111-8111-111111111111"),
    "B": dict(id=2, freq=523, secs=60, epoch=5000, flow="a2222222-2222-4222-8222-222222222222"),
    "C": dict(id=3, freq=660, secs=60, epoch=9000, flow="a3333333-3333-4333-8333-333333333333"),
    "D": dict(id=4, freq=880, secs=60, epoch=13000, flow="a4444444-4444-4444-8444-444444444444"),
    "X": dict(id=5, freq=1046, secs=60, epoch=17000, flow="a5555555-5555-4555-8555-555555555555"),
    "LIVE": dict(id=6, freq=1318, secs=200, epoch=21000, flow="a6666666-6666-4666-8666-666666666666", live=True),
    # epoch 95440 s: 2^33 ticks (95443.717 s) are crossed 3.7 s into the flow (S13)
    "WRAP": dict(id=7, freq=1568, secs=40, epoch=95440, flow="a7777777-7777-4777-8777-777777777777"),
    "SOAKLIVE": dict(id=8, freq=1760, secs=2400, epoch=30000, flow="a8888888-8888-4888-8888-888888888888", live=True, fast=True),
}
BY_ID = {m["id"]: n for n, m in MEDIA.items()}
SEG_SECS = 2.0


def ensure_media(root: str, names, log=print) -> None:
    """Generate (once, cached) the barcode clips and their timeline-aligned 2 s TS segments under root/<name>/."""
    import make_m3_clip
    import segmenter
    for n in names:
        m = MEDIA[n]
        d = os.path.join(root, n)
        if os.path.exists(os.path.join(d, "manifest.json")):
            continue
        os.makedirs(root, exist_ok=True)
        clip = os.path.join(root, f"{n}.mp4")
        log(f"  media {n}: {m['secs']} s clip id {m['id']} {m['freq']} Hz epoch {m['epoch']}")
        make_m3_clip.make(clip, m["id"], m["secs"], m["freq"], fast=m.get("fast", False))
        segmenter.split_clip(clip, d, SEG_SECS, m["epoch"], align=True)


def mock_config(root: str, port: int, names, auth="none", faults=None, live_opts=None, report_ts_offset=False,
                presign_ttl=300, default_limit=100, extra_flows=()):
    flows = []
    for n in names:
        m = MEDIA[n]
        f = {"id": m["flow"], "label": f"e2e m3 {n}", "segments_dir": os.path.join(root, n), "epoch_s": m["epoch"],
             "report_ts_offset": report_ts_offset}
        if m.get("live"):
            f["live"] = {"initial_segments": 6, "start": "manual", **(live_opts or {})}
        flows.append(f)
    flows += list(extra_flows)
    return {"host": "127.0.0.1", "port": port, "default_limit": default_limit,
            "auth": {"mode": auth, "api_token": API_TOKEN, "service_id": "tams"},
            "presign": {"ttl_s": presign_ttl}, "flows": flows, "faults": faults or {}}


def tr(name: str, a_s: float, b_s: float | None) -> str:
    """TAMS timerange of media `name` from a_s to b_s seconds after the flow epoch (b_s None = open-ended live)."""
    e = MEDIA[name]["epoch"] * NS
    a = fmt_ts(e + int(a_s * NS))
    return f"[{a}_)" if b_s is None else f"[{a}_{fmt_ts(e + int(b_s * NS))})"


def item(item_id: str, origin: str, media: str, a_s: float = 0, b_s: float | None = 30, cues=None, **extra) -> dict:
    it = {"id": item_id, "title": f"{media} {a_s}..{b_s}", "tams": {
        "store": origin, "flow_id": MEDIA[media]["flow"] if media != "ghost" else GHOST, "audio_flows": [],
        "timerange": tr(media, a_s, b_s) if media != "ghost" else tr("A", 0, 6)}}
    if cues:
        it["scte35"] = cues
    it.update(extra)
    return it


def playlist(pid: str, items: list, **kw) -> dict:
    return {"id": pid, "revision": 1, "name": pid, "loop": False, "items": items, **kw}


def exp_item(item_id: str, media: str, start_s: float, dur_s: float, in_s: float = 0.0, **kw) -> dict:
    """Expectation for check_m3_output: where an item's frames sit in the output (timeline seconds from program start)."""
    m = MEDIA[media]
    return {"id": item_id, "clip_id": m["id"], "freq": m["freq"], "start_s": start_s, "frames": int(round(dur_s * FPS)),
            "first_n": int(round(in_s * FPS)), **kw}


# ----------------------------------------------------------------------------- control API client (C4)
class Resp:
    def __init__(self, status, headers, body, dt):
        self.status, self.headers, self.raw, self.dt = status, headers, body, dt
        try:
            self.json = json.loads(body) if body else None
        except ValueError:
            self.json = None

    @property
    def code(self):
        return (self.json or {}).get("code") if isinstance(self.json, dict) else None

    @property
    def etag(self):
        return (self.headers.get("ETag") or "").strip('"') or None

    def __repr__(self):
        return f"<{self.status} {self.code or ''} {str(self.json)[:160]}>"


class Control:
    """Client for the control API (C4). Every call returns a Resp (never raises on HTTP errors).
    If-Match is sent quoted like the ETag (`"7"`); `quote_etag=False` sends it bare. Body size / raw bodies for hardening tests."""

    def __init__(self, base: str, token: str | None = None, quote_etag: bool = True, timeout: float = 15):
        self.base, self.token, self.quote, self.timeout = base.rstrip("/"), token, quote_etag, timeout

    def request(self, method, path, body=None, headers=None, raw: bytes | None = None, auth=True) -> Resp:
        h = {"Accept": "application/json", **(headers or {})}
        data = raw
        if body is not None:
            data = json.dumps(body).encode()
            h.setdefault("Content-Type", "application/json")
        if self.token and auth:
            h["Authorization"] = f"Bearer {self.token}"
        req = urllib.request.Request(self.base + path, data=data, method=method, headers=h)
        t0 = time.monotonic()
        try:
            with urllib.request.urlopen(req, timeout=self.timeout) as r:
                return Resp(r.status, r.headers, r.read(), time.monotonic() - t0)
        except urllib.error.HTTPError as e:
            return Resp(e.code, e.headers, e.read(), time.monotonic() - t0)
        except (urllib.error.URLError, ConnectionError, TimeoutError, OSError) as e:
            return Resp(0, {}, str(e).encode(), time.monotonic() - t0)

    def _im(self, rev):
        return None if rev is None else {"If-Match": f'"{rev}"' if self.quote else str(rev)}

    def get_playlist(self): return self.request("GET", "/playlist")
    def put_playlist(self, pl, if_match=None): return self.request("PUT", "/playlist", pl, self._im(if_match))
    def status(self): return self.request("GET", "/status")
    def events(self, since=0): return self.request("GET", f"/events?since={since}")
    def openapi(self): return self.request("GET", "/openapi.json")
    def cut(self, if_match=None): return self.request("POST", "/cut", {"if_match": if_match} if if_match is not None else {})

    def patch(self, op: dict, if_match=None, take=False) -> Resp:
        """PATCH /playlist with one EditOp (`{"op": "replace_item", "item_id": .., "item": {..}}`, insert/remove/append)."""
        body = dict(op)
        if take:
            body["take"] = True
        return self.request("PATCH", "/playlist", body, self._im(if_match))

    def take(self, item_id, if_match=None):
        b = {"item_id": item_id}
        if if_match is not None:
            b["if_match"] = if_match
        return self.request("POST", "/take", b)

    # edit-op builders
    @staticmethod
    def replace_item(item_id, new_item): return {"op": "replace_item", "item_id": item_id, "item": new_item}
    @staticmethod
    def insert(items, before=None, after=None, index=None):
        at = {"before": before} if before else {"after": after} if after else {"index": index}
        return {"op": "insert", "at": at, "items": items}
    @staticmethod
    def remove(*ids): return {"op": "remove", "item_ids": list(ids)}
    @staticmethod
    def append(items): return {"op": "append", "items": items}


class Timeline:
    """Maps wall time to program timeline time via /status.timeline_origin_unix_ns (C4)."""

    def __init__(self, ctl: Control):
        self.ctl, self.origin_ns = ctl, None

    def sync(self, timeout=30.0) -> bool:
        t_end = time.time() + timeout
        while time.time() < t_end:
            r = self.ctl.status()
            if r.status == 200 and isinstance(r.json, dict) and r.json.get("timeline_origin_unix_ns"):
                self.origin_ns = int(r.json["timeline_origin_unix_ns"])
                return True
            time.sleep(0.2)
        return False

    def now_s(self) -> float:
        return time.time() - self.origin_ns / 1e9

    def wait_until(self, t_s: float, limit=300.0) -> float:
        """Sleep until timeline time t_s; returns the actual timeline time (negative wait = already past)."""
        end = time.time() + limit
        while self.now_s() < t_s and time.time() < end:
            time.sleep(min(0.02, max(t_s - self.now_s(), 0)))
        return self.now_s()

    def rfc3339(self, t_s: float) -> str:
        """Wall time of timeline time t_s as RFC 3339 (for hard-timed `start_time`)."""
        from datetime import datetime, timezone
        ns = self.origin_ns + int(t_s * 1e9)
        return datetime.fromtimestamp(ns // 10**9, timezone.utc).strftime("%Y-%m-%dT%H:%M:%S") + f".{ns % 10**9:09d}Z"


def free_port(kind="tcp") -> int:
    import socket
    s = socket.socket(socket.AF_INET, socket.SOCK_STREAM if kind == "tcp" else socket.SOCK_DGRAM)
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def sh(cmd, **kw):
    return subprocess.run(cmd, capture_output=True, text=True, **kw)
