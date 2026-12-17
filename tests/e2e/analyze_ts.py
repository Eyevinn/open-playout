#!/usr/bin/env python3
"""MPEG-TS analyzer for the Open Playout e2e harness (stdlib only; run with `python3 -I`).

Parses 188-byte TS packets directly and checks:
  * sync bytes / packet alignment, transport_error_indicator
  * continuity counter errors per PID
  * PCR presence, interval (<= --pcr-max) and monotonicity
  * PTS/DTS monotonicity; video frame cadence and audio cadence (ADTS frame
    count * 1024/rate) so gaps/overlaps (e.g. at loop boundaries) show up
  * stream types (H.264 0x1b + AAC 0x0f), IDR presence/interval
  * ffprobe cross-check: resolution, fps, codecs, duration
Exit status: 0 all checks pass, 1 at least one failed, 2 usage/IO error.

Usage: analyze_ts.py FILE [--expect-duration S] [--duration-tol S] [--min-duration S]
                          [--format WxH@FPS] [--pcr-max S] [--ts-tol S] [--no-ffprobe]
"""
import argparse
import json
import shutil
import subprocess
import sys
from collections import defaultdict

PKT = 188
WRAP = 1 << 33
PCR_WRAP = WRAP * 300
ADTS_RATES = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350]
VIDEO_TYPES = {0x1B: "H.264", 0x24: "H.265", 0x02: "MPEG-2 video"}
AUDIO_TYPES = {0x0F: "AAC (ADTS)", 0x11: "AAC (LATM)", 0x03: "MP2", 0x04: "MP2", 0x81: "AC-3"}


class Report:
    def __init__(self):
        self.failures = []
        self.lines = []

    def info(self, msg):
        self.lines.append("  " + msg)

    def check(self, ok, name, detail=""):
        tag = "PASS" if ok else "FAIL"
        self.lines.append(f"[{tag}] {name}" + (f" - {detail}" if detail else ""))
        if not ok:
            self.failures.append(name + (f": {detail}" if detail else ""))
        return ok


def parse_pts(b, o):
    return (((b[o] >> 1) & 7) << 30) | (b[o + 1] << 22) | ((b[o + 2] >> 1) << 15) | (b[o + 3] << 7) | (b[o + 4] >> 1)


class Unwrap:
    """Unwrap 33-bit timestamps relative to the previous value."""

    def __init__(self):
        self.last = None
        self.off = 0

    def __call__(self, v):
        if self.last is not None:
            d = v + self.off - self.last
            if d < -WRAP // 2:
                self.off += WRAP
            elif d > WRAP // 2:
                self.off -= WRAP
        r = v + self.off
        self.last = r
        return r


def adts_frames(data):
    """Return (frame_count, sample_rate) for an ADTS PES payload."""
    n, i, rate = 0, 0, None
    while i + 7 <= len(data):
        if data[i] != 0xFF or (data[i + 1] & 0xF0) != 0xF0:
            i += 1
            continue
        flen = ((data[i + 3] & 3) << 11) | (data[i + 4] << 3) | (data[i + 5] >> 5)
        if flen < 7:
            break
        if rate is None:
            idx = (data[i + 2] >> 2) & 0xF
            rate = ADTS_RATES[idx] if idx < len(ADTS_RATES) else None
        n += 1
        i += flen
    return n, rate


def has_idr(data):
    i = 0
    while True:
        i = data.find(b"\x00\x00\x01", i)
        if i < 0 or i + 3 >= len(data):
            return False
        if data[i + 3] & 0x1F == 5:
            return True
        i += 3


