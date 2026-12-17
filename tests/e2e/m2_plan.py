#!/usr/bin/env python3
"""Scenario planner / verifier for scripts/e2e-m2.sh (stdlib only; run with `python3 -I`).

  m2_plan.py media DIR [--secs 14]                 make the 3 barcode clips (ids 1..3, tones 440/660/880 Hz, red/green/blue)
                                                   and split them into 2 s TS segments (DIR/flow1..3, epochs 1000/5000/9000 s)
  m2_plan.py plan SCENARIO DIR OUT                 write OUT/{mock.json,playlist.json,expect.json,scenario.env}
  m2_plan.py verify SCENARIO OUT SERVERLOG         check the mock's request log/stats (hygiene, retries, failover) + secrets in logs
  m2_plan.py list                                  scenario names

Scenario definitions live in SCENARIOS below, together with what each one expects of the server.
"""
import json
import os
import re
import socket
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "..", "mock_tams"))
from taitime import NS, fmt_ts  # noqa: E402

FRAME_NS = NS // 25
CLIPS = [  # id, freq, pattern, epoch_s, flow uuid
    {"id": 1, "freq": 440, "pattern": "red", "epoch": 1000, "flow": "11111111-1111-4111-8111-111111111111"},
    {"id": 2, "freq": 660, "pattern": "green", "epoch": 5000, "flow": "33333333-3333-4333-8333-333333333333"},
    {"id": 3, "freq": 880, "pattern": "blue", "epoch": 9000, "flow": "55555555-5555-4555-8555-555555555555"},
]
GHOST = "99999999-9999-4999-8999-999999999999"
# playlist trims in clip frames [in, out): deliberately mid-segment (segments are 50 frames = 2 s)
TRIMS = {1: (26, 187), 2: (55, 175), 3: (10, 160)}
API_TOKEN = "e2e-static-api-token-0001"
PAT = "e2e-pat-0001-not-a-real-token"

# name: description, auth mode, mock faults, presign overrides, order of clip ids (0 = ghost flow), expectation tweaks, mid-run action
SCENARIOS = {
    "basic": dict(desc="3 items, open gateway, paged listings, mid-segment trims; everything must match the playlist exactly"),
    "static-token": dict(desc="Authorization: Bearer <API_TOKEN>; presigned objects must be fetched without credentials", auth="static"),
    "osc-flaky": dict(desc="osc mode: PAT -> /servicetoken (first 2 calls 503) -> SAT as Authorization: Bearer", auth="osc",
                      faults={"token_service_fail_first": 2}),
    "osc-revoke": dict(desc="osc mode; all SATs revoked 9 s into the run (next gateway call 401 => drop SAT, re-mint, retry once)",
                       auth="osc", midrun=("revoke", 9)),
    "deleted-segment": dict(desc="segment 2 of item 2's flow is deleted (object 404) mid-item: stream continues, 50 frames of fill, "
                                 "timeline preserved, item 3 follows on time", faults={"deleted_segments": {CLIPS[1]["flow"]: [2]}},
                            missing={2: [100, 150]}),
    "flow-404": dict(desc="item 2 references a flow the gateway does not know: skipped, stream continues with items 1, 3, 4",
                     order=[1, 0, 2, 3]),
    "expired-url": dict(desc="presigned URLs expire after 4 s and the first listing hands out already-expired URLs: the server must "
                             "re-list and refetch; output identical to basic", presign={"ttl_s": 4}, faults={"expired_urls": 1}),
    "transient-500": dict(desc="gateway answers the first 2 API calls with 500: retry, no data loss",
                          faults={"error_500": {"count": 2, "scope": "api"}}),
    "mirror-failover": dict(desc="two get_urls per segment, the first one down (503): the second must be used",
                            presign={"mirror": True}, faults={"primary_url_down": True}),
}
DEFAULT_ORDER = [1, 2, 3]


def free_port():
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    p = s.getsockname()[1]
    s.close()
    return p


def cmd_media(d, secs):
    import segmenter
    for c in CLIPS:
        clip = os.path.join(d, f"clip{c['id']}.mp4")
        fd = os.path.join(d, f"flow{c['id']}")
        if not os.path.exists(os.path.join(fd, "manifest.json")):
            if not os.path.exists(clip):
                subprocess.run([sys.executable, "-I", os.path.join(HERE, "make_m2_clip.py"), clip, "--id", str(c["id"]), "--secs", str(secs),
                                "--freq", str(c["freq"]), "--pattern", c["pattern"], "--label", f"CLIP {c['id']}  {c['freq']} Hz"], check=True)
            segmenter.split_clip(clip, fd, 2.0, c["epoch"])
        print("media ready:", fd)


