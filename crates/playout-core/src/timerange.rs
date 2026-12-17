//! Minimal TAMS timerange / timestamp parsing with exact integer nanoseconds.
//!
//! This is a deliberately small, validation-oriented copy so that `playout-core` can
//! validate playlists and compute item durations without depending on any other crate.
//! `tams-client` has its own full implementation (arithmetic, formatting helpers, property
//! tests); the two must agree on the grammar below, which follows the TAMS API:
//!
//! * timestamp: `[-]<seconds>:<nanoseconds>` (TAI), nanoseconds `< 1_000_000_000`,
//!   no leading zeros (`0:5` is 5 ns, `0:05` is rejected as ambiguous);
//! * timerange: optional `[`/`(` + optional start + `_` + optional end + optional `]`/`)`;
//!   a missing bound is unbounded, a bare timestamp (`[5:0]`) is a single instant,
//!   `_` is eternity. Missing brackets are treated as inclusive.
//!
//! No floating point is used anywhere.

use std::fmt;

/// Nanoseconds per second.
pub const NS_PER_SEC: i128 = 1_000_000_000;

/// Why a timestamp or timerange string was rejected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TimeRangeError {
    /// The string (or its body between brackets) is empty, e.g. `()`.
    #[error("empty timerange")]
    Empty,
    /// A timestamp is not of the form `[-]sec:nanosec`.
    #[error("invalid timestamp {0:?}")]
    InvalidTimestamp(String),
    /// Nanosecond part is >= 1e9.
    #[error("nanosecond part out of range in {0:?}")]
    NanosOutOfRange(String),
    /// Value does not fit in i64 nanoseconds.
    #[error("timestamp out of range: {0:?}")]
    Overflow(String),
    /// The range has no start or no end where both are required.
    #[error("timerange must have both a start and an end")]
    Unbounded,
}

/// A parsed TAMS timerange. Bounds are exact TAI nanoseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeRange {
    /// Start in ns, `None` if unbounded.
    pub start_ns: Option<i64>,
    /// End in ns, `None` if unbounded.
    pub end_ns: Option<i64>,
    /// Whether the start bound is inclusive (`[`).
    pub start_inclusive: bool,
    /// Whether the end bound is inclusive (`]`).
    pub end_inclusive: bool,
}

impl TimeRange {
    /// Parse a TAMS timerange string such as `[0:0_10:0)`.
    pub fn parse(s: &str) -> Result<Self, TimeRangeError> {
        let s = s.trim();
        let (start_inclusive, body) = match s.chars().next() {
            Some('[') => (true, &s[1..]),
            Some('(') => (false, &s[1..]),
            _ => (true, s),
        };
        let (end_inclusive, body) = if let Some(b) = body.strip_suffix(']') {
            (true, b)
        } else if let Some(b) = body.strip_suffix(')') {
            (false, b)
        } else {
            (true, body)
        };
        if body.is_empty() {
            return Err(TimeRangeError::Empty);
        }
        let (start_ns, end_ns) = match body.split_once('_') {
            None => {
                let t = parse_timestamp(body)?;
                (Some(t), Some(t))
            }
            Some((a, b)) => (
                if a.is_empty() {
                    None
                } else {
                    Some(parse_timestamp(a)?)
                },
                if b.is_empty() {
                    None
                } else {
                    Some(parse_timestamp(b)?)
                },
            ),
        };
        Ok(Self {
            start_ns,
            end_ns,
            start_inclusive,
            end_inclusive,
        })
    }

    /// Normalise a fully bounded range to half-open `[start, end)` in ns
    /// (an exclusive start adds 1 ns, an inclusive end adds 1 ns).
    /// Fails with [`TimeRangeError::Unbounded`] if either bound is missing.
    /// The result may be empty or inverted; callers check `end > start`.
    pub fn half_open_ns(&self) -> Result<(i64, i64), TimeRangeError> {
        let (Some(s), Some(e)) = (self.start_ns, self.end_ns) else {
            return Err(TimeRangeError::Unbounded);
        };
        let s = if self.start_inclusive {
            s
        } else {
            s.checked_add(1)
                .ok_or_else(|| TimeRangeError::Overflow(format_timestamp(s)))?
        };
        let e = if self.end_inclusive {
            e.checked_add(1)
                .ok_or_else(|| TimeRangeError::Overflow(format_timestamp(e)))?
        } else {
            e
        };
        Ok((s, e))
    }
}

