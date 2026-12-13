//! Timestamps are FILETIME ticks (100 ns since 1601-01-01 UTC) stored as `u64`.
//! Formatting is pure arithmetic so the GUI can format thousands of cells per frame.

use std::fmt::Write;

use windows_sys::Win32::Foundation::FILETIME;
use windows_sys::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
use windows_sys::Win32::System::SystemInformation::GetSystemTimePreciseAsFileTime;

pub const TICKS_PER_SEC: u64 = 10_000_000;
pub const TICKS_PER_DAY: u64 = 86_400 * TICKS_PER_SEC;
/// Days from 1601-01-01 to 1970-01-01.
const DAYS_1601_TO_1970: i64 = 134_774;

#[inline]
pub fn now() -> u64 {
    let mut ft = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    unsafe { GetSystemTimePreciseAsFileTime(&mut ft) };
    (ft.dwHighDateTime as u64) << 32 | ft.dwLowDateTime as u64
}

/// UTC → local conversion with the current time zone bias (fixed at construction).
#[derive(Clone, Copy, Debug)]
pub struct LocalClock {
    bias: i64,
}

impl LocalClock {
    pub fn new() -> Self {
        let utc = now();
        let ft = FILETIME {
            dwLowDateTime: utc as u32,
            dwHighDateTime: (utc >> 32) as u32,
        };
        let mut local = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let bias = if unsafe { FileTimeToLocalFileTime(&ft, &mut local) } != 0 {
            ((local.dwHighDateTime as u64) << 32 | local.dwLowDateTime as u64) as i64 - utc as i64
        } else {
            0
        };
        LocalClock { bias }
    }

    pub const fn utc() -> Self {
        LocalClock { bias: 0 }
    }

    #[inline]
    pub fn to_local(&self, utc: u64) -> u64 {
        (utc as i64).wrapping_add(self.bias) as u64
    }

    #[inline]
    pub fn to_utc(&self, local: u64) -> u64 {
        (local as i64).wrapping_sub(self.bias) as u64
    }
}

impl Default for LocalClock {
    fn default() -> Self {
        Self::new()
    }
}

/// `HH:MM:SS` plus `.mmm` when `ms`.
pub fn fmt_clock(out: &mut String, local: u64, ms: bool) {
    let tod = local % TICKS_PER_DAY;
    let secs = tod / TICKS_PER_SEC;
    let _ = write!(
        out,
        "{:02}:{:02}:{:02}",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    );
    if ms {
        let _ = write!(out, ".{:03}", tod % TICKS_PER_SEC / 10_000);
    }
}

/// Seconds since `epoch` with microsecond precision, e.g. `12.000345`.
pub fn fmt_elapsed(out: &mut String, t: u64, epoch: u64) {
    let d = t as i64 - epoch as i64;
    if d < 0 {
        out.push('-');
    }
    let d = d.unsigned_abs();
    let _ = write!(out, "{}.{:06}", d / TICKS_PER_SEC, d % TICKS_PER_SEC / 10);
}

/// `YYYY-MM-DD HH:MM:SS.ffffff`.
pub fn fmt_datetime(out: &mut String, local: u64) {
    let days = (local / TICKS_PER_DAY) as i64;
    let (y, m, d) = civil_from_days(days - DAYS_1601_TO_1970);
    let tod = local % TICKS_PER_DAY;
    let secs = tod / TICKS_PER_SEC;
    let _ = write!(
        out,
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}.{:06}",
        secs / 3600,
        secs / 60 % 60,
        secs % 60,
        tod % TICKS_PER_SEC / 10
    );
}

/// Parses `YYYY-MM-DD HH:MM:SS[.fraction]` into local ticks.
pub fn parse_datetime(s: &str) -> Option<u64> {
    let (date, time) = s.trim().split_once(' ')?;
    let mut dp = date.splitn(3, '-');
    let y: i64 = dp.next()?.parse().ok()?;
    let m: u32 = dp.next()?.parse().ok()?;
    let d: u32 = dp.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let tod = parse_clock(time)?;
    let days = days_from_civil(y, m, d) + DAYS_1601_TO_1970;
    if days < 0 {
        return None;
    }
    Some(days as u64 * TICKS_PER_DAY + tod)
}

/// Parses `HH:MM:SS[.fraction]` into ticks since midnight.
pub fn parse_clock(s: &str) -> Option<u64> {
    let (hms, frac) = match s.split_once('.') {
        Some((a, b)) => (a, b),
        None => (s, ""),
    };
    let mut tp = hms.splitn(3, ':');
    let h: u64 = tp.next()?.parse().ok()?;
    let mi: u64 = tp.next()?.parse().ok()?;
    let se: u64 = tp.next()?.parse().ok()?;
    if h > 23 || mi > 59 || se > 60 {
        return None;
    }
    let mut ticks = 0u64;
    let mut scale = TICKS_PER_SEC / 10;
    for c in frac.bytes().take(7) {
        if !c.is_ascii_digit() {
            return None;
        }
        ticks += (c - b'0') as u64 * scale;
        scale /= 10;
    }
    Some((h * 3600 + mi * 60 + se) * TICKS_PER_SEC + ticks)
}

/// Howard Hinnant's `civil_from_days`, days relative to 1970-01-01.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe as i64 + era * 400 + (m <= 2) as i64, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let mp = ((m + 9) % 12) as u64;
    let doy = (153 * mp + 2) / 5 + d as u64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn datetime_round_trip_across_leap_day() {
        let t = parse_datetime("2024-02-29 23:59:58.1234567").unwrap();
        let mut s = String::new();
        fmt_datetime(&mut s, t);
        assert_eq!(s, "2024-02-29 23:59:58.123456");
        assert_eq!(parse_datetime(&s).unwrap(), t - 7);
    }

    #[test]
    fn unix_epoch_matches_filetime_constant() {
        // 1970-01-01 00:00:00 UTC is FILETIME 116444736000000000.
        assert_eq!(
            parse_datetime("1970-01-01 00:00:00").unwrap(),
            116_444_736_000_000_000
        );
    }

    #[test]
    fn elapsed_handles_negative() {
        let mut s = String::new();
        fmt_elapsed(&mut s, 5, 15);
        assert_eq!(s, "-0.000001");
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_datetime("2024-13-01 00:00:00").is_none());
        assert!(parse_datetime("2024-01-01 25:00:00").is_none());
        assert!(parse_clock("12:00:00.x").is_none());
    }
}
