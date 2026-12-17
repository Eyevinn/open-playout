"""Single-pass MPEG-TS demultiplexer producing the model all checks work on.

Collects per-packet facts (sync, TEI, scrambling, CC), PCRs, PSI/SI/SCTE-35 sections
(reassembled across packets, CRC-32 verified) and PES packets of the elementary
streams (PTS/DTS + payload) together with the packet index where each PES starts and
ends. Packet index -> time conversion goes through the PCR clock (`Clock`).
"""
from __future__ import annotations

import bisect
from array import array
from collections import defaultdict
from dataclasses import dataclass, field

PKT = 188
WRAP33 = 1 << 33
PCR_WRAP = WRAP33 * 300
NULL_PID = 0x1FFF
STREAM_TYPES = {
    0x01: "MPEG-1 video", 0x02: "MPEG-2 video", 0x03: "MPEG-1 audio", 0x04: "MPEG-2 audio",
    0x0F: "AAC (ADTS)", 0x11: "AAC (LATM)", 0x1B: "H.264", 0x24: "H.265", 0x81: "AC-3",
    0x86: "SCTE-35", 0x06: "private PES",
}
VIDEO_TYPES = {0x01, 0x02, 0x1B, 0x24}
AUDIO_TYPES = {0x03, 0x04, 0x0F, 0x11, 0x81}
SCTE35_TYPE = 0x86


def _crc32_table():
    t = []
    for i in range(256):
        c = i << 24
        for _ in range(8):
            c = ((c << 1) ^ 0x04C11DB7) & 0xFFFFFFFF if c & 0x80000000 else (c << 1) & 0xFFFFFFFF
        t.append(c)
    return t


_CRC_T = _crc32_table()


def crc32_mpeg(data: bytes) -> int:
    """CRC-32/MPEG-2 (poly 0x04C11DB7, init 0xFFFFFFFF, no reflection, no xorout)."""
    c = 0xFFFFFFFF
    for b in data:
        c = ((c << 8) & 0xFFFFFFFF) ^ _CRC_T[(c >> 24) ^ b]
    return c


def parse_pts(b, o):
    return (((b[o] >> 1) & 7) << 30) | (b[o + 1] << 22) | ((b[o + 2] >> 1) << 15) | (b[o + 3] << 7) | (b[o + 4] >> 1)


@dataclass
class Section:
    pid: int
    pkt: int              # packet index of the packet carrying the section's first byte
    pkt_end: int          # packet index where the section completed
    data: bytes
    crc_ok: bool | None   # None: section has no CRC (short-form, e.g. TDT)

    @property
    def table_id(self):
        return self.data[0]


@dataclass
class Pes:
    pid: int
    pkt: int
    pkt_last: int = 0
    pts: int | None = None
    dts: int | None = None
    data: bytes = b""


class Clock:
    """Packet index -> seconds on the PCR timeline (piecewise linear between PCRs)."""

    def __init__(self, pcrs):
        xs, ys = [], []
        last = None
        off = 0
        for n, _pid, v, _d, _r in pcrs:
            if last is not None:
                d = v - last
                if d < -PCR_WRAP // 2:
                    off += PCR_WRAP
            last = v
            t = (v + off) / 27e6
            if ys and t <= ys[-1]:
                continue
            xs.append(n)
            ys.append(t)
        self.xs, self.ys = xs, ys

    @property
    def ok(self):
        return len(self.xs) >= 2

    def t(self, n):
        xs, ys = self.xs, self.ys
        if not self.ok:
            return 0.0
        i = bisect.bisect_right(xs, n)
        i = min(max(i, 1), len(xs) - 1)
        x0, x1, y0, y1 = xs[i - 1], xs[i], ys[i - 1], ys[i]
        return y0 + (n - x0) * (y1 - y0) / (x1 - x0)

    def rate_bps(self):
        if not self.ok:
            return 0.0
        return (self.xs[-1] - self.xs[0]) * PKT * 8 / (self.ys[-1] - self.ys[0])


