//! Parsing of DATE, TIMESTAMP, INTERVAL and DECIMAL text at compile time
//! (literals, implicit casts of string literals, CSV schema inference).
//! The runtime (`runtime/sqlc_runtime.hpp`) implements the same formats.
//!
//! DATE is days since 1970-01-01, TIMESTAMP microseconds since then,
//! INTERVAL (months, days, microseconds), as in DuckDB.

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
                // Digits past microseconds are truncated (DuckDB).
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

/// A DECIMAL literal / text: (unscaled value, width, scale). DuckDB gives
/// `1.50` the type DECIMAL(3,2): width = integer digits + scale.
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
