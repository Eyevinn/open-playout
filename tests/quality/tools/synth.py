"""Synthetic stream construction for the gate's own tests: SCTE-35 injection and deliberate TS damage.

Everything here operates on 188-byte packets of an existing TS (keeps timing/CBR intact by
re-using null packets for the injected data).
"""
from __future__ import annotations

import os
import random
import struct
import sys

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
from qg import tsparse  # noqa: E402
from qg.tsparse import PKT, crc32_mpeg  # noqa: E402

SCTE_PID = 0x1F0


# --------------------------------------------------------------------------- SCTE-35 section builders
def _splice_time(pts):
    if pts is None:
        return bytes([0x7F])
    return bytes([0xFE | ((pts >> 32) & 1), (pts >> 24) & 0xFF, (pts >> 16) & 0xFF, (pts >> 8) & 0xFF, pts & 0xFF])


def _section(cmd_type, cmd, pts_adjustment=0, descriptors=b"", tier=0xFFF, good_crc=True):
    body = bytes([0])  # protocol_version
    body += struct.pack(">Q", (pts_adjustment & ((1 << 33) - 1)))[3:]  # encrypted(1)=0, alg(6)=0, pts_adjustment(33): 5 bytes
    body += bytes([0])  # cw_index
    body += bytes([(tier >> 4) & 0xFF, ((tier & 0xF) << 4) | ((len(cmd) >> 8) & 0xF), len(cmd) & 0xFF, cmd_type])
    body += cmd
    body += struct.pack(">H", len(descriptors)) + descriptors
    length = len(body) + 4
    head = bytes([0xFC, 0x30 | ((length >> 8) & 0xF), length & 0xFF])
    sec = head + body
    crc = crc32_mpeg(sec)
    if not good_crc:
        crc ^= 0xDEADBEEF
    return sec + struct.pack(">I", crc)


def splice_insert(event_id, pts_time, pts_adjustment=0, duration90k=None, out_of_network=True, immediate=False, **kw):
    cmd = struct.pack(">I", event_id) + bytes([0x7F])
    flags = (0x80 if out_of_network else 0) | 0x40 | (0x20 if duration90k else 0) | (0x10 if immediate else 0) | 0x0F
    cmd += bytes([flags])
    if not immediate:
        cmd += _splice_time(pts_time)
    if duration90k:
        cmd += bytes([0xFE | ((duration90k >> 32) & 1)]) + struct.pack(">I", duration90k & 0xFFFFFFFF)  # auto_return=1
    cmd += struct.pack(">HBB", 1, 0, 0)
    return _section(0x05, cmd, pts_adjustment, **kw)


def splice_cancel(event_id, pts_adjustment=0, **kw):
    """splice_insert with splice_event_cancel_indicator = 1."""
    return _section(0x05, struct.pack(">I", event_id) + bytes([0xFF]), pts_adjustment, **kw)


def time_signal(pts_time, pts_adjustment=0, seg_event_id=1, type_id=0x34, duration90k=0, **kw):
    cmd = _splice_time(pts_time)
    # cancel=0 (0x7F: reserved bits set); program_segmentation=1, duration_flag=1, delivery_not_restricted=1, reserved=1s
    seg = b"CUEI" + struct.pack(">I", seg_event_id) + bytes([0x7F, 0xFF])
    seg += struct.pack(">Q", duration90k)[3:]  # 40 bit duration
    seg += bytes([0x0F, 0x00, type_id, 1, 1])
    desc = bytes([0x02, len(seg)]) + seg
    return _section(0x06, cmd, pts_adjustment, descriptors=desc, **kw)


# --------------------------------------------------------------------------- TS helpers
def read_packets(path):
    data = open(path, "rb").read()
    assert len(data) % PKT == 0 and data[0] == 0x47
    return [bytearray(data[i:i + PKT]) for i in range(0, len(data), PKT)]


def write_packets(path, pkts):
    with open(path, "wb") as f:
        for p in pkts:
            f.write(bytes(p))


def pid_of(p):
    return ((p[1] & 0x1F) << 8) | p[2]


def packetize_section(sec, pid, cc):
    payload = bytes([0]) + sec
    pkts = []
    first = True
    while payload:
        chunk, payload = payload[:184], payload[184:]
        hdr = bytes([0x47, (0x40 if first else 0) | ((pid >> 8) & 0x1F), pid & 0xFF, 0x10 | (cc & 0xF)])
        pkts.append(bytearray(hdr + chunk + b"\xff" * (184 - len(chunk))))
        cc += 1
        first = False
    return pkts, cc