impl fmt::Display for TimeRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", if self.start_inclusive { '[' } else { '(' })?;
        if let Some(s) = self.start_ns {
            write!(f, "{}", format_timestamp(s))?;
        }
        write!(f, "_")?;
        if let Some(e) = self.end_ns {
            write!(f, "{}", format_timestamp(e))?;
        }
        write!(f, "{}", if self.end_inclusive { ']' } else { ')' })
    }
}

fn digits_ok(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s.len() == 1 || !s.starts_with('0'))
}

/// Parse `[-]sec:nanosec` into signed nanoseconds.
pub fn parse_timestamp(s: &str) -> Result<i64, TimeRangeError> {
    let bad = || TimeRangeError::InvalidTimestamp(s.to_string());
    let (neg, rest) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let (sec, ns) = rest.split_once(':').ok_or_else(bad)?;
    if !digits_ok(sec) || !digits_ok(ns) {
        return Err(bad());
    }
    let sec: u64 = sec
        .parse()
        .map_err(|_| TimeRangeError::Overflow(s.to_string()))?;
    let ns: u64 = ns
        .parse()
        .map_err(|_| TimeRangeError::NanosOutOfRange(s.to_string()))?;
    if ns >= NS_PER_SEC as u64 {
        return Err(TimeRangeError::NanosOutOfRange(s.to_string()));
    }
    let total = sec as i128 * NS_PER_SEC + ns as i128;
    let total = if neg { -total } else { total };
    i64::try_from(total).map_err(|_| TimeRangeError::Overflow(s.to_string()))
}

/// Format signed nanoseconds as `[-]sec:nanosec`.
pub fn format_timestamp(ns: i64) -> String {
    let v = ns as i128;
    let a = v.abs();
    format!(
        "{}{}:{}",
        if v < 0 { "-" } else { "" },
        a / NS_PER_SEC,
        a % NS_PER_SEC
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic() {
        let r = TimeRange::parse("[0:0_10:0)").unwrap();
        assert_eq!(r.half_open_ns().unwrap(), (0, 10_000_000_000));
        let r = TimeRange::parse("(1:5_2:0]").unwrap();
        assert_eq!(r.half_open_ns().unwrap(), (1_000_000_006, 2_000_000_001));
    }

    #[test]
    fn single_instant_and_unbounded() {
        let r = TimeRange::parse("[5:0]").unwrap();
        assert_eq!(r.half_open_ns().unwrap(), (5_000_000_000, 5_000_000_001));
        assert_eq!(
            TimeRange::parse("[5:0_)").unwrap().half_open_ns(),
            Err(TimeRangeError::Unbounded)
        );
        assert_eq!(
            TimeRange::parse("_").unwrap().half_open_ns(),
            Err(TimeRangeError::Unbounded)
        );
    }

    #[test]
    fn missing_brackets_are_inclusive() {
        let r = TimeRange::parse("0:0_1:0").unwrap();
        assert_eq!(r.half_open_ns().unwrap(), (0, 1_000_000_001));
    }

    #[test]
    fn rejects_garbage() {
        for s in [
            "",
            "()",
            "[]",
            "abc",
            "[1_2)",
            "[0:0_1:0_2:0)",
            "[0:05_1:0)",
            "[01:0_2:0)",
            "[0:1000000000_1:0)",
            "[-:0_1:0)",
            "[1.5:0_2:0)",
            "[0:0__1:0)",
            "[99999999999999999999:0_1:0)",
        ] {
            assert!(TimeRange::parse(s).is_err(), "{s} should be rejected");
        }
    }

    #[test]
    fn negative_and_roundtrip() {
        assert_eq!(parse_timestamp("-1:500000000").unwrap(), -1_500_000_000);
        assert_eq!(format_timestamp(-1_500_000_000), "-1:500000000");
        assert_eq!(parse_timestamp("-0:0").unwrap(), 0);
        for v in [
            0i64,
            1,
            -1,
            999_999_999,
            1_000_000_000,
            i64::MAX,
            i64::MIN + 1,
        ] {
            assert_eq!(parse_timestamp(&format_timestamp(v)).unwrap(), v);
        }
        let r = TimeRange::parse("[1:2_3:4)").unwrap();
        assert_eq!(TimeRange::parse(&r.to_string()).unwrap(), r);
    }

    #[test]
    fn overflow_detected() {
        // i64::MAX ns is ~9.22e9 s.
        assert!(matches!(
            parse_timestamp("9223372037:0"),
            Err(TimeRangeError::Overflow(_))
        ));
        assert_eq!(parse_timestamp("9223372036:854775807").unwrap(), i64::MAX);
    }
}