def analyze(path, a, rep):
    with open(path, "rb") as f:
        data = f.read()
    rep.info(f"file: {path} ({len(data)} bytes)")
    if not data:
        rep.check(False, "file not empty")
        return None
    start = -1
    for s in range(min(PKT, len(data))):
        k = min(5, (len(data) - s) // PKT)
        if k and all(data[s + i * PKT] == 0x47 for i in range(k)):
            start = s
            break
    rep.check(start == 0, "stream starts on packet boundary", f"first aligned sync at byte {start}")
    if start < 0:
        return None
    total = (len(data) - start) // PKT
    trailing = (len(data) - start) % PKT
    rep.check(trailing == 0, "no truncated trailing packet", f"{trailing} stray bytes at end" if trailing else "")

    bad_sync = tei = 0
    cc_last = {}
    cc_err = defaultdict(int)
    cc_first_err = {}
    pid_count = defaultdict(int)
    pmt_pids, es = set(), {}
    pcr_pid = None
    pat_seen = pmt_seen = False
    pcr_list = []  # (pkt_index, pid, pcr_27MHz, discontinuity_flag)
    pes_buf, pes_meta = {}, {}
    frames = defaultdict(list)  # pid -> (pkt_idx, pts, dts, extra)

    def flush_pes(pid):
        buf, meta = pes_buf.get(pid), pes_meta.get(pid)
        if buf is None or meta is None:
            return
        pts, dts, idx = meta
        st = es.get(pid)
        extra = None
        off = 9 + buf[8] if len(buf) > 9 else len(buf)
        payload = bytes(buf[off:])
        if st == 0x0F:
            extra = adts_frames(payload)
        elif st in VIDEO_TYPES:
            extra = has_idr(payload)
        frames[pid].append((idx, pts, dts, extra))

    for n in range(total):
        o = start + n * PKT
        if data[o] != 0x47:
            bad_sync += 1
            continue
        b1, b2, b3 = data[o + 1], data[o + 2], data[o + 3]
        pid = ((b1 & 0x1F) << 8) | b2
        pusi = bool(b1 & 0x40)
        if b1 & 0x80:
            tei += 1
        afc = (b3 >> 4) & 3
        cc = b3 & 0xF
        pid_count[pid] += 1
        p = o + 4
        discont = False
        if afc & 2:
            alen = data[p]
            if alen > 0 and p + 1 + alen <= o + PKT:
                fl = data[p + 1]
                discont = bool(fl & 0x80)
                if fl & 0x10 and alen >= 7:
                    q = p + 2
                    base = (data[q] << 25) | (data[q + 1] << 17) | (data[q + 2] << 9) | (data[q + 3] << 1) | (data[q + 4] >> 7)
                    ext = ((data[q + 4] & 1) << 8) | data[q + 5]
                    pcr_list.append((n, pid, base * 300 + ext, discont))
            p += 1 + alen
        if pid == 0x1FFF:
            continue
        if afc & 1:
            if pid in cc_last and not discont:
                last = cc_last[pid]
                if cc != last and cc != (last + 1) & 0xF:  # one duplicate packet is legal
                    cc_err[pid] += 1
                    cc_first_err.setdefault(pid, (n, last, cc))
            cc_last[pid] = cc
        else:  # no payload: CC must not change
            if pid in cc_last and cc != cc_last[pid] and not discont:
                cc_err[pid] += 1
                cc_first_err.setdefault(pid, (n, cc_last[pid], cc))
            cc_last.setdefault(pid, cc)
            continue
        payload = data[p:o + PKT]
        if pid == 0 or pid in pmt_pids:
            sec = payload[1 + payload[0]:] if pusi and payload else payload
            if pid == 0 and len(sec) > 12 and sec[0] == 0:
                pat_seen = True
                slen = ((sec[1] & 0xF) << 8) | sec[2]
                i = 8
                while i + 4 <= 3 + slen - 4:
                    prog = (sec[i] << 8) | sec[i + 1]
                    if prog != 0:
                        pmt_pids.add(((sec[i + 2] & 0x1F) << 8) | sec[i + 3])
                    i += 4
            elif pid in pmt_pids and len(sec) > 12 and sec[0] == 2:
                pmt_seen = True
                slen = ((sec[1] & 0xF) << 8) | sec[2]
                pcr_pid = ((sec[8] & 0x1F) << 8) | sec[9]
                i = 12 + (((sec[10] & 0xF) << 8) | sec[11])
                while i + 5 <= 3 + slen - 4:
                    es[((sec[i + 1] & 0x1F) << 8) | sec[i + 2]] = sec[i]
                    i += 5 + (((sec[i + 3] & 0xF) << 8) | sec[i + 4])
            continue
        if pid in es:
            if pusi:
                flush_pes(pid)
                if payload[:3] == b"\x00\x00\x01" and len(payload) >= 14:
                    fl = payload[7]
                    pts = dts = None
                    if fl & 0x80:
                        pts = parse_pts(payload, 9)
                        dts = parse_pts(payload, 14) if (fl & 0x40 and len(payload) >= 19) else pts
                    pes_buf[pid] = bytearray(payload)
                    pes_meta[pid] = (pts, dts, n)
                else:
                    pes_buf.pop(pid, None)
                    pes_meta.pop(pid, None)
            elif pid in pes_buf:
                pes_buf[pid] += payload
    for pid in list(pes_buf):
        flush_pes(pid)

    rep.info(f"packets: {total}, pids: " + ", ".join(f"0x{p:x}={c}" for p, c in sorted(pid_count.items())))
    rep.check(bad_sync == 0, "sync byte 0x47 on every packet", f"{bad_sync} bad" if bad_sync else "")
    rep.check(tei == 0, "no transport_error_indicator", f"{tei} packets" if tei else "")
    rep.check(pat_seen and pmt_seen, "PAT and PMT present")
    detail = "; ".join(f"pid 0x{p:x}: {c} errors (first at pkt {cc_first_err[p][0]}, cc {cc_first_err[p][1]} -> {cc_first_err[p][2]})" for p, c in cc_err.items())
    rep.check(sum(cc_err.values()) == 0, "continuity counters", detail)

    vpids = [p for p, t in es.items() if t in VIDEO_TYPES]
    apids = [p for p, t in es.items() if t in AUDIO_TYPES]
    rep.info("streams: " + ", ".join(f"0x{p:x}={VIDEO_TYPES.get(t) or AUDIO_TYPES.get(t) or hex(t)}" for p, t in es.items()))
    rep.check(len(vpids) == 1 and es[vpids[0]] == 0x1B, "video stream type is H.264 (0x1b)")
    rep.check(len(apids) == 1 and es[apids[0]] == 0x0F, "audio stream type is AAC ADTS (0x0f)")

    pcrs = [x for x in pcr_list if x[1] == pcr_pid]
    rep.check(len(pcrs) >= 2, "PCR present on PCR PID", f"pcr_pid={pcr_pid}, {len(pcrs)} PCRs")
    if len(pcrs) >= 2:
        nonmono, too_long, max_iv = [], [], 0.0
        for (_, _, v0, _), (n1, _, v1, d1) in zip(pcrs, pcrs[1:]):
            d = v1 - v0
            if d < -PCR_WRAP // 2:
                d += PCR_WRAP
            dt = d / 27e6
            if dt <= 0:
                nonmono.append((n1, dt))
            elif dt > a.pcr_max:
                too_long.append((n1, dt))
            max_iv = max(max_iv, dt)
        rep.check(not nonmono, "PCR monotonic", f"{len(nonmono)} non-increasing, first at pkt {nonmono[0][0]} dt={nonmono[0][1]*1000:.1f}ms" if nonmono else "")
        rep.check(not too_long, f"PCR interval <= {a.pcr_max*1000:.0f} ms",
                  f"{len(too_long)} violations, first at pkt {too_long[0][0]} dt={too_long[0][1]*1000:.1f}ms" if too_long else f"max {max_iv*1000:.1f} ms over {len(pcrs)} PCRs")
        span = (pcrs[-1][2] - pcrs[0][2]) / 27e6
        if span > 0:
            rep.info(f"PCR span {span:.2f}s; mux rate ~ {(pcrs[-1][0]-pcrs[0][0])*PKT*8/span/1e6:.2f} Mbit/s")

    stats = {}
    for kind, pids in (("video", vpids), ("audio", apids)):
        for pid in pids:
            fr = [f for f in frames[pid] if f[1] is not None]
            if not rep.check(len(fr) >= 2, f"{kind} PES with timestamps", f"{len(fr)} PES"):
                continue
            up, ud = Unwrap(), Unwrap()
            pts = [up(f[1]) / 90000 for f in fr]
            dts = [ud(f[2]) / 90000 for f in fr]
            stats[kind] = (pts[0], pts[-1], len(fr))
            if kind == "video":
                back = [i for i in range(1, len(dts)) if dts[i] <= dts[i - 1]]
                rep.check(not back, "video DTS strictly increasing", f"{len(back)} violations, first at frame {back[0]}" if back else "")
                inv = [i for i in range(len(pts)) if pts[i] < dts[i]]
                rep.check(not inv, "video PTS >= DTS", f"{len(inv)} violations" if inv else "")
                nominal = 1.0 / a.fps
                odd = [(i, dts[i] - dts[i - 1]) for i in range(1, len(dts)) if abs(dts[i] - dts[i - 1] - nominal) > a.ts_tol]
                rep.check(not odd, f"video frame cadence {nominal*1000:.1f} ms +/- {a.ts_tol*1000:.1f} ms (no gaps/jumps)",
                          f"{len(odd)} off-cadence, first at frame {odd[0][0]} (delta {odd[0][1]*1000:.1f} ms, t={dts[odd[0][0]]-dts[0]:.2f}s)" if odd else f"{len(fr)} frames")
                idr_t = [pts[i] for i, f in enumerate(fr) if f[3]]
                rep.check(len(idr_t) >= 1, "video has IDR frames", f"{len(idr_t)} IDR")
                if len(idr_t) >= 2:
                    gaps = [y - x for x, y in zip(idr_t, idr_t[1:])]
                    rep.check(max(gaps) <= a.max_gop, f"IDR interval <= {a.max_gop:.1f}s", f"min {min(gaps):.2f}s max {max(gaps):.2f}s")
            else:
                back = [i for i in range(1, len(pts)) if pts[i] <= pts[i - 1]]
                rep.check(not back, "audio PTS strictly increasing", f"{len(back)} violations, first at PES {back[0]}" if back else "")
                bad = []
                for i in range(len(fr) - 1):
                    nfr, rate = fr[i][3] or (0, None)
                    if not nfr or not rate:
                        continue
                    got, exp = pts[i + 1] - pts[i], nfr * 1024 / rate
                    if abs(got - exp) > a.ts_tol:
                        bad.append((i + 1, got - exp))
                rep.check(not bad, f"audio cadence (ADTS frames*1024/rate) +/- {a.ts_tol*1000:.1f} ms (no gaps/overlaps)",
                          f"{len(bad)} discontinuities, first at PES {bad[0][0]} ({bad[0][1]*1000:+.1f} ms, t={pts[bad[0][0]]-pts[0]:.2f}s)" if bad else f"{len(fr)} PES")
                rates = {f[3][1] for f in fr if f[3] and f[3][1]}
                rep.check(rates == {48000}, "audio sample rate 48000 Hz (ADTS header)", str(sorted(rates)))

    if "video" in stats and "audio" in stats:
        off = abs(stats["video"][0] - stats["audio"][0])
        rep.check(off < 1.0, "initial A/V PTS offset < 1 s", f"{off*1000:.0f} ms")
    if "video" in stats:
        v = stats["video"]
        dur = v[1] - v[0] + 1.0 / a.fps
        rep.info(f"video PTS span {dur:.3f}s over {v[2]} frames")
        if a.expect_duration is not None:
            rep.check(abs(dur - a.expect_duration) <= a.duration_tol, f"duration ~= {a.expect_duration:.2f}s +/- {a.duration_tol:.2f}s", f"measured {dur:.3f}s")
        if a.min_duration is not None:
            rep.check(dur >= a.min_duration, f"duration >= {a.min_duration:.2f}s", f"measured {dur:.3f}s")


def ffprobe_check(path, a, rep):
    exe = shutil.which("ffprobe")
    if not exe:
        rep.info("ffprobe not found; skipping")
        return
    try:
        out = subprocess.run([exe, "-v", "error", "-show_streams", "-show_format", "-of", "json", path],
                             capture_output=True, text=True, timeout=120)
        j = json.loads(out.stdout or "{}")
    except Exception as e:  # noqa: BLE001
        rep.check(False, "ffprobe runs", str(e))
        return
    rep.check(out.returncode == 0 and not out.stderr.strip(), "ffprobe reads TS without errors", out.stderr.strip()[:200])
    v = next((s for s in j.get("streams", []) if s.get("codec_type") == "video"), None)
    au = next((s for s in j.get("streams", []) if s.get("codec_type") == "audio"), None)
    if not (v and au):
        rep.check(False, "ffprobe finds video and audio streams")
        return
    rep.check(v["codec_name"] == "h264", "ffprobe video codec h264", v["codec_name"])
    rep.check((v["width"], v["height"]) == (a.fmt_w, a.fmt_h), f"ffprobe resolution {a.fmt_w}x{a.fmt_h}", f"{v['width']}x{v['height']}")
    num, den = (int(x) for x in v["avg_frame_rate"].split("/"))
    fps = num / den if den else 0
    rep.check(abs(fps - a.fps) < 0.05, f"ffprobe fps {a.fps:g}", f"{fps:.3f}")
    rep.check(au["codec_name"] == "aac", "ffprobe audio codec aac", au["codec_name"])
    rep.check(int(au["sample_rate"]) == 48000 and au["channels"] == 2, "ffprobe audio 48 kHz stereo", f"{au['sample_rate']} Hz, {au['channels']} ch")
    d = j.get("format", {}).get("duration")
    if d:
        rep.info(f"ffprobe format duration {float(d):.3f}s")
        if a.expect_duration is not None:
            rep.check(abs(float(d) - a.expect_duration) <= a.duration_tol + 0.5, "ffprobe duration within tolerance", f"{float(d):.3f}s")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("file")
    ap.add_argument("--expect-duration", type=float)
    ap.add_argument("--duration-tol", type=float, default=0.5)
    ap.add_argument("--min-duration", type=float)
    ap.add_argument("--format", default="1280x720@25")
    ap.add_argument("--pcr-max", type=float, default=0.1, help="max PCR interval in seconds")
    ap.add_argument("--ts-tol", type=float, default=0.002, help="PTS/DTS cadence tolerance in seconds")
    ap.add_argument("--max-gop", type=float, default=5.0, help="max IDR interval in seconds")
    ap.add_argument("--no-ffprobe", action="store_true")
    a = ap.parse_args()
    try:
        res, fps = a.format.split("@")
        a.fmt_w, a.fmt_h = (int(x) for x in res.split("x"))
        a.fps = float(fps)
    except ValueError:
        print("bad --format, expected WxH@FPS", file=sys.stderr)
        return 2
    rep = Report()
    try:
        analyze(a.file, a, rep)
    except OSError as e:
        print(f"cannot read {a.file}: {e}", file=sys.stderr)
        return 2
    if not a.no_ffprobe:
        ffprobe_check(a.file, a, rep)
    print(f"== TS analysis: {a.file}")
    print("\n".join(rep.lines))
    if rep.failures:
        print(f"\nRESULT: FAIL ({len(rep.failures)} check(s) failed)")
        for f in rep.failures:
            print("  - " + f)
        return 1
    print("\nRESULT: PASS")
    return 0


if __name__ == "__main__":
    sys.exit(main())
