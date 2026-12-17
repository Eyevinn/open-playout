"""Audio checks: AAC parameters, EBU R128 loudness, A/V sync and drift."""
from __future__ import annotations

import re
import shutil
import subprocess

from .tsparse import unwrap33

S = "Audio / A-V sync"
ADTS_RATES = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350]
AAC_PROFILES = {0: "Main", 1: "LC", 2: "SSR", 3: "LTP"}


def parse_adts(data):
    """Return list of (profile, rate, channels, frame_len, offset) and whether the payload had stray bytes."""
    out, i, stray = [], 0, 0
    while i + 7 <= len(data):
        if data[i] != 0xFF or (data[i + 1] & 0xF0) != 0xF0:
            i += 1
            stray += 1
            continue
        flen = ((data[i + 3] & 3) << 11) | (data[i + 4] << 3) | (data[i + 5] >> 5)
        if flen < 7:
            break
        idx = (data[i + 2] >> 2) & 0xF
        rate = ADTS_RATES[idx] if idx < len(ADTS_RATES) else None
        ch = ((data[i + 2] & 1) << 2) | (data[i + 3] >> 6)
        out.append((((data[i + 2] >> 6) & 3), rate, ch, flen, i))
        i += flen
    return out, stray


def ebur128(path, stream="0:a:0", extra=""):
    exe = shutil.which("ffmpeg")
    if not exe:
        return None
    cmd = [exe, "-hide_banner", "-nostats", "-nostdin", "-i", path, "-map", stream, "-af", "ebur128=peak=true" + extra, "-f", "null", "-"]
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=1800)
    txt = r.stderr
    # summary block at the end
    i = txt.rfind("Summary:")
    if i < 0:
        return None
    s = txt[i:]
    def g(pat):
        m = re.search(pat, s)
        return float(m.group(1)) if m else None
    return {"integrated": g(r"I:\s+(-?[\d.]+|-inf)\s+LUFS"), "lra": g(r"LRA:\s+(-?[\d.]+)\s+LU"),
            "true_peak": g(r"Peak:\s+(-?[\d.]+|-inf)\s+dBFS")}


def silence(path, db, min_s):
    exe = shutil.which("ffmpeg")
    r = subprocess.run([exe, "-hide_banner", "-nostats", "-nostdin", "-i", path, "-map", "0:a:0", "-af", f"silencedetect=n={db}dB:d={min_s}", "-f", "null", "-"],
                       capture_output=True, text=True, timeout=1800)
    starts = [float(x) for x in re.findall(r"silence_start:\s*(-?[\d.]+)", r.stderr)]
    durs = [float(x) for x in re.findall(r"silence_duration:\s*([\d.]+)", r.stderr)]
    return starts, durs


def _slope(xs, ys):
    n = len(xs)
    mx, my = sum(xs) / n, sum(ys) / n
    sxx = sum((x - mx) ** 2 for x in xs)
    return sum((x - mx) * (y - my) for x, y in zip(xs, ys)) / sxx if sxx else 0.0


