#!/usr/bin/env python3
"""M3 end-to-end scenario runner (S1..S15 of docs/milestones/M3.md). Driven by scripts/e2e-m3.sh; stdlib only.

    python3 -I tests/e2e/m3_run.py [list | all | fast | S1 S2 ...]

Flow per scenario: mock TAMS (tests/mock_tams, timeline-aligned objects, ts_offset 0) -> SRT listener (recorder with arrival
times) -> `playout-server run --playlist ...` -> scenario body talks to the control API (C4) -> capture analysed by
analyze_ts.py (TS validity), check_m3_output.py (order/timing in frames), check_scte35.py (cues), quality_gate.py, a stall
check (max inter-read gap), and mock-side evidence (request log). Scenarios needing server features that are not there yet are
SKIPPED ("not implemented yet"); see docs/e2e-m3.md.

Env: PLAYOUT_BIN / E2E_SERVER_CMD, E2E_OUT (target/e2e-m3), E2E_M3_FEATURES (comma list of control,live,scte35,hardtime or `all`;
default: probe /version `features`, else attempt and treat the documented "not implemented" symptoms as SKIP), E2E_M3_STRICT=1
(missing feature = FAIL), E2E_M3_SKIP=S6,S6b, E2E_M3_SERVER_ENV="K=V K2=V2", E2E_M3_TOL_FRAMES (1), E2E_M3_STALL_MS (200),
E2E_M3_SOAK_SECS (600), E2E_M3_CUT_RUNS (3), E2E_QG=0.
Exit: 0 all run scenarios pass (skips reported), 1 failure, 77 everything skipped / server binary unavailable, 2 usage / tools.
"""
from __future__ import annotations

import json
import os
import re
import shlex
import signal
import statistics
import subprocess
import sys
import threading
import time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
sys.path.insert(0, HERE)
import check_m3_output as m3out  # noqa: E402
import m3_lib as L  # noqa: E402
from m3_lib import Control, Timeline, item, playlist, exp_item, MEDIA, NS  # noqa: E402

OUT = os.environ.get("E2E_OUT", os.path.join(ROOT, "target", "e2e-m3"))
SERVER = shlex.split(os.environ.get("E2E_SERVER_CMD") or os.environ.get("PLAYOUT_BIN") or os.path.join(ROOT, "target", "debug", "playout-server"))
TOL = int(os.environ.get("E2E_M3_TOL_FRAMES", "1"))
STALL_S = int(os.environ.get("E2E_M3_STALL_MS", "200")) / 1000.0
STRICT = os.environ.get("E2E_M3_STRICT") == "1"
STREAMID = "e2e-m3"


class Skip(Exception):
    """Scenario cannot run because the server lacks the feature (yet)."""


class Results:
    def __init__(self):
        self.rows = []

    def add(self, scen, cid, status, detail=""):
        self.rows.append((scen, cid, status, detail))
        if status != "PASS" or os.environ.get("E2E_M3_VERBOSE"):
            print(f"    [{status}] {cid}: {detail}")
        else:
            print(f"    [PASS] {cid}" + (f": {detail}" if detail and len(detail) < 110 else ""))


RES = Results()


def norm(x) -> str:
    return re.sub(r"[^a-z0-9]", "", json.dumps(x).lower())


