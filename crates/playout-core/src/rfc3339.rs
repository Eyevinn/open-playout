//! Minimal RFC 3339 timestamp parser (no external dependency, integer arithmetic only).
//! Used for hard-timed playlist items (`start_time`).

/// Days since 1970-01-01 of a proleptic Gregorian civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn num(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Parse `YYYY-MM-DDTHH:MM:SS[.frac](Z|+HH:MM|-HH:MM)` into Unix nanoseconds (UTC).
/// Returns `None` for anything malformed or out of range. Leap seconds (`:60`) are rejected.
pub fn parse_unix_ns(s: &str) -> Option<i64> {
    let s = s.trim();
    // Everything below slices by byte offsets: non-ASCII input would panic on a char boundary.
    if !s.is_ascii() {
        return None;
    }
    let b = s.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !(b[10] == b'T' || b[10] == b't') {
        return None;
    }
    if b[13] != b':' || b[16] != b':' {
        return None;
    }
    let (y, mo, d) = (num(&s[0..4])?, num(&s[5..7])?, num(&s[8..10])?);
    let (h, mi, sec) = (num(&s[11..13])?, num(&s[14..16])?, num(&s[17..19])?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 59 {
        return None;
    }
    let mut rest = &s[19..];
    let mut frac_ns: i64 = 0;
    if let Some(f) = rest.strip_prefix('.') {
        let end = f
            .bytes()
            .position(|c| !c.is_ascii_digit())
            .unwrap_or(f.len());
        let digits = &f[..end];
        if digits.is_empty() {
            return None;
        }
        let mut v = 0i64;
        for (i, c) in digits.bytes().take(9).enumerate() {
            v += (c - b'0') as i64 * 10i64.pow(8 - i as u32);
        }
        frac_ns = v;
        rest = &f[end..];
    }
    let offset_s: i64 = match rest {
        "Z" | "z" => 0,
        r if r.len() == 6 && (r.starts_with('+') || r.starts_with('-')) => {
            let rb = r.as_bytes();
            if rb[3] != b':' {
                return None;
            }
            let (oh, om) = (num(&r[1..3])?, num(&r[4..6])?);
            if oh > 23 || om > 59 {
                return None;
            }
            let v = oh * 3600 + om * 60;
            if rb[0] == b'-' {
                -v
            } else {
                v
            }
        }
        _ => return None,
    };
    // Reject impossible days of month (e.g. Feb 30) via round trip of the day count.
    let days = days_from_civil(y, mo, d);
    let back = days_from_civil(y, mo, 1) + d - 1;
    if days != back || d > 31 {
        return None;
    }
    let dim = days_from_civil(
        if mo == 12 { y + 1 } else { y },
        if mo == 12 { 1 } else { mo + 1 },
        1,
    ) - days_from_civil(y, mo, 1);
    if d > dim {
        return None;
    }
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset_s;
    secs.checked_mul(1_000_000_000)?.checked_add(frac_ns)
}

#[cfg(test)]
mod tests {
    #[test]
    fn non_ascii_input_is_rejected_not_a_panic() {
        // multi-byte characters straddling every slice boundary used by the parser
        for t in [
            "2026-12-17T10:00:00é+01:00",
            "é026-12-17T10:00:00Z",
            "2026-12-17T10:00:0\u{1F600}Z",
            "2026-12-1\u{1F600}T10:00:00Z",
            "2026-12-17T10:00:00.\u{e9}\u{e9}Z",
        ] {
            assert_eq!(parse_unix_ns(t), None, "{t}");
        }
    }

    use super::*;

    #[test]
    fn parses_known_instants() {
        assert_eq!(parse_unix_ns("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            parse_unix_ns("2000-03-01T00:00:00Z"),
            Some(951_868_800_000_000_000)
        );
        assert_eq!(
            parse_unix_ns("2026-12-17T12:00:00.5+01:00"),
            parse_unix_ns("2026-12-17T11:00:00.5Z")
        );
        assert_eq!(
            parse_unix_ns("2026-12-17T12:00:00+02:00"),
            parse_unix_ns("2026-12-17T10:00:00Z")
        );
        assert_eq!(parse_unix_ns("1970-01-01T00:00:00.000000001Z"), Some(1));
    }

    #[test]
    fn rejects_garbage() {
        for s in [
            "",
            "2026-12-17",
            "2026-12-17T12:00:00",
            "2026-13-01T00:00:00Z",
            "2026-02-30T00:00:00Z",
            "2026-12-17T24:00:00Z",
            "2026-12-17T12:00:00+0100",
            "2026-12-17T12:00:00.Z",
        ] {
            assert_eq!(parse_unix_ns(s), None, "{s}");
        }
    }
}