def check(ts, cfg, rep, path, reference=None):
    c = cfg.audio
    apids = ts.audio_pids()
    if not apids:
        rep.check("audio.present", S, "audio elementary stream present", False, "no audio stream in PMT")
        return
    apid = apids[0]
    st = ts.es_pids()[apid][0]
    rep.check("audio.stream_type", S, "audio stream type is AAC ADTS (0x0f)", st == 0x0F, f"stream_type 0x{st:02x} on PID 0x{apid:x}", standard="ISO 13818-1 Table 2-34")
    frames_total, per_pes, stray = [], [], 0
    for p in ts.pes.get(apid, []):
        fr, sb = parse_adts(p.data)
        stray += sb
        per_pes.append((p, fr))
        frames_total += fr
    if not frames_total:
        rep.check("audio.adts", S, "ADTS frames parse", False, "no ADTS frames found")
        return
    profs = {AAC_PROFILES.get(f[0], f[0]) for f in frames_total}
    rates = {f[1] for f in frames_total}
    chs = {f[2] for f in frames_total}
    rep.check("audio.params", S, f"AAC {c.profile}, {c.sample_rate} Hz, {c.channels} ch, constant over the whole stream",
              profs == {c.profile} and rates == {c.sample_rate} and chs == {c.channels} and stray == 0,
              f"profile {sorted(map(str, profs))}, rate {sorted(rates)}, channel_config {sorted(chs)}, stray bytes {stray}, {len(frames_total)} frames",
              standard="ETSI TS 101 154 (AAC-LC, 48 kHz)")
    # timing
    pts = [x / 90000 for x in unwrap33([p.pts for p, _ in per_pes if p.pts is not None])]
    sr = c.sample_rate
    cum, acc = [], 0
    for p, fr in per_pes:
        if p.pts is None:
            continue
        cum.append(acc)
        acc += len(fr) * 1024
    dur = acc / sr
    rep.meta["audio_frames"] = len(frames_total)
    rep.meta["audio_duration_s"] = round(dur, 3)
    if dur >= cfg.ts.min_duration_s:
        avg = sum(f[3] for f in frames_total) * 8 / dur
        dev = abs(avg / 1000 - c.bitrate_kbps) / c.bitrate_kbps * 100
        rep.check("audio.bitrate", S, f"AAC bitrate {c.bitrate_kbps} kbit/s +-{c.bitrate_tolerance_pct:g} %", dev <= c.bitrate_tolerance_pct, f"{avg/1000:.1f} kbit/s", measured=round(avg), threshold=c.bitrate_kbps * 1000)
    # cadence: pts[i+1]-pts[i] == frames[i]*1024/rate
    errs = []
    for k in range(len(pts) - 1):
        exp = (cum[k + 1] - cum[k]) / sr
        d = pts[k + 1] - pts[k]
        if abs(d - exp) > c.cadence_tolerance_ms / 1000:
            errs.append((k + 1, d - exp))
    rep.check("audio.cadence", S, f"audio PTS follows sample count +-{c.cadence_tolerance_ms:g} ms (no gaps/overlaps)", not errs,
              (f"{len(errs)} discontinuity(ies), first at PES {errs[0][0]} ({errs[0][1]*1000:+.1f} ms, t={pts[errs[0][0]]-pts[0]:.2f}s)" if errs else f"{len(pts)} PES, {len(frames_total)} frames"),
              standard="BS.1770 / sample-accurate audio; no dropouts")
    # A/V sync
    vpid = ts.video_pid()
    vps = [p for p in ts.pes.get(vpid, []) if p.pts is not None] if vpid is not None else []
    if vps and pts:
        vpts = [x / 90000 for x in unwrap33([p.pts for p in vps])]
        # align audio/video 33-bit wrap epoch
        wrap = (1 << 33) / 90000
        a0 = pts[0] + round((vpts[0] - pts[0]) / wrap) * wrap
        off_ms = (a0 - vpts[0]) * 1000  # negative: audio earlier than video
        early, late = c.av_audio_early_max_ms, c.av_audio_late_max_ms
        ok = -early <= off_ms <= late
        rep.check("audio.av_initial_offset", S, f"initial A/V offset within R37 (audio early <= {early:g} ms, late <= {late:g} ms)", ok,
                  f"first audio PTS - first video PTS = {off_ms:+.1f} ms ({'audio early' if off_ms < 0 else 'audio late' if off_ms > 0 else 'aligned'})",
                  measured=round(off_ms, 2), threshold=[-early, late], standard="EBU R37")
        span = min(pts[-1] - pts[0], vpts[-1] - vpts[0])
        if span >= c.av_min_duration_s:
            # each stream's PTS against its ideal clock (audio: sample count, video: frame count)
            a_dev = [(pts[k] - pts[0]) - cum[k] / sr for k in range(len(pts))]
            nominal = cfg.video.fps_den / cfg.video.fps_num
            v_dev = [(vpts[k] - vpts[0]) - k * nominal for k in range(len(vpts))]
            a_ppm = _slope(pts, a_dev) * 1e6
            v_ppm = _slope(vpts, v_dev) * 1e6
            rel = a_ppm - v_ppm
            rep.meta["av_drift_ppm"] = round(rel, 3)
            rep.check("audio.av_drift", S, f"A/V drift <= {c.av_drift_max_ppm:g} ppm over the run", abs(rel) <= c.av_drift_max_ppm,
                      f"relative drift {rel:+.2f} ppm = {rel*3.6:+.1f} ms/hour (audio clock vs samples {a_ppm:+.2f} ppm, video vs frames {v_ppm:+.2f} ppm; max PTS deviation audio {max(map(abs, a_dev))*1000:.2f} ms, video {max(map(abs, v_dev))*1000:.2f} ms) over {span:.1f}s",
                      measured=round(rel, 3), threshold=c.av_drift_max_ppm, standard="EBU R37 (engineering budget, see thresholds.toml)")
        else:
            rep.info("audio.av_drift", S, "A/V drift", f"run {span:.1f}s shorter than av_min_duration_s={c.av_min_duration_s:g}s; not evaluated")
    else:
        rep.check("audio.av_initial_offset", S, "A/V offset", False, "video or audio PTS missing")
    # loudness
    if not shutil.which("ffmpeg"):
        for rid in ("audio.loudness", "audio.true_peak"):
            rep.skip(rid, S, "EBU R128 loudness", "SKIPPED: ffmpeg missing", engine="ffmpeg")
        return
    if dur < c.min_loudness_duration_s:
        rep.info("audio.loudness", S, "EBU R128 loudness", f"audio {dur:.1f}s shorter than min_loudness_duration_s={c.min_loudness_duration_s:g}s; not evaluated")
        return
    m = ebur128(path)
    if not m or m["integrated"] is None:
        rep.check("audio.loudness", S, "EBU R128 loudness measurable", False, "ffmpeg ebur128 produced no summary", engine="ffmpeg")
        return
    I, lra, tp = m["integrated"], m["lra"], m["true_peak"]
    rep.meta["loudness"] = m
    rep.check("audio.loudness", S, f"integrated loudness {c.target_lufs:g} LUFS +-{c.tolerance_lu:g} LU", abs(I - c.target_lufs) <= c.tolerance_lu,
              f"{I:.1f} LUFS (target {c.target_lufs:g}, delta {I - c.target_lufs:+.1f} LU)", measured=I, threshold=[c.target_lufs - c.tolerance_lu, c.target_lufs + c.tolerance_lu],
              standard="EBU R128 / BS.1770-4", engine="ffmpeg ebur128")
    rep.check("audio.true_peak", S, f"true peak <= {c.true_peak_max_dbtp:g} dBTP", tp is not None and tp <= c.true_peak_max_dbtp,
              f"{tp:.1f} dBTP", measured=tp, threshold=c.true_peak_max_dbtp, standard="EBU R128 s.3 / BS.1770-4 Annex 2", engine="ffmpeg ebur128")
    rep.check("audio.lra", S, f"loudness range <= {c.lra_max_lu:g} LU (advisory)", lra is not None and lra <= c.lra_max_lu, f"LRA {lra:.1f} LU", warn_only=True,
              measured=lra, threshold=c.lra_max_lu, standard="EBU Tech 3342 (descriptor, no normative limit)", engine="ffmpeg ebur128")
    if reference:
        mr = ebur128(reference)
        if mr and mr["integrated"] is not None:
            d = I - mr["integrated"]
            dp = (tp - mr["true_peak"]) if tp is not None and mr["true_peak"] is not None else None
            rep.check("audio.loudness_transparent", S, f"playout path is level transparent (|delta| <= {c.reference_delta_max_lu:g} LU vs source)", abs(d) <= c.reference_delta_max_lu,
                      f"source {mr['integrated']:.1f} LUFS / {mr['true_peak']:.1f} dBTP -> output {I:.1f} LUFS / {tp:.1f} dBTP (delta {d:+.2f} LU" + (f", peak {dp:+.2f} dB)" if dp is not None else ")"),
                      measured=round(d, 3), threshold=c.reference_delta_max_lu, standard="playout must not alter programme level; EBU R128", engine="ffmpeg ebur128")
        else:
            rep.skip("audio.loudness_transparent", S, "level transparency vs reference", "SKIPPED: reference loudness not measurable", engine="ffmpeg")
    sil_s, sil_d = silence(path, c.silence_threshold_db, 1.0)
    longest = max(sil_d) if sil_d else 0.0
    rep.check("audio.silence", S, f"no silence longer than {c.silence_max_s:g} s (below {c.silence_threshold_db:g} dB)", longest <= c.silence_max_s,
              f"{len(sil_d)} silent period(s) >= 1 s, longest {longest:.1f} s" + (f" at t={sil_s[sil_d.index(longest)]:.1f}s" if sil_d else ""), warn_only=True,
              standard="operational practice (dead-air alarm)", engine="ffmpeg silencedetect")
