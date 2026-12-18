"""H.264 conformance checks: profile/level, SPS/VUI, GOP/IDR, B-frames, VBV/HRD."""
from __future__ import annotations

import json
import re
import shutil
import subprocess

from . import h264
from .tsparse import WRAP33, unwrap33

S = "Video (H.264)"
H264 = "ITU-T H.264 "


def _ffprobe_video(path):
    exe = shutil.which("ffprobe")
    if not exe:
        return None
    r = subprocess.run([exe, "-v", "error", "-select_streams", "v:0", "-show_streams", "-of", "json", path],
                       capture_output=True, text=True, timeout=300)
    try:
        return (json.loads(r.stdout).get("streams") or [None])[0]
    except ValueError:
        return None


def _trace_headers(path, secs=3):
    """ffmpeg -bsf trace_headers (independent SPS parser): dict of first-seen syntax elements."""
    exe = shutil.which("ffmpeg")
    if not exe:
        return None
    r = subprocess.run([exe, "-hide_banner", "-nostdin", "-v", "debug", "-t", str(secs), "-i", path, "-map", "0:v:0", "-c:v", "copy",
                        "-bsf:v", "trace_headers", "-f", "null", "-"], capture_output=True, text=True, timeout=300)
    out = {}
    for ln in r.stderr.splitlines():
        m = re.match(r"\[trace_headers[^\]]*\]\s+\d+\s+([A-Za-z0-9_]+)(?:\[\d+\])?\s+[01 ]*\s*=\s*(-?\d+)\s*$", ln)
        if m:
            out.setdefault(m.group(1), int(m.group(2)))
    return out


def extract_aus(ts, vpid):
    """Decode-order access units: dict(pts, dts, bytes, nals, idr, types, sps, ...)."""
    aus, sps, sps_by_id = [], None, {}
    for p in ts.pes.get(vpid, []):
        nals = h264.split_nals(p.data)
        au = {"pkt": p.pkt, "pkt_last": p.pkt_last, "pts": p.pts, "dts": p.dts if p.dts is not None else p.pts,
              "nal_types": [], "idr": False, "slice_types": set(), "bytes": len(p.data), "sei": [], "filler": 0,
              "has_aud": False, "has_sps": False, "has_pps": False, "recovery": False, "nal_count": len(nals)}
        for n in nals:
            t = n[0] & 0x1F
            au["nal_types"].append(t)
            if t == 9:
                au["has_aud"] = True
            elif t == 7:
                au["has_sps"] = True
                s = h264.parse_sps(n)
                if s:
                    sps_by_id[s["sps_id"]] = s
                    sps = s
                    au["sps"] = s
            elif t == 8:
                au["has_pps"] = True
            elif t == 5:
                au["idr"] = True
            elif t in (1, 5):
                pass
            elif t == 12:
                au["filler"] += len(n)
            if t in (1, 5, 2, 3, 4):
                st = h264.slice_type(n)
                if st is not None:
                    au["slice_types"].add(st)
            elif t == 6:
                for ptype, info in h264.parse_sei(n, sps):
                    au["sei"].append((ptype, info))
                    if ptype == 6:
                        au["recovery"] = True
        aus.append(au)
    return aus, sps


