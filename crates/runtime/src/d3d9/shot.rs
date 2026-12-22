//! SWAT4_SHOT=<dir>: saves the back buffer as PPM every SWAT4_SHOT_MS (default 1000) and on `shot` in SWAT4_INPUT.
use super::{index, vcall};
use super::table::*;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Instant;

struct Shots { dir: String, every: u128, last: Option<Instant>, count: u32, frames: u32 }
static SHOTS: Mutex<Option<Option<Shots>>> = Mutex::new(None);

static WANTED: AtomicBool = AtomicBool::new(false);
pub fn request() { WANTED.store(true, Ordering::Relaxed); }

pub unsafe fn before_present(dev: u64) {
    let mut g = SHOTS.lock().unwrap();
    let Some(s) = g.get_or_insert_with(|| std::env::var("SWAT4_SHOT").ok().map(|dir| Shots { dir, every: std::env::var("SWAT4_SHOT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(1000), last: None, count: 0, frames: 0 })) else { return };
    s.frames += 1;
    if !WANTED.swap(false, Ordering::Relaxed) && s.last.is_some_and(|t| t.elapsed().as_millis() < s.every) { return; }
    eprintln!("[shot] {} after {} frames", s.count, s.frames);
    (s.last, s.frames) = (Some(Instant::now()), 0);
    if save(dev, &format!("{}/shot{:03}.ppm", s.dir, s.count)).is_none() { eprintln!("[shot] failed"); }
    s.count += 1;
}
unsafe fn save(dev: u64, path: &str) -> Option<()> {
    let ptr = |p: &mut u64| p as *mut u64 as u64;
    let (mut back, mut copy) = (0u64, 0u64);
    let release = |p: u64| { vcall(p, 2, &[]); };
    if vcall(dev, index(DEVICE, "GetBackBuffer"), &[0, 0, 0, ptr(&mut back)]) != 0 { return None; }
    let mut d = [0u32; 8];
    vcall(back, index(SURFACE, "GetDesc"), &[d.as_mut_ptr() as u64]);
    let (w, h) = (d[6] as usize, d[7] as usize);
    // System memory surface of the same format
    let ok = vcall(dev, index(DEVICE, "CreateOffscreenPlainSurface"), &[w as u64, h as u64, d[0] as u64, 2, ptr(&mut copy), 0]) == 0
        && vcall(dev, index(DEVICE, "GetRenderTargetData"), &[back, copy]) == 0;
    release(back);
    let mut l = [0u64; 2];
    if !ok || vcall(copy, index(SURFACE, "LockRect"), &[l.as_mut_ptr() as u64, 0, 0x10]) != 0 { return None; }
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    for y in 0..h {
        for x in 0..w {
            let p = (l[1] as *const u8).add(y * l[0] as u32 as usize);
            if matches!(d[0], 21 | 22) { let q = p.add(x * 4); out.extend([*q.add(2), *q.add(1), *q]); }
            else { let v = (p.add(x * 2) as *const u16).read(); out.extend([(v >> 11 << 3) as u8, (v >> 5 << 2) as u8, (v << 3) as u8]); }
        }
    }
    vcall(copy, index(SURFACE, "UnlockRect"), &[]);
    release(copy);
    std::fs::File::create(path).ok()?.write_all(&out).ok()
}
