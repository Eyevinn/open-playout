//! TTML time expressions (TTML1 §10.3.1) for `ttp:timeBase="media"`, as used by EBU-TT-D and
//! IMSC1 Text. Exact integer arithmetic: every value becomes nanoseconds, rounded half up once.
//!
//! * clock time: `hh:mm:ss`, `hh:mm:ss.fff`, `hh:mm:ss:ff`, `hh:mm:ss:ff.sf`
//! * offset time: `<n>[.<frac>]` followed by `h`, `m`, `s`, `ms`, `f` or `t`

use super::TtmlError;

const NS_PER_SEC: i128 = 1_000_000_000;
/// Largest accepted parameter value (frame rate, multiplier terms, sub-frame or tick rate).
const MAX_PARAM: u64 = 100_000_000;
/// Longest integer part accepted in an expression (digits).
const MAX_INT_DIGITS: usize = 15;
/// Fraction digits beyond this are ignored (sub-nanosecond).
const MAX_FRAC_DIGITS: usize = 12;

/// Timing parameters of a document (`ttp:*` on the root `tt` element).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeParams {
    /// `ttp:frameRate` (default 30).
    pub frame_rate: u64,
    /// `ttp:frameRateMultiplier` as `(numerator, denominator)` (default `1 1`).
    pub frame_rate_multiplier: (u64, u64),
    /// `ttp:subFrameRate` (default 1).
    pub sub_frame_rate: u64,
    /// `ttp:tickRate`; `None` = default (effective frame rate x sub-frame rate when
    /// `ttp:frameRate` is given, else 1).
    pub tick_rate: Option<u64>,
    /// Whether `ttp:frameRate` was given (affects the default tick rate).
    pub frame_rate_given: bool,
}

impl Default for TimeParams {
    fn default() -> Self {
        TimeParams {
            frame_rate: 30,
            frame_rate_multiplier: (1, 1),
            sub_frame_rate: 1,
            tick_rate: None,
            frame_rate_given: false,
        }
    }
}

fn bad(expr: &str, reason: impl Into<String>) -> TtmlError {
    TtmlError::Time {
        expr: expr.chars().take(64).collect(),
        reason: reason.into(),
    }
}

/// Parse a positive integer parameter (`ttp:frameRate`, `ttp:subFrameRate`, `ttp:tickRate`).
pub fn parse_param(name: &str, v: &str) -> Result<u64, TtmlError> {
    let t = v.trim();
    if t.is_empty() || t.len() > 9 || !t.bytes().all(|c| c.is_ascii_digit()) {
        return Err(bad(v, format!("{name} must be a positive integer")));
    }
    match t.parse::<u64>() {
        Ok(n) if n > 0 && n <= MAX_PARAM => Ok(n),
        _ => Err(bad(v, format!("{name} out of range"))),
    }
}

/// Parse `ttp:frameRateMultiplier` (`"<num> <den>"`).
pub fn parse_multiplier(v: &str) -> Result<(u64, u64), TtmlError> {
    let mut it = v.split_ascii_whitespace();
    match (it.next(), it.next(), it.next()) {
        (Some(n), Some(d), None) => Ok((
            parse_param("ttp:frameRateMultiplier", n)?,
            parse_param("ttp:frameRateMultiplier", d)?,
        )),
        _ => Err(bad(v, "ttp:frameRateMultiplier must be two integers")),
    }
}

impl TimeParams {
    /// Nanoseconds per frame as a fraction `(num, den)`.
    /// Parameters are at most [`MAX_PARAM`], so this cannot overflow, but it is checked anyway.
    fn frame_ns(&self) -> Option<(i128, i128)> {
        let (mn, md) = self.frame_rate_multiplier;
        Some((
            (md as i128).checked_mul(NS_PER_SEC)?,
            (self.frame_rate as i128).checked_mul(mn as i128)?,
        ))
    }

    /// Nanoseconds per tick as a fraction `(num, den)`.
    fn tick_ns(&self) -> Option<(i128, i128)> {
        match self.tick_rate {
            Some(t) => Some((NS_PER_SEC, t as i128)),
            None if self.frame_rate_given => {
                let (n, d) = self.frame_ns()?;
                Some((n, d.checked_mul(self.sub_frame_rate as i128)?))
            }
            None => Some((NS_PER_SEC, 1)),
        }
    }
}