def cmd_plan(name, media, out):
    sc = SCENARIOS[name]
    os.makedirs(out, exist_ok=True)
    port = free_port()
    origin = f"http://127.0.0.1:{port}"
    auth = sc.get("auth", "none")
    cfg = {"host": "127.0.0.1", "port": port, "default_limit": 3,
           "auth": {"mode": auth, "api_token": API_TOKEN, "pat": PAT, "service_id": "tams", "sat_ttl_s": 3600},
           "presign": {"ttl_s": 300, **sc.get("presign", {})},
           "flows": [{"id": c["flow"], "label": f"e2e clip {c['id']}", "segments_dir": os.path.join(media, f"flow{c['id']}"),
                      "epoch_s": c["epoch"]} for c in CLIPS],
           "faults": sc.get("faults", {})}
    json.dump(cfg, open(os.path.join(out, "mock.json"), "w"), indent=1)
    items, exp_items, order = [], [], sc.get("order", DEFAULT_ORDER)
    for k, cid in enumerate(order, 1):
        if cid == 0:
            items.append({"id": f"item-{k}", "title": "ghost (flow 404)", "tams": {
                "store": origin, "flow_id": GHOST, "audio_flows": [], "timerange": f"[{fmt_ts(1000 * NS)}_{fmt_ts(1006 * NS)})"}})
            continue
        c = CLIPS[cid - 1]
        a, b = TRIMS[cid]
        tr = f"[{fmt_ts(c['epoch'] * NS + a * FRAME_NS)}_{fmt_ts(c['epoch'] * NS + b * FRAME_NS)})"
        items.append({"id": f"item-{k}", "title": f"clip {cid} {a}..{b}", "tams": {
            "store": origin, "flow_id": c["flow"], "audio_flows": [], "timerange": tr}})
        e = {"id": f"item-{k}", "clip_id": cid, "freq": c["freq"], "in_frame": a, "out_frame": b}
        if cid in sc.get("missing", {}):
            e["missing"] = sc["missing"][cid]
        exp_items.append(e)
    json.dump({"id": f"e2e-m2-{name}", "revision": 1, "name": name, "loop": False, "items": items},
              open(os.path.join(out, "playlist.json"), "w"), indent=1)
    exp = {"fps": 25, "trim_tol_frames": 0, "total_tol_frames": 1, "fill_tol_frames": 3, "fill_policy": "fill",
           "allow_lead_fill_frames": 0, "av_tol_ms": 80, "items": exp_items}
    for k, v in (("trim_tol_frames", "E2E_TRIM_TOL_FRAMES"), ("fill_tol_frames", "E2E_FILL_TOL_FRAMES"),
                 ("total_tol_frames", "E2E_TOTAL_TOL_FRAMES"), ("allow_lead_fill_frames", "E2E_ALLOW_LEAD_FILL_FRAMES")):
        if os.environ.get(v):
            exp[k] = int(os.environ[v])
    if os.environ.get("E2E_FILL_POLICY"):  # fill (default: timeline preserved) | skip (frames of the lost segment dropped)
        exp["fill_policy"] = os.environ["E2E_FILL_POLICY"]
    json.dump(exp, open(os.path.join(out, "expect.json"), "w"), indent=1)
    total = sum(e["out_frame"] - e["in_frame"] for e in exp_items)
    if exp["fill_policy"] == "skip":
        total -= sum(e["missing"][1] - e["missing"][0] for e in exp_items if "missing" in e)
    mid = sc.get("midrun")
    env = {"ORIGIN": origin, "PORT": port, "AUTH_MODE": auth, "API_TOKEN": API_TOKEN if auth == "static" else "",
           "PAT": PAT if auth == "osc" else "", "TOKEN_URL": origin + "/servicetoken" if auth == "osc" else "",
           "EXPECT_FRAMES": total, "EXPECT_SECS": f"{total / 25:.2f}", "MIDRUN": f"{mid[0]}@{mid[1]}" if mid else "",
           "DESC": sc["desc"]}
    with open(os.path.join(out, "scenario.env"), "w") as fh:
        for k, v in env.items():
            fh.write(f"{k}={json.dumps(str(v))}\n")


