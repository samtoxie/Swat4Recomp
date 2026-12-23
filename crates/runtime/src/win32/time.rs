//! Clocks and calendar conversions.
use super::apis;
use crate::guest::*;
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const EPOCH: u64 = 116_444_736_000_000_000;
pub fn from_system(t: SystemTime) -> u64 { t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64 / 100) + EPOCH }
pub fn uptime() -> std::time::Duration { static T: OnceLock<Instant> = OnceLock::new(); T.get_or_init(Instant::now).elapsed() }
pub fn millis() -> u32 { uptime().as_millis() as u32 + 1_000_000 }

fn unix(ft: u64) -> i64 { (ft as i64 - EPOCH as i64).div_euclid(10_000_000) }
fn offset(t: i64) -> i64 { crate::os::utc_offset(t) }

/// Days since 1970-01-01 of a proleptic Gregorian date, and back.
fn days(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + (153 * ((m + 9) % 12) + 2) / 5 + d - 1 - 719_468
}
fn date(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = (mp + 2) % 12 + 1;
    (yoe + era * 400 + (m <= 2) as i64, m, doy - (153 * mp + 2) / 5 + 1)
}
/// SYSTEMTIME for a Unix time already shifted to the wanted zone.
fn put_systemtime(at: u32, t: i64, ms: u16) {
    let (day, s) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    let (y, m, d) = date(day);
    for (k, x) in [y, m, (day + 4).rem_euclid(7), d, s / 3600, s / 60 % 60, s % 60].into_iter().enumerate() { write(at + k as u32 * 2, x as u16); }
    write(at + 14, ms);
}
fn from_systemtime(at: u32) -> u64 {
    let f = |k: u32| read::<u16>(at + k * 2) as i64;
    ((days(f(0), f(1), f(3)) * 86_400 + f(4) * 3600 + f(5) * 60 + f(6)) * 10_000_000 + EPOCH as i64) as u64 + f(7) as u64 * 10_000
}

apis! { "kernel32.dll";
    "GetTickCount"(0) |_, _| Ok(millis());
    "QueryPerformanceCounter"(1) |_, a| { write(a[0], uptime().as_nanos() as u64 / 100 + 10_000_000_000); Ok(1) };
    "QueryPerformanceFrequency"(1) |_, a| { write(a[0], 10_000_000u64); Ok(1) };
    "GetSystemTimeAsFileTime"(1) |_, a| { write(a[0], from_system(SystemTime::now())); Ok(0) };
    "Sleep"(1) |_, a| { if a[0] == 0 { std::thread::yield_now(); } else { std::thread::sleep(std::time::Duration::from_millis(a[0] as u64)); } Ok(0) };
    "GetLocalTime"(1) |_, a| { let n = from_system(SystemTime::now()); let t = unix(n); put_systemtime(a[0], t + offset(t), (n / 10_000 % 1000) as u16); Ok(0) };
    "FileTimeToSystemTime"(2) |_, a| { let n: u64 = read(a[0]); put_systemtime(a[1], unix(n), (n / 10_000 % 1000) as u16); Ok(1) };
    "SystemTimeToFileTime"(2) |_, a| { write(a[1], from_systemtime(a[0])); Ok(1) };
    "FileTimeToLocalFileTime"(2) |_, a| { let n: u64 = read(a[0]); write(a[1], (n as i64 + offset(unix(n)) * 10_000_000) as u64); Ok(1) };
    "LocalFileTimeToFileTime"(2) |_, a| { let n: u64 = read(a[0]); write(a[1], (n as i64 - offset(unix(n)) * 10_000_000) as u64); Ok(1) };
    "GetTimeZoneInformation"(1) |_, a| {
        put_bytes(a[0], &[0; 172]);
        // Current offset as a fixed bias; no daylight rules.
        write(a[0], -(offset(unix(from_system(SystemTime::now()))) / 60) as i32);
        Ok(0)
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn calendar() {
        assert_eq!((days(1970, 1, 1), days(2000, 3, 1), days(1601, 1, 1)), (0, 11_017, -134_774));
        for d in -200_000..200_000 { let (y, m, dd) = date(d); assert_eq!(days(y, m, dd), d); }
        assert_eq!((date(11_016), date(19_782)), ((2000, 2, 29), (2024, 2, 29)));
    }
}
