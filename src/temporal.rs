//! Parsing of DATE, TIMESTAMP, INTERVAL and DECIMAL text at compile time
//! (literals, implicit casts of string literals, CSV schema inference).
//! The runtime (`runtime/castql_runtime.hpp`) implements the same formats.
//!
//! DATE is days since 1970-01-01, TIMESTAMP microseconds since then,
//! INTERVAL (months, days, microseconds).

pub const MICROS_PER_DAY: i64 = 86_400_000_000;

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant).
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if is_leap(y) => 29,
        _ => 28,
    }
}

fn num(s: &str) -> Option<i64> {
    if s.is_empty() || s.len() > 9 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// `YYYY-MM-DD` (month and day may have one digit).
pub fn parse_date(s: &str) -> Option<i32> {
    let s = s.trim();
    let mut it = s.splitn(3, '-');
    let (y, m, d) = (it.next()?, it.next()?, it.next()?);
    if y.len() != 4 {
        return None;
    }
    let (y, m, d) = (num(y)?, num(m)?, num(d)?);
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return None;
    }
    i32::try_from(days_from_civil(y, m, d)).ok()
}

/// `YYYY-MM-DD[( |T)HH:MM[:SS[.ffffff]]]`.
pub fn parse_timestamp(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date, time) = match s.find([' ', 'T']) {
        Some(i) => (&s[..i], Some(s[i + 1..].trim())),
        None => (s, None),
    };
    let days = parse_date(date)? as i64;
    let mut micros = 0;
    if let Some(t) = time {
        let mut it = t.splitn(3, ':');
        let h = num(it.next()?)?;
        let mi = num(it.next()?)?;
        let (sec, frac) = match it.next() {
            None => (0, 0),
            Some(sf) => {
                let (sec, frac) = match sf.split_once('.') {
                    Some((a, b)) => (a, b),
                    None => (sf, ""),
                };
                if !frac.bytes().all(|b| b.is_ascii_digit())
                    || (frac.is_empty() && sf.contains('.'))
                {
                    return None;
                }
                // Digits past microseconds are truncated.
                let frac = &frac[..frac.len().min(6)];
                let f = if frac.is_empty() {
                    0
                } else {
                    frac.parse::<i64>().ok()? * 10i64.pow(6 - frac.len() as u32)
                };
                (num(sec)?, f)
            }
        };
        if h > 23 || mi > 59 || sec > 59 {
            return None;
        }
        micros = ((h * 60 + mi) * 60 + sec) * 1_000_000 + frac;
    }
    days.checked_mul(MICROS_PER_DAY)?.checked_add(micros)
}

/// TIME text `HH:MM[:SS[.ffffff]]` (or a timestamp's time of day), as
/// microseconds since midnight; `24:00:00` is the end of the day.
pub fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.contains('-') {
        return parse_timestamp(s).map(|t| t.rem_euclid(MICROS_PER_DAY));
    }
    if let Some(t) = parse_timestamp(&format!("1970-01-01 {s}")) {
        return Some(t);
    }
    // 24:00:00 (only with zero minutes, seconds and fraction).
    let rest = s.strip_prefix("24:")?;
    (parse_timestamp(&format!("1970-01-01 00:{rest}")) == Some(0)).then_some(MICROS_PER_DAY)
}

