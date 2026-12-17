#!/usr/bin/env python3
"""TEST-ONLY stand-in for `playout-server run` (until the real subcommand exists). Not product code.

    standin_server.py run --playlist FILE --srt-uri URI

Reads the same env as the real server (TAMS_URL, TAMS_AUTH_MODE=static|osc|none, TAMS_API_TOKEN, OSC_ACCESS_TOKEN,
TAMS_OSC_TOKEN_URL) and behaves like the e2e-m2 expectations describe, so the harness (mock TAMS, SRT capture,
analyzers, order/timing checker) can be validated end to end:
  * TAMS client: auth (static bearer; osc SAT minting with 5 x 0.8 s retry, 401 -> re-mint once, Authorization header),
    GET flow (404 => item skipped), paged segment listing (`Link` followed only on the same origin),
    include_object_timerange, presigned objects fetched with NO credentials and failover across get_urls,
    403 (expired URL) => re-list and retry, 404 object / transient 5xx handling, truncated listing => hole filled.
  * Composition: exact trim of the first/last segment on object time, black + silence for unavailable spans,
    one continuous encode (x264 GOP 50, CBR 4 Mbit/s, AAC 128k, CBR mux), paced to real time, SRT caller via
    srt-live-transmit. Exit 0 after the last item.
Credentials are never logged.
"""
import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "mock_tams"))
from taitime import NS, TimeRange, fmt_ts, parse_ts  # noqa: E402

FRAME_NS = NS // 25


def log(*a):
    print("[standin]", *a, file=sys.stderr, flush=True)


class Tams:
    def __init__(self, base, mode, api_token, pat, token_url):
        self.base = base.rstrip("/")
        self.origin = urllib.parse.urlparse(self.base)
        self.mode, self.api_token, self.pat, self.token_url = mode, api_token, pat, token_url
        self.sat, self.sat_exp = None, 0

    def _mint(self):
        last = None
        for i in range(5):
            req = urllib.request.Request(self.token_url, data=json.dumps({"serviceId": "tams"}).encode(), method="POST",
                                         headers={"x-pat-jwt": f"Bearer {self.pat}", "Content-Type": "application/json"})
            try:
                with urllib.request.urlopen(req, timeout=10) as r:
                    d = json.load(r)
                self.sat, self.sat_exp = d["token"], d["expiry"]
                log("minted SAT (expiry", d["expiry"], ")")
                return
            except urllib.error.HTTPError as e:
                last = e.code
            except Exception as e:  # noqa: BLE001
                last = repr(e)
            log(f"token service attempt {i + 1}/5 failed ({last}); retrying")
            time.sleep(0.8)
        raise RuntimeError(f"token service unavailable: {last}")

    def _auth(self):
        if self.mode == "static" and self.api_token:
            return {"Authorization": f"Bearer {self.api_token}"}
        if self.mode == "osc":
            if not self.sat or time.time() > self.sat_exp - 5:
                self._mint()
            return {"Authorization": f"Bearer {self.sat}"}
        return {}

    def get(self, url, retries=3):
        """JSON GET on the gateway origin only. Returns (json, headers)."""
        u = urllib.parse.urlparse(url)
        if (u.scheme, u.netloc) != (self.origin.scheme, self.origin.netloc):
            raise RuntimeError("refusing cross-origin URL for a credentialed request")
        reauthed = False
        for i in range(retries + 1):
            req = urllib.request.Request(url, headers=self._auth())
            try:
                with urllib.request.urlopen(req, timeout=15) as r:
                    return json.load(r), r.headers
            except urllib.error.HTTPError as e:
                if e.code == 401 and self.mode == "osc" and not reauthed:
                    log("401 from gateway: dropping cached SAT and retrying once")
                    self.sat, reauthed = None, True
                    continue
                if e.code >= 500 and i < retries:
                    log(f"gateway {e.code} on {u.path}; retry {i + 1}")
                    time.sleep(0.3)
                    continue
                raise

    def flow(self, fid):
        return self.get(f"{self.base}/flows/{fid}")[0]

    def segments(self, fid, a_ns, b_ns):
        q = urllib.parse.urlencode({"timerange": f"[{fmt_ts(a_ns)}_{fmt_ts(b_ns)})", "include_object_timerange": "true"})
        url, out = f"{self.base}/flows/{fid}/segments?{q}", []
        while url:
            data, h = self.get(url)
            out += data
            url = None
            if h.get("X-Paging-NextKey") or h.get("Link"):
                m = re.search(r'<([^>]+)>\s*;\s*rel="?next"?', h.get("Link", ""))
                if m:
                    url = m.group(1)
                else:
                    url = f"{self.base}/flows/{fid}/segments?{q}&page={urllib.parse.quote(h['X-Paging-NextKey'])}"
        out.sort(key=lambda s: parse_ts(s["timerange"][1:-1].split("_")[0]))
        return out


