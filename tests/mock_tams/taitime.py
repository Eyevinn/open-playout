"""Exact-integer TAI timestamp / timerange helpers for the TAMS mock (no floats anywhere).

Timestamp text form: `sec:nanosec` (`1700000000:40000000`), optional leading `-`.
Timerange text form: `[sec:ns_sec:ns)`; bounds may be open (`[5:0_)`, `(_9:0]`), `_`-separated;
`[5:0]` is a single instant; `()` is the empty range. Inclusive `[`/`]`, exclusive `(`/`)`.
"""
from __future__ import annotations

import re
from dataclasses import dataclass
from typing import Optional

NS = 1_000_000_000
_TS = re.compile(r"^(-?)(\d+):(\d+)$")


def fmt_ts(ns: int) -> str:
    sign = "-" if ns < 0 else ""
    ns = abs(ns)
    return f"{sign}{ns // NS}:{ns % NS}"


def parse_ts(s: str) -> int:
    m = _TS.match(s.strip())
    if not m:
        raise ValueError(f"bad TAI timestamp {s!r}")
    v = int(m.group(2)) * NS + int(m.group(3))
    if int(m.group(3)) >= NS:
        raise ValueError(f"nanoseconds out of range in {s!r}")
    return -v if m.group(1) else v


def fmt_range(start: int, end: int) -> str:
    """Canonical `[start_end)` text for a half-open segment range."""
    return f"[{fmt_ts(start)}_{fmt_ts(end)})"


@dataclass
class TimeRange:
    start: Optional[int] = None
    end: Optional[int] = None
    start_incl: bool = True
    end_incl: bool = False
    empty: bool = False

    @classmethod
    def parse(cls, text: str) -> "TimeRange":
        t = text.strip()
        if t in ("()", "[]", "(]", "[)"):
            return cls(empty=True)
        if len(t) < 3 or t[0] not in "[(" or t[-1] not in "])":
            raise ValueError(f"bad timerange {text!r}")
        si, ei = t[0] == "[", t[-1] == "]"
        body = t[1:-1]
        if "_" not in body:  # single instant
            v = parse_ts(body)
            return cls(v, v, True, True)
        a, b = body.split("_", 1)
        return cls(parse_ts(a) if a else None, parse_ts(b) if b else None, si, ei)

    def overlaps(self, s: int, e: int) -> bool:
        """Does the half-open segment range [s, e) overlap this range?"""
        if self.empty:
            return False
        if self.end is not None:
            if self.end_incl:
                if s > self.end:
                    return False
            elif s >= self.end:
                return False
        if self.start is not None:
            # segment ends (exclusive) at e: overlaps if e > start (an exclusive start `(` needs e > start too)
            if e <= self.start:
                return False
        return True