def hrd_simulate(aus, sps, rate_bps, cpb_bits, cbr, slack_bits):
    """Annex C style check. Returns dict(underflows, overflows, t0_req, ...)."""
    if not aus:
        return None
    tc = None
    v = sps.get("vui") or {}
    if v.get("timing_info_present") and v.get("num_units_in_tick"):
        tc = v["num_units_in_tick"] / v["time_scale"] * 2
        tc = v["num_units_in_tick"] * 2 / v["time_scale"] if v.get("fixed_frame_rate") is not None else tc
    dts = [d / 90000.0 for d in unwrap33([a["dts"] for a in aus])]
    cum, c = [], 0
    for a in aus:
        c += a["bytes"] * 8
        cum.append(c)
    # minimal initial CPB delay so that no picture underflows (leaky-bucket feasibility)
    t0_req = max(cum[i] / rate_bps - (dts[i] - dts[0]) for i in range(len(aus)))
    res = {"t0_req_s": t0_req, "start_fullness_bits": t0_req * rate_bps, "underflow": 0, "overflow": 0, "first_violation": None,
           "max_fullness_bits": 0.0, "min_slack_bits": None, "used_bp": False}
    # exact HRD timing from buffering period / pic timing SEI when present
    t_r = None
    bp0 = next(((i, info) for i, a in enumerate(aus) for pt, info in a["sei"] if pt == 0 and info.get("nal")), None)
    if bp0 and bp0[0] == 0 and cbr is not None:
        d0 = bp0[1]["nal"][0][0] / 90000.0
        t_r = [d0 + (dts[i] - dts[0]) for i in range(len(aus))]
        res["used_bp"] = True
        res["initial_cpb_removal_delay_s"] = d0
    if t_r is None:
        # no usable BP: assume the encoder filled the buffer to capacity before the first picture (worst case start)
        t_r = [cpb_bits / rate_bps + (dts[i] - dts[0]) for i in range(len(aus))]
        res["assumed_full_start"] = True
    removed = 0
    arrived_cap = cum[-1]
    min_slack = None
    for i, a in enumerate(aus):
        arrived = min(rate_bps * t_r[i], arrived_cap)
        # underflow: picture not completely received at its removal time
        slack = arrived - cum[i]
        if min_slack is None or slack < min_slack:
            min_slack = slack
        if cum[i] > rate_bps * t_r[i] + slack_bits:
            res["underflow"] += 1
            res["first_violation"] = res["first_violation"] or ("underflow", i, dts[i] - dts[0])
        fullness = arrived - removed
        res["max_fullness_bits"] = max(res["max_fullness_bits"], fullness)
        if cbr and fullness > cpb_bits + slack_bits and i + 1 < len(aus) and arrived < arrived_cap:
            res["overflow"] += 1
            res["first_violation"] = res["first_violation"] or ("overflow", i, dts[i] - dts[0])
        removed = cum[i]
    res["min_slack_bits"] = min_slack
    res["tc"] = tc
    return res


