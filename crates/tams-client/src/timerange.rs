//! Exact integer-nanosecond TAI timestamps and timeranges in TAMS notation.
//!
//! TAMS writes a timestamp as `<seconds>:<nanoseconds>` (e.g. `10:500000000`,
//! negative: `-1:500000000` is minus 1.5 s) and a timerange as
//! `[<start>_<end>)` where `[`/`]` are inclusive and `(`/`)` exclusive bounds.
//! Either bound may be absent (unbounded), `_` alone is "eternity" and `()` is
//! the empty range. A bare `[t]` is the single instant `t`.
//!
//! Everything here is `i64` nanoseconds with checked arithmetic; there are no
//! floats anywhere. A [`TimeRange`] is stored canonically as half-open
//! `[start, end)` over the integers, so `(a_b]` and `[a+1ns_b+1ns)` are equal.
//!
//! Defaults for omitted brackets: start inclusive, end exclusive (a bare `[t]`
//! style instant needs both brackets to be inclusive; without brackets a lone
//! timestamp `t` is the instant `[t, t]`).

use std::fmt;
use std::str::FromStr;

/// Nanoseconds per second.
pub const NS_PER_SEC: i64 = 1_000_000_000;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TimeRangeError {
    #[error("invalid TAMS timestamp {0:?}")]
    BadTimestamp(String),
    #[error("invalid TAMS timerange {0:?}")]
    BadTimerange(String),
    #[error("timestamp/timerange arithmetic overflows i64 nanoseconds")]
    Overflow,
}

/// Parse a TAMS timestamp (`sec:nanosec`, optionally negative) into nanoseconds.
pub fn parse_timestamp(s: &str) -> Result<i64, TimeRangeError> {
    let bad = || TimeRangeError::BadTimestamp(s.to_string());
    let t = s.trim();
    let (neg, rest) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t),
    };
    let (sec, nanos) = rest.split_once(':').ok_or_else(bad)?;
    let digits = |x: &str| !x.is_empty() && x.bytes().all(|b| b.is_ascii_digit());
    if !digits(sec) || !digits(nanos) || nanos.len() > 9 {
        return Err(bad());
    }
    let sec: i128 = sec.parse().map_err(|_| bad())?;
    let nanos: i128 = nanos.parse().map_err(|_| bad())?;
    if nanos >= NS_PER_SEC as i128 {
        return Err(bad());
    }
    let mut total = sec
        .checked_mul(NS_PER_SEC as i128)
        .and_then(|v| v.checked_add(nanos))
        .ok_or_else(bad)?;
    if neg {
        total = -total;
    }
    i64::try_from(total).map_err(|_| TimeRangeError::Overflow)
}

/// Format nanoseconds as a TAMS timestamp (`sec:nanosec`, `-` prefix if negative).
pub fn format_timestamp(ns: i64) -> String {
    let abs = ns.unsigned_abs();
    let sec = abs / NS_PER_SEC as u64;
    let nanos = abs % NS_PER_SEC as u64;
    if ns < 0 {
        format!("-{sec}:{nanos}")
    } else {
        format!("{sec}:{nanos}")
    }
}

/// A TAMS timerange, canonically half-open `[start, end)` in nanoseconds.
/// `None` means unbounded on that side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimeRange {
    start: Option<i64>,
    end: Option<i64>,
    empty: bool,
}

impl TimeRange {
    /// The empty range, `()`.
    pub const EMPTY: TimeRange = TimeRange {
        start: None,
        end: None,
        empty: true,
    };
    /// Everything, `_`.
    pub const ETERNITY: TimeRange = TimeRange {
        start: None,
        end: None,
        empty: false,
    };

    /// Half-open `[start, end)`; `None` is unbounded. `start >= end` gives the empty range.
    pub fn new(start: Option<i64>, end: Option<i64>) -> TimeRange {
        if let (Some(s), Some(e)) = (start, end) {
            if s >= e {
                return Self::EMPTY;
            }
        }
        TimeRange {
            start,
            end,
            empty: false,
        }
    }

