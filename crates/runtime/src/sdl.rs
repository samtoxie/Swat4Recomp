//! The few SDL3 calls we need, loaded on demand so the dedicated server does not need SDL.
use std::ffi::{c_char, c_int, c_void, CStr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

struct Api {
    create: unsafe extern "C" fn(*const c_char, c_int, c_int, u64) -> *mut c_void,
    set_size: unsafe extern "C" fn(*mut c_void, c_int, c_int) -> bool,
    set_full: unsafe extern "C" fn(*mut c_void, bool) -> bool,
    poll: unsafe extern "C" fn(*mut u8) -> bool,
    push: unsafe extern "C" fn(*mut u8) -> bool,
    id: unsafe extern "C" fn(*mut c_void) -> u32,
    get_size: unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> bool,
    get_pixels: unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> bool,
    relative: unsafe extern "C" fn(*mut c_void, bool) -> bool,
    text: unsafe extern "C" fn(*mut c_void) -> bool,
    title: unsafe extern "C" fn(*mut c_void, *const c_char) -> bool,
    hide: unsafe extern "C" fn() -> bool,
    show: unsafe extern "C" fn() -> bool,
    primary: unsafe extern "C" fn() -> u32,
    displays: unsafe extern "C" fn(*mut c_int) -> *mut u32,
    free: unsafe extern "C" fn(*mut c_void),
    desktop: unsafe extern "C" fn(u32) -> *const DisplayMode,
    error: unsafe extern "C" fn() -> *const c_char,
}
#[repr(C)]
struct DisplayMode { display: u32, format: u32, w: c_int, h: c_int, density: f32 }
static API: OnceLock<Result<Api, String>> = OnceLock::new();
/// (guest HWND, SDL_Window*)
static WINDOWS: Mutex<Vec<(u32, u64)>> = Mutex::new(vec![]);
const VULKAN: u64 = 0x1000_0000;
const RESIZABLE: u64 = 0x20;
/// Draw real pixels on a scaled desktop.
const HIGH_DENSITY: u64 = 0x2000;

/// An environment switch: on unless unset, empty or 0.
fn setting(name: &str) -> bool { std::env::var(name).is_ok_and(|v| !v.is_empty() && v != "0") }

pub fn init() -> Result<(), String> {
    API.get_or_init(|| unsafe {
        let h = libc::dlopen(c"libSDL3.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL);
        if h.is_null() { return Err("libSDL3.so.0 not found".into()); }
        let sym = |n: &CStr| { let p = libc::dlsym(h, n.as_ptr()); if p.is_null() { Err(format!("SDL3 lacks {n:?}")) } else { Ok(p) } };
        macro_rules! f { ($n:literal) => { std::mem::transmute::<*mut c_void, _>(sym($n)?) } }
        let init: unsafe extern "C" fn(u32) -> bool = f!(c"SDL_Init");
        let a = Api { create: f!(c"SDL_CreateWindow"), set_size: f!(c"SDL_SetWindowSize"), set_full: f!(c"SDL_SetWindowFullscreen"), error: f!(c"SDL_GetError"),
            poll: f!(c"SDL_PollEvent"), push: f!(c"SDL_PushEvent"), id: f!(c"SDL_GetWindowID"), get_size: f!(c"SDL_GetWindowSize"), get_pixels: f!(c"SDL_GetWindowSizeInPixels"), relative: f!(c"SDL_SetWindowRelativeMouseMode"),
            hide: f!(c"SDL_HideCursor"), show: f!(c"SDL_ShowCursor"), primary: f!(c"SDL_GetPrimaryDisplay"), displays: f!(c"SDL_GetDisplays"), free: f!(c"SDL_free"), desktop: f!(c"SDL_GetDesktopDisplayMode"),
            text: f!(c"SDL_StartTextInput"), title: f!(c"SDL_SetWindowTitle") };
        // SDL_INIT_VIDEO
        if !init(0x20) { return Err(format!("SDL_Init: {}", CStr::from_ptr((a.error)()).to_string_lossy())); }
        Ok(a)
    }).as_ref().map(|_| ()).map_err(Clone::clone)
}

/// Host window for a guest window, created on first use. A zero size leaves it unchanged.
pub fn window(hwnd: u32, w: i32, h: i32, full: bool) -> u64 {
    let Some(Ok(a)) = API.get() else { return 0 };
    let full = full && !setting("SWAT4_WINDOWED");
    let mut g = WINDOWS.lock().unwrap();
    if let Some(&(_, p)) = g.iter().find(|x| x.0 == hwnd) {
        if w > 0 && h > 0 { unsafe {
            (a.set_full)(p as *mut _, full);
            if !full { (a.set_size)(p as *mut _, w, h); }
        } }
        return p;
    }
    let (w, h) = if w > 0 && h > 0 { (w, h) } else { (800, 600) };
    let p = unsafe { (a.create)(c"SWAT 4".as_ptr(), w, h, VULKAN | RESIZABLE | HIGH_DENSITY | full as u64) } as u64;
    if p == 0 { eprintln!("[sdl] cannot create a window: {}", unsafe { CStr::from_ptr((a.error)()) }.to_string_lossy()); return 0; }
    unsafe { (a.text)(p as *mut _); (a.title)(p as *mut _, c"SWAT 4".as_ptr()); }
    eprintln!("[sdl] window {w}x{h}{}", if full { " full screen" } else { "" });
    FIRST.get_or_init(|| (hwnd, Instant::now()));
    g.push((hwnd, p));
    p
}
static FIRST: OnceLock<(u32, Instant)> = OnceLock::new();
pub fn first_window() -> Option<(u32, Instant)> { FIRST.get().copied() }

/// Next SDL event as raw bytes.
pub fn poll() -> Option<[u8; 128]> {
    let Some(Ok(a)) = API.get() else { return None };
    let mut e = [0u8; 128];
    unsafe { (a.poll)(e.as_mut_ptr()) }.then_some(e)
}
/// Queues a test event for the first window: type, then bytes from offset 24 on.
pub fn push(kind: u32, body: &[u8]) {
    let (Some(Ok(a)), Some(&(_, p))) = (API.get(), WINDOWS.lock().unwrap().first()) else { return };
    let mut e = [0u8; 128];
    e[..4].copy_from_slice(&kind.to_ne_bytes());
    e[16..20].copy_from_slice(&unsafe { (a.id)(p as *mut _) }.to_ne_bytes());
    e[24..24 + body.len()].copy_from_slice(body);
    unsafe { (a.push)(e.as_mut_ptr()); }
}
/// Where a `gw` x `gh` picture goes in a `w` x `h` window: x, y, width, height. It keeps its shape
/// and leaves black bars, unless SWAT4_STRETCH=1.
fn fit(gw: i32, gh: i32, w: i32, h: i32) -> [i32; 4] {
    if setting("SWAT4_STRETCH") || gw <= 0 || gh <= 0 { return [0, 0, w, h]; }
    let (a, b) = (w as i64 * gh as i64, h as i64 * gw as i64);
    let (pw, ph) = if a > b { ((b / gh as i64) as i32, h) } else { (w, (a / gw as i64) as i32) };
    // A sliver of rounding is not worth a bar.
    let (pw, ph) = (if w - pw < 4 { w } else { pw }, if h - ph < 4 { h } else { ph });
    [(w - pw) / 2, (h - ph) / 2, pw, ph]
}
/// Part of the first window, in pixels, that shows a `gw` x `gh` picture: left, top, right, bottom.
pub fn picture(gw: i32, gh: i32) -> Option<[i32; 4]> {
    let Some(Ok(a)) = API.get() else { return None };
    let p = WINDOWS.lock().unwrap().first()?.1;
    let (mut w, mut h) = (0, 0);
    if !unsafe { (a.get_pixels)(p as *mut _, &mut w, &mut h) } || w <= 0 || h <= 0 { return None; }
    let [x, y, pw, ph] = fit(gw, gh, w, h);
    Some([x, y, x + pw, y + ph])
}
/// From window to guest coordinates.
#[derive(Clone, Copy)]
pub struct Map { origin: (f32, f32), pub scale: (f32, f32), size: (i32, i32) }
impl Map {
    /// The black bars belong to the nearest edge of the picture.
    pub fn to_guest(self, x: f32, y: f32) -> (i32, i32) {
        ((((x - self.origin.0) * self.scale.0) as i32).clamp(0, (self.size.0 - 1).max(0)), (((y - self.origin.1) * self.scale.1) as i32).clamp(0, (self.size.1 - 1).max(0)))
    }
    pub fn to_host(self, x: i32, y: i32) -> (f32, f32) {
        // Aim at the middle of the guest pixel, so rounding down finds it again.
        ((x as f32 + 0.5) / self.scale.0 + self.origin.0, (y as f32 + 0.5) / self.scale.1 + self.origin.1)
    }
}
/// Guest window for an SDL window id, and how to translate its mouse positions.
pub fn event_window(id: u32) -> Option<(u32, Map)> {
    let Some(Ok(a)) = API.get() else { return None };
    let (hwnd, p) = WINDOWS.lock().unwrap().iter().copied().find(|x| unsafe { (a.id)(x.1 as *mut _) } == id)?;
    let (mut w, mut h) = (0, 0);
    unsafe { (a.get_size)(p as *mut _, &mut w, &mut h); }
    let (gw, gh) = crate::win32::user32::client_size(hwnd).unwrap_or((w, h));
    let [x, y, pw, ph] = fit(gw, gh, w, h);
    Some((hwnd, Map { origin: (x as f32, y as f32), scale: (gw as f32 / pw.max(1) as f32, gh as f32 / ph.max(1) as f32), size: (gw, gh) }))
}
static GRABBED: AtomicBool = AtomicBool::new(false);
pub fn grabbed() -> bool { GRABBED.load(Ordering::Relaxed) }
/// `event_window` for the first window.
pub fn first_map() -> Option<(u32, Map)> {
    let id = match (API.get(), WINDOWS.lock().unwrap().first()) { (Some(Ok(a)), Some(w)) => unsafe { (a.id)(w.1 as *mut _) }, _ => 0 };
    event_window(id)
}
/// Captures the pointer and reports relative motion only. SWAT4_NO_GRAB leaves it free, for tests.
pub fn grab(on: bool) {
    let Some(Ok(a)) = API.get() else { return };
    let on = on && !setting("SWAT4_NO_GRAB");
    GRABBED.store(on, Ordering::Relaxed);
    for (_, p) in WINDOWS.lock().unwrap().iter() { unsafe { (a.relative)(*p as *mut _, on); } }
}
pub fn guest_window(p: u64) -> u32 { WINDOWS.lock().unwrap().iter().find(|x| x.1 == p).map_or(0, |x| x.0) }

/// Sizes of the connected displays in pixels, the primary one first.
pub fn displays() -> Vec<(u32, u32)> {
    let Some(Ok(a)) = API.get() else { return vec![] };
    unsafe {
        let mut n = 0;
        let list = (a.displays)(&mut n);
        let mut ids = vec![(a.primary)()];
        if !list.is_null() {
            ids.extend(std::slice::from_raw_parts(list, n.max(0) as usize).iter().filter(|&&d| d != ids[0]).copied().collect::<Vec<_>>());
            (a.free)(list as *mut _);
        }
        ids.into_iter().filter_map(|d| (a.desktop)(d).as_ref()).map(|m| {
            let k = if m.density > 0.0 { m.density } else { 1.0 };
            ((m.w as f32 * k).round() as u32, (m.h as f32 * k).round() as u32)
        }).collect()
    }
}
/// Shows or hides the desktop's pointer over our windows.
pub fn pointer(visible: bool) { if let Some(Ok(a)) = API.get() { unsafe { if visible { (a.show)() } else { (a.hide)() }; } } }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn picture_keeps_its_shape() {
        assert_eq!(fit(1024, 768, 1920, 1080), [240, 0, 1440, 1080]);
        assert_eq!(fit(1920, 1080, 2560, 1080), [320, 0, 1920, 1080]);
        assert_eq!(fit(2560, 1080, 1920, 1080), [0, 135, 1920, 810]);
        assert_eq!(fit(1366, 768, 1920, 1080), [0, 0, 1920, 1080]);
    }
    #[test]
    fn positions_survive_the_round_trip() {
        for (g, w) in [((800, 600), (1920, 1080)), ((2560, 1080), (1920, 1080)), ((1024, 768), (2560, 1080))] {
            let [x, y, pw, ph] = fit(g.0, g.1, w.0, w.1);
            let m = Map { origin: (x as f32, y as f32), scale: (g.0 as f32 / pw as f32, g.1 as f32 / ph as f32), size: g };
            for px in 0..g.0 { let h = m.to_host(px, px % g.1); assert_eq!(m.to_guest(h.0, h.1), (px, px % g.1)); }
            assert_eq!((m.to_guest(-5.0, -5.0), m.to_guest(1e4, 1e4)), ((0, 0), (g.0 - 1, g.1 - 1)));
        }
    }
}
