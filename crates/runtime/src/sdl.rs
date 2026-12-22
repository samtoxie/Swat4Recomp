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
    relative: unsafe extern "C" fn(*mut c_void, bool) -> bool,
    text: unsafe extern "C" fn(*mut c_void) -> bool,
    title: unsafe extern "C" fn(*mut c_void, *const c_char) -> bool,
    hide: unsafe extern "C" fn() -> bool,
    show: unsafe extern "C" fn() -> bool,
    primary: unsafe extern "C" fn() -> u32,
    desktop: unsafe extern "C" fn(u32) -> *const [i32; 4],
    error: unsafe extern "C" fn() -> *const c_char,
}
static API: OnceLock<Result<Api, String>> = OnceLock::new();
/// (guest HWND, SDL_Window*)
static WINDOWS: Mutex<Vec<(u32, u64)>> = Mutex::new(vec![]);
const VULKAN: u64 = 0x1000_0000;
const RESIZABLE: u64 = 0x20;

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
            poll: f!(c"SDL_PollEvent"), push: f!(c"SDL_PushEvent"), id: f!(c"SDL_GetWindowID"), get_size: f!(c"SDL_GetWindowSize"), relative: f!(c"SDL_SetWindowRelativeMouseMode"),
            hide: f!(c"SDL_HideCursor"), show: f!(c"SDL_ShowCursor"), primary: f!(c"SDL_GetPrimaryDisplay"), desktop: f!(c"SDL_GetDesktopDisplayMode"),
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
    let p = unsafe { (a.create)(c"SWAT 4".as_ptr(), w, h, VULKAN | RESIZABLE | full as u64) } as u64;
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
/// Guest window for an SDL window id, and the factor from host to guest coordinates.
pub fn event_window(id: u32) -> Option<(u32, (f32, f32))> {
    let Some(Ok(a)) = API.get() else { return None };
    let (hwnd, p) = WINDOWS.lock().unwrap().iter().copied().find(|x| unsafe { (a.id)(x.1 as *mut _) } == id)?;
    let (mut w, mut h) = (0, 0);
    unsafe { (a.get_size)(p as *mut _, &mut w, &mut h); }
    let (gw, gh) = crate::win32::user32::client_size(hwnd).unwrap_or((w, h));
    Some((hwnd, (gw as f32 / w.max(1) as f32, gh as f32 / h.max(1) as f32)))
}
static GRABBED: AtomicBool = AtomicBool::new(false);
pub fn grabbed() -> bool { GRABBED.load(Ordering::Relaxed) }
/// `event_window` for the first window.
pub fn event_scale() -> (u32, (f32, f32)) {
    let id = match (API.get(), WINDOWS.lock().unwrap().first()) { (Some(Ok(a)), Some(w)) => unsafe { (a.id)(w.1 as *mut _) }, _ => 0 };
    event_window(id).unwrap_or((0, (1.0, 1.0)))
}
/// Captures the pointer and reports relative motion only. SWAT4_NO_GRAB leaves it free, for tests.
pub fn grab(on: bool) {
    let Some(Ok(a)) = API.get() else { return };
    let on = on && !setting("SWAT4_NO_GRAB");
    GRABBED.store(on, Ordering::Relaxed);
    for (_, p) in WINDOWS.lock().unwrap().iter() { unsafe { (a.relative)(*p as *mut _, on); } }
}
pub fn guest_window(p: u64) -> u32 { WINDOWS.lock().unwrap().iter().find(|x| x.1 == p).map_or(0, |x| x.0) }

/// Size of the primary display.
pub fn desktop() -> Option<(u32, u32)> {
    let Some(Ok(a)) = API.get() else { return None };
    let m = unsafe { (a.desktop)((a.primary)()).as_ref()? }; // display id, format, width, height
    Some((m[2] as u32, m[3] as u32))
}
/// Shows or hides the desktop's pointer over our windows.
pub fn pointer(visible: bool) { if let Some(Ok(a)) = API.get() { unsafe { if visible { (a.show)() } else { (a.hide)() }; } } }
