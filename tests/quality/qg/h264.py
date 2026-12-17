"""Minimal H.264 bitstream parsing: NAL splitting, SPS (incl. VUI/HRD), slice type, SEI (BP, PT, recovery point)."""
from __future__ import annotations


class BitReader:
    def __init__(self, data: bytes):
        self.d = data
        self.pos = 0
        self.n = len(data) * 8

    def left(self):
        return self.n - self.pos

    def u(self, k):
        v = 0
        for _ in range(k):
            if self.pos >= self.n:
                raise EOFError
            v = (v << 1) | ((self.d[self.pos >> 3] >> (7 - (self.pos & 7))) & 1)
            self.pos += 1
        return v

    def ue(self):
        z = 0
        while self.u(1) == 0:
            z += 1
            if z > 32:
                raise EOFError
        return (1 << z) - 1 + (self.u(z) if z else 0)

    def se(self):
        k = self.ue()
        return (k + 1) // 2 if k & 1 else -(k // 2)

    def more_rbsp_data(self):
        if self.pos >= self.n:
            return False
        # find last 1 bit
        i = len(self.d) - 1
        while i >= 0 and self.d[i] == 0:
            i -= 1
        if i < 0:
            return False
        b = self.d[i]
        tz = 0
        while not (b >> tz) & 1:
            tz += 1
        last_one = i * 8 + (7 - tz)
        return self.pos < last_one


def unescape(b: bytes) -> bytes:
    if b"\x00\x00\x03" not in b:
        return b
    out = bytearray()
    zeros = 0
    for x in b:
        if zeros >= 2 and x == 3:
            zeros = 0
            continue
        out.append(x)
        zeros = zeros + 1 if x == 0 else 0
    return bytes(out)


def split_nals(data: bytes):
    """Annex B byte stream -> list of NAL unit bytes (header byte first, trailing zeros stripped)."""
    out = []
    i = data.find(b"\x00\x00\x01")
    while i >= 0:
        j = data.find(b"\x00\x00\x01", i + 3)
        end = len(data) if j < 0 else j
        nal = data[i + 3:end]
        nal = nal.rstrip(b"\x00") if j >= 0 else nal
        if nal:
            out.append(nal)
        i = j
    return out


PROFILE_NAMES = {66: "Baseline", 77: "Main", 88: "Extended", 100: "High", 110: "High 10", 122: "High 4:2:2",
                 244: "High 4:4:4 Predictive", 44: "CAVLC 4:4:4", 118: "Multiview High", 128: "Stereo High"}


def profile_name(idc, cs):
    if idc == 66 and cs & 0x40:
        return "Constrained Baseline"
    if idc == 77 and cs & 0x40 and False:
        return "Main"
    if idc == 100 and cs & 0x08 and cs & 0x04 and cs & 0x02:
        return "Progressive High"
    return PROFILE_NAMES.get(idc, f"profile_idc {idc}")


def _scaling_list(r, size):
    last = nxt = 8
    for j in range(size):
        if nxt != 0:
            nxt = (last + r.se() + 256) % 256
        last = last if nxt == 0 else nxt


def _hrd(r):
    h = {"cpb_cnt": r.ue() + 1, "bit_rate_scale": r.u(4), "cpb_size_scale": r.u(4), "bit_rate": [], "cpb_size": [], "cbr": []}
    for _ in range(h["cpb_cnt"]):
        brv = r.ue() + 1
        csv = r.ue() + 1
        h["bit_rate"].append(brv * (1 << (6 + h["bit_rate_scale"])))
        h["cpb_size"].append(csv * (1 << (4 + h["cpb_size_scale"])))
        h["cbr"].append(bool(r.u(1)))
    h["initial_cpb_removal_delay_length"] = r.u(5) + 1
    h["cpb_removal_delay_length"] = r.u(5) + 1
    h["dpb_output_delay_length"] = r.u(5) + 1
    h["time_offset_length"] = r.u(5)
    return h


