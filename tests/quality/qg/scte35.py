"""SCTE-35 (ANSI/SCTE 35) splice_info_section checks. Prepared for milestone M2; absence is reported, not failed
(unless scte35.require = true).
"""
from __future__ import annotations

from .tsparse import SCTE35_TYPE, WRAP33, crc32_mpeg, unwrap33

S = "SCTE-35 (M2 readiness)"
STD = "ANSI/SCTE 35 "
CMD_NAMES = {0x00: "splice_null", 0x04: "splice_schedule", 0x05: "splice_insert", 0x06: "time_signal", 0x07: "bandwidth_reservation", 0xFF: "private_command"}


class Bits:
    def __init__(self, d):
        self.d, self.p = d, 0

    def u(self, n):
        v = 0
        for _ in range(n):
            if self.p >= len(self.d) * 8:
                raise ValueError("section truncated")
            v = (v << 1) | ((self.d[self.p >> 3] >> (7 - (self.p & 7))) & 1)
            self.p += 1
        return v


def parse_splice_time(b):
    spec = b.u(1)
    if spec:
        b.u(6)
        return b.u(33)
    b.u(7)
    return None


def parse_section(data):
    """Parse a splice_info_section. Returns dict with 'errors' (structural problems) and decoded fields."""
    r = {"errors": [], "events": [], "descriptors": []}
    if len(data) < 18:
        r["errors"].append("section too short")
        return r
    b = Bits(data)
    try:
        r["table_id"] = b.u(8)
        r["ssi"] = b.u(1)
        r["private"] = b.u(1)
        b.u(2)
        slen = b.u(12)
        r["section_length"] = slen
        if r["table_id"] != 0xFC:
            r["errors"].append(f"table_id 0x{r['table_id']:02x} != 0xFC")
        if r["ssi"] != 0:
            r["errors"].append("section_syntax_indicator must be 0")
        if r["private"] != 0:
            r["errors"].append("private_indicator must be 0")
        if slen + 3 != len(data):
            r["errors"].append(f"section_length {slen} inconsistent with {len(data)} bytes in section")
        r["protocol_version"] = b.u(8)
        if r["protocol_version"] != 0:
            r["errors"].append(f"protocol_version {r['protocol_version']} != 0")
        r["encrypted"] = b.u(1)
        b.u(6)
        r["pts_adjustment"] = b.u(33)
        b.u(8)
        r["tier"] = b.u(12)
        clen = b.u(12)
        ctype = b.u(8)
        r["command_type"] = ctype
        r["command"] = CMD_NAMES.get(ctype, f"0x{ctype:02x}")
        if r["encrypted"]:
            r["errors"].append("section is encrypted: command not parsed")
            return r
        cstart = b.p
        # command_length 0xFFF means "unknown/legacy": derive from parse
        ev = {"type": ctype}
        if ctype == 0x05:
            ev["event_id"] = b.u(32)
            ev["cancel"] = bool(b.u(1))
            b.u(7)
            if not ev["cancel"]:
                ev["out_of_network"] = bool(b.u(1))
                prog = b.u(1)
                dur = b.u(1)
                ev["immediate"] = bool(b.u(1))
                b.u(4)
                ev["pts_time"] = None
                if prog and not ev["immediate"]:
                    ev["pts_time"] = parse_splice_time(b)
                if not prog:
                    for _ in range(b.u(8)):
                        b.u(8)
                        if not ev["immediate"]:
                            parse_splice_time(b)
                if dur:
                    ev["auto_return"] = bool(b.u(1))
                    b.u(6)
                    ev["duration"] = b.u(33)
                ev["unique_program_id"] = b.u(16)
                ev["avail_num"] = b.u(8)
                ev["avails_expected"] = b.u(8)
            r["events"].append(ev)
        elif ctype == 0x06:
            ev["pts_time"] = parse_splice_time(b)
            ev["event_id"] = None
            r["events"].append(ev)
        elif ctype in (0x00, 0x07):
            pass
        else:
            b.p = cstart + clen * 8 if clen != 0xFFF else b.p
        used = (b.p - cstart) // 8
        if ctype in (0x00, 0x05, 0x06, 0x07) and clen != 0xFFF and used != clen:
            r["errors"].append(f"splice_command_length {clen} != parsed command size {used}")
        if ctype in (0x04, 0xFF) and clen != 0xFFF:
            pass
        dll = b.u(16)
        dstart = b.p
        while b.p - dstart < dll * 8:
            tag, dl = b.u(8), b.u(8)
            body_start = b.p
            d = {"tag": tag, "len": dl}
            if tag == 0x02 and dl >= 9:
                d["identifier"] = bytes(b.u(8) for _ in range(4)).decode("latin1")
                d["event_id"] = b.u(32)
                d["cancel"] = bool(b.u(1))
                b.u(7)
                if not d["cancel"]:
                    prog = b.u(1)
                    dflag = b.u(1)
                    b.u(6)
                    if not prog:
                        for _ in range(b.u(8)):
                            b.u(8)
                            b.u(8)
                    if dflag:
                        d["duration"] = b.u(40)
                    d["upid_type"] = b.u(8)
                    ul = b.u(8)
                    for _ in range(ul):
                        b.u(8)
                    d["type_id"] = b.u(8)
                    d["segment_num"] = b.u(8)
                    d["segments_expected"] = b.u(8)
            b.p = body_start + dl * 8
            r["descriptors"].append(d)
        if b.p - dstart != dll * 8:
            r["errors"].append("descriptor_loop_length mismatch")
        # remaining bytes: alignment stuffing then CRC32 (4 bytes)
        if (len(data) * 8 - b.p) < 32:
            r["errors"].append("no room for CRC_32")
    except ValueError as e:
        r["errors"].append(str(e))
    return r