def cmd_verify(name, out, serverlog):
    sc = SCENARIOS[name]
    import urllib.request
    cfg = json.load(open(os.path.join(out, "mock.json")))
    base = f"http://127.0.0.1:{cfg['port']}"
    try:
        stats = json.load(urllib.request.urlopen(base + "/_admin/stats", timeout=5))
        reqs = json.load(urllib.request.urlopen(base + "/_admin/requests", timeout=5))
    except Exception as e:  # noqa: BLE001
        print(f"FAIL mock.stats: cannot read mock admin API ({e})")
        return 1
    json.dump({"stats": stats, "requests": reqs}, open(os.path.join(out, "mock_stats.json"), "w"), indent=1)
    bad = 0

    def res(level, cid, msg):
        nonlocal bad
        print(f"[{level}] {cid}: {msg}")
        if level == "FAIL":
            bad += 1

    res("FAIL" if stats["credentials_to_foreign_origin"] else "PASS", "hygiene.origin",
        f"credentials sent to a foreign origin: {stats['credentials_to_foreign_origin']}")
    res("FAIL" if stats["presigned_with_auth_header"] else "PASS", "hygiene.presigned",
        f"presigned object requests carrying Authorization/x-jwt: {stats['presigned_with_auth_header']} (must be 0)")
    if sc.get("auth", "none") == "none":
        n = sum(1 for r in reqs if r["kind"] == "api" and r["auth"] != "none")
        res("FAIL" if n else "PASS", "auth.none", f"{n} unexpected authenticated API requests")
    if sc.get("auth") == "static":
        res("PASS" if stats["gateway_401"] == 0 else "WARN", "auth.static", f"gateway 401s: {stats['gateway_401']} (client should send the token on the first call)")
    if sc.get("auth") == "osc":
        res("PASS" if stats["token_mints"] >= 1 else "FAIL", "auth.osc.mint", f"SATs minted: {stats['token_mints']}, token service failures survived: {stats['token_failures']}")
        res("PASS" if not any(r["kind"] == "api" and "x-pat-jwt" in r["auth"] for r in reqs) else "FAIL", "auth.osc.pat_scope",
            "PAT (x-pat-jwt) is only ever sent to the token service")
        if "token_service_fail_first" in sc.get("faults", {}):
            res("PASS" if stats["token_failures"] >= 2 else "WARN", "auth.osc.retry", f"token service failures seen {stats['token_failures']} of 2 injected")
        if sc.get("midrun"):
            res("PASS" if stats["token_mints"] >= 2 else "WARN", "auth.osc.refresh",
                f"mints={stats['token_mints']}; >= 2 proves the SAT was re-minted after revocation (WARN if the server resolved every item before t=9 s)")
    if name == "expired-url":
        res("PASS" if stats["presigned_403_expired"] > 0 else "WARN", "presign.expired",
            f"expired-URL 403s served: {stats['presigned_403_expired']} (0 = the scenario did not exercise expiry)")
        res("PASS" if stats["listings"] > 8 else "WARN", "presign.relist", f"listing requests: {stats['listings']} (refresh = more listings than one per item)")
    if name == "mirror-failover":
        n = sum(1 for r in reqs if r["path"].startswith("/mirror/") and r["status"] in (200, 206))
        res("PASS" if n else "FAIL", "failover.mirror", f"objects served from the second get_url: {n}")
    if name == "deleted-segment":
        n = sum(1 for r in reqs if r["kind"] == "object" and r["status"] == 404)
        res("PASS" if n else "WARN", "deleted.requested", f"object 404s observed: {n}")
    if name == "flow-404":
        n = sum(1 for r in reqs if r["kind"] == "api" and GHOST in r["path"] and r["status"] == 404)
        res("PASS" if n else "WARN", "flow404.requested", f"GET of the unknown flow answered 404 {n}x")
    if name == "transient-500":
        n = sum(1 for r in reqs if r["status"] == 500)
        res("PASS" if n >= 2 else "WARN", "retry.500", f"injected 500s served: {n}")
    # secrets in the server log
    try:
        log = open(serverlog, errors="replace").read()
    except OSError:
        log = ""
    leaks = [w for w in (API_TOKEN, PAT) if w in log]
    if re.search(r"eyJ[A-Za-z0-9_-]{16,}\.", log):
        leaks.append("<SAT/JWT>")
    res("FAIL" if leaks else "PASS", "secrets.log", "no credentials in the server log" if not leaks else f"credentials found in the server log: {leaks}")
    res("WARN" if "X-Signature=" in log else "PASS", "secrets.presign", "presigned URL signatures appear in the server log" if "X-Signature=" in log else "no presigned signatures in the log")
    return 1 if bad else 0


def main():
    a = sys.argv[1:]
    if not a:
        print(__doc__)
        return 2
    if a[0] == "media":
        cmd_media(a[1], int(a[a.index("--secs") + 1]) if "--secs" in a else 14)
    elif a[0] == "plan":
        cmd_plan(a[1], a[2], a[3])
    elif a[0] == "verify":
        return cmd_verify(a[1], a[2], a[3])
    elif a[0] == "list":
        for k, v in SCENARIOS.items():
            print(f"{k}\t{v['desc']}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