def _rewrite_pmt(pkts, pmt_pid, add_pid, with_registration=True):
    # find first PMT packet and rebuild section with the extra ES entry
    first = next(p for p in pkts if pid_of(p) == pmt_pid and p[1] & 0x40)
    sec = bytes(first[5:5 + 3 + (((first[6] & 0xF) << 8) | first[7])])
    pil = ((sec[10] & 0xF) << 8) | sec[11]
    es = sec[12 + pil:-4]
    desc = b"\x05\x04CUEI" if with_registration else b""
    es += bytes([0x86, 0xE0 | (add_pid >> 8), add_pid & 0xFF, 0xF0 | (len(desc) >> 8), len(desc) & 0xFF]) + desc
    body = sec[3:12 + pil] + es
    length = len(body) + 4
    new = bytes([sec[0], (sec[1] & 0xF0) | ((length >> 8) & 0xF), length & 0xFF]) + body
    new += struct.pack(">I", crc32_mpeg(new))
    assert len(new) + 1 <= 184
    for p in pkts:
        if pid_of(p) == pmt_pid and p[1] & 0x40:
            p[4:] = (bytes([0]) + new).ljust(184, b"\xff")


def inject_scte35(src, dst, events, pid=SCTE_PID, registration=True):
    """events: list of (arrival_clock_offset_s, section_bytes); offset from the start of the stream.
    Sections replace null packets at the requested PCR-clock times; PMT gets a 0x86 stream."""
    ts = tsparse.parse(src)
    pkts = read_packets(src)
    pmt_pid = next(iter(ts.pat.values()))
    _rewrite_pmt(pkts, pmt_pid, pid, registration)
    nulls = [i for i, p in enumerate(pkts) if pid_of(p) == 0x1FFF]
    t0 = ts.t(0)
    cc = 0
    used = set()
    for off, sec in sorted(events, key=lambda e: e[0]):
        target = t0 + off
        # first null packet at/after target
        cand = next(i for i in nulls if i not in used and ts.t(i) >= target)
        sp, cc2 = packetize_section(sec, pid, cc)
        # need len(sp) consecutive nulls
        idxs = [cand]
        j = nulls.index(cand)
        while len(idxs) < len(sp):
            j += 1
            idxs.append(nulls[j])
        for i, q in zip(idxs, sp):
            pkts[i] = q
            used.add(i)
        cc = cc2
    write_packets(dst, pkts)
    return ts


def video_aus(path):
    from qg import video
    ts = tsparse.parse(path)
    aus, _ = video.extract_aus(ts, ts.video_pid())
    return ts, aus