/// Interval text: `<n> <unit> ...` and/or `[-]HH:MM[:SS[.f]]`, e.g.
/// `1 year 2 months`, `-3 days 04:00:00`, `1.5 days`, `90 minutes`.
pub fn parse_interval(s: &str) -> Option<(i32, i32, i64)> {
    let (mut months, mut days, mut micros) = (0i64, 0i64, 0i64);
    let toks: Vec<&str> = s.split_whitespace().collect();
    let mut i = 0;
    if toks.is_empty() {
        return None;
    }
    while i < toks.len() {
        let t = toks[i];
        if t.contains(':') {
            let (neg, t) = match t.strip_prefix('-') {
                Some(r) => (true, r),
                None => (false, t),
            };
            let parts: Vec<&str> = t.split(':').collect();
            if parts.len() < 2 || parts.len() > 3 {
                return None;
            }
            let h = num(parts[0])?;
            let m = num(parts[1])?;
            let sec = if parts.len() == 3 {
                parse_decimal_micros(parts[2])?
            } else {
                0
            };
            let v = (h * 3600 + m * 60) * 1_000_000 + sec;
            micros += if neg { -v } else { v };
            i += 1;
            continue;
        }
        let value: f64 = t.parse().ok()?;
        let lower = toks.get(i + 1)?.to_ascii_lowercase();
        let unit = match lower.as_str() {
            "ms" | "us" => lower.as_str(),
            u => u.strip_suffix('s').filter(|r| !r.is_empty()).unwrap_or(u),
        };
        let whole = value.trunc();
        let frac = value - whole;
        match unit {
            "year" | "y" | "yr" => months += (value * 12.0).round() as i64,
            "month" | "mon" => {
                months += whole as i64;
                days += (frac * 30.0).round() as i64;
            }
            "week" | "w" => {
                let d = value * 7.0;
                days += d.trunc() as i64;
                micros += ((d - d.trunc()) * MICROS_PER_DAY as f64).round() as i64;
            }
            "day" | "d" => {
                days += whole as i64;
                micros += (frac * MICROS_PER_DAY as f64).round() as i64;
            }
            "hour" | "h" | "hr" => micros += (value * 3.6e9).round() as i64,
            "minute" | "min" | "m" => micros += (value * 6e7).round() as i64,
            "second" | "sec" | "s" => micros += (value * 1e6).round() as i64,
            "millisecond" | "msec" | "ms" => micros += (value * 1e3).round() as i64,
            "microsecond" | "usec" | "us" => micros += value.round() as i64,
            "decade" => months += (value * 120.0).round() as i64,
            "century" | "centurie" => months += (value * 1200.0).round() as i64,
            _ => return None,
        }
        i += 2;
    }
    Some((
        i32::try_from(months).ok()?,
        i32::try_from(days).ok()?,
        micros,
    ))
}

/// `SS[.ffffff]` as microseconds.
fn parse_decimal_micros(s: &str) -> Option<i64> {
    let (a, b) = s.split_once('.').unwrap_or((s, ""));
    if b.len() > 6 || !b.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let f = if b.is_empty() {
        0
    } else {
        b.parse::<i64>().ok()? * 10i64.pow(6 - b.len() as u32)
    };
    Some(num(a)? * 1_000_000 + f)
}

/// A DECIMAL literal / text: (unscaled value, width, scale). `1.50` has
/// the type DECIMAL(3,2): width = integer digits + scale.
pub fn parse_decimal(s: &str) -> Option<(i128, u8, u8)> {
    let s = s.trim();
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s.strip_prefix('+').unwrap_or(s)),
    };
    let (int, frac) = s.split_once('.').unwrap_or((s, ""));
    if (int.is_empty() && frac.is_empty())
        || !int.bytes().all(|b| b.is_ascii_digit())
        || !frac.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let int = int.trim_start_matches('0');
    let width = int.len().max(1) + frac.len();
    if width > 38 {
        return None;
    }
    let digits = format!("{int}{frac}");
    let v: i128 = if digits.is_empty() {
        0
    } else {
        digits.parse().ok()?
    };
    Some((if neg { -v } else { v }, width as u8, frac.len() as u8))
}