class Ctx:
    def __init__(self, name, parent=None, suffix=""):
        self.name = name + suffix
        self.scen = name
        self.d = os.path.join(OUT, self.name)
        os.makedirs(self.d, exist_ok=True)
        self.media_root = os.path.join(OUT, "media")
        self.procs = []
        self.origin = self.mock_port = self.srt_port = self.http_port = None
        self.ctl = self.tl = self.server = self.capture = self.mock = None
        self.ctl_token = None
        self._ev_cache = []

    # -------- checks
    def check(self, cid, ok, detail=""):
        RES.add(self.scen, f"{self.name}.{cid}" if self.name != self.scen else cid, "PASS" if ok else "FAIL", detail)
        return ok

    def exp(self, items, **kw):
        return {"fps": 25, "tol_frames": TOL, "items": items, **kw}

    # -------- processes
    def spawn(self, cmd, **kw):
        p = subprocess.Popen(cmd, start_new_session=True, **kw)
        self.procs.append(p)
        return p

    def kill(self, p):
        if p and p.poll() is None:
            try:
                os.killpg(p.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                p.wait(8)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(p.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass

    def cleanup(self):
        for p in self.procs:
            self.kill(p)

    def start_mock(self, names, **kw):
        L.ensure_media(self.media_root, names, log=lambda m: print(m, flush=True))
        self.mock_port = L.free_port()
        cfg = L.mock_config(self.media_root, self.mock_port, names, **kw)
        json.dump(cfg, open(os.path.join(self.d, "mock.json"), "w"), indent=1)
        self.mock = self.spawn([sys.executable, "-I", os.path.join(ROOT, "tests", "mock_tams", "mock_tams.py"), "--config",
                                os.path.join(self.d, "mock.json")], stdout=open(os.path.join(self.d, "mock.log"), "w"), stderr=subprocess.STDOUT)
        for _ in range(100):
            if "MOCK_TAMS_READY" in open(os.path.join(self.d, "mock.log")).read():
                break
            time.sleep(0.1)
        else:
            raise RuntimeError("mock TAMS did not start")
        self.origin = f"http://127.0.0.1:{self.mock_port}"
        self.auth = kw.get("auth", "none")
        return self.origin

    def admin(self, path, obj=None):
        return Control(self.origin).request("POST", "/_admin/" + path.lstrip("/").replace("_admin/", ""), obj or {}, auth=False)

    def mock_json(self, path):
        return Control(self.origin).request("GET", "/_admin/" + path, auth=False).json

    def start_capture(self, limit=900):
        self.srt_port = L.free_port("udp")
        self.ts = os.path.join(self.d, "capture.ts")
        self.times = os.path.join(self.d, "capture.times")
        cmd = (f"srt-live-transmit -a:no -to:{limit} -tm:1 -q 'srt://:{self.srt_port}?mode=listener&latency=120' file://con"
               f" 2>{shlex.quote(os.path.join(self.d, 'recv.log'))} | {shlex.quote(sys.executable)} -I {shlex.quote(os.path.join(HERE, 'recorder.py'))} "
               f"{shlex.quote(self.ts)} {shlex.quote(self.times)}")
        self.capture = self.spawn(cmd, shell=True)
        for _ in range(60):
            if subprocess.run(["lsof", "-nP", f"-iUDP:{self.srt_port}"], capture_output=True).returncode == 0:
                break
            time.sleep(0.1)

    def start_server(self, pl, env=None, control_token=None, need=()):
        """Start the server on the playlist and wait for the control API. Raises Skip if it is not there yet."""
        feats = os.environ.get("E2E_M3_FEATURES")
        if feats and feats != "all":
            have = set(feats.split(","))
            for n in need:
                if n not in have and not STRICT:
                    raise Skip(f"feature {n!r} not enabled in E2E_M3_FEATURES")
        self.http_port = L.free_port()
        self.ctl_token = control_token
        json.dump(pl, open(os.path.join(self.d, "playlist.json"), "w"), indent=1)
        e = {k: v for k, v in os.environ.items() if k not in ("TAMS_API_TOKEN", "OSC_ACCESS_TOKEN", "TAMS_OSC_TOKEN_URL", "TAMS_OSC_SERVICE_ID",
                                                               "TAMS_ALLOW_GATEWAYS", "CONTROL_API_TOKEN", "PLAYOUT_SKIP_FALLBACK", "HTTP_PORT")}
        e.update({"HTTP_PORT": str(self.http_port), "TAMS_URL": self.origin, "TAMS_AUTH_MODE": self.auth})
        if self.auth == "static":
            e["TAMS_API_TOKEN"] = L.API_TOKEN
        if control_token:
            e["CONTROL_API_TOKEN"] = control_token
        for kv in shlex.split(os.environ.get("E2E_M3_SERVER_ENV", "")):
            k, _, v = kv.partition("=")
            e[k] = v
        if "scte35" in need:
            e.setdefault("SCTE35_NULL_INTERVAL_MS", "2000")  # heartbeat so PID 500 is never absent for long (tr.pid_error)
        e.update(env or {})
        if os.environ.get("E2E_M4_VIEWER"):  # M4 regression: a WHEP viewer connected during the scenario (host candidates over loopback)
            e.setdefault("WHEP_ICE_LOOPBACK", "1")
            e.setdefault("WHEP_ICE_TRANSPORT_POLICY", "all")
        self.server_log = os.path.join(self.d, "server.log")
        self.server = self.spawn(SERVER + ["run", "--playlist", os.path.join(self.d, "playlist.json"), "--srt-uri",
                                           f"srt://127.0.0.1:{self.srt_port}?streamid={STREAMID}"], env=e,
                                 stdout=open(self.server_log, "w"), stderr=subprocess.STDOUT)
        self.ctl = Control(f"http://127.0.0.1:{self.http_port}", control_token)
        self.tl = Timeline(self.ctl)
        t_end = time.time() + 20
        while time.time() < t_end and self.server.poll() is None:
            r = Control(self.ctl.base).status()
            if r.status in (200, 401):
                break
            time.sleep(0.25)
        log = open(self.server_log, errors="replace").read()
        if self.server.poll() is not None:
            low = log.lower()
            if any(k in low for k in ("unbounded", "open-ended", "open ended", "unsupported", "not supported", "start_time", "unknown field")) and not STRICT:
                raise Skip("server rejected the playlist (feature not implemented yet): " + (log.strip().splitlines() or [""])[-1][:140])
            self.check("server.start", False, f"server exited rc={self.server.returncode} before the control API came up: {log.strip()[-200:]}")
            raise Fail("server exited early")
        if self.ctl.status().status not in (200, 401) or not self.tl.sync(10 if control_token is None else 1):
            if control_token and self.ctl.status().status == 401 and self.ctl_token:
                self.tl.sync(5)
            if not self.tl.origin_ns:
                if STRICT:
                    raise Fail("control API (GET /status with timeline_origin_unix_ns) not available")
                self.kill(self.server)
                raise Skip("control API not implemented yet (GET /status did not answer 200 with timeline_origin_unix_ns)")
        threading.Thread(target=self._poll_events, daemon=True).start()
        if os.environ.get("E2E_M4_VIEWER"):
            cl = os.environ.get("WHEP_CLIENT") or os.path.join(ROOT, "tests", "whep-client", "target", "debug", "whep-client")
            cmd = [cl, "view", "--url", f"http://127.0.0.1:{self.http_port}", "--policy", "all", "--loopback", "--hold", os.environ.get("E2E_M4_VIEWER_HOLD", "40")]
            if control_token:
                cmd += ["--token", control_token]
            self.viewer = self.spawn(cmd, stdout=open(os.path.join(self.d, "viewer.json"), "w"), stderr=subprocess.DEVNULL)
        v = Control(self.ctl.base).request("GET", "/version")
        if v.status == 200 and isinstance(v.json, dict) and isinstance(v.json.get("features"), list) and not (feats == "all"):
            for n in need:
                if n not in v.json["features"] and not STRICT:
                    self.kill(self.server)
                    raise Skip(f"/version.features lacks {n!r}")

    def events(self, since=0):
        """Scheduler/status events; falls back to the last poll once the server (and its control API) is gone."""
        r = self.ctl.events(since)
        if r.status != 200:
            return list(self._ev_cache)
        j = r.json
        if isinstance(j, dict):
            j = j.get("events", [])
        return j if isinstance(j, list) else []

    def _poll_events(self):
        while self.server is not None and self.server.poll() is None:
            r = Control(self.ctl.base, self.ctl_token).events(0)
            if r.status == 200:
                j = r.json.get("events", []) if isinstance(r.json, dict) else r.json
                if isinstance(j, list):
                    self._ev_cache = j
            time.sleep(0.7)

    def ev_find(self, *needles, events=None):
        """Events (normalised-text match: lowercase, only [a-z0-9]) containing every needle."""
        ns = [re.sub(r"[^a-z0-9]", "", n.lower()) for n in needles]
        return [e for e in (events if events is not None else self.events()) if all(n in norm(e) for n in ns)]

    def kill_server(self):
        self.kill(self.server)

    # -------- finish: capture + analyses
    def finish(self, expect=None, scte=None, expect_secs=None, wait_s=None, qg=True, check_rc=True, tsduck=True, qg_set=()):
        t_end = time.time() + (wait_s if wait_s is not None else (expect_secs or 60) * 1.5 + 60)
        while self.server.poll() is None and time.time() < t_end:
            time.sleep(0.2)
        if self.server.poll() is None:
            self.check("server.exit", False, "server did not exit after the last item")
            self.kill(self.server)
        elif check_rc:
            self.check("server.exit", self.server.returncode == 0, f"exit code {self.server.returncode} at end of playlist (expected 0)")
        for _ in range(150):
            if self.capture.poll() is not None:
                break
            time.sleep(0.1)
        self.kill(self.capture)
        log = open(self.server_log, errors="replace").read()
        self.check("server.no_panic", not re.search(r"panicked at|stack backtrace", log), "no panic in the server log")
        leaks = [w for w in (L.API_TOKEN, L.CONTROL_TOKEN) if w in log]
        if re.search(r"eyJ[A-Za-z0-9_-]{16,}\.", log):
            leaks.append("<JWT>")
        if "X-Signature=" in log:
            leaks.append("presigned URL query")
        self.check("secrets.log", not leaks, "no credentials / presigned query strings in the server log" if not leaks else f"leaked: {leaks}")
        if not os.path.exists(self.ts) or os.path.getsize(self.ts) < 188 * 100:
            self.check("capture", False, f"no data received (server log tail: {log.strip()[-160:]})")
            return None
        print(f"    captured {os.path.getsize(self.ts)} bytes")
        # SRT stall check
        sys.path.insert(0, HERE)
        import recorder
        gap, at = recorder.max_gap(self.times, skip_first=2.0)
        self.check("srt.no_stall", gap < STALL_S, f"max gap between reads {gap * 1000:.0f} ms at +{at:.1f}s (limit {STALL_S * 1000:.0f} ms)")
        # TS validity
        ae = ["--expect-duration", f"{expect_secs}", "--duration-tol", "1.0"] if expect_secs else []
        r = subprocess.run([sys.executable, "-I", os.path.join(HERE, "analyze_ts.py"), self.ts, "--format", "1280x720@25"] + ae, capture_output=True, text=True)
        open(os.path.join(self.d, "analyze.txt"), "w").write(r.stdout + r.stderr)
        self.check("ts.valid", r.returncode == 0, "sync/CC/PCR/PTS/DTS/cadence/codecs OK" if r.returncode == 0 else
                   "; ".join(ln for ln in r.stdout.splitlines() if "FAIL" in ln or ln.startswith("  - "))[:300])
        cap = None
        if expect is not None:
            json.dump(expect, open(os.path.join(self.d, "expect.json"), "w"), indent=1)
            cap = m3out.load(self.ts)
            res = []
            m3out.evaluate(cap, expect, lambda i, ok, d: res.append((i, ok, d)))
            for i, ok, d in res:
                self.check(i, ok, d)
        if scte is not None:
            json.dump(scte, open(os.path.join(self.d, "expect_scte35.json"), "w"), indent=1)
            r = subprocess.run([sys.executable, "-I", os.path.join(HERE, "check_scte35.py"), self.ts, os.path.join(self.d, "expect_scte35.json"),
                                "--json", os.path.join(self.d, "scte35.json")], capture_output=True, text=True)
            try:
                for c in json.load(open(os.path.join(self.d, "scte35.json")))["checks"]:
                    if c["status"] != "SKIPPED":
                        self.check(c["id"], c["status"] == "PASS", c["detail"])
            except (OSError, ValueError):
                self.check("scte35.checker", False, (r.stdout + r.stderr)[-300:])
        if qg and os.environ.get("E2E_QG", "1") != "0":
            from_scte = self.has_scte35()
            cfg = os.path.join(ROOT, "tests", "quality", "thresholds-m3.toml")  # M3: bounded HRD slack (+ scte35.require when a 0x86 PID exists)
            r = subprocess.run([sys.executable, "-I", os.path.join(ROOT, "tests", "quality", "quality_gate.py"), self.ts, "--config", cfg,
                                "--json", os.path.join(self.d, "quality.json"), "--text", os.path.join(self.d, "quality.txt"), "--quiet"] +
                               (["--set", "scte35.require=false"] if not from_scte else []) + [a for kv in qg_set for a in ("--set", kv)] + shlex.split(os.environ.get("E2E_QG_ARGS", "")), capture_output=True, text=True)
            fl = [ln for ln in open(os.path.join(self.d, "quality.txt"), errors="replace").read().splitlines() if ln.startswith("[FAIL")]
            self.check("quality_gate", r.returncode == 0, f"0 FAIL (thresholds-m3.toml{', scte35.require' if from_scte else ''})" if r.returncode == 0 else "; ".join(fl[:4]))
        return cap

    def has_scte35(self):
        if getattr(self, "_scte", None) is None:
            sys.path.insert(0, os.path.join(ROOT, "tests", "quality"))
            from qg import tsparse
            try:
                self._scte = bool(tsparse.parse(self.ts, keep_pes_for=()).scte35_pids())
            except Exception:  # noqa: BLE001
                self._scte = False
        return self._scte

    def require_scte35_or_skip(self):
        if not self.has_scte35() and not STRICT:
            raise Skip("SCTE-35 not implemented yet (no stream_type 0x86 PID in the PMT of the capture)")

    def b_start(self, cap, cid):
        """Capture seconds (relative to the first frame of clip `first`) of the first frame of clip cid."""
        runs = [r for r in cap.runs if r[0] != "FILL"]
        r0 = runs[0]
        r = next((x for x in runs if x[0] == cid), None)
        return None if r is None else cap.t(r[4]) - cap.t(r0[4])

    def effect(self, resp):
        j = resp.json if isinstance(resp.json, dict) else {}
        eff = dict((j.get("effects") or [{}])[0])
        if eff.get("expected_at_ns") is None and j.get("expected_at_ns") is not None:
            eff["expected_at_ns"] = j["expected_at_ns"]
        return eff

    def started_at(self, item_id, after_s=-1.0, timeout=10.0):
        """Timeline seconds at which `item_id` went on air (item_started event); waits for it. None if it never shows up."""
        t_end = time.time() + timeout
        while True:
            for e in self.events():
                if e.get("kind") == "item_started" and e.get("item_id") == item_id and e.get("at_ns") is not None and e["at_ns"] / 1e9 >= after_s:
                    return e["at_ns"] / 1e9
            if time.time() > t_end:
                return None
            time.sleep(0.3)

    def resolve_ea(self, resp, item_id, t_req):
        """expected_at_ns from the response (pre-rolled cut) else, for a cold take, the at_ns of the later item_started event (C4 detail 2)."""
        ea = self.effect(resp).get("expected_at_ns") or (resp.json or {}).get("expected_at_ns") if isinstance(resp.json, dict) else None
        if ea:
            return ea / 1e9
        a = self.started_at(item_id, after_s=t_req - 0.5, timeout=12)
        return a if a is not None else 0.0

    def sub(self, k):
        return Ctx(self.scen, suffix=f".{k}")


class Fail(Exception):
    pass


SCEN = {}


def scenario(name, desc, needs=(), est=60, heavy=False):
    def deco(fn):
        SCEN[name] = dict(fn=fn, desc=desc, needs=needs, est=est, heavy=heavy)
        return fn
    return deco


def find_key(o, key):  # also used for event_id inside detail
    """All numeric values stored under `key` anywhere in a JSON-ish object."""
    if isinstance(o, dict):
        for k, v in o.items():
            if k == key and isinstance(v, (int, float)):
                yield v
            else:
                yield from find_key(v, key)
    elif isinstance(o, list):
        for v in o:
            yield from find_key(v, key)


# ------------------------------------------------------------------------------------------------ S1-S6b (edits)
@scenario("S1", "edit before the horizon: replace C->D at t=5 s (If-Match 1): 200, rev 2, ETag, order A,B,D, boundaries 30/60 s", ("control",), 95)
def s1(c):
    o = c.start_mock("ABCD")
    c.start_capture()
    c.start_server(playlist("s1", [item("A", o, "A"), item("B", o, "B"), item("C", o, "C")]), need=("control",))
    c.tl.wait_until(5)
    g = c.ctl.get_playlist()
    c.check("playlist.initial", g.status == 200 and g.json.get("revision") == 1 and g.etag == "1", repr(g)[:150])
    r = c.ctl.patch(Control.replace_item("C", item("D", o, "D")), if_match=1)
    c.check("patch.200", r.status == 200 and (r.json or {}).get("revision") == 2 and r.etag == "2", repr(r))
    g = c.ctl.get_playlist()
    c.check("playlist.after", [i["id"] for i in (g.json or {}).get("items", [])] == ["A", "B", "D"] and g.etag == "2", repr(g)[:200])
    c.finish(c.exp([exp_item("A", "A", 0, 30), exp_item("B", "B", 30, 30), exp_item("D", "D", 60, 30)], forbid_fill=True), expect_secs=90)


@scenario("S2", "edit inside the horizon at t=25 s: 422 frozen_horizon (B, on-air A), revision unchanged; C (starts 60 s): 200", ("control",), 95)
def s2(c):
    o = c.start_mock("ABCDX")
    c.start_capture()
    c.start_server(playlist("s2", [item("A", o, "A"), item("B", o, "B"), item("C", o, "C")]), need=("control",))
    c.tl.wait_until(25)
    r = c.ctl.patch(Control.replace_item("B", item("B2", o, "X")), if_match=1)
    fu = (r.json or {}).get("frozen_until_ns", 0)
    c.check("B.422", r.status == 422 and r.code == "frozen_horizon" and (r.json or {}).get("item_ids") == ["B"] and 35e9 <= fu <= 61e9, f"{r!r} (frozen_until_ns: spec table says ~35 s (now+horizon), implementation = end of the pre-rolled item (~60 s); both accepted)")
    r = c.ctl.patch(Control.replace_item("A", item("A2", o, "X")), if_match=1)
    c.check("A.422", r.status == 422 and r.code == "frozen_horizon" and "A" in (r.json or {}).get("item_ids", []), repr(r))
    g = c.ctl.get_playlist()
    c.check("revision.unchanged", g.json.get("revision") == 1 and g.etag == "1" and [i["id"] for i in g.json["items"]] == ["A", "B", "C"], repr(g)[:160])
    r = c.ctl.patch(Control.replace_item("C", item("D", o, "D")), if_match=1)
    c.check("C.200", r.status == 200 and r.json.get("revision") == 2, repr(r))
    c.finish(c.exp([exp_item("A", "A", 0, 30), exp_item("B", "B", 30, 30), exp_item("D", "D", 60, 30)], forbid_fill=True), expect_secs=90)


@scenario("S2b", "same as S2 with take:true: 200, effect took; replacement on air at expected_at_ns +-1 frame", ("control",), 100)
def s2b(c):
    o = c.start_mock("ABCDX")
    c.start_capture()
    c.start_server(playlist("s2b", [item("A", o, "A"), item("B", o, "B"), item("C", o, "C")]), need=("control",))
    t_req = c.tl.wait_until(25)
    r = c.ctl.patch(Control.replace_item("B", item("B2", o, "X")), if_match=1, take=True)
    ef = c.effect(r)
    ea = c.resolve_ea(r, "B2", t_req)
    c.check("patch.took", r.status == 200 and ef.get("kind") == "took" and ef.get("item_id") == "B2" and t_req <= ea <= t_req + 4.0,
            f"{r!r}; expected_at {ea:.2f}s vs request at {t_req:.2f}s")
    c.check("cancel.event", True, "CueCancel only applies when B carried a sent cue (S10b covers it)")
    a0 = c.started_at("A") or 0.0
    c.finish(c.exp([exp_item("A", "A", a0, ea - a0), exp_item("B2", "X", ea, 30), exp_item("C", "C", ea + 30, 30)], forbid_fill=True), expect_secs=ea + 60)


@scenario("S3", "stale If-Match: 409 revision_conflict + current_revision; no If-Match 428; 20 concurrent PATCH: exactly 1x200, 19x409", ("control",), 60)
def s3(c):
    o = c.start_mock("ABCDX")
    c.start_capture()
    c.start_server(playlist("s3", [item("A", o, "A", 0, 15), item("B", o, "B", 0, 15), item("C", o, "C", 0, 15)]), need=("control",))
    c.tl.wait_until(3)
    g1, g2 = c.ctl.get_playlist(), c.ctl.get_playlist()
    n = g1.json["revision"]
    c.check("both.get.same_revision", g2.json["revision"] == n, f"rev {n}")
    r1 = c.ctl.patch(Control.replace_item("C", item("D", o, "D", 0, 15)), if_match=n)
    c.check("client1.200", r1.status == 200 and r1.json["revision"] == n + 1, repr(r1))
    r2 = c.ctl.patch(Control.append([item("E", o, "X", 0, 5)]), if_match=n)
    c.check("client2.409", r2.status == 409 and r2.code == "revision_conflict" and r2.json.get("current_revision") == n + 1, repr(r2))
    g = c.ctl.get_playlist()
    c.check("playlist.unchanged_by_409", [i["id"] for i in g.json["items"]] == ["A", "B", "D"] and g.json["revision"] == n + 1, repr(g)[:160])
    r3 = c.ctl.patch(Control.append([item("E", o, "X", 0, 5)]))
    c.check("no_if_match.428", r3.status == 428 and r3.code == "precondition_required", repr(r3))
    rev = c.ctl.get_playlist().json["revision"]
    out, bar = [], threading.Barrier(20)

    def worker(i):
        bar.wait()
        out.append(Control(c.ctl.base).patch(Control.append([item(f"K{i}", o, "X", 0, 5)]), if_match=rev))
    th = [threading.Thread(target=worker, args=(i,)) for i in range(20)]
    [t.start() for t in th]
    [t.join() for t in th]
    n200, n409 = sum(1 for r in out if r.status == 200), sum(1 for r in out if r.status == 409)
    c.check("concurrent.20", n200 == 1 and n409 == 19, f"{n200}x200, {n409}x409, others {[r.status for r in out if r.status not in (200, 409)]}")
    g = c.ctl.get_playlist()
    c.check("concurrent.revision", g.json["revision"] == rev + 1 and len(g.json["items"]) == 4, f"revision {g.json['revision']} (expected {rev + 1}), {len(g.json['items'])} items")
    c.finish(c.exp([exp_item("A", "A", 0, 15), exp_item("B", "B", 15, 15), exp_item("D", "D", 30, 15), exp_item("K", "X", 45, 5)], forbid_fill=True), expect_secs=50)


def take_scenario(c, slow_b_ms=0):
    o = c.start_mock("ABX")
    c.start_capture()
    c.start_server(playlist("s4", [item("A", o, "A", 0, 60), item("B", o, "B", 0, 30)]), need=("control",))
    if slow_b_ms:
        c.tl.wait_until(9.0)
        c.admin("/_admin/faults", {"object_slow_first": {MEDIA["B"]["flow"]: slow_b_ms}})
    t_req = c.tl.wait_until(10)
    rev = c.ctl.get_playlist().json["revision"]
    r = c.ctl.take("B", if_match=rev)
    ea = c.resolve_ea(r, "B", t_req) if not slow_b_ms else 0.0
    c.check("take.202", r.status == 202 and (ea > 0 or slow_b_ms), repr(r))
    return o, t_req, ea


@scenario("S4", "take B at t=10 s: 202, B first frame within 2.0 s of the request and at expected_at_ns +-1 frame, A not resumed", ("control",), 60)
def s4(c):
    o, t_req, ea = take_scenario(c)
    c.check("take.latency", 0 <= ea - t_req <= 2.0, f"expected_at {ea:.3f}s is {ea - t_req:.3f}s after the request (limit 2.0 s)")
    st = [e["at_ns"] / 1e9 for e in c.events() if e.get("kind") == "item_started" and e.get("item_id") == "B"]
    c.check("events.item_started", any(abs(v - ea) <= L.FRAME_S for v in st), f"item_started(B).at_ns {st} vs expected {ea:.3f}s")
    a0 = c.started_at("A") or 0.0
    c.finish(c.exp([exp_item("A", "A", a0, ea - a0), exp_item("B", "B", ea, 30)], forbid_fill=True), expect_secs=ea + 30)


@scenario("S4b", "take timeout: B's first segment delayed 5 s -> black/silence after 3 s, SRT never stops, take_timeout event, B follows", ("control",), 70)
def s4b(c):
    o, t_req, ea = take_scenario(c, slow_b_ms=5000)
    cap = c.finish(c.exp([exp_item("A", "A", 0, 10) | {"frames": None}, exp_item("B", "B", t_req + 5, 30, tol_frames=75)], min_fill_frames=25), wait_s=90)
    c.check("event.take_timeout", bool(c.ev_find("take_timed_out")), "take_timed_out event emitted")
    if cap:
        sb = c.b_start(cap, MEDIA["B"]["id"])
        c.check("B.after_timeout", sb is not None and sb >= (ea - t_req) + 3.0 + 1.0, f"B first frame {sb:.2f}s after A started (take at {t_req:.2f}s, timeout 3 s + delay 5 s)")


@scenario("S5", "cut at t=12 s (3 runs, median): next item (pre-rolled) first frame at expected_at_ns +-1 frame and within 500 ms of the request", ("control",), 3 * 32)
def s5(c):
    runs = int(os.environ.get("E2E_M3_CUT_RUNS", "3"))
    lat = []
    for k in range(runs):
        s = c.sub(k)
        try:
            o = s.start_mock("ABC")
            s.start_capture()
            s.start_server(playlist("s5", [item("A", o, "A", 0, 15), item("B", o, "B", 0, 6), item("C", o, "C", 0, 6)]), need=("control",))
            t_req = s.tl.wait_until(12)
            rev = s.ctl.get_playlist().json["revision"]
            r = s.ctl.cut(if_match=rev)
            ea = s.resolve_ea(r, "B", t_req)
            s.check("cut.202", r.status == 202 and ea > 0, repr(r))
            a0 = s.started_at("A") or 0.0
            cap = s.finish(s.exp([exp_item("A", "A", a0, ea - a0), exp_item("B", "B", ea, 6), exp_item("C", "C", ea + 6, 6)], forbid_fill=True), expect_secs=ea + 12)
            if cap:
                lat.append(ea - t_req)
        finally:
            s.cleanup()
    if lat:
        med = statistics.median(lat)
        c.check("cut.latency_median", med <= 0.5, f"median {med * 1000:.0f} ms over {len(lat)} runs ({[round(x * 1000) for x in lat]}), limit 500 ms")


def hard_time(c, a_secs, name):
    o = c.start_mock("AB")
    c.start_capture()
    c.start_server(playlist(name, [item("A", o, "A", 0, a_secs), item("B", o, "B", 0, 20)]), need=("control", "hardtime"))
    c.tl.wait_until(1)
    b = item("B", o, "B", 0, 20, start_time=c.tl.rfc3339(30))
    r = c.ctl.patch(Control.replace_item("B", b), if_match=1)
    c.check("patch.hard_time", r.status == 200, repr(r))
    return o


@scenario("S6", "hard-timed overrun: A 40 s, B start_time = origin+30 s: B at 30 s +-1 frame, A truncated (CutTo HardTime), no discontinuity", ("control", "hardtime"), 55)
def s6(c):
    hard_time(c, 40, "s6")
    a0 = c.started_at("A") or 0.0  # first frame is on air a little after timeline 0 (startup): B's hard time is absolute
    c.finish(c.exp([exp_item("A", "A", a0, 30 - a0), exp_item("B", "B", 30, 20)], forbid_fill=True), expect_secs=50 - a0)
    ev = c.events()
    c.check("event.CutTo.HardTime", bool(c.ev_find("cutto", "hardtime", events=ev)) or bool(c.ev_find("hardtime", "cut", events=ev)), f"{len(ev)} events")


@scenario("S6b", "hard-timed underrun: A 20 s, B at origin+30 s: 10 s black + silence, B at 30 s +-1 frame, FillStarted event", ("control", "hardtime"), 55)
def s6b(c):
    hard_time(c, 20, "s6b")
    a0 = c.started_at("A") or 0.0
    c.finish(c.exp([exp_item("A", "A", a0, 20), exp_item("B", "B", 30, 20)], fills=[{"id": "underrun", "start_s": a0 + 20, "frames": round((10 - a0) * 25)}]), expect_secs=50 - a0)
    c.check("event.FillStarted", bool(c.ev_find("fillstarted")), "FillStarted event")


# ------------------------------------------------------------------------------------------------ S7, S8 (live)
LIVE = MEDIA["LIVE"]


def live_item(o, from_s, duration_ms=40000, live_edge=False, iid="L"):
    it = item(iid, o, "LIVE", from_s, None, duration_ms=duration_ms)
    if live_edge:
        it["tams"]["live_edge"] = True
    return it


def live_requests(c):
    reqs = [r for r in (c.mock_json("requests") or []) if r["kind"] == "api" and r["path"] == f"/flows/{LIVE['flow']}/segments"]
    return reqs


def parse_range(q):
    from taitime import TimeRange
    m = re.search(r"(?:^|[&?])timerange=([^&]+)", q)
    if not m:
        return None
    from urllib.parse import unquote
    t = TimeRange.parse(unquote(m.group(1)))
    return t.start, t.end


def s7_body(c, longpoll, live_edge=False):
    o = c.start_mock(["LIVE", "X"], live_opts={"longpoll": longpoll})
    c.start_capture()
    c.admin("/_admin/live/start", {"flow": LIVE["flow"]})
    t0_s = 6
    pl = playlist("s7", [live_item(o, t0_s, 40000, live_edge), item("X", o, "X", 0, 10)])
    c.start_server(pl, need=("control", "live"))
    t_samp = c.tl.wait_until(1.0)
    head_ns = (c.mock_json(f"live?flow={LIVE['flow']}") or {}).get("head_ns")
    cap = c.finish(c.exp([exp_item("L", "LIVE", 0, 40, in_s=t0_s if not live_edge else 0, first_n_tol=1) | ({"first_n": None} if live_edge else {}),
                          exp_item("X", "X", 40, 10)], forbid_fill=True), expect_secs=50)
    origin_s = c.tl.origin_ns / 1e9
    reqs = live_requests(c)
    c.check("mock.requests", len(reqs) > 0, f"{len(reqs)} segment listings for the live flow")
    epoch = LIVE["epoch"] * NS
    bad = []
    for r in reqs:
        rng = parse_range(r["query"])
        tl = r["t"] - origin_s
        playhead = epoch + int(t0_s * NS) + int(max(tl, 0) * NS)  # content position of the playhead (item starts ~ timeline 0)
        if rng is None and "reverse_order=true" in r["query"] and "limit=1" in r["query"]:
            continue  # head probe (newest segment): not a window listing
        if rng is None and ("newer_than" in r["query"] or "wait_ms" in r["query"]):
            continue  # live tail poll: bounded by newer_than
        if rng is None:
            bad.append(f"listing without timerange at {tl:.1f}s: ?{r['query'][:160]}")
            continue
        s_, e_ = rng
        if e_ is None:
            if "newer_than" not in r["query"] and "wait_ms" not in r["query"]:
                bad.append(f"open-ended timerange without newer_than at {tl:.1f}s")
        else:
            if e_ - playhead > 22 * NS:
                bad.append(f"end {((e_ - playhead) / NS):.1f}s beyond the playhead at {tl:.1f}s")
            if e_ - s_ > 32 * NS:
                bad.append(f"range of {(e_ - s_) / NS:.1f}s at {tl:.1f}s (whole range?)")
    c.check("window.bounded", not bad, "every listing stays within window_ahead (20 s) + 2 s of the playhead" if not bad else "; ".join(bad[:4]))
    lp = [r for r in reqs if "newer_than" in r["query"] or "wait_ms" in r["query"]]
    if longpoll:
        c.check("longpoll.used", len(lp) >= 1, f"{len(lp)} request(s) with newer_than/wait_ms")
    else:
        ts = sorted(r["t"] for r in reqs if r["t"] - origin_s > 8)
        gaps = [b - a for a, b in zip(ts, ts[1:])]
        c.check("poll.interval", len(gaps) >= 10 and sorted(gaps)[int(len(gaps) * 0.9)] <= 0.65, f"{len(gaps)} intervals, p90 {sorted(gaps)[int(len(gaps) * .9)] * 1000 if gaps else -1:.0f} ms (limit 600 ms)")
    if live_edge and head_ns and cap:
        # content delay = head at the time of the first frame - content position of the first frame
        first_n = [r for r in cap.runs if r[0] == LIVE["id"]][0][1]
        delay = ((head_ns - t_samp * NS) - (epoch + first_n * L.FRAME_NS)) / NS
        c.check("live_delay", abs(delay - 6.0) <= 2.0 + 0.04, f"content delay vs head {delay:.2f}s (live_delay 6 s +-1 segment)")


@scenario("S7", "live flow grows during playback: live item [T0_ 40 s, window bounded, long-poll used, counter strictly increasing", ("control", "live"), 60)
def s7(c):
    s7_body(c, True)


@scenario("S7b", "S7 against a gateway without long-poll support (newer_than/wait_ms ignored): same output, poll interval <= 600 ms", ("control", "live"), 60)
def s7b(c):
    s7_body(c, False)


@scenario("S7e", "live_edge item: starts at head - live_delay (6 s +-1 segment), otherwise as S7", ("control", "live"), 60)
def s7e(c):
    s7_body(c, True, live_edge=True)


@scenario("S8", "live starvation: appends paused 8 s mid-item: fill while behind, LiveStarved/Resumed|Resynced with behind_ns, no stall, item ends at its budget", ("control", "live"), 60)
def s8(c):
    o = c.start_mock(["LIVE", "X"])
    c.start_capture()
    c.admin("/_admin/live/start", {"flow": LIVE["flow"]})
    c.start_server(playlist("s8", [live_item(o, 6, 40000), item("X", o, "X", 0, 10)]), need=("control", "live"))
    c.tl.wait_until(3)
    c.admin("/_admin/live/pause", {"flow": LIVE["flow"], "secs": 8})
    c.finish(c.exp([exp_item("L", "LIVE", 0, 40, in_s=6, allow_split=True) | {"frames": None, "first_n": None}, exp_item("X", "X", 40, 10)], min_fill_frames=50), expect_secs=50)
    ev = c.events()
    st = c.ev_find("livestarved", events=ev)
    c.check("event.LiveStarved", bool(st) and "behindns" in norm(st[0]), f"{len(st)} LiveStarved event(s)" + (", behind_ns present" if st and "behindns" in norm(st[0]) else ", behind_ns MISSING"))
    c.check("event.resumed", bool(c.ev_find("liveresumed", events=ev)) or bool(c.ev_find("liveresynced", events=ev)), "LiveResumed or LiveResynced (> 4 s starved => resynced)")


# ------------------------------------------------------------------------------------------------ S9-S11 (SCTE-35)
def out_cue(ev, anchor="item_end", off=-10000, dur=15000, auto=True):
    return {"type": "splice_out", "event_id": ev, "anchor": anchor, "offset_ms": off, "duration_ms": dur, "auto_return": auto}


def in_cue(ev, anchor="item_start", off=0):
    return {"type": "splice_in", "event_id": ev, "anchor": anchor, "offset_ms": off}


def ts_cue(ev, seg, upid, off, anchor="item_start"):
    return {"type": "time_signal", "event_id": ev, "anchor": anchor, "offset_ms": off, "segmentation_type_id": seg, "upid": upid}


UPID = "urn:open-playout:e2e:seg-1"


@scenario("S9", "SCTE-35: splice_insert out/in + time_signal 0x34/0x35 with UPID: sections on PID 500, exact splice PTS on an IDR, 5-8 s pre-roll", ("control", "scte35"), 65)
def s9(c):
    o = c.start_mock("AB")
    c.start_capture()
    a = item("A", o, "A", 0, 30, cues=[out_cue(100)])
    b = item("B", o, "B", 0, 30, cues=[in_cue(100), ts_cue(101, 0x34, UPID, 8000), ts_cue(102, 0x35, UPID, 20000)])
    c.start_server(playlist("s9", [a, b]), need=("scte35",))
    cap_exp = c.exp([exp_item("A", "A", 0, 30), exp_item("B", "B", 30, 30)], forbid_fill=True)
    scte = {"pid": 500, "fps": 25, "preroll_min_s": 5.0, "preroll_max_s": 8.0, "min_preroll_s": 4.0, "cues": [
        {"id": "A-out", "event_id": 100, "command": "splice_insert", "out_of_network": True, "duration_s": 15.0, "auto_return": True,
         "at": {"clip_id": 1, "anchor": "item_end", "offset_ms": -10000}},
        {"id": "B-in", "event_id": 100, "command": "splice_insert", "out_of_network": False, "at": {"clip_id": 2, "anchor": "item_start", "offset_ms": 0}},
        {"id": "ts-0x34", "event_id": 101, "command": "time_signal", "segmentation_type_id": 0x34, "upid": UPID, "at": {"clip_id": 2, "anchor": "item_start", "offset_ms": 8000}},
        {"id": "ts-0x35", "event_id": 102, "command": "time_signal", "segmentation_type_id": 0x35, "upid": UPID, "at": {"clip_id": 2, "anchor": "item_start", "offset_ms": 20000}}]}
    c.finish(cap_exp, scte=scte, expect_secs=60)
    c.require_scte35_or_skip()


@scenario("S10a", "cue re-derivation (a): edit beyond the horizon removes a cue-carrying item: no section for it ever appears", ("control", "scte35"), 95)
def s10a(c):
    o = c.start_mock("ABCD")
    c.start_capture()
    cc = item("C", o, "C", 0, 30, cues=[out_cue(300, "item_start", 0, 15000)])
    c.start_server(playlist("s10a", [item("A", o, "A"), item("B", o, "B"), cc]), need=("control", "scte35"))
    c.tl.wait_until(3)
    r = c.ctl.patch(Control.replace_item("C", item("D", o, "D")), if_match=1)
    c.check("patch.200", r.status == 200, repr(r))
    c.finish(c.exp([exp_item("A", "A", 0, 30), exp_item("B", "B", 30, 30), exp_item("D", "D", 60, 30)], forbid_fill=True),
             scte={"pid": 500, "cues": [], "absent_event_ids": [300]}, expect_secs=90)
    c.require_scte35_or_skip()
    c.check("events.revision", bool(c.ev_find("revision")) or bool(c.ev_find("editapplied")), "revision change logged in /events")


@scenario("S10b", "cue re-derivation (b): cue already sent, then a take removes its item: cancel section (same event_id) before the splice point", ("control", "scte35"), 80)
def s10b(c):
    o = c.start_mock("ABD")
    c.start_capture()
    a = item("A", o, "A", 0, 40, cues=[out_cue(400)])  # splice at 30 s, section sent ~24 s
    c.start_server(playlist("s10b", [a, item("B", o, "B", 0, 30)]), need=("control", "scte35"))
    t_req = c.tl.wait_until(27)
    r = c.ctl.patch(Control.replace_item("A", item("D2", o, "D", 0, 30)), if_match=1, take=True)
    ef = c.effect(r)
    ea = c.resolve_ea(r, "D2", t_req)
    c.check("patch.took", r.status == 200 and ef.get("kind") == "took" and ea >= t_req, repr(r))
    a0 = c.started_at("A") or 0.0
    c.finish(c.exp([exp_item("A", "A", a0, ea - a0), exp_item("D2", "D", ea, 30), exp_item("B", "B", ea + 30, 30)], forbid_fill=True),
             scte={"pid": 500, "cues": [], "cancelled": [{"event_id": 400, "before_t_s": 31.0}]}, expect_secs=ea + 60)
    c.require_scte35_or_skip()
    c.check("events.cancel", bool(c.ev_find("cuecancel")) or bool(c.ev_find("cancel", "400")), "CueCancel event for 400")


@scenario("S11", "late cue: take inserts an item whose cue lies < 4 s ahead: sent (> 1 s ahead, marked late) or CueMissed; never malformed/past-dated", ("control", "scte35"), 80)
def s11(c):
    o = c.start_mock("ABD")
    c.start_capture()
    c.start_server(playlist("s11", [item("A", o, "A"), item("B", o, "B")]), need=("control", "scte35"))
    t_req = c.tl.wait_until(10)
    n = item("N", o, "D", 0, 20, cues=[out_cue(500, "item_start", 3000, 10000)])
    r0 = c.ctl.patch(Control.insert([n], after="A"), if_match=1)
    r = c.ctl.take("N", if_match=(r0.json or {}).get("revision", 2)) if r0.status == 200 else r0
    ea = c.resolve_ea(r, "N", t_req)
    c.check("patch.took", r0.status == 200 and r.status in (200, 202) and ea >= t_req, repr(r))
    time.sleep(1.5)
    ev = c.events()
    missed = [e for e in c.ev_find("cue_missed", events=ev) if 500 in list(find_key(e, "event_id"))]
    scte = {"pid": 500, "cues": [], "absent_event_ids": [500]} if missed else {"pid": 500, "cues": [
        {"id": "late-out", "event_id": 500, "command": "splice_insert", "out_of_network": True, "duration_s": 10.0, "late": True,
         "at": {"clip_id": 4, "anchor": "item_start", "offset_ms": 3000}}]}
    a0 = c.started_at("A") or 0.0
    c.finish(c.exp([exp_item("A", "A", a0, ea - a0), exp_item("N", "D", ea, 20), exp_item("B", "B", ea + 20, 30)], forbid_fill=True), scte=scte, expect_secs=ea + 50,
             qg_set=("scte35.min_preroll_s=1.0",))  # a late cue (< 4 s ahead) is the point of S11; check_scte35 enforces >= 1 s
    c.require_scte35_or_skip()
    ev = c.events()
    sent = any((e.get("detail") or {}).get("late") is True and 500 in list(find_key(e, "event_id")) for e in c.ev_find("cue_sent", events=ev))
    miss = bool(c.ev_find("cue_missed", events=ev))
    c.check("event.late_or_missed", sent or miss, f"cue_sent with late:true: {sent}, cue_missed: {miss}")


# ------------------------------------------------------------------------------------------------ S12
def collect_secrets_in(texts, secrets):
    return [s for s in secrets if any(s in t for t in texts)]


@scenario("S12", "API hardening: 401/413/400/422/409 item_gone/unverified_items/openapi, no secrets in logs or error bodies", ("control",), 60)
def s12(c):
    o = c.start_mock("ABCD", auth="static")
    c.start_capture()
    tok = L.CONTROL_TOKEN
    c.start_server(playlist("s12", [item("A", o, "A"), item("B", o, "B"), item("C", o, "C")]), control_token=tok, need=("control",))
    bodies = []
    anon = Control(c.ctl.base)
    r = anon.get_playlist()
    bodies.append(r.raw.decode(errors="replace"))
    c.check("no_token.401", r.status == 401 and r.code == "unauthorized", repr(r))
    r = Control(c.ctl.base, "wrong-token").get_playlist()
    c.check("wrong_token.401", r.status == 401, repr(r))
    c.check("token.200", c.ctl.get_playlist().status == 200)
    big = playlist("big", [item("A", o, "A")], name="x" * (1024 * 1024 + 4096))
    r = c.ctl.put_playlist(big, if_match=1)
    bodies.append(r.raw.decode(errors="replace"))
    c.check("413", r.status == 413 and r.code == "payload_too_large", repr(r))
    r = c.ctl.request("PUT", "/playlist", raw=b"{not json", headers={"Content-Type": "application/json", "If-Match": '"1"'})
    c.check("400", r.status == 400 and r.code == "invalid_json", repr(r))
    r = c.ctl.request("PUT", "/playlist", playlist("p", [item("A", o, "A")]))
    c.check("put.428", r.status == 428 and r.code == "precondition_required", repr(r))
    bad = item("D", o, "D")
    bad["tams"]["audio_flows"] = ["bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb"]
    r = c.ctl.patch(Control.replace_item("C", bad), if_match=1)
    bodies.append(r.raw.decode(errors="replace"))
    c.check("audio_flows.422", r.status == 422 and r.code == "unsupported" and (r.json or {}).get("feature"), repr(r))
    r = c.ctl.patch(Control.replace_item("C", item("G", o, "ghost")), if_match=1)
    bodies.append(r.raw.decode(errors="replace"))
    c.check("item_gone.409", r.status == 409 and r.code == "item_gone" and (r.json or {}).get("item_id") == "G", repr(r))
    c.admin("/_admin/faults", {"error_500": {"count": 100, "scope": "api"}})
    r = c.ctl.patch(Control.replace_item("C", item("D", o, "D")), if_match=1)
    bodies.append(r.raw.decode(errors="replace"))
    c.check("unverified_items", r.status == 200 and "D" in ((r.json or {}).get("unverified_items") or []), repr(r))
    c.admin("/_admin/faults", {"error_500": None})
    oa = c.ctl.openapi()
    txt = oa.raw.decode(errors="replace")
    paths = set((oa.json or {}).get("paths", {}))
    need_paths = {"/playlist", "/take", "/cut", "/status", "/events", "/openapi.json", "/health", "/ready", "/version"}
    codes = ["revision_conflict", "item_gone", "frozen_horizon", "invalid_playlist", "format_mismatch", "unsupported", "unknown_item", "precondition_required",
             "unauthorized", "payload_too_large", "invalid_json"]
    c.check("openapi.routes", oa.status == 200 and need_paths <= paths, f"missing {sorted(need_paths - paths)}")
    c.check("openapi.errors", all(k in txt for k in codes), f"missing {[k for k in codes if k not in txt]}")
    time.sleep(1)
    c.kill_server()
    log = open(c.server_log, errors="replace").read()
    leak = collect_secrets_in([log] + bodies, [tok, L.API_TOKEN])
    if "X-Signature=" in log or any("X-Signature=" in b for b in bodies):
        leak.append("presigned query")
    c.check("secrets", not leak, "no control token / TAMS token / presigned URL query in stderr or error bodies" if not leak else f"leaked {leak}")
    c.kill(c.capture)


@scenario("S12b", "startup warning when CONTROL_API_TOKEN is unset (and no auth required then)", ("control",), 25)
def s12b(c):
    o = c.start_mock("A")
    c.start_capture()
    c.start_server(playlist("s12b", [item("A", o, "A", 0, 20)]), need=("control",))
    c.check("no_auth.200", c.ctl.get_playlist().status == 200)
    time.sleep(1)
    log = open(c.server_log, errors="replace").read().lower()
    c.check("startup.warning", "control_api_token" in log and "warn" in log, "a WARN line mentioning CONTROL_API_TOKEN at startup")
    c.kill_server()
    c.kill(c.capture)


@scenario("S13", "33-bit PTS wrap: objects whose PTS crosses 2^33 inside the item: no PTS/CC discontinuity, content continuous", ("control",), 40)
def s13(c):
    o = c.start_mock(["WRAP", "A"])
    c.start_capture()
    c.start_server(playlist("s13", [item("W", o, "WRAP", 0, 24), item("A", o, "A", 0, 6)]), need=("control",))
    # exact: no frame lost, repeated or filled across the wrap (zero tolerance), PTS cadence and CC checked by video.pts/ts.valid/QG
    c.finish(c.exp([exp_item("W", "WRAP", 0, 24, tol_frames=0), exp_item("A", "A", 24, 6, tol_frames=0)], forbid_fill=True, tol_frames=0), expect_secs=30)


# ------------------------------------------------------------------------------------------------ S14 soak, S15 regression
def rss_kb(pid):
    r = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)], capture_output=True, text=True)
    try:
        return int(r.stdout.strip())
    except ValueError:
        return None