def fetch_object(tams, fid, seg, dst, a_ns, b_ns):
    """Download with presigned URLs, no credentials. 'missing' on 404, refresh the listing on 403/expiry."""
    for attempt in range(3):
        err = None
        for u in seg["get_urls"]:
            try:
                with urllib.request.urlopen(urllib.request.Request(u["url"]), timeout=20) as r, open(dst, "wb") as fh:
                    shutil.copyfileobj(r, fh)
                return "ok"
            except urllib.error.HTTPError as e:
                err = e.code
                log(f"object {seg['object_id'][:8]} via {u.get('label')}: HTTP {err}")
            except Exception as e:  # noqa: BLE001
                err = repr(e)
        if err == 404:
            return "missing"
        log(f"object fetch failed ({err}); refreshing segment listing")
        fresh = [s for s in tams.segments(fid, a_ns, b_ns) if s["object_id"] == seg["object_id"]]
        if fresh:
            seg = fresh[0]
        time.sleep(0.3)
    return "missing"


def main(argv=None):
    ap = argparse.ArgumentParser()
    ap.add_argument("cmd", choices=["run"])
    ap.add_argument("--playlist", required=True)
    ap.add_argument("--srt-uri", required=True)
    a = ap.parse_args(argv)
    pl = json.load(open(a.playlist))
    env = os.environ
    mode = env.get("TAMS_AUTH_MODE", "static" if env.get("TAMS_API_TOKEN") else "none")
    tams_url = env.get("TAMS_URL") or pl["items"][0]["tams"]["store"]
    tams = Tams(tams_url, mode, env.get("TAMS_API_TOKEN", ""), env.get("OSC_ACCESS_TOKEN", ""), env.get("TAMS_OSC_TOKEN_URL", ""))
    work = tempfile.mkdtemp(prefix="standin_")
    inputs, filt, labels, n, ni = [], [], [], 0, 0

    def add_fill(frames):
        nonlocal n, ni
        d = frames * FRAME_NS / NS
        inputs.extend(["-f", "lavfi", "-t", f"{d:.6f}", "-i", "color=c=black:s=1280x720:r=25",
                       "-f", "lavfi", "-t", f"{d:.6f}", "-i", "anullsrc=r=48000:cl=stereo"])
        filt.append(f"[{ni}:v]format=yuv420p,setsar=1,setpts=PTS-STARTPTS[v{n}]")
        filt.append(f"[{ni + 1}:a]aformat=sample_fmts=fltp:channel_layouts=stereo,asetpts=PTS-STARTPTS[a{n}]")
        labels.append(f"[v{n}][a{n}]")
        n += 1
        ni += 2

    def add_piece(path, oa, ob):
        nonlocal n, ni
        inputs.extend(["-i", path])
        s, e = oa / NS, ob / NS
        filt.append(f"[{ni}:v]trim=start={s - 0.02:.6f}:end={e - 0.02:.6f},setpts=PTS-STARTPTS,format=yuv420p,setsar=1[v{n}]")
        filt.append(f"[{ni}:a]atrim=start={s:.6f}:end={e:.6f},asetpts=PTS-STARTPTS,aresample=48000,"
                    f"aformat=sample_fmts=fltp:channel_layouts=stereo[a{n}]")
        labels.append(f"[v{n}][a{n}]")
        n += 1
        ni += 1

    for item in pl["items"]:
        t = item["tams"]
        iid = item["id"]
        tr = TimeRange.parse(t["timerange"])
        a_ns, b_ns = tr.start, tr.end
        try:
            flow = tams.flow(t["flow_id"])
            ep = flow.get("essence_parameters", {})
            if (ep.get("frame_width"), ep.get("frame_height")) != (1280, 720) or ep.get("frame_rate", {}).get("numerator") != 25:
                log(f"item {iid}: flow format {ep.get('frame_width')}x{ep.get('frame_height')} rejected (ADR 11); skipping")
                continue
            segs = tams.segments(t["flow_id"], a_ns, b_ns)
        except urllib.error.HTTPError as e:
            log(f"item {iid}: flow unavailable (HTTP {e.code}); skipping item, stream continues")
            continue
        except Exception as e:  # noqa: BLE001
            log(f"item {iid}: resolve failed ({e}); skipping item")
            continue
        cur = a_ns
        for s in segs:
            ss, se = (parse_ts(x) for x in s["timerange"][1:-1].split("_"))
            if se <= cur:
                continue
            if ss > cur:
                log(f"item {iid}: hole in listing {fmt_ts(cur)}..{fmt_ts(ss)}; filling")
                add_fill((min(ss, b_ns) - cur) // FRAME_NS)
                cur = min(ss, b_ns)
            ue = min(se, b_ns)
            off = parse_ts(s["ts_offset"])
            p = os.path.join(work, s["object_id"] + ".ts")
            res = fetch_object(tams, t["flow_id"], s, p, ss, se)
            if res == "ok":
                # object time = flow time - ts_offset; ffmpeg filters see time relative to the file's first PTS (object_timerange start)
                o0 = parse_ts(s["object_timerange"][1:-1].split("_")[0])
                add_piece(p, cur - off - o0, ue - off - o0)
            else:
                log(f"item {iid}: segment {s['object_id'][:8]} unavailable; filling {(ue - cur) // FRAME_NS} frames with black/silence")
                add_fill((ue - cur) // FRAME_NS)
            cur = ue
            if cur >= b_ns:
                break
        if cur < b_ns:
            log(f"item {iid}: listing ends short at {fmt_ts(cur)} (truncated?); filling rest")
            add_fill((b_ns - cur) // FRAME_NS)
    if not labels:
        log("nothing to play")
        return 1
    graph = ";".join(filt) + ";" + "".join(labels) + f"concat=n={n}:v=1:a=1[vo][ao]"
    prog = os.path.join(work, "program.ts")
    x264 = "nal-hrd=cbr:force-cfr=1:aud=1:colorprim=bt709:transfer=bt709:colormatrix=bt709"
    mux = ["-f", "mpegts", "-muxrate", "4800000", "-pat_period", "0.1", "-pcr_period", "20",
           "-mpegts_flags", "+resend_headers+pat_pmt_at_frames"]
    cmd = (["ffmpeg", "-hide_banner", "-loglevel", os.environ.get("STANDIN_FFLOG", "error"), "-y"] + inputs + ["-filter_complex", graph, "-map", "[vo]", "-map", "[ao]",
           "-fps_mode", "cfr", "-r", "25", "-c:v", "libx264", "-preset", "veryfast", "-profile:v", "high", "-level", "3.1",
           "-b:v", "4000k", "-minrate", "4000k", "-maxrate", "4000k", "-bufsize", "4000k", "-bf", "0", "-g", "50", "-keyint_min", "50",
           "-sc_threshold", "0", "-pix_fmt", "yuv420p", "-x264-params", x264, "-color_primaries", "bt709", "-color_trc", "bt709",
           "-colorspace", "bt709", "-color_range", "tv", "-c:a", "aac", "-b:a", "128k", "-ar", "48000", "-ac", "2"] + mux + [prog])
    log(f"rendering {n} piece(s)")
    if os.environ.get("STANDIN_DEBUG"):
        log("ffmpeg graph:", graph)
    subprocess.run(cmd, check=True)
    q = 40000 + os.getpid() % 10000
    sp = subprocess.Popen(["srt-live-transmit", "-a:no", "-q", "-c:1316", f"udp://:{q}", a.srt_uri])
    time.sleep(0.5)
    log("on air")
    fp = subprocess.run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-re", "-i", prog, "-c", "copy"] + mux +
                        [f"udp://127.0.0.1:{q}?pkt_size=1316"])
    time.sleep(1.0)
    sp.terminate()
    try:
        sp.wait(5)
    except subprocess.TimeoutExpired:
        sp.kill()
    if os.environ.get("STANDIN_KEEP"):
        log("kept", work)
    else:
        shutil.rmtree(work, ignore_errors=True)
    return fp.returncode


if __name__ == "__main__":
    sys.exit(main())