/// A decimal number as `mantissa / 10^scale`.
#[derive(Clone, Copy)]
struct Dec {
    mantissa: i128,
    scale: u32,
}

fn parse_dec(expr: &str, s: &str, allow_frac: bool) -> Result<Dec, TtmlError> {
    let (int, frac) = match s.split_once('.') {
        Some((i, f)) if allow_frac => (i, f),
        Some(_) => return Err(bad(expr, "unexpected fraction")),
        None => (s, ""),
    };
    if int.is_empty() || !int.bytes().all(|c| c.is_ascii_digit()) {
        return Err(bad(expr, "expected digits"));
    }
    if s.contains('.') && (frac.is_empty() || !frac.bytes().all(|c| c.is_ascii_digit())) {
        return Err(bad(expr, "expected fraction digits"));
    }
    let int = int.trim_start_matches('0');
    if int.len() > MAX_INT_DIGITS {
        return Err(bad(expr, "number too large"));
    }
    let frac = &frac[..frac.len().min(MAX_FRAC_DIGITS)];
    let mut m: i128 = 0;
    for c in int.bytes().chain(frac.bytes()) {
        // At most 27 digits, far below i128::MAX; checked anyway.
        m = m
            .checked_mul(10)
            .and_then(|m| m.checked_add(i128::from(c - b'0')))
            .ok_or_else(|| bad(expr, "number too large"))?;
    }
    Ok(Dec {
        mantissa: m,
        scale: frac.len() as u32,
    })
}

/// `d * num / den` in ns, rounded half up, checked to fit `i64`. Every step is overflow-free:
/// the products are checked and the rounding uses quotient and remainder (`x + den / 2` could
/// overflow `i128` when `x` is close to its maximum).
fn to_ns(expr: &str, d: Dec, num: i128, den: i128) -> Result<i128, TtmlError> {
    let den = 10i128
        .checked_pow(d.scale)
        .and_then(|s| den.checked_mul(s))
        .filter(|&x| x > 0)
        .ok_or_else(|| bad(expr, "overflow"))?;
    let x = d
        .mantissa
        .checked_mul(num)
        .filter(|&x| x >= 0)
        .ok_or_else(|| bad(expr, "overflow"))?;
    let (q, rem) = (x / den, x % den);
    // Half up: `rem >= den / 2` rounded up, i.e. `2 * rem >= den`, without computing `2 * rem`.
    let r = if rem >= den - rem {
        q.checked_add(1).ok_or_else(|| bad(expr, "overflow"))?
    } else {
        q
    };
    if r > i64::MAX as i128 {
        return Err(bad(expr, "time too large"));
    }
    Ok(r)
}

fn two_digits(expr: &str, s: &str, max: u32) -> Result<i128, TtmlError> {
    if s.len() != 2 || !s.bytes().all(|c| c.is_ascii_digit()) {
        return Err(bad(expr, "expected two digits"));
    }
    let v = s
        .bytes()
        .fold(0u32, |acc, c| acc * 10 + u32::from(c - b'0'));
    if v > max {
        return Err(bad(expr, "field out of range"));
    }
    Ok(v as i128)
}

/// Parse a TTML time expression to nanoseconds (media time, non-negative).
pub fn parse_time(expr: &str, p: &TimeParams) -> Result<i64, TtmlError> {
    let s = expr.trim();
    if s.is_empty() {
        return Err(bad(expr, "empty"));
    }
    if s.contains(':') {
        return parse_clock(expr, s, p);
    }
    let split = s
        .find(|c: char| c.is_ascii_alphabetic())
        .ok_or_else(|| bad(expr, "missing metric (h, m, s, ms, f, t)"))?;
    let (num, metric) = s.split_at(split);
    let d = parse_dec(expr, num, true)?;
    let ns = match metric {
        "h" => to_ns(expr, d, 3600 * NS_PER_SEC, 1)?,
        "m" => to_ns(expr, d, 60 * NS_PER_SEC, 1)?,
        "s" => to_ns(expr, d, NS_PER_SEC, 1)?,
        "ms" => to_ns(expr, d, 1_000_000, 1)?,
        "f" => {
            let (n, dd) = p.frame_ns().ok_or_else(|| bad(expr, "overflow"))?;
            to_ns(expr, d, n, dd)?
        }
        "t" => {
            let (n, dd) = p.tick_ns().ok_or_else(|| bad(expr, "overflow"))?;
            to_ns(expr, d, n, dd)?
        }
        _ => return Err(bad(expr, "unknown metric")),
    };
    i64::try_from(ns).map_err(|_| bad(expr, "time too large"))
}