def parse_sps(nal: bytes):
    """nal includes the 1-byte NAL header. Returns dict or None on failure."""
    r = BitReader(unescape(nal[1:]))
    try:
        s = {}
        s["profile_idc"] = r.u(8)
        s["constraint_flags"] = r.u(8)
        s["level_idc"] = r.u(8)
        s["sps_id"] = r.ue()
        s["chroma_format_idc"], s["bit_depth_luma"], s["bit_depth_chroma"] = 1, 8, 8
        if s["profile_idc"] in (100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135):
            s["chroma_format_idc"] = r.ue()
            if s["chroma_format_idc"] == 3:
                r.u(1)
            s["bit_depth_luma"] = r.ue() + 8
            s["bit_depth_chroma"] = r.ue() + 8
            r.u(1)
            if r.u(1):
                for i in range(8 if s["chroma_format_idc"] != 3 else 12):
                    if r.u(1):
                        _scaling_list(r, 16 if i < 6 else 64)
        s["log2_max_frame_num"] = r.ue() + 4
        s["poc_type"] = r.ue()
        if s["poc_type"] == 0:
            s["log2_max_poc_lsb"] = r.ue() + 4
        elif s["poc_type"] == 1:
            r.u(1)
            r.se()
            r.se()
            for _ in range(r.ue()):
                r.se()
        s["max_num_ref_frames"] = r.ue()
        s["gaps_allowed"] = r.u(1)
        w_mbs = r.ue() + 1
        h_map = r.ue() + 1
        s["frame_mbs_only"] = r.u(1)
        if not s["frame_mbs_only"]:
            r.u(1)
        r.u(1)  # direct_8x8
        crop = [0, 0, 0, 0]
        if r.u(1):
            crop = [r.ue(), r.ue(), r.ue(), r.ue()]
        h_mbs = h_map * (2 - s["frame_mbs_only"])
        cf = s["chroma_format_idc"]
        cux = 1 if cf == 0 else (1 if cf == 3 else 2)
        cuy = (1 if cf == 0 else (1 if cf == 3 else 2)) * (2 - s["frame_mbs_only"])
        s["width_mbs"], s["height_mbs"] = w_mbs, h_mbs
        s["width"] = w_mbs * 16 - cux * (crop[0] + crop[1])
        s["height"] = h_mbs * 16 - cuy * (crop[2] + crop[3])
        s["vui"] = None
        if r.u(1):
            v = {}
            v["aspect_ratio_info_present"] = bool(r.u(1))
            v["sar"] = None
            if v["aspect_ratio_info_present"]:
                idc = r.u(8)
                table = {1: (1, 1), 2: (12, 11), 3: (10, 11), 4: (16, 11), 5: (40, 33), 6: (24, 11), 7: (20, 11), 8: (32, 11),
                         9: (80, 33), 10: (18, 11), 11: (15, 11), 12: (64, 33), 13: (160, 99), 14: (4, 3), 15: (3, 2), 16: (2, 1)}
                v["sar"] = (r.u(16), r.u(16)) if idc == 255 else table.get(idc)
            if r.u(1):
                r.u(1)
            v["video_signal_type_present"] = bool(r.u(1))
            v.update(video_format=None, full_range=None, colour_description_present=False, primaries=None, transfer=None, matrix=None)
            if v["video_signal_type_present"]:
                v["video_format"] = r.u(3)
                v["full_range"] = bool(r.u(1))
                v["colour_description_present"] = bool(r.u(1))
                if v["colour_description_present"]:
                    v["primaries"], v["transfer"], v["matrix"] = r.u(8), r.u(8), r.u(8)
            if r.u(1):
                r.ue()
                r.ue()
            v["timing_info_present"] = bool(r.u(1))
            v.update(num_units_in_tick=None, time_scale=None, fixed_frame_rate=None)
            if v["timing_info_present"]:
                v["num_units_in_tick"], v["time_scale"], v["fixed_frame_rate"] = r.u(32), r.u(32), bool(r.u(1))
            v["nal_hrd"] = _hrd(r) if r.u(1) else None
            v["vcl_hrd"] = _hrd(r) if r.u(1) else None
            if v["nal_hrd"] or v["vcl_hrd"]:
                r.u(1)  # low_delay_hrd_flag
            v["pic_struct_present"] = bool(r.u(1))
            v["bitstream_restriction"] = None
            if r.u(1):
                br = {"motion_vectors_over_pic_boundaries": r.u(1), "max_bytes_per_pic_denom": r.ue(), "max_bits_per_mb_denom": r.ue(),
                      "log2_max_mv_length_horizontal": r.ue(), "log2_max_mv_length_vertical": r.ue(),
                      "num_reorder_frames": r.ue(), "max_dec_frame_buffering": r.ue()}
                v["bitstream_restriction"] = br
            s["vui"] = v
        return s
    except EOFError:
        return None