# --------------------------------------------------------------------------- damage (negative tests)
def mutate(src, dst, op, **kw):
    pkts = read_packets(src)
    ts = tsparse.parse(src)
    t0 = ts.t(0)

    def idx_at(sec):
        return next(i for i in range(len(pkts)) if ts.t(i) >= t0 + sec)

    if op == "sync":
        for i in range(idx_at(kw.get("at", 2.0)), len(pkts)):
            pkts[i][0] = 0x00
            if i > idx_at(kw.get("at", 2.0)) + 3:
                break
    elif op == "tei":
        for i in range(idx_at(kw.get("at", 2.0)), len(pkts)):
            if pid_of(pkts[i]) == ts.video_pid():
                pkts[i][1] |= 0x80
                break
    elif op == "drop_pid":  # remove packets of a pid in a time window; fix_cc keeps CC continuous
        pid = kw["pid"]
        a, b = idx_at(kw["start"]), idx_at(kw["end"])
        keep = [p for i, p in enumerate(pkts) if not (a <= i < b and pid_of(p) == pid)]
        if kw.get("fix_cc"):
            cc = {}
            for p in keep:
                if pid_of(p) == pid and (p[3] & 0x10):
                    if pid in cc:
                        p[3] = (p[3] & 0xF0) | cc[pid]
                    cc[pid] = ((p[3] & 0xF) + 1) & 0xF
        pkts = keep
    elif op == "replace_pid_with_null":  # keeps stream length/PCR timing
        pid = kw["pid"]
        a, b = idx_at(kw["start"]), idx_at(kw["end"])
        for i in range(a, b):
            if pid_of(pkts[i]) == pid and not (pkts[i][3] & 0x20 and pkts[i][5] & 0x10):  # keep PCR carriers
                pkts[i] = bytearray(b"\x47\x1f\xff\x10" + b"\xff" * 184)
    elif op == "strip_pcr":  # clear PCR flag + field in a window (PCR repetition error)
        a, b = idx_at(kw["start"]), idx_at(kw["end"])
        for i in range(a, b):
            p = pkts[i]
            if pid_of(p) == ts.pcr_pid() and p[3] & 0x20 and p[5] & 0x10:
                p[5] &= ~0x10
                p[6:12] = b"\xff" * 6
    elif op == "pcr_jump":  # add offset to every PCR after t (no discontinuity flag)
        a = idx_at(kw["at"])
        add = int(kw.get("seconds", 1.0) * 27e6)
        for i in range(a, len(pkts)):
            p = pkts[i]
            if pid_of(p) == ts.pcr_pid() and p[3] & 0x20 and p[5] & 0x10:
                base = (p[6] << 25) | (p[7] << 17) | (p[8] << 9) | (p[9] << 1) | (p[10] >> 7)
                ext = ((p[10] & 1) << 8) | p[11]
                v = (base * 300 + ext + add) % (tsparse.PCR_WRAP)
                nb, ne = v // 300, v % 300
                p[6:12] = bytes([(nb >> 25) & 0xFF, (nb >> 17) & 0xFF, (nb >> 9) & 0xFF, (nb >> 1) & 0xFF, ((nb & 1) << 7) | 0x7E | (ne >> 8), ne & 0xFF])
    elif op == "pcr_jitter":  # small random noise on PCRs (accuracy error)
        rnd = random.Random(1)
        ns = kw.get("ns", 5000)
        for p in pkts:
            if pid_of(p) == ts.pcr_pid() and p[3] & 0x20 and p[5] & 0x10:
                base = (p[6] << 25) | (p[7] << 17) | (p[8] << 9) | (p[9] << 1) | (p[10] >> 7)
                ext = ((p[10] & 1) << 8) | p[11]
                v = base * 300 + ext + int(rnd.uniform(-ns, ns) * 0.027)
                nb, ne = v // 300, v % 300
                p[6:12] = bytes([(nb >> 25) & 0xFF, (nb >> 17) & 0xFF, (nb >> 9) & 0xFF, (nb >> 1) & 0xFF, ((nb & 1) << 7) | 0x7E | (ne >> 8), ne & 0xFF])
    elif op == "crc_pmt":
        pmt_pid = next(iter(ts.pat.values()))
        k = 0
        for p in pkts:
            if pid_of(p) == pmt_pid and p[1] & 0x40:
                k += 1
                if k == 5:
                    n = 5 + 3 + (((p[6] & 0xF) << 8) | p[7])
                    p[n - 1] ^= 0xFF
    elif op == "drop_psi":  # drop PAT and PMT in a window (> 0.5 s)
        pmt_pid = next(iter(ts.pat.values()))
        a, b = idx_at(kw["start"]), idx_at(kw["end"])
        keep = [p for i, p in enumerate(pkts) if not (a <= i < b and pid_of(p) in (0, pmt_pid))]
        cc = {}
        for p in keep:
            q = pid_of(p)
            if q in (0, pmt_pid):
                if q in cc:
                    p[3] = (p[3] & 0xF0) | cc[q]
                cc[q] = ((p[3] & 0xF) + 1) & 0xF
        pkts = keep
    elif op == "unreferenced":
        for i in range(idx_at(1.0), len(pkts)):
            if pid_of(pkts[i]) == 0x1FFF:
                pkts[i] = bytearray(bytes([0x47, 0x01, 0x23, 0x10]) + b"\xaa" * 184)
                break
    elif op == "audio_drift":  # stretch audio PTS by `ppm` (A/V drift)
        apid = ts.audio_pids()[0]
        ppm = kw.get("ppm", 500)
        first = None
        for p in pkts:
            if pid_of(p) == apid and p[1] & 0x40:
                o = 4 + (1 + p[4] if p[3] & 0x20 else 0)
                if p[o:o + 3] != b"\x00\x00\x01" or not (p[o + 7] & 0x80):
                    continue
                pts = tsparse.parse_pts(p, o + 9)
                if first is None:
                    first = pts
                new = (first + int((pts - first) * (1 + ppm * 1e-6))) & ((1 << 33) - 1)
                p[o + 9:o + 14] = bytes([0x21 | (((new >> 30) & 7) << 1), (new >> 22) & 0xFF, 0x01 | (((new >> 15) & 0x7F) << 1), (new >> 7) & 0xFF, 0x01 | ((new & 0x7F) << 1)])
    elif op == "truncate":
        pkts = pkts[:-1]
        write_packets(dst, pkts)
        with open(dst, "ab") as f:
            f.write(b"\x47\x00\x11")
        return
    else:
        raise ValueError(op)
    write_packets(dst, pkts)
