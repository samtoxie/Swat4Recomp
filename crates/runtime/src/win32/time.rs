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
fn tm(t: i64, local: bool) -> libc::tm {
    unsafe {
        let mut o = std::mem::zeroed();
        if local { libc::localtime_r(&t, &mut o); } else { libc::gmtime_r(&t, &mut o); }
        o
    }
}
fn put_systemtime(at: u32, t: &libc::tm, ms: u16) {
    let v = [t.tm_year + 1900, t.tm_mon + 1, t.tm_wday, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec];
    for (k, x) in v.into_iter().enumerate() { write(at + k as u32 * 2, x as u16); }
    write(at + 14, ms);
}
fn from_systemtime(at: u32) -> u64 {
    let f = |k: u32| read::<u16>(at + k * 2) as i32;
    let mut t: libc::tm = unsafe { std::mem::zeroed() };
    (t.tm_year, t.tm_mon, t.tm_mday, t.tm_hour, t.tm_min, t.tm_sec) = (f(0) - 1900, f(1) - 1, f(3), f(4), f(5), f(6));
    (unsafe { libc::timegm(&mut t) } * 10_000_000 + EPOCH as i64) as u64 + f(7) as u64 * 10_000
}
fn offset(t: i64) -> i64 { tm(t, true).tm_gmtoff }

apis! { "kernel32.dll";
    "GetTickCount"(0) |_, _| Ok(millis());
    "QueryPerformanceCounter"(1) |_, a| { write(a[0], uptime().as_nanos() as u64 / 100 + 10_000_000_000); Ok(1) };
    "QueryPerformanceFrequency"(1) |_, a| { write(a[0], 10_000_000u64); Ok(1) };
    "GetSystemTimeAsFileTime"(1) |_, a| { write(a[0], from_system(SystemTime::now())); Ok(0) };
    "Sleep"(1) |_, a| { if a[0] == 0 { std::thread::yield_now(); } else { std::thread::sleep(std::time::Duration::from_millis(a[0] as u64)); } Ok(0) };
    "GetLocalTime"(1) |_, a| { let n = from_system(SystemTime::now()); put_systemtime(a[0], &tm(unix(n), true), (n / 10_000 % 1000) as u16); Ok(0) };
    "FileTimeToSystemTime"(2) |_, a| { let n: u64 = read(a[0]); put_systemtime(a[1], &tm(unix(n), false), (n / 10_000 % 1000) as u16); Ok(1) };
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
