"""ETSI TR 101 290 transport-stream checks.

Own implementation on the demuxed model (deterministic timing on the PCR timeline) plus
independent TSDuck cross-checks. Each result carries the TR 101 290 error name.
Capture timing note: a file/SRT capture carries no arrival timestamps, so "time" is the
PCR timeline (exact for the CBR mux this server produces).
"""
from __future__ import annotations

from collections import defaultdict

from . import tsduck
from .tsparse import PKT, PCR_WRAP, WRAP33, SCTE35_TYPE, VIDEO_TYPES, crc32_mpeg  # noqa: F401

S = "TS layer (ETSI TR 101 290)"
TR = "ETSI TR 101 290 v1.4.1 "


def _fmt_t(t):
    return f"{t:.3f}s"


def _gaps(times, t_start):
    """Yield (gap, t_prev, t_cur) for consecutive occurrences, incl. head gap from stream start."""
    prev = t_start
    for t in times:
        yield t - prev, prev, t
        prev = t


def check_ts(ts, cfg, rep):
    c = cfg.ts
    if ts.total == 0 or not ts.clock or not ts.clock.ok:
        rep.check("tr.parse", S, "stream contains PCR and packets", False,
                  f"packets={ts.total}, PCRs={len(ts.pcrs)}: cannot establish a timeline")
        return
    t0, t_end = ts.t(0), ts.t(ts.total - 1)
    dur = t_end - t0
    rep.meta["ts_packets"] = ts.total
    rep.meta["ts_duration_s"] = round(dur, 3)
    rep.meta["ts_mux_bitrate_bps"] = round(ts.clock.rate_bps())
    rep.meta["pids"] = {f"0x{p:x}": len(v) for p, v in sorted(ts.pid_pkts.items())}

    # ---------------- Priority 1
    rep.check("tr.sync_byte", S, "sync byte 0x47 on every packet", not ts.bad_sync and ts.trailing == 0,
              f"{len(ts.bad_sync)} bad sync byte(s)" + (f", first at packet {ts.bad_sync[0]}" if ts.bad_sync else "")
              + (f"; {ts.trailing} stray byte(s) at end (truncated packet)" if ts.trailing else "") if (ts.bad_sync or ts.trailing) else f"{ts.total} packets aligned",
              tr101290="1.2 Sync_byte_error", measured=len(ts.bad_sync), threshold=0, standard=TR + "5.2.1")
    rep.check("tr.sync_loss", S, "no loss of synchronisation", ts.sync_loss_events == 0,
              f"{ts.sync_loss_events} sync loss event(s) (>= {c.sync_loss_consecutive} consecutive bad sync bytes)" if ts.sync_loss_events else "no sync loss",
              tr101290="1.1 TS_sync_loss", measured=ts.sync_loss_events, threshold=0, standard=TR + "5.2.1")

    # PAT
    pat_secs = [s for s in ts.sections.get(0, []) if s.table_id == 0 and s.crc_ok is not False]
    pat_other = [s for s in ts.sections.get(0, []) if s.table_id != 0]
    pat_scr = ts.scrambled.get(0, 0)
    problems = []
    if not pat_secs:
        problems.append("no valid PAT section in stream")
    else:
        gaps = list(_gaps([ts.t(s.pkt) for s in pat_secs], t0))
        g, a, b = max(gaps)
        if g * 1000 > c.pat_max_interval_ms:
            problems.append(f"PAT gap {g*1000:.0f} ms > {c.pat_max_interval_ms:.0f} ms between {_fmt_t(a)} and {_fmt_t(b)}")
        pat_iv = [(ts.t(y.pkt) - ts.t(x.pkt)) * 1000 for x, y in zip(pat_secs, pat_secs[1:])]
        if pat_iv:
            rep.meta["pat_interval_ms"] = {"min": round(min(pat_iv), 1), "max": round(max(pat_iv), 1), "n": len(pat_secs)}
    if pat_other:
        problems.append(f"{len(pat_other)} section(s) with table_id != 0x00 on PID 0")
    if pat_scr:
        problems.append(f"{pat_scr} scrambled packet(s) on PID 0")
    pm = rep.meta.get("pat_interval_ms")
    rep.check("tr.pat_error", S, f"PAT present, repeated <= {c.pat_max_interval_ms:.0f} ms, table_id 0x00, not scrambled", not problems,
              "; ".join(problems) if problems else (f"{pm['n']} PATs, interval {pm['min']}..{pm['max']} ms (max incl. head gap OK)" if pm else "1 PAT"),
              tr101290="1.3.a PAT_error", measured=pm, threshold=c.pat_max_interval_ms, standard=TR + "5.2.1")

    # PMT
    pmt_problems, pmt_stats = [], {}
    if not ts.pat:
        pmt_problems.append("no PAT, so no PMT can be referenced")
    for prog, pid in ts.pat.items():
        secs = [s for s in ts.sections.get(pid, []) if s.table_id == 2 and s.crc_ok is not False]
        if not secs:
            pmt_problems.append(f"program {prog}: no valid PMT section on PID 0x{pid:x}")
            continue
        gaps = list(_gaps([ts.t(s.pkt) for s in secs], t0))
        g, a, b = max(gaps)
        iv = [(ts.t(y.pkt) - ts.t(x.pkt)) * 1000 for x, y in zip(secs, secs[1:])]
        pmt_stats[f"0x{pid:x}"] = {"n": len(secs), "min_ms": round(min(iv), 1) if iv else None, "max_ms": round(max(iv), 1) if iv else None}
        if g * 1000 > c.pmt_max_interval_ms:
            pmt_problems.append(f"PMT 0x{pid:x} gap {g*1000:.0f} ms > {c.pmt_max_interval_ms:.0f} ms between {_fmt_t(a)} and {_fmt_t(b)}")
        if ts.scrambled.get(pid):
            pmt_problems.append(f"PMT PID 0x{pid:x} scrambled")
        other = [s for s in ts.sections.get(pid, []) if s.table_id != 2]
        if other:
            pmt_problems.append(f"PMT PID 0x{pid:x}: {len(other)} section(s) with table_id != 0x02")
    rep.meta["pmt_interval"] = pmt_stats
    rep.check("tr.pmt_error", S, f"PMT of every program repeated <= {c.pmt_max_interval_ms:.0f} ms, not scrambled", not pmt_problems,
              "; ".join(pmt_problems) if pmt_problems else "; ".join(f"{k}: {v['n']} PMTs, interval {v['min_ms']}..{v['max_ms']} ms" for k, v in pmt_stats.items()),
              tr101290="1.5.a PMT_error", measured=pmt_stats, threshold=c.pmt_max_interval_ms, standard=TR + "5.2.1")
    # TS_ID/ES sanity (informational but important): at least one video + one audio, one PCR PID referenced
    es = ts.es_pids()
    pcr_pid = ts.pcr_pid()
    rep.check("tr.pcr_pid_in_pmt", S, "PMT declares a PCR PID that carries PCR and is part of the program",
              pcr_pid is not None and (pcr_pid in es) and any(p[1] == pcr_pid for p in ts.pcrs),
              f"PCR_PID={pcr_pid}, streams={sorted(es)}", tr101290="2.3 (prerequisite)", standard="ISO 13818-1 2.4.4.8")

    # CC
    ccs = defaultdict(int)
    for pid, *_ in ts.cc_errors:
        ccs[pid] += 1
    first = ts.cc_errors[0] if ts.cc_errors else None
    rep.check("tr.cc", S, "continuity counters (no lost/out-of-order/repeated-twice packets)", not ts.cc_errors,
              (f"{len(ts.cc_errors)} error(s): " + ", ".join(f"PID 0x{p:x}={n}" for p, n in ccs.items())
               + f"; first at packet {first[1]} (t={_fmt_t(ts.t(first[1]))}) PID 0x{first[0]:x} cc {first[2]}->{first[3]}") if first else
              f"0 errors" + (f" ({sum(ts.dup_packets.values())} legal single duplicate packet(s): " + ", ".join(f"0x{p:x}={n}" for p, n in ts.dup_packets.items()) + ")" if ts.dup_packets else ""),
              tr101290="1.4 Continuity_count_error", measured=len(ts.cc_errors), threshold=0, standard=TR + "5.2.1; ISO 13818-1 2.4.3.3")

    # PID timeout
    referenced = {0} | set(ts.pat.values()) | set(es)
    if pcr_pid is not None:
        referenced.add(pcr_pid)
    bad = []
    for pid in sorted(referenced):
        times = [ts.t(n) for n in ts.pid_pkts.get(pid, [])]
        if not times:
            bad.append(f"PID 0x{pid:x} never occurs")
            continue
        g, a, b = max(_gaps(times, t0))
        if g > c.pid_timeout_s:
            bad.append(f"PID 0x{pid:x} absent {g:.2f}s ({_fmt_t(a)}..{_fmt_t(b)})")
    rep.check("tr.pid_error", S, f"every referenced PID occurs at least every {c.pid_timeout_s:g} s", not bad,
              "; ".join(bad) if bad else f"{len(referenced)} referenced PIDs all present",
              tr101290="1.6 PID_error", threshold=c.pid_timeout_s, standard=TR + "5.2.1 (period user defined)")

    # ---------------- Priority 2
    rep.check("tr.tei", S, "no transport_error_indicator", not ts.tei,
              f"{len(ts.tei)} packet(s), first at packet {ts.tei[0]}" if ts.tei else "0 packets",
              tr101290="2.1 Transport_error", measured=len(ts.tei), threshold=0, standard=TR + "5.2.2")
    crc_bad, crc_total = [], 0
    for pid, secs in ts.sections.items():
        for s in secs:
            if s.crc_ok is None:
                continue
            crc_total += 1
            if not s.crc_ok:
                crc_bad.append(s)
    rep.check("tr.crc", S, "CRC-32 of all PSI/SI sections", not crc_bad,
              (f"{len(crc_bad)}/{crc_total} section(s) with bad CRC, first PID 0x{crc_bad[0].pid:x} table 0x{crc_bad[0].table_id:02x} at t={_fmt_t(ts.t(crc_bad[0].pkt))}" if crc_bad else f"{crc_total} sections verified"),
              tr101290="2.2 CRC_error", measured=len(crc_bad), threshold=0, standard=TR + "5.2.2")

    pp = [x for x in ts.pcrs if x[1] == pcr_pid]
    rep.check("tr.pcr_present", S, "PCR present on the PCR PID", len(pp) >= 2, f"{len(pp)} PCRs on PID {pcr_pid}", tr101290="2.3 (prerequisite)")
    if len(pp) >= 2:
        rep_bad, disc_bad, ivs = [], [], []
        last = None
        for n, _pid, v, d, _r in pp:
            if last is not None and not d:
                dv = v - last[2]
                if dv < -PCR_WRAP // 2:
                    dv += PCR_WRAP
                dt = dv / 27e6
                ivs.append(dt)
                if dt > c.pcr_repetition_max_ms / 1000 and 0 <= dt <= c.pcr_discontinuity_max_ms / 1000:
                    rep_bad.append((n, dt))
                if dt < 0 or dt > c.pcr_discontinuity_max_ms / 1000:
                    disc_bad.append((n, dt))
            last = (n, _pid, v)
        mx = max(ivs) if ivs else 0
        rep.meta["pcr_interval_ms"] = {"min": round(min(ivs) * 1000, 3), "max": round(mx * 1000, 3), "mean": round(sum(ivs) / len(ivs) * 1000, 3), "n": len(pp)}
        rep.check("tr.pcr_repetition", S, f"PCR repetition <= {c.pcr_repetition_max_ms:g} ms", not rep_bad and not disc_bad,
                  (f"{len(rep_bad) + len(disc_bad)} interval(s) too long; max {mx*1000:.2f} ms; first at packet {(rep_bad or disc_bad)[0][0]} (t={_fmt_t(ts.t((rep_bad or disc_bad)[0][0]))}, {(rep_bad or disc_bad)[0][1]*1000:.2f} ms)"
                   if (rep_bad or disc_bad) else f"{len(pp)} PCRs, interval {min(ivs)*1000:.2f}..{mx*1000:.2f} ms"),
                  tr101290="2.3a PCR_repetition_error", measured=round(mx * 1000, 3), threshold=c.pcr_repetition_max_ms, standard=TR + "5.2.2")
        rep.check("tr.pcr_discontinuity", S, "no unsignalled PCR discontinuity (delta in 0..100 ms or discontinuity_indicator)", not disc_bad,
                  (f"{len(disc_bad)} unsignalled jump(s), first at packet {disc_bad[0][0]} delta {disc_bad[0][1]*1000:.1f} ms" if disc_bad else "none"),
                  tr101290="2.3b PCR_discontinuity_indicator_error", measured=len(disc_bad), threshold=0, standard=TR + "5.2.2; ISO 13818-1 2.4.3.5")
        # accuracy: PCR value vs linear (CBR) byte-position model, per segment between signalled discontinuities
        if not getattr(c, "assume_cbr", True):
            rep.na("tr.pcr_accuracy", S, "PCR accuracy", "assume_cbr=false", tr101290="2.4 PCR_accuracy_error")
        else:
            segs, cur = [], []
            for n, _p, v, d, _r in pp:
                if d and cur:
                    segs.append(cur)
                    cur = []
                cur.append((n, v))
            segs.append(cur)
            worst, nbad, ntot, wn = 0.0, 0, 0, None
            for seg in segs:
                if len(seg) < 3:
                    continue
                xs, ys, off = [], [], 0
                prev = None
                for n, v in seg:
                    if prev is not None and v - prev < -PCR_WRAP // 2:
                        off += PCR_WRAP
                    prev = v
                    xs.append(n * PKT * 8.0)
                    ys.append((v + off) / 27e6)
                m = len(xs)
                mx_, my_ = sum(xs) / m, sum(ys) / m
                sxx = sum((x - mx_) ** 2 for x in xs)
                slope = sum((x - mx_) * (y - my_) for x, y in zip(xs, ys)) / sxx
                for (n, _v), x, y in zip(seg, xs, ys):
                    r = abs(y - (my_ + slope * (x - mx_))) * 1e9
                    ntot += 1
                    if r > c.pcr_accuracy_max_ns:
                        nbad += 1
                    if r > worst:
                        worst, wn = r, n
            rep.meta["pcr_accuracy_max_ns"] = round(worst, 1)
            rep.check("tr.pcr_accuracy", S, f"PCR accuracy +-{c.pcr_accuracy_max_ns:g} ns vs CBR byte-position model", nbad == 0,
                      f"max deviation {worst:.0f} ns (at packet {wn}); {nbad}/{ntot} PCRs outside +-{c.pcr_accuracy_max_ns:g} ns" if nbad else f"max deviation {worst:.0f} ns over {ntot} PCRs",
                      tr101290="2.4 PCR_accuracy_error", measured=round(worst, 1), threshold=c.pcr_accuracy_max_ns, standard=TR + "5.2.2")

    # PTS repetition
    for pid in sorted(es):
        st = es[pid][0]
        if st == SCTE35_TYPE:
            continue
        items = [p for p in ts.pes.get(pid, []) if p.pts is not None]
        if len(items) < 2:
            rep.check(f"tr.pts_repetition.0x{pid:x}", S, f"PID 0x{pid:x} carries PTS", False, f"{len(items)} PES with PTS", tr101290="2.5 PTS_error")
            continue
        g, a, b = max(_gaps([ts.t(p.pkt) for p in items[1:]], ts.t(items[0].pkt)))
        rep.check(f"tr.pts_repetition.0x{pid:x}", S, f"PTS repetition PID 0x{pid:x} <= {c.pts_repetition_max_ms:g} ms", g * 1000 <= c.pts_repetition_max_ms,
                  f"max gap between PTS-bearing PES {g*1000:.0f} ms ({_fmt_t(a)}..{_fmt_t(b)}), {len(items)} PES",
                  tr101290="2.5 PTS_error", measured=round(g * 1000, 1), threshold=c.pts_repetition_max_ms, standard=TR + "5.2.2")
    rep.check("tr.cat", S, "no scrambling / CAT not required (clear stream)", not any(ts.scrambled.values()) and 1 not in ts.pid_pkts,
              f"scrambled packets: {sum(ts.scrambled.values())}", tr101290="2.6 CAT_error", standard=TR + "5.2.2")

    # ---------------- Priority 3
    known = referenced | {1, 0x10, 0x11, 0x12, 0x13, 0x14, 0x1FFF} | set(ts.scte35_pids())
    unref = sorted(p for p in ts.pid_pkts if p not in known)
    rep.check("tr.unreferenced_pid", S, "no unreferenced PIDs", not unref,
              ("unreferenced PID(s): " + ", ".join(f"0x{p:x} ({len(ts.pid_pkts[p])} pkts)" for p in unref)) if unref else "all PIDs referenced by PAT/PMT",
              tr101290="3.4 Unreferenced_PID", standard=TR + "5.2.3")
    si_pids = {0x10: "NIT", 0x11: "SDT/BAT", 0x12: "EIT", 0x14: "TDT/TOT"}
    for pid, name in si_pids.items():
        present = pid in ts.pid_pkts
        if c.require_dvb_si:
            rep.check(f"tr.si.{name.lower().replace('/', '_')}", S, f"{name} present (DVB SI required by config)", present,
                      "" if present else f"PID 0x{pid:x} absent", tr101290={0x10: "3.1 NIT_error", 0x11: "3.5 SDT_error", 0x12: "3.6 EIT_error", 0x14: "3.8 TDT_error"}[pid])
        else:
            rep.na(f"tr.si.{name.lower().replace('/', '_')}", S, f"{name} (DVB SI)", f"not applicable: bare PAT/PMT SRT contribution stream, {'present' if present else 'absent'}; enable ts.require_dvb_si to enforce",
                   tr101290={0x10: "3.1 NIT_error", 0x11: "3.5 SDT_error", 0x12: "3.6 EIT_error", 0x14: "3.8 TDT_error"}[pid])
    rep.na("tr.empty_buffer", S, "Empty_buffer_error / Data_delay_error", "needs T-STD model of the decoder side; see video.vbv + tr.stc_dts for the EB underflow proxy",
           tr101290="3.7 Empty_buffer_error / 3.8 Data_delay_error")

    # T-STD proxy (Buffer_error): each video AU must be fully delivered before its DTS
    vpid = ts.video_pid()
    if vpid is not None and ts.pes.get(vpid):
        under, worst_margin, max_delay, maxn = [], 1e9, 0.0, 0
        for p in ts.pes[vpid]:
            ref = p.dts if p.dts is not None else p.pts
            if ref is None:
                continue
            tarr_end, tarr_start = ts.t(p.pkt_last), ts.t(p.pkt)
            dts_s = ref / 90000.0
            k = round((tarr_end - dts_s) / (WRAP33 / 90000.0))
            dts_s += k * WRAP33 / 90000.0
            margin = dts_s - tarr_end
            if margin < -cfg.video.stc_dts_margin_ms / 1000 - 1e-9:
                under.append((p.pkt, margin))
            worst_margin = min(worst_margin, margin)
            if dts_s - tarr_start > max_delay:
                max_delay, maxn = dts_s - tarr_start, p.pkt
        rep.meta["dts_minus_arrival_end_min_ms"] = round(worst_margin * 1000, 2)
        rep.meta["max_decode_delay_ms"] = round(max_delay * 1000, 1)
        rep.check("tr.stc_dts", S, "every video AU fully delivered before its DTS (EB underflow, T-STD proxy)", not under,
                  (f"{len(under)} AU(s) delivered late, worst {min(m for _, m in under)*1000:.1f} ms, first at packet {under[0][0]} (t={_fmt_t(ts.t(under[0][0]))})" if under else f"min margin {worst_margin*1000:.1f} ms"),
                  tr101290="3.3 Buffer_error (EB underflow proxy)", measured=round(worst_margin * 1000, 2), threshold=0, standard="ISO 13818-1 2.4.2 T-STD; " + TR + "5.2.3")
        rep.check("tr.decode_delay", S, f"DTS - PCR(first byte of AU) <= {cfg.video.max_decode_delay_ms:g} ms (EB overflow proxy)", max_delay * 1000 <= cfg.video.max_decode_delay_ms,
                  f"max {max_delay*1000:.0f} ms (at packet {maxn})", tr101290="3.3 Buffer_error (EB overflow proxy)",
                  measured=round(max_delay * 1000, 1), threshold=cfg.video.max_decode_delay_ms, standard="ISO 13818-1 2.4.2")
    # mux bitrate
    rate = ts.clock.rate_bps()
    if c.expected_mux_kbps:
        dev = abs(rate / 1000 - c.expected_mux_kbps) / c.expected_mux_kbps * 100
        rep.check("tr.mux_bitrate", S, f"mux bitrate ~ {c.expected_mux_kbps} kbit/s +-{c.mux_bitrate_tolerance_pct:g} %", dev <= c.mux_bitrate_tolerance_pct,
                  f"PCR-derived {rate/1000:.1f} kbit/s ({dev:.2f} % off)", measured=round(rate), threshold=c.expected_mux_kbps)
    else:
        rep.info("tr.mux_bitrate", S, "mux bitrate (PCR-derived)", f"{rate/1000:.1f} kbit/s, null packets {ts.null_packets} ({ts.null_packets*100/ts.total:.1f} %)", measured=round(rate))