def check(ts, cfg, rep, path):
    c = cfg.video
    vpid = ts.video_pid()
    if vpid is None:
        rep.check("video.present", S, "video elementary stream present", False, "no video stream in PMT")
        return
    aus, sps = extract_aus(ts, vpid)
    st = ts.es_pids()[vpid][0]
    rep.check("video.codec", S, "video stream type is H.264 (0x1b)", st == 0x1B, f"stream_type 0x{st:02x} on PID 0x{vpid:x}", standard="ISO 13818-1 Table 2-34")
    if st != 0x1B or not aus or not sps:
        rep.check("video.sps", S, "SPS found in stream", False, "no parseable H.264 SPS")
        return
    rep.meta["video_frames"] = len(aus)
    p_name = h264.profile_name(sps["profile_idc"], sps["constraint_flags"])
    lvl = sps["level_idc"]
    # ---- profile / level
    rep.check("video.profile", S, f"profile in {c.allowed_profiles}", p_name in c.allowed_profiles,
              f"{p_name} (profile_idc {sps['profile_idc']}, constraint 0x{sps['constraint_flags']:02x})", measured=p_name, threshold=c.allowed_profiles,
              standard="ETSI TS 101 154 (HD H.264: High/Main profile)")
    rep.check("video.level", S, f"declared level <= {h264.level_text(c.max_level_idc)}", lvl <= c.max_level_idc,
              f"level {h264.level_text(lvl)} (level_idc {lvl})", measured=lvl, threshold=c.max_level_idc, standard="ETSI TS 101 154; " + H264 + "Annex A")
    rep.check("video.format", S, f"{c.width}x{c.height}, {c.chroma_format_idc and '4:2:0'} {c.bit_depth}-bit, progressive",
              (sps["width"], sps["height"]) == (c.width, c.height) and sps["chroma_format_idc"] == c.chroma_format_idc and
              sps["bit_depth_luma"] == c.bit_depth and sps["frame_mbs_only"] == 1,
              f"{sps['width']}x{sps['height']}, chroma_format_idc {sps['chroma_format_idc']}, {sps['bit_depth_luma']}-bit, frame_mbs_only={sps['frame_mbs_only']}",
              standard="ETSI TS 101 154")
    # level limits (H.264 Table A-1) vs measured stream
    if lvl in h264.LEVELS:
        mbps_max, fs_max, dpb_max, br_max, cpb_max = h264.LEVELS[lvl]
        f = h264.br_factor(sps["profile_idc"])
        fs = sps["width_mbs"] * sps["height_mbs"]
        fps_nom = c.fps_num / c.fps_den
        dpb_frames = min(dpb_max // fs, 16)
        problems = []
        if fs > fs_max:
            problems.append(f"frame size {fs} MB > MaxFS {fs_max}")
        if fs * fps_nom > mbps_max:
            problems.append(f"{fs*fps_nom:.0f} MB/s > MaxMBPS {mbps_max}")
        if sps["max_num_ref_frames"] > dpb_frames:
            problems.append(f"num_ref_frames {sps['max_num_ref_frames']} > MaxDpbFrames {dpb_frames}")
        hrd = ((sps.get("vui") or {}).get("nal_hrd")) or ((sps.get("vui") or {}).get("vcl_hrd"))
        if hrd:
            if hrd["bit_rate"][0] > br_max * 1000 * f:
                problems.append(f"HRD bit_rate {hrd['bit_rate'][0]/1000:.0f} kbit/s > MaxBR {br_max*f:.0f}")
            if hrd["cpb_size"][0] > cpb_max * 1000 * f:
                problems.append(f"HRD cpb_size {hrd['cpb_size'][0]/1000:.0f} kbit > MaxCPB {cpb_max*f:.0f}")
        dur_s = (unwrap33([a["dts"] for a in aus])[-1] - unwrap33([a["dts"] for a in aus])[0]) / 90000 or 1
        # peak 1 s window bitrate vs MaxBR
        win_peak = _window_peak_bps(aus, 1.0)
        if win_peak > br_max * 1000 * f:
            problems.append(f"peak 1 s bitrate {win_peak/1000:.0f} kbit/s > MaxBR {br_max*f:.0f} kbit/s")
        rep.check("video.level_limits", S, "stream respects the limits of its declared level (MaxFS/MaxMBPS/MaxDpbFrames/MaxBR/MaxCPB)", not problems,
                  "; ".join(problems) if problems else f"level {h264.level_text(lvl)}: {fs} MB/frame <= {fs_max}, {fs*fps_nom:.0f} MB/s <= {mbps_max}, peak 1 s {win_peak/1000:.0f} kbit/s <= {br_max*f:.0f}",
                  standard=H264 + "Table A-1")
    else:
        rep.check("video.level_limits", S, "declared level is a valid H.264 level", False, f"unknown level_idc {lvl}", standard=H264 + "Table A-1")

    # ---- VUI
    v = sps.get("vui")
    rep.check("video.vui_present", S, "SPS contains VUI", bool(v) or not c.require_vui, "VUI present" if v else "no vui_parameters in SPS", standard=H264 + "Annex E")
    if v:
        want = (c.colour_primaries, c.transfer_characteristics, c.matrix_coefficients)
        got = (v.get("primaries"), v.get("transfer"), v.get("matrix"))
        ok = v.get("colour_description_present") and got == want
        rep.check("video.vui_colour", S, f"colour primaries/transfer/matrix = {want} (BT.709)", ok or not c.require_colour_description,
                  f"primaries/transfer/matrix = {got}" if v.get("colour_description_present") else "colour_description_present_flag = 0 (colour unspecified)",
                  measured=got, threshold=want, standard="ITU-R BT.709; ETSI TS 101 154; " + H264 + "Table E-3/E-4")
        rep.check("video.vui_range", S, f"video range {'full' if c.full_range else 'limited (16-235)'}",
                  v.get("video_signal_type_present") and v.get("full_range") == c.full_range,
                  f"video_full_range_flag = {v.get('full_range')}" if v.get("video_signal_type_present") else "video_signal_type not present (range unspecified)",
                  standard="ITU-R BT.709 / BT.1886 (limited range)")
        want_fps = c.fps_num / c.fps_den
        if v.get("timing_info_present") and v.get("num_units_in_tick"):
            fps = v["time_scale"] / (2.0 * v["num_units_in_tick"])
            rep.check("video.vui_timing", S, f"timing_info matches {want_fps:g} fps", abs(fps - want_fps) < 0.001 and (v["fixed_frame_rate"] or not c.require_fixed_frame_rate),
                      f"time_scale {v['time_scale']} / (2*num_units_in_tick {v['num_units_in_tick']}) = {fps:.3f} fps, fixed_frame_rate_flag={int(v['fixed_frame_rate'])}",
                      measured=round(fps, 4), threshold=want_fps, standard=H264 + "E.2.1 (framerate = time_scale / (2 * num_units_in_tick))")
        else:
            rep.check("video.vui_timing", S, f"timing_info matches {want_fps:g} fps", not c.require_timing_info, "timing_info_present_flag = 0", standard=H264 + "Annex E")
        if v.get("sar") is not None or c.sar:
            rep.check("video.vui_sar", S, f"sample aspect ratio {c.sar[0]}:{c.sar[1]}", tuple(v["sar"] or ()) == tuple(c.sar) if v.get("sar") else False,
                      f"SAR {v['sar']}" if v.get("sar") else "aspect_ratio_info absent", standard=H264 + "Table E-1")
    # ---- cross-check against ffprobe and ffmpeg trace_headers (independent parsers)
    fp = _ffprobe_video(path)
    th = _trace_headers(path)
    if fp is None or th is None:
        rep.skip("video.crosscheck", S, "SPS parse cross-checked with ffprobe/trace_headers", "SKIPPED: ffprobe/ffmpeg missing")
    else:
        diffs = []
        fpl = {"High": "High", "Main": "Main", "Constrained Baseline": "Constrained Baseline"}
        if fp.get("profile") and fp["profile"] != p_name:
            diffs.append(f"profile own={p_name} ffprobe={fp['profile']}")
        if fp.get("level") and int(fp["level"]) != lvl:
            diffs.append(f"level own={lvl} ffprobe={fp['level']}")
        if (fp.get("width"), fp.get("height")) != (sps["width"], sps["height"]):
            diffs.append(f"size own={sps['width']}x{sps['height']} ffprobe={fp.get('width')}x{fp.get('height')}")
        if v:
            if th.get("num_units_in_tick") is not None and (th["num_units_in_tick"], th.get("time_scale")) != (v["num_units_in_tick"], v["time_scale"]):
                diffs.append(f"timing own={v['num_units_in_tick']}/{v['time_scale']} trace={th['num_units_in_tick']}/{th.get('time_scale')}")
            if v.get("colour_description_present") and th.get("colour_primaries") is not None and th["colour_primaries"] != v["primaries"]:
                diffs.append(f"colour_primaries own={v['primaries']} trace={th['colour_primaries']}")
            if th.get("video_full_range_flag") is not None and bool(th["video_full_range_flag"]) != bool(v.get("full_range")):
                diffs.append("full_range mismatch")
        rep.check("video.crosscheck", S, "own SPS/VUI parser agrees with ffprobe + ffmpeg trace_headers", not diffs, "; ".join(diffs) if diffs else
                  f"agree ({len(th)} syntax elements traced, e.g. num_units_in_tick={th.get('num_units_in_tick')}, time_scale={th.get('time_scale')})", engine="ffmpeg")

    # ---- cadence / timestamps
    pts = [x / 90000 for x in unwrap33([a["pts"] for a in aus if a["pts"] is not None])]
    dts = [x / 90000 for x in unwrap33([a["dts"] for a in aus if a["dts"] is not None])]
    nominal = c.fps_den / c.fps_num
    odd = [(i, dts[i] - dts[i - 1]) for i in range(1, len(dts)) if abs(dts[i] - dts[i - 1] - nominal) > c.cadence_tolerance_ms / 1000]
    rep.check("video.cadence", S, f"frame cadence {nominal*1000:.1f} ms +-{c.cadence_tolerance_ms:g} ms (no dropped/duplicated frames)", not odd,
              (f"{len(odd)} off-cadence interval(s), first at frame {odd[0][0]} ({odd[0][1]*1000:.1f} ms, t={dts[odd[0][0]]-dts[0]:.2f}s)" if odd else f"{len(aus)} frames, avg {(dts[-1]-dts[0])/(len(dts)-1)*1000:.3f} ms"),
              standard="program format 25 fps (ADR 0001)")
    # ---- B-frames / ordering / closed GOP
    has_b = [i for i, a in enumerate(aus) if 1 in a["slice_types"]]
    reorder = [i for i in range(len(aus)) if aus[i]["pts"] is not None and aus[i]["dts"] is not None and aus[i]["pts"] != aus[i]["dts"]]
    nrf = ((v or {}).get("bitstream_restriction") or {}).get("num_reorder_frames")
    prob = []
    if has_b and not c.allow_b_frames:
        prob.append(f"{len(has_b)} access unit(s) with B slices, first at frame {has_b[0]}")
    if reorder and not c.allow_b_frames:
        prob.append(f"{len(reorder)} AU(s) with PTS != DTS (reordering)")
    if nrf and not c.allow_b_frames:
        prob.append(f"num_reorder_frames={nrf} signalled")
    rep.check("video.no_bframes", S, "no B-frames / frame reordering (PTS == DTS), as configured", not prob, "; ".join(prob) if prob else f"{len(aus)} AUs, slice types {sorted({t for a in aus for t in a['slice_types']})} (0=P 2=I), num_reorder_frames={nrf}",
              standard="Open Playout program format policy (zerolatency)")
    recov = [i for i, a in enumerate(aus) if a["recovery"] and not a["idr"]]
    rep.check("video.closed_gop", S, "closed GOP: no open-GOP / recovery-point random access, every GOP starts with IDR", not recov and not has_b,
              f"{len(recov)} non-IDR recovery-point AU(s)" if recov else "all random access points are IDR", standard=H264 + "7.4.1.2.4 / SAP type 1")
    # ---- GOP / IDR
    idr_idx = [i for i, a in enumerate(aus) if a["idr"]]
    rep.check("video.starts_with_idr", S, "stream starts with an IDR access unit", bool(aus) and aus[0]["idr"], f"first AU nal types {aus[0]['nal_types'][:6]}", standard=H264 + "random access")
    want_gop = round(c.gop_seconds * c.fps_num / c.fps_den)
    if len(idr_idx) >= 2:
        gaps = [b - a for a, b in zip(idr_idx, idr_idx[1:])]
        bad = [(idr_idx[k], g) for k, g in enumerate(gaps) if (g - want_gop > c.gop_tolerance_frames) or (not c.allow_short_gop and want_gop - g > c.gop_tolerance_frames)]
        rep.check("video.gop", S, f"IDR every {want_gop} frames ({c.gop_seconds:g} s) +-{c.gop_tolerance_frames}", not bad,
                  (f"{len(bad)} irregular GOP(s), first at frame {bad[0][0]} length {bad[0][1]}" if bad else f"{len(idr_idx)} IDRs, GOP length {min(gaps)}..{max(gaps)} frames"),
                  measured={"min": min(gaps), "max": max(gaps)}, threshold=want_gop, standard="Open Playout config gop_seconds; HLS/DASH segmenting (<=2 s GOP)")
        mx = max(gaps) * c.fps_den / c.fps_num
        rep.check("video.max_idr_interval", S, f"max IDR spacing <= {c.max_idr_interval_s:g} s", mx <= c.max_idr_interval_s, f"{mx:.2f} s", measured=round(mx, 3), threshold=c.max_idr_interval_s)
    else:
        rep.info("video.gop", S, "GOP structure", f"only {len(idr_idx)} IDR in {len(aus)} frames (stream too short for GOP statistics)")
    missing = [i for i in idr_idx if not (aus[i]["has_sps"] and aus[i]["has_pps"])]
    rep.check("video.param_sets_at_idr", S, "SPS+PPS repeated in-band before every IDR (random access / splicing)", not missing,
              f"{len(missing)}/{len(idr_idx)} IDR AU(s) without SPS+PPS" if missing else f"all {len(idr_idx)} IDRs carry SPS+PPS", standard="ISO 13818-1 2.14.3.1; SCTE 35 splice points")
    noaud = [i for i, a in enumerate(aus) if not a["has_aud"]]
    rep.check("video.aud", S, "access unit delimiter in every AU", not noaud, f"{len(noaud)} AU(s) without AUD" if noaud else "AUD in all AUs", standard="ISO 13818-1 2.14.3.1 (H.264 in TS)")
    multi = [i for i, a in enumerate(aus) if a["nal_types"].count(9) > 1]
    rep.check("video.one_au_per_pes", S, "one access unit per PES packet", not multi, f"{len(multi)} PES with several AUDs" if multi else "ok")

    sl = [sum(1 for t in a["nal_types"] if t in (1, 5)) for a in aus]
    rep.info("video.slices", S, "slices per picture (informational)", f"{min(sl)}..{max(sl)} VCL NAL units per access unit" + (" (sliced-threads encoding; legal, but some hardware decoders/transcoders prefer 1 slice)" if max(sl) > 1 else ""),
             measured={"min": min(sl), "max": max(sl)}, standard=H264 + "7.4.1.2.3")

    # ---- Rate control: bitrate, VBV, HRD
    total_bits = sum(a["bytes"] for a in aus) * 8
    dur = (dts[-1] - dts[0]) + nominal if len(dts) > 1 else 0
    if dur >= cfg.ts.min_duration_s:
        avg = total_bits / dur
        dev = abs(avg / 1000 - c.expected_bitrate_kbps) / c.expected_bitrate_kbps * 100
        rep.check("video.bitrate", S, f"average video bitrate {c.expected_bitrate_kbps} kbit/s +-{c.bitrate_tolerance_pct:g} %", dev <= c.bitrate_tolerance_pct,
                  f"{avg/1000:.0f} kbit/s ({dev:.1f} % off), filler data {sum(a['filler'] for a in aus)} bytes", measured=round(avg), threshold=c.expected_bitrate_kbps * 1000, standard="encoder configuration")
        peaks = _window_peak_bps(aus, 1.0)
        rep.meta["video_peak_1s_kbps"] = round(peaks / 1000)
    hrd = (v or {}).get("nal_hrd") if v else None
    rep.check("video.hrd_present", S, "SPS signals CBR HRD (nal_hrd_parameters, cbr_flag=1)", bool(hrd and all(hrd["cbr"])) or not c.require_hrd,
              (f"nal_hrd present: bit_rate {hrd['bit_rate'][0]/1000:.0f} kbit/s, cpb_size {hrd['cpb_size'][0]/1000:.0f} kbit, cbr_flag={hrd['cbr'][0]}" if hrd else
               "no HRD parameters in SPS" + (f" (x264 reports: {_x264_hrd(aus)})" if _x264_hrd(aus) else "")),
              standard=H264 + "Annex C/E.1.2; ETSI TS 101 154 (HRD conformance)")
    cpb_kbit = c.expected_cpb_kbit if getattr(c, "expected_cpb_kbit", 0) else c.expected_bitrate_kbps * getattr(c, "expected_vbv_ms", 1000) / 1000.0
    if hrd:
        R, B, cbr = hrd["bit_rate"][0], hrd["cpb_size"][0], all(hrd["cbr"])
        src = "SPS HRD"
        rep.check("video.hrd_params", S, f"HRD bit_rate = {c.expected_bitrate_kbps} kbit/s, cpb_size = {cpb_kbit:.0f} kbit", R == c.expected_bitrate_kbps * 1000 and abs(B - cpb_kbit * 1000) <= 1000 * 0.05 * cpb_kbit,
                  f"bit_rate {R/1000:.0f} kbit/s, cpb_size {B/1000:.0f} kbit", standard="encoder configuration (program.rs)")
    else:
        R, B, cbr = c.expected_bitrate_kbps * 1000, cpb_kbit * 1000, None
        src = "configured rate/buffer (no HRD in SPS)"
    if len(aus) >= 10:
        sim = hrd_simulate(aus, sps, R, B, cbr, c.hrd_slack_bits)
        under_ok = sim["start_fullness_bits"] <= B + c.hrd_slack_bits and sim["underflow"] == 0
        rep.check("video.vbv_underflow", S, "VBV/CPB never underflows (no frame exceeds what the bucket has delivered)", under_ok,
                  f"{src}: R={R/1000:.0f} kbit/s B={B/1000:.0f} kbit; required initial fullness {sim['start_fullness_bits']/1000:.0f} kbit (limit {B/1000:.0f} kbit)"
                  + (f", {sim['underflow']} underflow(s), first at frame {sim['first_violation'][1]}" if sim["underflow"] else ""),
                  measured=round(sim["start_fullness_bits"]), threshold=int(B), standard=H264 + "Annex C.1.2 (CPB underflow); TR 101 290 3.3 Buffer_error")
        if cbr:
            rep.check("video.cbr_overflow", S, "CBR HRD never overflows (encoder pads to the constant rate)", sim["overflow"] == 0,
                      (f"{sim['overflow']} overflow(s), first at frame {sim['first_violation'][1]} (t={sim['first_violation'][2]:.2f}s); max CPB fullness {sim['max_fullness_bits']/1000:.0f} kbit > {B/1000:.0f} kbit"
                       if sim["overflow"] else f"max CPB fullness {sim['max_fullness_bits']/1000:.0f} kbit <= {B/1000:.0f} kbit" + (" (exact BP timing)" if sim["used_bp"] else " (assumed full start)")),
                      standard=H264 + "Annex C.1.2 (CBR: overflow not allowed); TR 101 290 3.3 Buffer_error")
        else:
            rep.na("video.cbr_overflow", S, "CBR HRD overflow", "no CBR HRD signalled; overflow is not a violation for a VBV-only (capped VBR) stream")
        # how CBR is the stream? ratio of min/max 1 s window to rate
        mn, mxw = _window_minmax_bps(aus, 1.0)
        rep.info("video.cbr_profile", S, "1 s window bitrate (min..max)", f"{mn/1000:.0f}..{mxw/1000:.0f} kbit/s vs configured {R/1000:.0f} kbit/s", measured={"min_kbps": round(mn / 1000), "max_kbps": round(mxw / 1000)})
    else:
        rep.info("video.vbv_underflow", S, "VBV/HRD simulation", f"only {len(aus)} frames; need >= 10")


def _x264_hrd(aus):
    for a in aus:
        for pt, info in a["sei"]:
            if pt == 5 and "text" in info:
                m = re.search(r"nal_hrd=(\w+)", info["text"])
                if m:
                    return f"nal_hrd={m.group(1)}"
    return None


def _window_series(aus, win):
    dts = [x / 90000 for x in unwrap33([a["dts"] for a in aus])]
    out, j, acc = [], 0, 0
    for i in range(len(aus)):
        acc += aus[i]["bytes"] * 8
        while dts[i] - dts[j] >= win:
            acc -= aus[j]["bytes"] * 8
            j += 1
        if dts[i] - dts[0] >= win - 1e-9:
            out.append(acc / win)
    return out


def _window_peak_bps(aus, win):
    s = _window_series(aus, win)
    return max(s) if s else sum(a["bytes"] for a in aus) * 8 / max(win, 1e-9)


def _window_minmax_bps(aus, win):
    s = _window_series(aus, win)
    return (min(s), max(s)) if s else (0, 0)