/// Rescales an unscaled decimal value, rounding half away from zero.
pub fn rescale(v: i128, from: u8, to: u8) -> Option<i128> {
    if to >= from {
        v.checked_mul(10i128.checked_pow((to - from) as u32)?)
    } else {
        let p = 10i128.pow((from - to) as u32);
        let q = v / p;
        let r = v % p;
        Some(if r.abs() * 2 >= p { q + v.signum() } else { q })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates() {
        assert_eq!(parse_date("1970-01-01"), Some(0));
        assert_eq!(parse_date("2024-02-29"), Some(19782));
        assert_eq!(parse_date("2023-02-29"), None);
        assert_eq!(parse_date("2024-1-5"), parse_date("2024-01-05"));
        assert_eq!(parse_date("hello"), None);
        assert_eq!(
            parse_timestamp("1970-01-02 00:00:01.5"),
            Some(MICROS_PER_DAY + 1_500_000)
        );
        assert_eq!(
            parse_timestamp("2024-01-01T10:00"),
            parse_timestamp("2024-01-01 10:00:00")
        );
    }

    #[test]
    fn intervals() {
        assert_eq!(parse_interval("1 year 2 months"), Some((14, 0, 0)));
        assert_eq!(parse_interval("1.5 days"), Some((0, 1, MICROS_PER_DAY / 2)));
        assert_eq!(
            parse_interval("-1 day -03:00:00"),
            Some((0, -1, -3 * 3_600_000_000))
        );
        assert_eq!(parse_interval("90 minutes"), Some((0, 0, 90 * 60_000_000)));
        assert_eq!(parse_interval("soon"), None);
    }

    #[test]
    fn decimals() {
        assert_eq!(parse_decimal("1.50"), Some((150, 3, 2)));
        assert_eq!(parse_decimal("0.05"), Some((5, 3, 2)));
        assert_eq!(parse_decimal("-12"), Some((-12, 2, 0)));
        assert_eq!(rescale(25, 1, 0), Some(3));
        assert_eq!(rescale(-25, 1, 0), Some(-3));
        assert_eq!(rescale(2345, 3, 2), Some(235));
    }
}

/// Whether `s` is a timestamp with a UTC offset ("Z", "+01", "-05:30",
/// "+0130"), as CSV type detection reads TIMESTAMP WITH TIME ZONE.
pub fn is_timestamptz(s: &str) -> bool {
    let s = s.trim();
    if let Some(rest) = s.strip_suffix(['Z', 'z']) {
        return rest.contains(':') && parse_timestamp(rest).is_some();
    }
    let Some(colon) = s.find(':') else {
        return false;
    };
    let Some(sg) = s[colon..].find(['+', '-']).map(|i| i + colon) else {
        return false;
    };
    let off = &s[sg + 1..];
    let digits = |v: &str| !v.is_empty() && v.len() <= 2 && v.bytes().all(|b| b.is_ascii_digit());
    let ok = match off.split(':').collect::<Vec<_>>()[..] {
        [h] if h.len() == 4 => h.bytes().all(|b| b.is_ascii_digit()),
        [h] => digits(h),
        [h, m] => digits(h) && digits(m),
        [h, m, sec] => digits(h) && digits(m) && digits(sec),
        _ => false,
    };
    ok && parse_timestamp(s[..sg].trim()).is_some()
}

/// Whether `s` reads with a strptime format `f` (as the runtime's
/// `strptime_parse` reads it; `%Y` has at most four digits, as in
/// format detection). Specifiers: `%Y %y %m %d %e %H %I %M %S %f %g %n
/// %p %z %b %h %B %j %%`; others never match.
pub fn strptime_matches(s: &str, f: &str) -> bool {
    let s = s.as_bytes();
    let f = f.as_bytes();
    let mut p = 0;
    let (mut y, mut mo, mut d, mut yday) = (1900i64, 1i64, 1i64, -1i64);
    let space = |c: u8| matches!(c, b' ' | b'\t' | b'\n' | b'\r');
    // Up to `width` digits (after optional spaces), at least one.
    let number = |p: &mut usize, width: usize| -> Option<(i64, usize)> {
        while *p < s.len() && space(s[*p]) {
            *p += 1;
        }
        let start = *p;
        let mut v = 0i64;
        while *p < s.len() && *p - start < width && s[*p].is_ascii_digit() {
            v = v * 10 + i64::from(s[*p] - b'0');
            *p += 1;
        }
        (*p > start).then_some((v, *p - start))
    };
    const MONTHS: [&str; 12] = [
        "january",
        "february",
        "march",
        "april",
        "may",
        "june",
        "july",
        "august",
        "september",
        "october",
        "november",
        "december",
    ];
    let mut i = 0;
    while i < f.len() {
        if f[i] != b'%' || i + 1 == f.len() {
            if p >= s.len() || s[p] != f[i] {
                return false;
            }
            p += 1;
            i += 1;
            continue;
        }
        i += 1;
        let mut k = f[i];
        if k == b'-' && i + 1 < f.len() {
            i += 1;
            k = f[i];
        }
        i += 1;
        let ok = match k {
            b'Y' => number(&mut p, 4).map(|(v, _)| y = v).is_some(),
            b'y' => number(&mut p, 2)
                .map(|(v, _)| y = if v < 69 { 2000 + v } else { 1900 + v })
                .is_some(),
            b'm' => number(&mut p, 2).is_some_and(|(v, _)| {
                mo = v;
                (1..=12).contains(&v)
            }),
            b'd' | b'e' => number(&mut p, 2).is_some_and(|(v, _)| {
                d = v;
                (1..=31).contains(&v)
            }),
            b'j' => number(&mut p, 3).is_some_and(|(v, _)| {
                yday = v;
                (1..=366).contains(&v)
            }),
            b'H' => number(&mut p, 2).is_some_and(|(v, _)| v <= 23),
            b'I' => number(&mut p, 2).is_some_and(|(v, _)| (1..=12).contains(&v)),
            b'M' | b'S' => number(&mut p, 2).is_some_and(|(v, _)| v <= 59),
            b'f' => number(&mut p, 6).is_some(),
            b'g' => number(&mut p, 3).is_some(),
            b'n' => number(&mut p, 9).is_some(),
            b'p' => {
                let ok = s.len() - p.min(s.len()) >= 2
                    && (s[p..p + 2].eq_ignore_ascii_case(b"AM")
                        || s[p..p + 2].eq_ignore_ascii_case(b"PM"));
                p += 2;
                ok
            }
            b'b' | b'h' | b'B' => {
                let rest = String::from_utf8_lossy(&s[p.min(s.len())..]).to_ascii_lowercase();
                let found = (0..2).find_map(|full| {
                    MONTHS.iter().enumerate().find_map(|(m, n)| {
                        let n = if full == 0 { *n } else { &n[..3] };
                        rest.starts_with(n).then_some((m, n.len()))
                    })
                });
                match found {
                    Some((m, len)) => {
                        mo = m as i64 + 1;
                        p += len;
                        true
                    }
                    None => false,
                }
            }
            b'z' => {
                // Z, or ±HH[[:]MM].
                if p < s.len() && s[p] == b'Z' {
                    p += 1;
                    true
                } else if p < s.len() && (s[p] == b'+' || s[p] == b'-') {
                    p += 1;
                    let digits = |p: &mut usize, n: usize| {
                        let ok = *p + n <= s.len() && s[*p..*p + n].iter().all(u8::is_ascii_digit);
                        if ok {
                            *p += n;
                        }
                        ok
                    };
                    if !digits(&mut p, 2) {
                        false
                    } else if p < s.len() && s[p] == b':' {
                        p += 1;
                        digits(&mut p, 2)
                    } else {
                        digits(&mut p, 2); // minutes are optional
                        true
                    }
                } else {
                    false
                }
            }
            b'%' => {
                let ok = p < s.len() && s[p] == b'%';
                p += 1;
                ok
            }
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    while p < s.len() && space(s[p]) {
        p += 1;
    }
    if p != s.len() {
        return false;
    }
    if yday > 0 {
        return yday <= if is_leap(y) { 366 } else { 365 };
    }
    d <= days_in_month(y, mo)
}

#[cfg(test)]
mod strptime_tests {
    use super::strptime_matches as m;

    #[test]
    fn formats() {
        assert!(m("13-02-2024", "%d-%m-%Y"));
        assert!(!m("13-02-2024", "%m-%d-%Y"));
        assert!(m(" 2024-1-2 ", "%Y-%m-%d"));
        assert!(!m("10000-01-01", "%Y-%m-%d"));
        assert!(!m("30-02-2024", "%d-%m-%Y"));
        assert!(m("29-02-2024", "%d-%m-%Y"));
        assert!(m("01-02-2024 10:00:00 pm", "%m-%d-%Y %I:%M:%S %p"));
        assert!(!m("13-02-2024 10:00:00 AM", "%m-%d-%Y %I:%M:%S %p"));
        assert!(m("2024-01-02 10:00:00.5", "%Y-%m-%d %H:%M:%S.%f"));
        assert!(!m("2024-01-02 10:00:00.123456789", "%Y-%m-%d %H:%M:%S.%f"));
        assert!(!m("2024-01-02 24:00:00", "%Y-%m-%d %H:%M:%S"));
        assert!(m("2024-01-02T10:00:00+02:00", "%Y-%m-%dT%H:%M:%S%z"));
        assert!(m("2024-01-02 10:00:00 +0200", "%Y-%m-%d %H:%M:%S %z"));
        assert!(m("Jan 5, 2024", "%b %d, %Y"));
        assert!(m("5/1/2024", "%d/%m/%Y"));
    }
}