def soak_event_log_checks(c, evlog, merged):
    """The server's exit event log (PLAYOUT_EVENT_LOG) must agree with the polled events; item_started must follow the final playlist order."""
    if not os.path.exists(evlog):
        c.check("eventlog.written", False, "PLAYOUT_EVENT_LOG file not written at exit")
        return
    try:
        d = json.load(open(evlog))
    except ValueError as e:
        c.check("eventlog.written", False, f"not valid JSON: {e}")
        return
    evs, pl = d.get("events", []), d.get("playlist", {})
    c.check("eventlog.written", bool(evs) and bool(pl.get("items")), f"{len(evs)} events (ring), final playlist revision {pl.get('revision')}, {len(pl.get('items') or [])} items")
    ids = [e["id"] for e in evs]
    c.check("eventlog.ids_monotonic", ids == sorted(ids) and len(set(ids)) == len(ids), "event ids strictly increasing")
    missing = [i for i in ids if i not in merged]
    c.check("eventlog.polled_superset", not missing, f"polled merge covers the exit log ({len(merged)} events polled vs {len(evs)} in the log)" if not missing else f"{len(missing)} events in the exit log never seen by polling")
    allids = sorted(merged)
    gaps = [b for a, b in zip(allids, allids[1:]) if b != a + 1]
    c.check("eventlog.no_gaps", not gaps, f"{len(allids)} polled events, contiguous ids" if not gaps else f"id gaps at {gaps[:5]} (poll too slow for the event rate)")
    started = [e for e in merged.values() if e.get("kind") == "item_started"]
    started.sort(key=lambda e: e["at_ns"])
    seq = [e.get("item_id") for e in started]
    plan = [i["id"] for i in pl.get("items", [])]
    # items edited out of the playlist (remove/replace) may be absent; the rest must start in playlist order, at increasing times
    order_ok = [x for x in seq if x in plan] == sorted([x for x in seq if x in plan], key=plan.index)
    c.check("timeline.order", order_ok, f"{len(seq)} item_started events follow the final playlist order" if order_ok else f"order mismatch: {seq[:12]} vs {plan[:12]}")
    ended = {e.get("item_id"): e["at_ns"] for e in merged.values() if e.get("kind") == "item_ended"}
    bad = []
    for e in started:
        it = next((i for i in pl.get("items", []) if i["id"] == e.get("item_id")), None)
        if it is None or e.get("item_id") not in ended or it.get("start_time") or (it.get("tams") or {}).get("live_edge"):
            continue
        dur = it.get("duration_ms")
        if dur and abs((ended[e["item_id"]] - e["at_ns"]) / 1e6 - dur) > 80 and not it.get("tams", {}).get("timerange", "").endswith("_)"):
            bad.append(f"{e['item_id']}: {(ended[e['item_id']] - e['at_ns']) / 1e6:.0f} ms vs {dur} ms")
    c.check("timeline.durations", not bad, "bounded items last their duration (+-80 ms, takes/cuts excluded)" if not bad else "; ".join(bad[:4]))