def slice_type(nal: bytes):
    r = BitReader(unescape(nal[1:40]))
    try:
        r.ue()
        return r.ue() % 5  # 0 P, 1 B, 2 I, 3 SP, 4 SI
    except EOFError:
        return None


def parse_sei(nal: bytes, sps):
    """Yield (payload_type, dict) for each SEI message."""
    data = unescape(nal[1:])
    i, out = 0, []
    while i < len(data) - 1:
        t = 0
        while i < len(data) and data[i] == 0xFF:
            t += 255
            i += 1
        if i >= len(data):
            break
        t += data[i]
        i += 1
        sz = 0
        while i < len(data) and data[i] == 0xFF:
            sz += 255
            i += 1
        if i >= len(data):
            break
        sz += data[i]
        i += 1
        pl = data[i:i + sz]
        i += sz
        info = {}
        try:
            if t == 0 and sps:  # buffering period
                r = BitReader(pl)
                info["sps_id"] = r.ue()
                hrd = (sps["vui"] or {}).get("nal_hrd")
                if hrd:
                    info["nal"] = [(r.u(hrd["initial_cpb_removal_delay_length"]), r.u(hrd["initial_cpb_removal_delay_length"])) for _ in range(hrd["cpb_cnt"])]
            elif t == 1 and sps and sps["vui"]:  # pic timing
                v = sps["vui"]
                hrd = v.get("nal_hrd") or v.get("vcl_hrd")
                r = BitReader(pl)
                if hrd:
                    info["cpb_removal_delay"] = r.u(hrd["cpb_removal_delay_length"])
                    info["dpb_output_delay"] = r.u(hrd["dpb_output_delay_length"])
                if v.get("pic_struct_present"):
                    info["pic_struct"] = r.u(4)
            elif t == 6:
                r = BitReader(pl)
                info["recovery_frame_cnt"] = r.ue()
            elif t == 5 and len(pl) > 16:
                info["text"] = pl[16:].decode("latin1", "replace")
        except EOFError:
            info["truncated"] = True
        out.append((t, info))
    return out


# ITU-T H.264 Table A-1: level_idc -> (MaxMBPS, MaxFS, MaxDpbMbs, MaxBR[kbit/s*1000/factor], MaxCPB[kbit/factor])
LEVELS = {
    10: (1485, 99, 396, 64, 175), 9: (1485, 99, 396, 128, 350), 11: (3000, 396, 900, 192, 500),
    12: (6000, 396, 2376, 384, 1000), 13: (11880, 396, 2376, 768, 2000), 20: (11880, 396, 2376, 2000, 2000),
    21: (19800, 792, 4752, 4000, 4000), 22: (20250, 1620, 8100, 4000, 4000), 30: (40500, 1620, 8100, 10000, 10000),
    31: (108000, 3600, 18000, 14000, 14000), 32: (216000, 5120, 20480, 20000, 20000), 40: (245760, 8192, 32768, 20000, 25000),
    41: (245760, 8192, 32768, 50000, 62500), 42: (522240, 8704, 34816, 50000, 62500), 50: (589824, 22080, 110400, 135000, 135000),
    51: (983040, 36864, 184320, 240000, 240000), 52: (2073600, 36864, 184320, 240000, 240000),
    60: (4177920, 139264, 696320, 240000, 240000), 61: (8355840, 139264, 696320, 480000, 480000),
    62: (16711680, 139264, 696320, 800000, 800000),
}


def br_factor(profile_idc):
    return {100: 1.25, 110: 3.0, 122: 4.0, 244: 4.0, 44: 4.0}.get(profile_idc, 1.0)


def level_text(idc):
    return f"{idc // 10}.{idc % 10}" if idc != 9 else "1b"