def check_tsduck(path, ts, cfg, rep):
    """Independent cross-check with TSDuck. All checks are SKIPPED (never passed) if it is missing."""
    ids = [
        ("tsd.analyze", "tsanalyze: no invalid sync / transport errors / PCR/PTS leaps / unexpected discontinuities", "1.1/1.2/2.1/1.4"),
        ("tsd.continuity", "tsp -P continuity: no continuity errors", "1.4 Continuity_count_error"),
        ("tsd.psi_repetition", f"tsanalyze: PAT/PMT table repetition <= {cfg.ts.pat_max_interval_ms:.0f} ms", "1.3.a PAT_error / 1.5.a PMT_error"),
        ("tsd.pcr_accuracy", f"tsp -P pcrverify: PCR jitter <= {cfg.ts.pcr_accuracy_max_ns:g} ns", "2.4 PCR_accuracy_error"),
        ("tsd.error_analysis", "tsanalyze --error-analysis: no errors", "various"),
        ("tsd.sections", "tstables: PAT/PMT sections parse (CRC valid) consistent with own parser", "2.2 CRC_error"),
    ]
    if not tsduck.available():
        for rid, name, tr in ids:
            rep.skip(rid, S, name, "SKIPPED: tsduck missing (install: brew install tsduck / see docs/quality-gate.md); own parser results above still apply", tr101290=tr, engine="tsduck")
        return
    rep.meta["tsduck"] = tsduck.version()
    j = tsduck.analyze_json(path)
    if not j:
        rep.check("tsd.analyze", S, ids[0][1], False, "tsanalyze produced no JSON", tr101290=ids[0][2], engine="tsduck")
    else:
        pk = j["ts"]["packets"]
        probs = []
        if pk["invalid-syncs"]:
            probs.append(f"{pk['invalid-syncs']} invalid sync")
        if pk["transport-errors"]:
            probs.append(f"{pk['transport-errors']} transport errors")
        for p in j["pids"]:
            pp = p.get("packets", {})
            pid = p.get("id", p.get("pid"))
            for k in ("discontinuities", "pcr-leap", "pts-leap", "dts-leap", "invalid-scrambling"):
                if pp.get(k):
                    probs.append(f"PID {pid} {k}={pp[k]}")
        unref = j["ts"].get("pids", {}).get("unreferenced", 0)
        if unref:
            probs.append(f"{unref} unreferenced PID(s)")
        rep.check("tsd.analyze", S, ids[0][1], not probs, "; ".join(probs) if probs else f"{pk['total']} packets clean, pcr-bitrate {j['ts'].get('pcr-bitrate')} b/s",
                  tr101290=ids[0][2], engine="tsduck")
        bad = []
        seen = []
        for t in j.get("tables", []):
            if t["pid"] == 0 or t["tid"] == 2:
                seen.append(f"{'PAT' if t['pid'] == 0 else 'PMT'} {t['min-repetition-ms']}..{t['max-repetition-ms']} ms")
                limit = cfg.ts.pat_max_interval_ms if t["pid"] == 0 else cfg.ts.pmt_max_interval_ms
                if t["max-repetition-ms"] > limit:
                    bad.append(f"{'PAT' if t['pid'] == 0 else 'PMT'} max repetition {t['max-repetition-ms']} ms")
        rep.check("tsd.psi_repetition", S, ids[2][1], not bad and bool(seen), "; ".join(bad) if bad else ("; ".join(seen) if seen else "no PAT/PMT tables seen"),
                  tr101290=ids[2][2], engine="tsduck")
    ce = tsduck.continuity(path)
    rep.check("tsd.continuity", S, ids[1][1], not ce, f"{len(ce)} report(s): {ce[0]}" if ce else "no continuity errors reported", tr101290=ids[1][2], engine="tsduck")
    rate = ts.clock.rate_bps() if ts.clock and ts.clock.ok else None
    pv = tsduck.pcrverify(path, jitter_units=cfg.ts.pcr_accuracy_max_ns * 27e6 / 1e9, bitrate=rate)
    if pv is None:
        rep.check("tsd.pcr_accuracy", S, ids[3][1], False, "pcrverify output not understood", tr101290=ids[3][2], engine="tsduck")
    else:
        rep.check("tsd.pcr_accuracy", S, ids[3][1], pv["jitter_violations"] == 0,
                  f"{pv['ok']} PCR OK, {pv['jitter_violations']} beyond limit, {pv['unchecked']} unchecked", tr101290=ids[3][2], engine="tsduck",
                  measured=pv["jitter_violations"], threshold=0)
    lines, count = tsduck.error_analysis(path)
    real = []
    for ln in lines:
        low = ln.lower()
        if "duplicated ts packets" in low:
            continue
        if any(x in low for x in ("no sdt", "no bat", "no tdt", "no tot", "no nit", "no eit")) and not cfg.ts.require_dvb_si:
            continue
        real.append(ln)
    rep.check("tsd.error_analysis", S, ids[4][1], not real,
              ("; ".join(real[:4]) + (f" (+{len(real)-4} more)" if len(real) > 4 else "")) if real else f"{count or 0} reported, all benign/non-applicable (duplicate-packet notices, DVB SI absent)",
              tr101290=ids[4][2], engine="tsduck")
    # sections: PAT/PMT parse count vs own
    pids = [0] + list(ts.pat.values())
    sl = tsduck.tables(path, pids)
    n_pat_ts = sum(1 for x in sl if "TID 0x00" in x)
    n_pmt_ts = sum(1 for x in sl if "TID 0x02" in x)
    own_pat = sum(1 for s in ts.sections.get(0, []) if s.table_id == 0 and s.crc_ok)
    own_pmt = sum(1 for pid in ts.pat.values() for s in ts.sections.get(pid, []) if s.table_id == 2 and s.crc_ok)
    # tstables --all-sections reports every valid (CRC ok) section once
    ok = (n_pat_ts == own_pat and n_pmt_ts == own_pmt)
    if not ok:
        ok = (0 <= own_pat - n_pat_ts <= ts.dup_packets.get(0, 0)) and (0 <= own_pmt - n_pmt_ts <= sum(ts.dup_packets.get(p, 0) for p in ts.pat.values()))
    rep.check("tsd.sections", S, ids[5][1], ok, f"tstables PAT/PMT sections {n_pat_ts}/{n_pmt_ts}; own parser CRC-valid {own_pat}/{own_pmt}", tr101290=ids[5][2], engine="tsduck")