fn parse_clock(expr: &str, s: &str, p: &TimeParams) -> Result<i64, TtmlError> {
    let mut parts = s.split(':');
    let (h, m, sec, frames) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(h), Some(m), Some(sec), f) if parts.next().is_none() => (h, m, sec, f),
        _ => {
            return Err(bad(
                expr,
                "clock time needs hh:mm:ss[.fff] or hh:mm:ss:ff[.sf]",
            ))
        }
    };
    if h.len() < 2 || h.len() > 6 || !h.bytes().all(|c| c.is_ascii_digit()) {
        return Err(bad(expr, "hours need two to six digits"));
    }
    let hours = parse_dec(expr, h, false)?.mantissa;
    let minutes = two_digits(expr, m, 59)?;
    let overflow = || bad(expr, "overflow");
    let whole = hours
        .checked_mul(3600)
        .and_then(|x| x.checked_add(minutes.checked_mul(60)?))
        .and_then(|x| x.checked_mul(NS_PER_SEC))
        .ok_or_else(overflow)?;
    let ns = match frames {
        None => {
            // `ss` or `ss.fraction`; seconds 00..59 (media time has no leap seconds).
            let (si, _) = sec.split_once('.').unwrap_or((sec, ""));
            two_digits(expr, si, 59)?;
            let t = to_ns(expr, parse_dec(expr, sec, true)?, NS_PER_SEC, 1)?;
            whole.checked_add(t).ok_or_else(overflow)?
        }
        Some(fr) => {
            let seconds = two_digits(expr, sec, 59)?;
            let (fr, sub) = match fr.split_once('.') {
                Some((f, sf)) => (f, Some(sf)),
                None => (fr, None),
            };
            if fr.len() < 2 {
                return Err(bad(expr, "frames need at least two digits"));
            }
            let frames = parse_dec(expr, fr, false)?;
            // Frames are 0..frameRate-1 (TTML1 §10.3.1).
            if frames.mantissa >= p.frame_rate as i128 {
                return Err(bad(expr, "frames must be less than ttp:frameRate"));
            }
            let (fnum, fden) = p.frame_ns().ok_or_else(overflow)?;
            let mut t = seconds
                .checked_mul(NS_PER_SEC)
                .and_then(|x| x.checked_add(whole))
                .ok_or_else(overflow)?;
            t = t
                .checked_add(to_ns(expr, frames, fnum, fden)?)
                .ok_or_else(overflow)?;
            if let Some(sf) = sub {
                let sf = parse_dec(expr, sf, false)?;
                if sf.mantissa >= p.sub_frame_rate as i128 {
                    return Err(bad(expr, "sub-frames must be less than ttp:subFrameRate"));
                }
                let sden = fden
                    .checked_mul(p.sub_frame_rate as i128)
                    .ok_or_else(overflow)?;
                t = t
                    .checked_add(to_ns(expr, sf, fnum, sden)?)
                    .ok_or_else(overflow)?;
            }
            t
        }
    };
    i64::try_from(ns).map_err(|_| bad(expr, "time too large"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = 1_000_000;
    const S: i64 = 1_000_000_000;

    fn t(e: &str) -> i64 {
        parse_time(e, &TimeParams::default()).unwrap()
    }

    #[test]
    fn clock_times() {
        assert_eq!(t("00:00:01.500"), 1500 * MS);
        assert_eq!(t("01:02:03"), 3723 * S);
        assert_eq!(t("00:00:00.1"), 100 * MS);
        assert_eq!(t("100:00:00.000"), 360_000 * S);
        assert_eq!(t(" 00:00:02.25 "), 2250 * MS);
        assert_eq!(t("00:00:01.0000000005"), S + 1); // half up
    }

    #[test]
    fn clock_with_frames() {
        let p = TimeParams {
            frame_rate: 25,
            frame_rate_given: true,
            ..Default::default()
        };
        assert_eq!(parse_time("00:00:01:05", &p).unwrap(), 1200 * MS);
        let p = TimeParams {
            frame_rate: 30,
            frame_rate_multiplier: (1000, 1001),
            sub_frame_rate: 2,
            frame_rate_given: true,
            tick_rate: None,
        };
        // 29 frames at 29.97 = 29 * 1001/30000 s = 0.967633333 s (rounded half up).
        assert_eq!(parse_time("00:00:00:29", &p).unwrap(), 967_633_333);
        // Frames must be below the frame rate, sub-frames below the sub-frame rate.
        assert!(parse_time("00:00:00:30", &p).is_err());
        assert!(parse_time("00:00:00:00.2", &p).is_err());
        assert_eq!(
            parse_time("00:00:00:00.1", &p).unwrap(),
            16_683_333 // 1001/60000 s
        );
        // Default frame rate 30 when not given.
        assert_eq!(t("00:00:00:15"), 500 * MS);
    }

    #[test]
    fn offset_times() {
        assert_eq!(t("1.5s"), 1500 * MS);
        assert_eq!(t("250ms"), 250 * MS);
        assert_eq!(t("2m"), 120 * S);
        assert_eq!(t("0.5h"), 1800 * S);
        assert_eq!(t("15f"), 500 * MS);
        assert_eq!(t("3t"), 3 * S); // tick rate 1 by default
        let p = TimeParams {
            tick_rate: Some(10_000_000),
            ..Default::default()
        };
        assert_eq!(parse_time("15000000t", &p).unwrap(), 1500 * MS);
        let p = TimeParams {
            frame_rate: 25,
            frame_rate_given: true,
            sub_frame_rate: 4,
            ..Default::default()
        };
        assert_eq!(parse_time("100t", &p).unwrap(), S); // default tick rate 25*4
        assert_eq!(parse_time("50f", &p).unwrap(), 2 * S);
        assert_eq!(parse_time("2.5f", &p).unwrap(), 100 * MS);
    }

    #[test]
    fn rejects_bad_expressions() {
        for e in [
            "",
            "1",
            "s",
            "1.s",
            ".5s",
            "1x",
            "-1s",
            "1:2:3",
            "00:60:00",
            "00:00:61",
            "00:00:60",
            "00:00:60.5",
            "00:00:60:00",
            "00:00:00:30",
            "000000000:00:00",
            "00:00:01.x",
            "00:00:01:5",
            "00:00:01:05:00",
            "00:00",
            "a0:00:00",
            "1e3s",
            "9999999999999999999s",
            "9999999h",
            "1.5f5",
        ] {
            assert!(
                parse_time(e, &TimeParams::default()).is_err(),
                "{e:?} should fail"
            );
        }
    }

    #[test]
    fn rounding_near_i128_max_does_not_overflow() {
        // Review #43: mantissa * num is just below i128::MAX, so `x + den / 2` overflowed.
        let p = TimeParams {
            frame_rate: 100_000_000,
            frame_rate_multiplier: (100_000_000, 100_000_000),
            frame_rate_given: true,
            ..Default::default()
        };
        // 10 ns per frame: 1_701_411_834_604_692.317316 ns, rounded down.
        assert_eq!(
            parse_time("170141183460469.2317316f", &p).unwrap(),
            1_701_411_834_604_692
        );
        assert_eq!(
            parse_time("170141183460469.2317315f", &p).unwrap(),
            1_701_411_834_604_692
        );
        assert_eq!(parse_time("0.05f", &p).unwrap(), 1, "half up");
        assert_eq!(parse_time("0.0499999f", &p).unwrap(), 0);
        // Largest accepted mantissa with the largest factor: an error, never a panic.
        assert!(parse_time("999999999999999.999999999999h", &p).is_err());
        assert!(parse_time("999999999999999.999999999999f", &p).is_err());
    }

    #[test]
    fn params() {
        assert_eq!(parse_param("x", "25").unwrap(), 25);
        assert!(parse_param("x", "0").is_err());
        assert!(parse_param("x", "-1").is_err());
        assert!(parse_param("x", "25.0").is_err());
        assert!(parse_param("x", "9999999999").is_err());
        assert_eq!(parse_multiplier("1000 1001").unwrap(), (1000, 1001));
        assert!(parse_multiplier("1000").is_err());
        assert!(parse_multiplier("1 2 3").is_err());
    }
}