    /// Bounded half-open `[start_ns, end_ns)`.
    pub fn from_ns(start_ns: i64, end_ns: i64) -> TimeRange {
        Self::new(Some(start_ns), Some(end_ns))
    }

    /// Inclusive start (`None` unbounded), exclusive end, in nanoseconds.
    pub fn start(&self) -> Option<i64> {
        self.start
    }
    pub fn end(&self) -> Option<i64> {
        self.end
    }
    pub fn is_empty(&self) -> bool {
        self.empty
    }
    pub fn is_bounded(&self) -> bool {
        !self.empty && self.start.is_some() && self.end.is_some()
    }

    /// `(start, end)` when both bounds exist and the range is non-empty.
    pub fn bounds(&self) -> Option<(i64, i64)> {
        match (self.empty, self.start, self.end) {
            (false, Some(s), Some(e)) => Some((s, e)),
            _ => None,
        }
    }

    /// Length in nanoseconds of a bounded range (`0` if empty); `None` if unbounded or overflowing.
    pub fn duration_ns(&self) -> Option<i64> {
        if self.empty {
            return Some(0);
        }
        self.end?.checked_sub(self.start?)
    }

    pub fn contains(&self, ts: i64) -> bool {
        !self.empty && self.start.is_none_or(|s| ts >= s) && self.end.is_none_or(|e| ts < e)
    }

    /// Whether `other` lies entirely inside `self`. The empty range is inside everything.
    pub fn contains_range(&self, other: &TimeRange) -> bool {
        if other.empty {
            return true;
        }
        if self.empty {
            return false;
        }
        let start_ok = match (self.start, other.start) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(a), Some(b)) => b >= a,
        };
        let end_ok = match (self.end, other.end) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(a), Some(b)) => b <= a,
        };
        start_ok && end_ok
    }

    pub fn overlaps(&self, other: &TimeRange) -> bool {
        !self.intersect(other).empty
    }

    pub fn intersect(&self, other: &TimeRange) -> TimeRange {
        if self.empty || other.empty {
            return Self::EMPTY;
        }
        let start = match (self.start, other.start) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let end = match (self.end, other.end) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        Self::new(start, end)
    }

    /// Move both bounds by `delta_ns` (e.g. to apply a TAMS `ts_offset`).
    pub fn shift(&self, delta_ns: i64) -> Result<TimeRange, TimeRangeError> {
        if self.empty {
            return Ok(*self);
        }
        let add = |v: Option<i64>| -> Result<Option<i64>, TimeRangeError> {
            v.map(|x| x.checked_add(delta_ns).ok_or(TimeRangeError::Overflow))
                .transpose()
        };
        Ok(TimeRange {
            start: add(self.start)?,
            end: add(self.end)?,
            empty: false,
        })
    }
}

impl fmt::Display for TimeRange {
    /// Canonical TAMS notation: `[s:n_s:n)`, `[s:n_`, `_s:n)`, `_` or `()`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.empty {
            return f.write_str("()");
        }
        match (self.start, self.end) {
            (None, None) => f.write_str("_"),
            (Some(s), None) => write!(f, "[{}_", format_timestamp(s)),
            (None, Some(e)) => write!(f, "_{})", format_timestamp(e)),
            (Some(s), Some(e)) => write!(f, "[{}_{})", format_timestamp(s), format_timestamp(e)),
        }
    }
}

impl FromStr for TimeRange {
    type Err = TimeRangeError;

