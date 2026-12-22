//! JavaScript semantics the event store depends on: string conversion, truthiness,
//! BigInt cursor comparison, UTF-16 lengths and ISO timestamps.

use anyhow::{Result, anyhow, bail};
use serde_json::Value;

/// `String(value)`; `None` stands for `undefined`.
pub fn string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".into(),
        Some(Value::Null) => "null".into(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Number(n)) => number(n.as_f64().unwrap_or(f64::NAN)),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => string(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".into(),
    }
}

/// `Number.prototype.toString()` for a double.
pub fn number(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    if x == 0.0 {
        return "0".into();
    }
    let magnitude = x.abs();
    if (1e-6..1e21).contains(&magnitude) {
        return format!("{x}");
    }
    let formatted = format!("{x:e}");
    match formatted.split_once('e') {
        Some((mantissa, exponent)) if !exponent.starts_with('-') => {
            format!("{mantissa}e+{exponent}")
        }
        _ => formatted,
    }
}

/// JavaScript truthiness of a JSON value; `None` is `undefined`.
pub fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|x| x != 0.0 && !x.is_nan()),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// ECMAScript `\s`: WhiteSpace plus LineTerminator.
pub fn is_space(c: char) -> bool {
    matches!(
        c,
        '\u{9}'..='\u{d}'
            | ' '
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

/// `string.length`: UTF-16 code units.
pub fn utf16_len(s: &str) -> usize {
    s.chars().map(char::len_utf16).sum()
}

/// `string.slice(0, units)`; a surrogate pair cut in half is dropped.
pub fn utf16_prefix(s: &str, units: usize) -> &str {
    let mut used = 0;
    for (index, c) in s.char_indices() {
        used += c.len_utf16();
        if used > units {
            return &s[..index];
        }
    }
    s
}

/// `BigInt(string)`, limited to i128.
pub fn bigint_str(text: &str) -> Result<i128> {
    let trimmed = text.trim_matches(is_space);
    if trimmed.is_empty() {
        return Ok(0);
    }
    let invalid = || anyhow!("Cannot convert {text} to a BigInt");
    for (prefix, radix) in [
        ("0x", 16),
        ("0X", 16),
        ("0o", 8),
        ("0O", 8),
        ("0b", 2),
        ("0B", 2),
    ] {
        if let Some(digits) = trimmed.strip_prefix(prefix) {
            if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
                return Err(invalid());
            }
            return i128::from_str_radix(digits, radix).map_err(|_| invalid());
        }
    }
    let digits = trimmed.strip_prefix(['+', '-']).unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    trimmed.parse::<i128>().map_err(|_| invalid())
}

/// `BigInt(value)` for a cursor read from JSON or SQLite; `None` is `undefined`.
pub fn bigint(value: Option<&Value>) -> Result<i128> {
    match value {
        Some(Value::String(s)) => bigint_str(s),
        Some(Value::Bool(b)) => Ok(i128::from(*b)),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                return Ok(i128::from(i));
            }
            if let Some(u) = n.as_u64() {
                return Ok(i128::from(u));
            }
            let x = n.as_f64().unwrap_or(f64::NAN);
            if x.is_finite() && x.fract() == 0.0 && x.abs() < 1.7e38 {
                Ok(x as i128)
            } else {
                bail!("The number {} cannot be converted to a BigInt", number(x))
            }
        }
        other => bail!("Cannot convert {} to a BigInt", string(other)),
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

/// `new Date(ms).toISOString()`.
pub fn iso(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let rest = ms.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let year = if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else {
        format!("{}{:06}", if year < 0 { '-' } else { '+' }, year.abs())
    };
    format!(
        "{year}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3_600_000,
        rest / 60_000 % 60,
        rest / 1000 % 60,
        rest % 1000
    )
}

fn digits(s: &[u8], at: usize, len: usize) -> Option<i64> {
    let part = s.get(at..at + len)?;
    part.iter()
        .all(u8::is_ascii_digit)
        .then(|| part.iter().fold(0, |n, d| n * 10 + i64::from(d - b'0')))
}

/// Validates `z.iso.datetime({offset:true})` (zod 4.6.7) and returns `Date.parse(text)`.
pub fn parse_datetime(text: &str) -> Option<i64> {
    let s = text.as_bytes();
    let year = digits(s, 0, 4)?;
    let month = digits(s, 5, 2)?;
    let day = digits(s, 8, 2)?;
    let hour = digits(s, 11, 2)?;
    let minute = digits(s, 14, 2)?;
    let second = digits(s, 17, 2)?;
    if [s[4], s[7], s[10], s[13], s[16]] != *b"--T::" {
        return None;
    }
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let month_days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if !(1..=month_days).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut at = 19;
    let mut millis = 0;
    if s.get(at) == Some(&b'.') {
        let start = at + 1;
        let mut end = start;
        while s.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if end == start {
            return None;
        }
        let mut fraction = s[start..end.min(start + 3)].to_vec();
        fraction.resize(3, b'0');
        millis = digits(&fraction, 0, 3)?;
        at = end;
    }
    let offset = match &s[at..] {
        b"Z" => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let hours = digits(&[*h1, *h2], 0, 2)?;
            let minutes = digits(&[*m1, *m2], 0, 2)?;
            if hours > 23 || minutes > 59 {
                return None;
            }
            let total = (hours * 60 + minutes) * 60_000;
            if *sign == b'+' { total } else { -total }
        }
        _ => return None,
    };
    let local = days_from_civil(year, month, day) * 86_400_000
        + ((hour * 60 + minute) * 60 + second) * 1000
        + millis;
    Some(local - offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn matches_javascript_conversions() {
        assert_eq!(
            string(Some(&json!(123_456_789_012_345_678_u64))),
            "123456789012345680"
        );
        assert_eq!(string(Some(&json!(1e21))), "1e+21");
        assert_eq!(string(Some(&json!(1.5))), "1.5");
        assert_eq!(string(None), "undefined");
        assert_eq!(bigint_str(" 12 ").unwrap(), 12);
        assert_eq!(bigint_str("").unwrap(), 0);
        assert_eq!(bigint_str("0x10").unwrap(), 16);
        assert!(
            bigint_str("1.5").is_err() && bigint_str("+").is_err() && bigint_str("-0x1").is_err()
        );
        assert_eq!(utf16_len("a👍"), 3);
        assert_eq!(utf16_prefix("a👍b", 2), "a");
    }

    #[test]
    fn matches_date_parse_and_iso() {
        for (text, ms) in [
            ("2026-01-01T00:00:00.123999Z", 1_767_225_600_123),
            ("2026-01-01T00:00:00.1Z", 1_767_225_600_100),
            ("2026-01-01T00:00:00+09:00", 1_767_193_200_000),
            ("0000-01-01T00:00:00Z", -62_167_219_200_000),
            ("2024-02-29T23:59:59.999-00:30", 1_709_252_999_999),
        ] {
            assert_eq!(parse_datetime(text), Some(ms), "{text}");
        }
        for text in [
            "2026-02-29T00:00:00Z",
            "2026-01-01T00:00Z",
            "2026-01-01T00:00:00",
            "2026-01-01T00:00:00+0900",
            "2026-01-01T24:00:00Z",
            "2026-01-01T00:00:00.Z",
        ] {
            assert_eq!(parse_datetime(text), None, "{text}");
        }
        assert_eq!(iso(1_767_225_600_123), "2026-01-01T00:00:00.123Z");
        assert_eq!(iso(-62_167_219_200_000), "0000-01-01T00:00:00.000Z");
    }
}
