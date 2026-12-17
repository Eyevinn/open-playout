#!/usr/bin/env python3
"""Test-only SCTE-35 builder + TS injector (stdlib): proves the checkers work before the server emits cues, and can build
negative fixtures. NOT the product encoder (that is playout-core::scte35); this one is deliberately independent.

    python3 -I scte35_fixture.py IN.ts OUT.ts --pid 500 --cue out:100:PTS_TICKS:SEND_T[:DUR_S[:auto]] ...
    (programmatic use: `build_splice_insert(..)`, `build_time_signal(..)`, `build_cancel(..)`, `inject(in_ts, out_ts, pid, [(send_t_s, section)])`)

`inject` adds an ES (stream_type 0x86, registration descriptor 'CUEI') to the PMT with a fresh CRC and inserts each section as
TS packets on `pid` at the first packet whose PCR-clock time is >= send_t (seconds from the first PCR).
"""
from __future__ import annotations

import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "quality"))
from qg import tsparse  # noqa: E402

PKT = 188


class W:
    def __init__(self):
        self.v, self.n = 0, 0

    def u(self, bits, val):
        self.v = (self.v << bits) | (val & ((1 << bits) - 1))
        self.n += bits
        return self

    def bytes(self):
        assert self.n % 8 == 0, self.n
        return self.v.to_bytes(self.n // 8, "big")


def _splice_time(pts):
    w = W()
    if pts is None:
        return w.u(1, 0).u(7, 0x7F).bytes()
    return w.u(1, 1).u(6, 0x3F).u(33, pts).bytes()


def _section(cmd_type, cmd: bytes, descriptors=b"", pts_adjustment=0):
    body = W().u(8, 0).u(1, 0).u(6, 0).u(33, pts_adjustment).u(8, 0).u(12, 0xFFF).u(12, len(cmd)).u(8, cmd_type).bytes()
    body += cmd + len(descriptors).to_bytes(2, "big") + descriptors
    length = len(body) + 4
    head = W().u(8, 0xFC).u(1, 0).u(1, 0).u(2, 3).u(12, length).bytes()
    sec = head + body
    return sec + tsparse.crc32_mpeg(sec).to_bytes(4, "big")


def build_splice_insert(event_id, pts, out=True, duration_ticks=None, auto_return=False, immediate=False, pts_adjustment=0, program_id=1):
    w = W().u(32, event_id).u(1, 0).u(7, 0x7F).u(1, int(out)).u(1, 1).u(1, int(duration_ticks is not None)).u(1, int(immediate)).u(4, 0xF)
    c = w.bytes()
    if not immediate:
        c += _splice_time(pts)
    if duration_ticks is not None:
        c += W().u(1, int(auto_return)).u(6, 0x3F).u(33, duration_ticks).bytes()
    c += W().u(16, program_id).u(8, 0).u(8, 0).bytes()
    return _section(0x05, c, pts_adjustment=pts_adjustment)


def build_cancel(event_id, pts_adjustment=0):
    return _section(0x05, W().u(32, event_id).u(1, 1).u(7, 0x7F).bytes(), pts_adjustment=pts_adjustment)


def build_time_signal(event_id, pts, seg_type=0x34, upid="urn:test:break", duration_ticks=None, pts_adjustment=0):
    u = upid.encode()
    d = b"CUEI" + W().u(32, event_id).u(1, 0).u(7, 0x7F).u(1, 1).u(1, int(duration_ticks is not None)).u(1, 1).u(5, 0x1F).bytes()
    if duration_ticks is not None:
        d += duration_ticks.to_bytes(5, "big")
    d += bytes([0x0F, len(u)]) + u + bytes([seg_type, 0, 0])
    desc = bytes([0x02, len(d)]) + d
    return _section(0x06, _splice_time(pts), desc, pts_adjustment)


def _pkt(pid, payload, cc, pusi):
    hdr = bytes([0x47, (0x40 if pusi else 0) | (pid >> 8), pid & 0xFF, 0x10 | (cc & 0xF)])
    return hdr + payload + b"\xff" * (184 - len(payload))


def _rewrite_pmt(sec: bytes, pid: int) -> bytes:
    """Add (pid, stream_type 0x86, CUEI registration descriptor) to a PMT section (no pointer byte in `sec`)."""
    body = sec[:-4]
    plen = ((body[10] & 0xF) << 8) | body[11]
    es = bytes([0x86, 0xE0 | (pid >> 8), pid & 0xFF, 0xF0, 6, 0x05, 4]) + b"CUEI"
    body = body + es
    sl = len(body) + 4 - 3
    body = body[:1] + bytes([(body[1] & 0xF0) | (sl >> 8), sl & 0xFF]) + body[3:]
    return body + tsparse.crc32_mpeg(body).to_bytes(4, "big")


def inject(in_ts, out_ts, pid, cues):
    """cues: [(send_t_seconds_from_first_PCR, section_bytes)]"""
    ts = tsparse.parse(in_ts, keep_pes_for=())
    data = open(in_ts, "rb").read()
    pmt_pid = next(iter(ts.pmts))
    queue = sorted(cues, key=lambda c: c[0])
    out, cc = bytearray(), 0
    n = len(data) // PKT
    t0 = ts.t(0)
    for i in range(n):
        p = data[i * PKT:(i + 1) * PKT]
        ppid = ((p[1] & 0x1F) << 8) | p[2]
        while queue and ts.t(i) - t0 >= queue[0][0]:
            sec = queue.pop(0)[1]
            out += _pkt(pid, b"\x00" + sec, cc, True)
            cc += 1
        if ppid == pmt_pid and (p[1] & 0x40):
            ptr = p[4]
            sec = p[5 + ptr:]
            sl = (((sec[1] & 0xF) << 8) | sec[2]) + 3
            sec = _rewrite_pmt(sec[:sl], pid)
            out += _pkt(pmt_pid, b"\x00" + sec, p[3] & 0xF, True)
            continue
        out += p
    open(out_ts, "wb").write(bytes(out))


def main(argv=None):
    a = sys.argv[1:] if argv is None else argv
    src, dst, pid = a[0], a[1], int(a[a.index("--pid") + 1]) if "--pid" in a else 500
    cues = []
    for i, x in enumerate(a):
        if x == "--cue":
            k, ev, pts, at, *rest = a[i + 1].split(":")
            dur = int(float(rest[0]) * 90000) if rest else None
            sec = build_splice_insert(int(ev), int(pts), out=(k == "out"), duration_ticks=dur, auto_return=len(rest) > 1)
            cues.append((float(at), sec))
    inject(src, dst, pid, cues)
    return 0


if __name__ == "__main__":
    sys.exit(main())