class SectionAssembler:
    def __init__(self, pid, force_crc=False):
        self.pid = pid
        self.force_crc = force_crc  # SCTE-35: section_syntax_indicator=0 but a CRC_32 is still present
        self.buf = bytearray()
        self.start_pkt = 0
        self.active = False

    def feed(self, payload, pusi, n, out):
        if pusi:
            if not payload:
                return
            ptr = payload[0]
            if self.active and ptr:  # tail of the previous section
                self.buf += payload[1:1 + ptr]
                self._try(n, out)
            self.buf = bytearray()
            self.active = False
            body = payload[1 + ptr:]
            self._add(body, n, out)
        elif self.active:
            self.buf += payload
            self._try(n, out)

    def _add(self, body, n, out):
        while body:
            if body[0] == 0xFF:  # stuffing
                self.active = False
                self.buf = bytearray()
                return
            self.buf = bytearray(body)
            self.start_pkt = n
            self.active = True
            consumed = self._try(n, out)
            if consumed is None:
                return
            body = body[consumed:]

    def _try(self, n, out):
        if len(self.buf) < 3:
            return None
        slen = ((self.buf[1] & 0xF) << 8) | self.buf[2]
        total = 3 + slen
        if len(self.buf) < total:
            return None
        data = bytes(self.buf[:total])
        long_form = bool(data[1] & 0x80)
        crc_ok = (crc32_mpeg(data) == 0) if (long_form or self.force_crc) and len(data) >= 12 else None
        out.append(Section(self.pid, self.start_pkt, n, data, crc_ok))
        self.buf = bytearray()
        self.active = False
        return total


@dataclass
class TS:
    path: str
    size: int = 0
    start: int = 0
    total: int = 0
    trailing: int = 0
    bad_sync: list = field(default_factory=list)
    sync_loss_events: int = 0
    tei: list = field(default_factory=list)
    scrambled: dict = field(default_factory=lambda: defaultdict(int))
    pid_pkts: dict = field(default_factory=lambda: defaultdict(lambda: array("I")))
    cc_errors: list = field(default_factory=list)   # (pid, pkt, last_cc, cc)
    dup_packets: dict = field(default_factory=lambda: defaultdict(int))
    pcrs: list = field(default_factory=list)        # (pkt, pid, pcr27, discontinuity, rai)
    sections: dict = field(default_factory=lambda: defaultdict(list))
    pat: dict = field(default_factory=dict)         # program_number -> pmt pid
    pmts: dict = field(default_factory=dict)        # pmt pid -> {program, pcr_pid, streams{pid: (type, desc)}}
    pes: dict = field(default_factory=lambda: defaultdict(list))
    null_packets: int = 0
    clock: Clock | None = None

    # -- helpers
    def es_pids(self):
        out = {}
        for p in self.pmts.values():
            out.update(p["streams"])
        return out

    def video_pid(self):
        for pid, (st, _d) in self.es_pids().items():
            if st in VIDEO_TYPES:
                return pid
        return None

    def audio_pids(self):
        return [pid for pid, (st, _d) in self.es_pids().items() if st in AUDIO_TYPES]

    def scte35_pids(self):
        return [pid for pid, (st, _d) in self.es_pids().items() if st == SCTE35_TYPE]

    def pcr_pid(self):
        for p in self.pmts.values():
            return p["pcr_pid"]
        return None

    def t(self, n):
        return self.clock.t(n) if self.clock else 0.0


def parse_pat(sec, ts):
    d = sec.data
    slen = ((d[1] & 0xF) << 8) | d[2]
    i = 8
    prog = {}
    while i + 4 <= 3 + slen - 4:
        pn = (d[i] << 8) | d[i + 1]
        pid = ((d[i + 2] & 0x1F) << 8) | d[i + 3]
        if pn != 0:
            prog[pn] = pid
        i += 4
    return prog


def parse_pmt(sec):
    d = sec.data
    if len(d) < 16:
        return None
    slen = ((d[1] & 0xF) << 8) | d[2]
    pn = (d[3] << 8) | d[4]
    pcr_pid = ((d[8] & 0x1F) << 8) | d[9]
    pil = ((d[10] & 0xF) << 8) | d[11]
    prog_desc = d[12:12 + pil]
    i = 12 + pil
    streams = {}
    end = min(3 + slen - 4, len(d))
    while i + 5 <= end:
        st = d[i]
        pid = ((d[i + 1] & 0x1F) << 8) | d[i + 2]
        el = ((d[i + 3] & 0xF) << 8) | d[i + 4]
        streams[pid] = (st, bytes(d[i + 5:i + 5 + el]))
        i += 5 + el
    return {"program": pn, "pcr_pid": pcr_pid, "streams": streams, "prog_desc": bytes(prog_desc)}