    fn from_str(input: &str) -> Result<Self, Self::Err> {
        let bad = || TimeRangeError::BadTimerange(input.to_string());
        let t = input.trim();
        if t.is_empty() {
            return Err(bad());
        }
        let (start_incl, body) = match t.as_bytes()[0] {
            b'[' => (Some(true), &t[1..]),
            b'(' => (Some(false), &t[1..]),
            _ => (None, t),
        };
        let (end_incl, body) = match body.as_bytes().last() {
            Some(b']') => (Some(true), &body[..body.len() - 1]),
            Some(b')') => (Some(false), &body[..body.len() - 1]),
            _ => (None, body),
        };
        let ts = |x: &str| -> Result<i64, TimeRangeError> {
            parse_timestamp(x).map_err(|e| match e {
                TimeRangeError::Overflow => TimeRangeError::Overflow,
                _ => bad(),
            })
        };

        // "()" / "[]": the empty range.
        if body.is_empty() {
            return if start_incl.is_some() && end_incl.is_some() {
                Ok(Self::EMPTY)
            } else {
                Err(bad())
            };
        }

        let Some((l, r)) = body.split_once('_') else {
            // Single instant: both brackets must be inclusive (or absent).
            let v = ts(body)?;
            if start_incl == Some(false) || end_incl == Some(false) {
                return Ok(Self::EMPTY);
            }
            return Ok(Self::new(
                Some(v),
                Some(v.checked_add(1).ok_or(TimeRangeError::Overflow)?),
            ));
        };
        if r.contains('_') {
            return Err(bad());
        }
        let start = if l.is_empty() {
            None
        } else {
            let v = ts(l)?;
            // Exclusive start: first included integer is v + 1.
            Some(if start_incl == Some(false) {
                v.checked_add(1).ok_or(TimeRangeError::Overflow)?
            } else {
                v
            })
        };
        let end = if r.is_empty() {
            None
        } else {
            let v = ts(r)?;
            // Inclusive end: first excluded integer is v + 1.
            Some(if end_incl == Some(true) {
                v.checked_add(1).ok_or(TimeRangeError::Overflow)?
            } else {
                v
            })
        };
        Ok(Self::new(start, end))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn timestamp_table() {
        let ok: &[(&str, i64)] = &[
            ("0:0", 0),
            ("1:0", 1_000_000_000),
            ("0:1", 1),
            ("10:500000000", 10_500_000_000),
            ("-1:500000000", -1_500_000_000),
            ("-0:5", -5),
            ("1700000000:999999999", 1_700_000_000_999_999_999),
            ("0:040000000", 40_000_000),
            (" 2:0 ", 2_000_000_000),
            ("9223372036:854775807", i64::MAX),
            ("-9223372036:854775808", i64::MIN),
        ];
        for (s, ns) in ok {
            assert_eq!(parse_timestamp(s), Ok(*ns), "{s}");
        }
        for s in [
            "",
            "1",
            ":",
            "1:",
            ":1",
            "1:1000000000",
            "1:0000000000",
            "a:b",
            "1:2:3",
            "+1:0",
            "1.5:0",
            "--1:0",
            "1 :0",
            "1: 0",
            "0x1:0",
        ] {
            assert!(
                matches!(parse_timestamp(s), Err(TimeRangeError::BadTimestamp(_))),
                "{s}"
            );
        }
        // Out of i64 range.
        assert_eq!(
            parse_timestamp("9223372036:854775808"),
            Err(TimeRangeError::Overflow)
        );
        assert_eq!(
            parse_timestamp("-9223372036:854775809"),
            Err(TimeRangeError::Overflow)
        );
        assert!(parse_timestamp("99999999999999999999999999999999999999999:0").is_err());
    }

    #[test]
    fn timestamp_format_table() {
        assert_eq!(format_timestamp(0), "0:0");
        assert_eq!(format_timestamp(-1), "-0:1");
        assert_eq!(format_timestamp(-1_500_000_000), "-1:500000000");
        assert_eq!(format_timestamp(i64::MIN), "-9223372036:854775808");
        assert_eq!(format_timestamp(i64::MAX), "9223372036:854775807");
    }

    fn tr(s: &str) -> TimeRange {
        s.parse().unwrap_or_else(|e| panic!("{s}: {e}"))
    }

    #[test]
    fn timerange_parse_table() {
        let b = |s, e| TimeRange::from_ns(s, e);
        let cases: &[(&str, TimeRange)] = &[
            ("[0:0_10:0)", b(0, 10_000_000_000)),
            ("[0:0_10:0]", b(0, 10_000_000_001)),
            ("(0:0_10:0)", b(1, 10_000_000_000)),
            ("(0:0_10:0]", b(1, 10_000_000_001)),
            ("0:0_10:0", b(0, 10_000_000_000)),
            ("[-1:500000000_0:0)", b(-1_500_000_000, 0)),
            ("(-1:0_-0:1]", b(-999_999_999, 0)),
            ("[5:0]", b(5_000_000_000, 5_000_000_001)),
            ("5:0", b(5_000_000_000, 5_000_000_001)),
            ("[5:0_5:0]", b(5_000_000_000, 5_000_000_001)),
            ("[5:0_", TimeRange::new(Some(5_000_000_000), None)),
            ("[5:0_)", TimeRange::new(Some(5_000_000_000), None)),
            ("_5:0)", TimeRange::new(None, Some(5_000_000_000))),
            ("_", TimeRange::ETERNITY),
            ("[_]", TimeRange::ETERNITY),
            ("()", TimeRange::EMPTY),
            ("[]", TimeRange::EMPTY),
            ("[5:0_5:0)", TimeRange::EMPTY),
            ("(5:0_5:0]", TimeRange::EMPTY),
            ("[6:0_5:0)", TimeRange::EMPTY),
            ("(5:0)", TimeRange::EMPTY),
        ];
        for (s, want) in cases {
            assert_eq!(&tr(s), want, "{s}");
        }
        for s in [
            "",
            "[",
            "[0:0_1:0_2:0)",
            "[x_y)",
            "[1_2)",
            "[1:0,2:0)",
            "foo",
            "[0:0__1:0)",
        ] {
            assert!(s.parse::<TimeRange>().is_err(), "{s}");
        }
        assert_eq!(
            "[9223372036:854775807]".parse::<TimeRange>(),
            Err(TimeRangeError::Overflow)
        );
        assert_eq!(
            "(9223372036:854775807_]".parse::<TimeRange>(),
            Err(TimeRangeError::Overflow)
        );
    }

    #[test]
    fn timerange_display() {
        assert_eq!(
            TimeRange::from_ns(0, 10_000_000_000).to_string(),
            "[0:0_10:0)"
        );
        assert_eq!(tr("(0:0_1:0]").to_string(), "[0:1_1:1)");
        assert_eq!(TimeRange::EMPTY.to_string(), "()");
        assert_eq!(TimeRange::ETERNITY.to_string(), "_");
        assert_eq!(tr("[5:0_").to_string(), "[5:0_");
        assert_eq!(tr("_5:0)").to_string(), "_5:0)");
        assert_eq!(
            TimeRange::from_ns(-1_500_000_000, 0).to_string(),
            "[-1:500000000_0:0)"
        );
    }

    #[test]
    fn arithmetic() {
        let a = tr("[0:0_10:0)");
        let b = tr("[5:0_15:0)");
        assert_eq!(a.intersect(&b), tr("[5:0_10:0)"));
        assert!(a.overlaps(&b));
        assert!(!a.overlaps(&tr("[10:0_11:0)")), "end exclusive, no overlap");
        assert!(!a.overlaps(&tr("[10:0_11:0]")));
        assert!(a.overlaps(&tr("[9:999999999_11:0)")));
        assert_eq!(a.duration_ns(), Some(10_000_000_000));
        assert_eq!(TimeRange::EMPTY.duration_ns(), Some(0));
        assert_eq!(tr("[5:0_").duration_ns(), None);
        assert!(
            a.contains(0)
                && a.contains(9_999_999_999)
                && !a.contains(10_000_000_000)
                && !a.contains(-1)
        );
        assert!(TimeRange::ETERNITY.contains(i64::MIN) && TimeRange::ETERNITY.contains(i64::MAX));
        assert!(!TimeRange::EMPTY.contains(0));
        assert!(a.contains_range(&tr("[1:0_2:0)")));
        assert!(!a.contains_range(&tr("[1:0_11:0)")));
        assert!(!a.contains_range(&tr("[1:0_")));
        assert!(TimeRange::ETERNITY.contains_range(&a));
        assert!(a.contains_range(&TimeRange::EMPTY));
        assert_eq!(a.shift(-2_000_000_000).unwrap(), tr("[-2:0_8:0)"));
        assert_eq!(a.intersect(&TimeRange::ETERNITY), a);
        assert_eq!(a.intersect(&tr("[20:0_")), TimeRange::EMPTY);
        assert_eq!(tr("[5:0_").intersect(&tr("_9:0)")), tr("[5:0_9:0)"));
        assert_eq!(
            TimeRange::from_ns(i64::MAX - 1, i64::MAX).shift(5),
            Err(TimeRangeError::Overflow)
        );
        assert_eq!(TimeRange::from_ns(0, 1).bounds(), Some((0, 1)));
        assert_eq!(TimeRange::ETERNITY.bounds(), None);
    }

    fn arb_range() -> impl Strategy<Value = TimeRange> {
        let ns = || -(1i64 << 60)..(1i64 << 60);
        (proptest::option::of(ns()), proptest::option::of(ns()))
            .prop_map(|(s, e)| TimeRange::new(s, e))
    }

    proptest! {
        #[test]
        fn timestamp_roundtrip(ns in any::<i64>()) {
            prop_assert_eq!(parse_timestamp(&format_timestamp(ns)), Ok(ns));
        }

        #[test]
        fn timestamp_format_is_wellformed(ns in any::<i64>()) {
            let s = format_timestamp(ns);
            let (sec, nanos) = s.trim_start_matches('-').split_once(':').unwrap();
            prop_assert!(nanos.parse::<u32>().unwrap() < 1_000_000_000);
            prop_assert!(sec.parse::<u64>().is_ok());
            prop_assert_eq!(s.starts_with('-'), ns < 0);
        }

        #[test]
        fn range_roundtrip(r in arb_range()) {
            prop_assert_eq!(r.to_string().parse::<TimeRange>(), Ok(r));
        }

        #[test]
        fn bracket_equivalence(a in -(1i64<<60)..(1i64<<60), len in 1i64..(1i64<<40)) {
            let b = a + len;
            let base = TimeRange::from_ns(a, b);
            let closed = format!("[{}_{}]", format_timestamp(a), format_timestamp(b - 1));
            let open = format!("({}_{})", format_timestamp(a - 1), format_timestamp(b));
            prop_assert_eq!(closed.parse::<TimeRange>().unwrap(), base);
            prop_assert_eq!(open.parse::<TimeRange>().unwrap(), base);
        }

        #[test]
        fn intersect_laws(a in arb_range(), b in arb_range(), x in -(1i64<<60)..(1i64<<60)) {
            let i = a.intersect(&b);
            prop_assert_eq!(i, b.intersect(&a));
            prop_assert_eq!(i.contains(x), a.contains(x) && b.contains(x));
            prop_assert!(a.contains_range(&i) && b.contains_range(&i));
            prop_assert_eq!(a.overlaps(&b), !i.is_empty());
            prop_assert_eq!(a.intersect(&a), a);
        }

        #[test]
        fn shift_inverse(r in arb_range(), d in -(1i64<<50)..(1i64<<50), x in -(1i64<<60)..(1i64<<60)) {
            let s = r.shift(d).unwrap();
            prop_assert_eq!(s.shift(-d).unwrap(), r);
            prop_assert_eq!(s.contains(x + d), r.contains(x));
            prop_assert_eq!(s.duration_ns(), r.duration_ns());
        }
    }
}