def _wrapfix(x, ref):
    """Bring x (seconds, mod 2^33/90000) nearest to ref."""
    w = WRAP33 / 90000.0
    return x + round((ref - x) / w) * w


def check(ts, cfg, rep):
    c = cfg.scte35
    pids = ts.scte35_pids()
    if not pids:
        if c.require:
            rep.check("scte35.present", S, "SCTE-35 PID (stream_type 0x86) present", False, "no SCTE-35 in PMT but scte35.require = true", standard=STD + "s.8")
        else:
            rep.na("scte35.present", S, "SCTE-35 PID (stream_type 0x86) present", "NOT PRESENT: no stream_type 0x86 PID in the PMT. Expected until milestone M2; set scte35.require=true to enforce", standard=STD + "s.8")
        return
    rep.check("scte35.present", S, "SCTE-35 PID (stream_type 0x86) present", True, "PID(s) " + ", ".join(f"0x{p:x}" for p in pids), standard=STD + "s.8")
    pmt = next(iter(ts.pmts.values()))
    for pid in pids:
        desc = pmt["streams"][pid][1]
        reg = b"CUEI" in desc or b"CUEI" in pmt.get("prog_desc", b"")
        rep.check(f"scte35.registration.0x{pid:x}", S, "registration_descriptor 'CUEI' signalled in PMT", reg or not c.require_registration_descriptor,
                  "CUEI present" if reg else "no CUEI registration descriptor (recommended by SCTE 35 s.8.1)", warn_only=True, standard=STD + "s.8.1")
    secs = [s for pid in pids for s in ts.sections.get(pid, [])]
    if not secs:
        rep.check("scte35.sections", S, "splice_info_sections present on SCTE-35 PID", False, "PID declared but carries no complete section")
        return
    t0 = ts.t(0)
    vpid = ts.video_pid()
    from .video import extract_aus
    aus, _sps = extract_aus(ts, vpid) if vpid is not None else ([], None)
    vp = [x / 90000 for x in unwrap33([a["pts"] for a in aus])] if aus else []
    if vp:
        ref = ts.t(ts.total // 2)
        vp = [_wrapfix(x, ref) for x in vp]
    nominal = cfg.video.fps_den / cfg.video.fps_num
    tol = c.splice_pts_tolerance_frames * nominal
    bad_crc = [s for s in secs if s.crc_ok is False]
    rep.check("scte35.crc", S, "CRC_32 of every splice_info_section", not bad_crc,
              f"{len(bad_crc)}/{len(secs)} section(s) with bad CRC, first at t={ts.t(bad_crc[0].pkt) - t0:.2f}s" if bad_crc else f"{len(secs)} sections verified",
              tr101290="2.2 CRC_error", standard=STD + "s.9.6 / ISO 13818-1 Annex B")
    parsed = [(s, parse_section(s.data)) for s in secs]
    struct = [(s, p) for s, p in parsed if p["errors"]]
    rep.check("scte35.structure", S, "splice_info_section syntax (table_id, lengths, command, descriptors)", not struct,
              ("; ".join(f"t={ts.t(s.pkt)-t0:.2f}s: {p['errors'][0]}" for s, p in struct[:3])) if struct else
              f"{len(parsed)} sections: " + ", ".join(sorted({p['command'] for _, p in parsed})), standard=STD + "s.9")
    events = []
    for s, p in parsed:
        for ev in p["events"]:
            ev = dict(ev, adj=p["pts_adjustment"], arrival=ts.t(s.pkt), cmd=p["command"], tier=p["tier"])
            events.append(ev)
    # --- cancel: every splice_event_cancel must refer to an event_id announced earlier and arrive before that event's splice point
    cancels = [e for e in events if e.get("cancel")]
    if cancels:
        bad = []
        for cx in cancels:
            orig = [e for e in events if e.get("event_id") == cx["event_id"] and not e.get("cancel") and e["arrival"] <= cx["arrival"]]
            if not orig:
                bad.append(f"cancel of event {cx['event_id']} at t={cx['arrival'] - t0:.2f}s without an earlier announcement")
                continue
            sp = orig[0].get("pts_time")
            if sp is not None and vp:
                spts = _wrapfix(((sp + orig[0]["adj"]) % WRAP33) / 90000.0, ts.t(ts.total // 2))
                if cx["arrival"] > spts:
                    bad.append(f"cancel of event {cx['event_id']} arrives after its splice point")
        rep.check("scte35.cancel", S, "splice_event_cancel refers to an announced event and precedes its splice point", not bad,
                  "; ".join(bad) if bad else f"{len(cancels)} cancel section(s) valid", standard=STD + "s.9.7.3 (splice_event_cancel_indicator)")
    else:
        rep.na("scte35.cancel", S, "splice_event_cancel sections", "no cancel sections in the capture")
    # --- heartbeat: with null_interval_ms > 0 splice_null sections must repeat at that interval
    ni = getattr(c, "null_interval_ms", 0)
    if ni:
        nulls = [ts.t(s.pkt) - t0 for s, p in parsed if p.get("command_type") == 0x00]
        gaps = [b2 - a2 for a2, b2 in zip(nulls, nulls[1:])]
        tolms = getattr(c, "null_interval_tolerance_ms", 100)
        badg = [g for g in gaps if abs(g * 1000 - ni) > tolms]
        rep.check("scte35.null_interval", S, f"splice_null heartbeat every {ni} ms (+-{tolms} ms)", len(nulls) >= 2 and not badg,
                  f"{len(nulls)} heartbeats, {len(badg)} off-interval (worst {max(gaps, key=lambda g: abs(g * 1000 - ni)) * 1000:.0f} ms)" if gaps else f"{len(nulls)} heartbeat(s): too few",
                  standard="SCTE 35 s.8.1 / operational practice")
    else:
        rep.na("scte35.null_interval", S, "splice_null heartbeat", "null_interval_ms = 0 (heartbeat disabled)")
    timed = [e for e in events if e.get("pts_time") is not None and not e.get("cancel")]
    immediate = [e for e in events if e.get("immediate")]
    if immediate:
        rep.info("scte35.immediate", S, "splice_immediate events", f"{len(immediate)} immediate splice(s): frame-accurate IDR/pre-roll checks not applicable", standard=STD + "s.9.7.3")
    if not timed:
        rep.info("scte35.splice_time", S, "splice_time / pts_adjustment", f"no timed splice command in {len(events)} event(s)")
        return
    seen, report_lines = set(), []
    pre_bad, idr_bad, range_bad, prerolls = [], [], [], []
    for e in timed:
        spts = ((e["pts_time"] + e["adj"]) % WRAP33) / 90000.0
        spts = _wrapfix(spts, ts.t(ts.total // 2))
        key = (e.get("event_id"), round(spts, 4))
        if key in seen:
            continue
        seen.add(key)
        preroll = spts - e["arrival"]
        prerolls.append(preroll)
        label = f"{e['cmd']} id={e.get('event_id')} pts={e['pts_time']}+adj {e['adj']} -> {spts:.3f}s preroll {preroll:.2f}s"
        if preroll < c.min_preroll_s:
            pre_bad.append(f"{label} < {c.min_preroll_s:g}s")
        if vp:
            if not (vp[0] - tol <= spts <= vp[-1] + tol):
                range_bad.append(f"{label} outside captured video range {vp[0]:.2f}..{vp[-1]:.2f}s")
                report_lines.append(label + " (outside capture)")
                continue
            i = min(range(len(vp)), key=lambda k: abs(vp[k] - spts))
            dpts = vp[i] - spts
            is_idr = aus[i]["idr"]
            if abs(dpts) > tol:
                idr_bad.append(f"{label}: no access unit at splice PTS (nearest {dpts*1000:+.1f} ms)")
            elif c.require_idr_at_splice and not is_idr:
                idr_bad.append(f"{label}: access unit at splice point is not an IDR (slice types {sorted(aus[i]['slice_types'])}, frame {i})")
            elif c.require_idr_at_splice and not (aus[i]["has_sps"] and aus[i]["has_pps"]):
                idr_bad.append(f"{label}: IDR at splice point lacks in-band SPS/PPS")
            report_lines.append(f"{label}, AU {i} {'IDR' if is_idr else 'non-IDR'} ({dpts*1000:+.1f} ms)")
        else:
            report_lines.append(label)
    rep.check("scte35.splice_time", S, "splice_time + pts_adjustment lands inside the stream's timeline", not range_bad,
              "; ".join(range_bad) if range_bad else "; ".join(report_lines[:3]), standard=STD + "s.9.7.3 (splice_time), 9.6 (pts_adjustment)")
    rep.check("scte35.preroll", S, f"cue arrives >= {c.min_preroll_s:g} s before the splice point", not pre_bad,
              "; ".join(pre_bad) if pre_bad else f"{len(prerolls)} timed splice(s), shortest pre-roll {min(prerolls):.2f}s",
              standard="SCTE 35 s.8/operational practice (SCTE 67)")
    if vp:
        rep.check("scte35.idr_at_splice", S, "an IDR access unit (with SPS/PPS) sits exactly at the splice point", not idr_bad,
                  "; ".join(idr_bad) if idr_bad else "; ".join(report_lines[:3]), standard=STD + "s.6 (splice points) / SAP type 1-2")
    else:
        rep.skip("scte35.idr_at_splice", S, "IDR at splice point", "SKIPPED: no video stream to compare against")
