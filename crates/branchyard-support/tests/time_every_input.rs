//! The clock's readers and writers on seeded inputs: what is written reads
//! back, and `parse_rfc3339` is the grammar of RFC 3339 and nothing wider,
//! compared with a reader written here from the RFC, without `jiff`.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report

use std::time::Duration;

use branchyard_support::rng::SplitMix64;
use branchyard_support::time::{
    http_date, human_duration, parse_duration, parse_http_date, parse_rfc3339, rfc3339,
    rfc3339_secs,
};

/// 9999-12-31T23:59:59.999Z, the last time the calendar names.
const MAX_MS: u64 = 253_402_300_799_999;
const CASES: u64 = 30_000;

#[test]
fn a_time_written_reads_back() {
    let mut rng = SplitMix64::new(1);
    let edges = [0, 1, 999, 1000, MAX_MS - 1, MAX_MS];
    let random = (0..CASES).map(|_| rng.below_or_at(MAX_MS));
    for ms in edges.into_iter().chain(random) {
        let seconds = ms / 1000 * 1000;
        assert_eq!(parse_rfc3339(&rfc3339(ms)), Ok(ms));
        assert_eq!(parse_rfc3339(&rfc3339_secs(ms)), Ok(seconds));
        assert_eq!(parse_http_date(&http_date(ms)), Ok(seconds));
    }
}

fn digits(text: &[u8]) -> Option<i64> {
    let mut value = 0;
    for byte in text {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + i64::from(byte - b'0');
    }
    (!text.is_empty()).then_some(value)
}

/// Days from 1970-01-01, counted year by year and month by month.
fn days(year: i64, month: i64, day: i64) -> Option<i64> {
    let leap = |y: i64| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let length = |y: i64, m: i64| match m {
        4 | 6 | 9 | 11 => 30,
        2 if leap(y) => 29,
        2 => 28,
        _ => 31,
    };
    if !(1..=12).contains(&month) || day < 1 || day > length(year, month) {
        return None;
    }
    let years: i64 = match year >= 1970 {
        true => (1970..year).map(|y| 365 + i64::from(leap(y))).sum(),
        false => -(year..1970).map(|y| 365 + i64::from(leap(y))).sum::<i64>(),
    };
    Some(years + (1..month).map(|m| length(year, m)).sum::<i64>() + day - 1)
}

/// RFC 3339 section 5.6 with what `parse_rfc3339` documents: cut to
/// milliseconds, and nothing before 1970 or after 9999. A fraction has at
/// most nine digits here, as it does for `jiff`.
fn naive(text: &str) -> Option<u64> {
    let t = text.as_bytes();
    let at = |range: std::ops::Range<usize>| t.get(range).and_then(digits);
    let mark = |i: usize, any: &[u8]| t.get(i).is_some_and(|b| any.contains(b));
    if !(mark(4, b"-") && mark(7, b"-") && mark(10, b"Tt") && mark(13, b":") && mark(16, b":")) {
        return None;
    }
    let day = days(at(0..4)?, at(5..7)?, at(8..10)?)?;
    let (hour, minute, second) = (at(11..13)?, at(14..16)?, at(17..19)?);
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut rest = &t[19..];
    let mut ms = 0;
    if let Some(after) = rest.strip_prefix(b".") {
        let length = after.iter().take_while(|b| b.is_ascii_digit()).count();
        if !(1..=9).contains(&length) {
            return None;
        }
        for i in 0..3 {
            ms = ms * 10 + after[..length].get(i).map_or(0, |b| i64::from(b - b'0'));
        }
        rest = &after[length..];
    }
    let offset = match rest {
        b"Z" | b"z" => 0,
        [sign @ (b'+' | b'-'), h1, h2, b':', m1, m2] => {
            let (h, m) = (digits(&[*h1, *h2])?, digits(&[*m1, *m2])?);
            if h > 23 || m > 59 {
                return None;
            }
            (h * 60 + m) * if *sign == b'+' { 60 } else { -60 }
        }
        _ => return None,
    };
    let seconds = ((day * 24 + hour) * 60 + minute) * 60 + second - offset;
    let ms = u64::try_from(seconds * 1000 + ms).ok()?;
    (ms <= MAX_MS).then_some(ms)
}

#[test]
fn rfc_3339_is_read_as_the_rfc_has_it_and_nothing_else_is() {
    const TAILS: &[&str] = &[
        "Z",
        "z",
        "",
        ".5Z",
        ".123456789Z",
        ".9999Z",
        ".Z",
        ",5Z",
        "+00:00",
        "-00:00",
        "+23:59",
        "-23:59",
        "+24:00",
        "+05:30",
        "+0530",
        "+05",
        "+05:30:15",
        "-05:60",
        "+00:00[UTC]",
        " Z",
        "+5:30",
        ".1234567891Z",
    ];
    const ODD: &[u8] = b"0123456789:-+.,TtZz [";
    for case in 0..CASES {
        let mut rng = SplitMix64::new(case);
        // Near an edge of what is readable, or anywhere.
        let ms = match rng.below(4) {
            0 => rng.below(100_000_000),
            1 => MAX_MS - rng.below(100_000_000),
            _ => rng.below_or_at(MAX_MS),
        };
        let mut text = rfc3339_secs(ms).into_bytes();
        text.pop();
        if rng.below(8) == 0 {
            text = b"1969-12-31T23:59:59".to_vec();
        }
        text.extend_from_slice(TAILS[rng.below(TAILS.len() as u64) as usize].as_bytes());
        for _ in 0..rng.below(3) {
            let i = rng.below(text.len() as u64) as usize;
            let odd = ODD[rng.below(ODD.len() as u64) as usize];
            match rng.below(4) {
                0 => text.insert(i, odd),
                1 => drop(text.remove(i)),
                _ => text[i] = odd,
            }
        }
        let text = String::from_utf8(text).unwrap();
        // The reader takes white space around a time, and a leap second as
        // the second before it; the grammar here has neither.
        if text.trim() != text || text.get(17..19) == Some("60") {
            continue;
        }
        let got = parse_rfc3339(&text);
        assert_eq!(
            got.clone().ok(),
            naive(&text),
            "seed {case}: {text:?}: {got:?}"
        );
    }
}

#[test]
fn a_duration_is_read_as_the_decimal_it_is() {
    const UNITS: &[(&str, u64)] = &[
        ("s", 1000),
        ("", 1000),
        ("m", 60_000),
        ("h", 3_600_000),
        ("d", 86_400_000),
    ];
    let mut rng = SplitMix64::new(2);
    for _ in 0..CASES {
        let (unit, factor) = UNITS[rng.below(UNITS.len() as u64) as usize];
        let (whole, thousandths) = (rng.below(100_000), rng.below(1000));
        let text = format!("{whole}.{thousandths:03}{unit}");
        let ms = (whole * 1000 + thousandths) * factor / 1000;
        assert_eq!(
            parse_duration(&text),
            Ok(Duration::from_millis(ms)),
            "{text}"
        );
        let d = Duration::from_secs(
            rng.below(1 << 40) * [1, 60, 3600, 86_400][rng.below(4) as usize] % (1 << 40),
        );
        assert_eq!(parse_duration(&human_duration(d)), Ok(d), "{d:?}");
    }
}