def parse(path, keep_pes_for=("video", "audio")) -> TS:
    ts = TS(path)
    with open(path, "rb") as f:
        data = f.read()
    ts.size = len(data)
    start = -1
    for s in range(min(PKT, len(data))):
        k = min(5, (len(data) - s) // PKT)
        if k and all(data[s + i * PKT] == 0x47 for i in range(k)):
            start = s
            break
    ts.start = max(start, 0)
    if start < 0:
        start = 0
    total = (len(data) - start) // PKT
    ts.total = total
    ts.trailing = (len(data) - start) % PKT

    cc_last, dup_run = {}, {}
    asm = {}
    psi_pids = {0, 1, 0x10, 0x11, 0x12, 0x14}
    pes_buf, pes_cur = {}, {}
    consecutive_bad = 0
    in_loss = False
    pmt_pids = set()
    es_type = {}     # pid -> stream_type (from the latest PMTs)
    scte_pids = set()

    def flush(pid):
        buf, cur = pes_buf.get(pid), pes_cur.get(pid)
        if buf is not None and cur is not None:
            if len(buf) > 9:
                cur.data = bytes(buf[9 + buf[8]:])
            ts.pes[pid].append(cur)
        pes_buf.pop(pid, None)
        pes_cur.pop(pid, None)

    for n in range(total):
        o = start + n * PKT
        if data[o] != 0x47:
            ts.bad_sync.append(n)
            consecutive_bad += 1
            if consecutive_bad >= 2 and not in_loss:
                in_loss = True
                ts.sync_loss_events += 1
            continue
        if consecutive_bad == 0 and in_loss:
            pass
        consecutive_bad = 0
        in_loss = False
        b1, b2, b3 = data[o + 1], data[o + 2], data[o + 3]
        pid = ((b1 & 0x1F) << 8) | b2
        pusi = bool(b1 & 0x40)
        if b1 & 0x80:
            ts.tei.append(n)
        afc = (b3 >> 4) & 3
        cc = b3 & 0xF
        if b3 >> 6:
            ts.scrambled[pid] += 1
        if pid == NULL_PID:
            ts.null_packets += 1
            continue
        ts.pid_pkts[pid].append(n)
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
                    ts.pcrs.append((n, pid, base * 300 + ext, discont, bool(fl & 0x40)))
            p += 1 + alen
        has_payload = bool(afc & 1)
        if pid in cc_last and not discont:
            last = cc_last[pid]
            if has_payload:
                if cc == last:
                    if dup_run.get(pid):
                        ts.cc_errors.append((pid, n, last, cc))
                    else:
                        ts.dup_packets[pid] += 1
                        dup_run[pid] = True
                        continue  # a single duplicate is legal; decoders discard it
                    dup_run[pid] = True
                elif cc == (last + 1) & 0xF:
                    dup_run[pid] = False
                else:
                    ts.cc_errors.append((pid, n, last, cc))
                    dup_run[pid] = False
            elif cc != last:
                ts.cc_errors.append((pid, n, last, cc))
        cc_last[pid] = cc
        if not has_payload:
            continue
        payload = data[p:o + PKT]
        if pid in psi_pids or pid in pmt_pids or pid in scte_pids:
            a = asm.get(pid)
            if a is None:
                a = asm[pid] = SectionAssembler(pid, force_crc=pid in scte_pids)
            new = []
            a.feed(payload, pusi, n, new)
            for sec in new:
                ts.sections[pid].append(sec)
                if sec.crc_ok is False:
                    continue
                if pid == 0 and sec.table_id == 0 and len(sec.data) >= 12:
                    ts.pat = parse_pat(sec, ts)
                    pmt_pids = set(ts.pat.values())
                elif pid in pmt_pids and sec.table_id == 2:
                    pm = parse_pmt(sec)
                    if pm:
                        ts.pmts[pid] = pm
                        for epid, (st, _d) in pm["streams"].items():
                            es_type[epid] = st
                            if st == SCTE35_TYPE:
                                scte_pids.add(epid)
            continue
        # ES PES
        known = es_type.get(pid)
        if known is None or known == SCTE35_TYPE:
            continue
        if pusi:
            flush(pid)
            if payload[:3] == b"\x00\x00\x01" and len(payload) >= 9:
                fl = payload[7]
                pts = dts = None
                if fl & 0x80 and len(payload) >= 14:
                    pts = parse_pts(payload, 9)
                    dts = parse_pts(payload, 14) if (fl & 0x40 and len(payload) >= 19) else pts
                pes_buf[pid] = bytearray(payload)
                pes_cur[pid] = Pes(pid, n, n, pts, dts)
        elif pid in pes_buf:
            pes_buf[pid] += payload
            pes_cur[pid].pkt_last = n
    for pid in list(pes_buf):
        flush(pid)
    pp = ts.pcr_pid()
    ts.clock = Clock([x for x in ts.pcrs if x[1] == pp] if pp is not None else ts.pcrs)
    return ts


def unwrap33(values, ref=None):
    """Unwrap a sequence of 33-bit timestamps (90 kHz ticks) into monotonic-ish ints."""
    out, last, off = [], None, 0
    for v in values:
        if last is not None:
            d = v - last
            if d < -WRAP33 // 2:
                off += WRAP33
            elif d > WRAP33 // 2:
                off -= WRAP33
        last = v
        out.append(v + off)
    return out