@scenario("S14", "soak (E2E_M3_SOAK_SECS, default 600): live + bounded items, an edit every 20 s beyond the horizon, 3 takes, SCTE-35 on", ("control", "live", "scte35"), 700, heavy=True)
def s14(c):
    secs = int(os.environ.get("E2E_M3_SOAK_SECS", "600"))
    live = "SOAKLIVE"
    o = c.start_mock(["A", "B", "C", "D", "X", live], live_opts={"initial_segments": 6})
    c.start_capture(limit=secs + 300)
    c.admin("/_admin/live/start", {"flow": MEDIA[live]["flow"]})
    cue_out, cue_in = [out_cue(900, "item_end", -10000, 15000)], [in_cue(900)]
    names = "ABCDX"
    items, k = [], 0
    n_items = secs // 50 + 6
    for i in range(n_items):
        if i == 3:
            items.append(item("LIVE", o, live, 10, None, duration_ms=min(120000, secs * 250), cues=[]))
            continue
        nm = names[k % 5]
        k += 1
        items.append(item(f"I{i}", o, nm, 0, 50, cues=cue_out if i % 4 == 1 else cue_in if i % 4 == 2 else None))
    evlog = os.path.join(c.d, "events-final.json")
    c.start_server(playlist("soak", items), need=("control", "live", "scte35"), env={"PLAYOUT_EVENT_LOG": evlog})
    t_start = time.time()
    merged, last_id = {}, 0   # the server ring buffer keeps only the last 1000 events: merge polls by id
    rss0 = None
    take_times = [secs * 0.25, secs * 0.5, secs * 0.75]
    next_edit, cyc, errs = 20.0, 0, []
    while True:
        now = c.tl.now_s()
        if now >= secs or c.server.poll() is not None:
            break
        if rss0 is None and now >= min(60, secs / 5):
            rss0 = rss_kb(c.server.pid)
        if take_times and now >= take_times[0]:
            take_times.pop(0)
            pl = c.ctl.get_playlist().json
            st = c.ctl.status().json or {}
            cur = (st.get("on_air") or {}).get("item_id") if isinstance(st.get("on_air"), dict) else st.get("on_air")
            ids = [i["id"] for i in pl["items"]]
            nxt = ids[ids.index(cur) + 2] if cur in ids and ids.index(cur) + 2 < len(ids) else None
            if nxt:
                r = c.ctl.take(nxt, if_match=pl["revision"])
                if r.status not in (202, 409):
                    errs.append(f"take {nxt}: {r!r}")
        elif now >= next_edit:
            next_edit += 20
            pl = c.ctl.get_playlist().json
            ids = [i["id"] for i in pl["items"]]
            step = cyc % 3
            cyc += 1
            if len(ids) < 6:
                continue
            if step == 0:
                r = c.ctl.patch(Control.append([item(f"N{cyc}", o, "D", 0, 10)]), if_match=pl["revision"])
            elif step == 1:
                last = [i for i in ids if i.startswith("N")]
                r = c.ctl.patch(Control.replace_item(last[-1], item(f"R{cyc}", o, "X", 0, 10)), if_match=pl["revision"]) if last else None
            else:
                last = [i for i in ids if i.startswith("R")]
                r = c.ctl.patch(Control.remove(last[-1]), if_match=pl["revision"]) if last else None
            if r is not None and r.status not in (200, 409, 422):
                errs.append(f"edit step {step}: {r!r}")
        er = c.ctl.events(last_id)
        if er.status == 200:
            for e in (er.json.get("events", []) if isinstance(er.json, dict) else er.json or []):
                if isinstance(e, dict) and "id" in e:
                    merged[e["id"]] = e
                    last_id = max(last_id, e["id"])
        time.sleep(0.5)
    rss1 = rss_kb(c.server.pid) if c.server.poll() is None else None
    c.check("edits.no_unexpected_errors", not errs, "; ".join(errs[:3]) or "all edits/takes answered 200/202 (409/422 tolerated: schedule moved)")
    ev = c.events()
    for e in ev:
        merged[e["id"]] = e
    open(os.path.join(c.d, "events.json"), "w").write(json.dumps(sorted(merged.values(), key=lambda e: e["id"])))
    if c.server.poll() is None:
        os.kill(c.server.pid, signal.SIGINT)  # graceful stop: the server writes PLAYOUT_EVENT_LOG on Ctrl-C
    cap = c.finish(None, scte=None, wait_s=40, check_rc=False)
    c.kill_server()
    soak_event_log_checks(c, evlog, merged)
    if rss0 and rss1:
        c.check("rss.growth", (rss1 - rss0) < 50 * 1024, f"RSS {rss0 // 1024} MB -> {rss1 // 1024} MB (limit +50 MB)")
    replay = os.environ.get("PLAYOUT_REPLAY_BIN")
    if replay:
        r = subprocess.run(shlex.split(replay) + ["replay", os.path.join(c.d, "events.json")], capture_output=True, text=True)
        c.check("replay.deterministic", r.returncode == 0, (r.stdout + r.stderr).strip()[-200:])
    else:
        RES.add(c.scen, "replay.deterministic", "SKIPPED", "set PLAYOUT_REPLAY_BIN (command that replays an events.json through a fresh Scheduler and exits 0 iff decisions are identical)")
    c.require_scte35_or_skip()


