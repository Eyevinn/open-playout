#!/usr/bin/env python3
"""Harness self-test for M4 QA tooling (no product needed): coturn harness + whep-client + mock WHEP server + check_m4_output.
Covers: static/REST creds over TCP relay-only, real-TLS turns via the client shim (good CA ok, wrong CA fails without fallback),
token + trickle (credentials only in the POST response), churn. Skips the host-candidate case when UDP on the LAN address is blocked.
"""
import json
import os
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import check_m4_output as chk  # noqa: E402
import m4_run as R  # noqa: E402

FAILS = []


def ok(name, cond, detail=""):
    print(f"  [{'PASS' if cond else 'FAIL'}] {name} {detail}")
    if not cond:
        FAILS.append(name)


def view(url, *args, timeout=90):
    p = subprocess.run([R.CLIENT, "view", "--url", url, *args], capture_output=True, text=True, timeout=timeout)
    try:
        return p.returncode, json.loads(p.stdout)
    except ValueError:
        return p.returncode, {"errors": [p.stderr[-200:]]}


def mock(port, turn, *extra, secret=True):
    cmd = [R.CLIENT, "mock-server", "--port", str(port), "--policy", "relay", "--turn-url", turn["TURN_URL_TCP"], *extra]
    cmd += ["--turn-secret", turn["TURN_SECRET"]] if secret else ["--turn-user", turn["TURN_USERNAME"], "--turn-cred", turn["TURN_CREDENTIAL"]]
    p = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    p.stdout.readline()
    return p


def main():
    if not os.path.exists(R.CLIENT):
        print("whep-client not built", file=sys.stderr)
        return 2
    port = R.L.free_port()
    url = f"http://127.0.0.1:{port}"
    for profile, secret in (("both-rest", True), ("both-static", False)):
        t = R.Turn(profile)
        print(f"== {profile}")
        m = mock(port, t, secret=secret)
        try:
            rc, rep = view(url, "--hold", "6", "--policy", "relay", "--expect-pair", "relay")
            res = chk.check(rep, "tcp", min_s=5, max_lat=10**9)
            for i, o, d in res:
                ok(f"{profile}.tcp.{i}", o, d)
            al = t.allocations()
            ok(f"{profile}.coturn_tcp_alloc", al.get("sessions_on_tcp_port", 0) >= 2, str(al))
        finally:
            m.kill()
        if secret:
            m = subprocess.Popen([R.CLIENT, "mock-server", "--port", str(port), "--policy", "relay", "--turn-url", t["TURN_URL_TCP"], "--turn-secret", t["TURN_SECRET"], "--link-url", t["TURN_URL_TLS"], "--hide-server-urls"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
            m.stdout.readline()
            try:
                rc, rep = view(url, "--hold", "6", "--policy", "relay", "--turns-ca", t["TURN_CA_FILE"])
                for i, o, d in chk.check(rep, "tls", min_s=5, max_lat=10**9):
                    ok(f"{profile}.tls.{i}", o, d)
                rc, bad = view(url, "--hold", "3", "--policy", "relay", "--turns-ca", t["TURN_WRONG_CA_FILE"], "--gather-timeout", "3", "--connect-timeout", "5")
                ok(f"{profile}.tls.wrong_ca_fails", rc != 0 and bad.get("connected_ms") is None and not bad.get("local_candidate_types"), f"rc={rc} cands={bad.get('local_candidate_types')}")
            finally:
                m.kill()
        t.stop()
    # token + trickle with credentials only in POST
    t = R.Turn("tcp-rest")
    m = subprocess.Popen([R.CLIENT, "mock-server", "--port", str(port), "--policy", "relay", "--turn-url", t["TURN_URL_TCP"], "--turn-secret", t["TURN_SECRET"], "--token", "tok"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    m.stdout.readline()
    try:
        print("== token + trickle")
        rc, rep = view(url, "--token", "tok", "--trickle", "--hold", "5", "--policy", "relay")
        ok("trickle.ok", rep.get("ok") is True, str(rep.get("errors")))
        ok("trickle.options_no_creds", not rep.get("options", {}).get("link_has_credentials") and rep.get("post", {}).get("link_has_credentials"), "creds only in POST")
        ok("trickle.patches", rep.get("patches") and all(p.get("status") == 204 for p in rep["patches"]), str(rep.get("patches")))
        rc, rep = view(url, "--token", "bad", "--trickle", "--hold", "2")
        ok("token.401", rc != 0 and rep.get("post", {}).get("status") == 401, "")
        print("== churn x3")
        rc, rep = view(url, "--token", "tok", "--trickle", "--hold", "2", "--policy", "relay", "--churn", "3")
        ok("churn.ok", rc == 0 and len(rep.get("sessions", [])) == 3, "")
    finally:
        m.kill()
        t.stop()
    print("M4 harness selftest:", "FAIL " + str(FAILS) if FAILS else "PASS")
    return 1 if FAILS else 0


if __name__ == "__main__":
    sys.exit(main())