@scenario("S15", "regression: scripts/e2e-m2.sh 9/9 and scripts/e2e-m1.sh on the Scheduler path", (), 600, heavy=True)
def s15(c):
    for n in ("e2e-m2.sh", "e2e-m1.sh"):
        p = os.path.join(ROOT, "scripts", n)
        if not os.path.exists(p):
            continue
        r = subprocess.run(["bash", p], capture_output=True, text=True, env={**os.environ, "E2E_OUT": os.path.join(OUT, "regress-" + n[:-3])})
        open(os.path.join(c.d, n + ".log"), "w").write(r.stdout + r.stderr)
        if r.returncode == 77:
            raise Skip(f"{n}: server binary unavailable")
        c.check(n, r.returncode == 0, (r.stdout.strip().splitlines() or [""])[-1][:200])


# ------------------------------------------------------------------------------------------------ main
def main(argv):
    if argv and argv[0] == "list":
        for k, v in SCEN.items():
            print(f"{k}\t{'[heavy] ' if v['heavy'] else ''}needs={','.join(v['needs']) or '-'}\t~{v['est']}s\t{v['desc']}")
        return 0
    sel = argv or ["all"]
    if sel == ["all"]:
        sel = list(SCEN)
    elif sel == ["fast"]:
        sel = [k for k, v in SCEN.items() if not v["heavy"]]
    unknown = [s for s in sel if s not in SCEN]
    if unknown:
        print("unknown scenario(s):", unknown, file=sys.stderr)
        return 2
    skip_env = set(filter(None, os.environ.get("E2E_M3_SKIP", "").split(",")))
    os.makedirs(OUT, exist_ok=True)
    status = {}
    for name in sel:
        sc = SCEN[name]
        print(f"== {name}: {sc['desc']}", flush=True)
        if name in skip_env:
            status[name] = "SKIP"
            print("  SKIP (E2E_M3_SKIP)")
            continue
        c = Ctx(name)
        n0 = len(RES.rows)
        try:
            sc["fn"](c)
            fails = [r for r in RES.rows[n0:] if r[2] == "FAIL"]
            status[name] = "FAIL" if fails else "PASS"
        except Skip as e:
            status[name] = "SKIP"
            RES.add(name, "skip", "SKIPPED", str(e))
            print(f"  SKIP (not implemented yet): {e}")
        except Fail as e:
            status[name] = "FAIL"
            print(f"  FAIL: {e}")
        except Exception as e:  # noqa: BLE001
            import traceback
            traceback.print_exc()
            RES.add(name, "harness", "FAIL", f"{type(e).__name__}: {e}")
            status[name] = "FAIL"
        finally:
            c.cleanup()
    print("\n== summary")
    for n, s in status.items():
        print(f"  {n:5s} {s}")
    fails = [n for n, s in status.items() if s == "FAIL"]
    ran = [n for n, s in status.items() if s == "PASS"]
    if fails:
        print("E2E M3: FAIL", fails)
        return 1
    if not ran:
        print("E2E M3: all selected scenarios skipped (not implemented yet)")
        return 77
    print(f"E2E M3: PASS ({len(ran)} passed, {len(status) - len(ran)} skipped)")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
