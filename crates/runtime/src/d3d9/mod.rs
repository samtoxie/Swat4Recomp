//! Direct3D 9 through DXVK's native 64-bit library.
//!
//! Guest interfaces are 16-byte proxies in guest memory: { vtable, kind, host pointer }.
//! Vtable entries are fake addresses in `COM_BASE..` that encode interface and method.
pub mod shot;
#[allow(dead_code)]
mod table;

use crate::guest::*;
use crate::helpers::die;
use crate::sdl;
use abi::*;
use std::collections::HashMap;
use std::ffi::{c_void, CString};
use std::sync::{Mutex, OnceLock};
use table::*;

pub const COM_BASE: u32 = 0xF100_0000;
const DISCARD: u32 = 0x2000;
const READONLY: u32 = 0x10;
const E_FAIL: u32 = 0x8000_4005;

type HostMethod = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, u64, u64, u64, u64) -> u64;
/// Calls method `m` of a host interface. Unused trailing arguments are harmless in the SysV ABI.
unsafe fn vcall(host: u64, m: usize, a: &[u64]) -> u32 {
    let vtable = *(host as *const *const HostMethod);
    let mut v = [0u64; 9];
    v[..a.len()].copy_from_slice(a);
    (*vtable.add(m))(host, v[0], v[1], v[2], v[3], v[4], v[5], v[6], v[7], v[8]) as u32
}
fn index(kind: usize, name: &str) -> usize { INTERFACES[kind].1.iter().position(|m| m.name == name).expect("known method") }

#[derive(Default)]
struct State {
    proxies: HashMap<u64, u32>,
    /// Vertex and index buffers keep a permanent guest copy.
    buffers: HashMap<u64, Buffer>,
    /// (object, face, level) of locked images.
    images: HashMap<(u64, u32, u32), Image>,
}
impl State {
    /// Drops the copies of locked memory kept for an object.
    fn forget_contents(&mut self, host: u64) {
        if let Some(b) = self.buffers.remove(&host) { free(b.mem); }
        self.images.retain(|k, i| { let keep = k.0 != host; if !keep { free(i.mem); } keep });
    }
    fn forget(&mut self, host: u64) {
        if let Some(p) = self.proxies.remove(&host) { free(p); }
        self.forget_contents(host);
    }
}
struct Buffer { mem: u32, size: u32, locks: Vec<(u64, u32, u32)> }
struct Image { host: u64, mem: u32, row: usize, rows: usize, pitch: usize, slices: usize, slice_pitch: usize, readonly: bool }
static STATE: Mutex<Option<State>> = Mutex::new(None);
fn state<T>(f: impl FnOnce(&mut State) -> T) -> T { f(STATE.lock().unwrap().get_or_insert_with(State::default)) }

fn vtable(kind: usize) -> u32 {
    static V: OnceLock<Vec<u32>> = OnceLock::new();
    V.get_or_init(|| INTERFACES.iter().enumerate().map(|(k, i)| {
        let p = alloc(i.1.len() as u32 * 4, false);
        for m in 0..i.1.len() as u32 { write(p + m * 4, COM_BASE + ((k as u32) << 12) + m * 16); }
        p
    }).collect())[kind]
}
/// Guest proxy for a host interface; the same object always gets the same proxy.
fn wrap(kind: usize, host: u64) -> u32 {
    if host == 0 { return 0; }
    let kind = if kind == BASETEXTURE {
        match unsafe { vcall(host, index(BASETEXTURE, "GetType"), &[]) } { 4 => VOLUMETEXTURE, 5 => CUBETEXTURE, _ => TEXTURE }
    } else { kind };
    let vt = vtable(kind);
    state(|s| {
        if let Some(&p) = s.proxies.get(&host) {
            if read::<u32>(p + 4) == kind as u32 { return p; }
            // The old object died without us noticing: a texture takes its surfaces with it, and releasing
            // a surface reports the texture's count. The address now belongs to something else.
            if crate::loader::tracing() { eprintln!("[d3d9] stale {} proxy replaced by {}", INTERFACES[read::<u32>(p + 4) as usize].0, INTERFACES[kind].0); }
            s.forget(host);
        }
        let p = alloc(16, false);
        write(p, vt);
        write(p + 4, kind as u32);
        write(p + 8, host);
        s.proxies.insert(host, p);
        p
    })
}
fn unwrap(p: u32) -> u64 { if p == 0 { 0 } else { read(p + 8) } }

/// Loads DXVK and returns a guest IDirect3D9.
pub fn create(c: &mut Cpu, version: u32) -> HostResult {
    type Create = unsafe extern "C" fn(u32) -> u64;
    static LIB: OnceLock<Result<Create, String>> = OnceLock::new();
    let f = LIB.get_or_init(|| unsafe {
        std::env::set_var("DXVK_WSI_DRIVER", "SDL3");
        sdl::init()?;
        let mut names = vec![];
        if let Some(p) = std::env::var_os("SWAT4_DXVK") { names.push(p.to_string_lossy().into_owned()); }
        names.push(crate::loader::process().dxvk.to_string_lossy().into_owned());
        names.push("libdxvk_d3d9.so.0".into());
        for n in &names {
            let s = CString::new(n.as_str()).unwrap();
            let h = libc::dlopen(s.as_ptr(), libc::RTLD_NOW);
            if h.is_null() { continue; }
            let f = libc::dlsym(h, c"Direct3DCreate9".as_ptr());
            if !f.is_null() { return Ok(std::mem::transmute::<*mut c_void, Create>(f)); }
        }
        Err(format!("DXVK not found (tried {names:?}); run ./build-dxvk.sh"))
    });
    match f {
        Ok(f) => Ok(wrap(D3D, unsafe { f(version) })),
        Err(e) => die(c, e),
    }
}

/// D3DFORMAT of a guest surface proxy.
pub fn surface_format(p: u32) -> u32 {
    let mut d = [0u32; 8];
    unsafe { vcall(unwrap(p), index(SURFACE, "GetDesc"), &[d.as_mut_ptr() as u64]); }
    d[0]
}

/// Bytes per block and block edge for a D3DFORMAT.
fn format(f: u32) -> Option<(usize, usize)> {
    Some(match f {
        20 => (3, 1),
        21 | 22 | 31..=36 | 40 | 62 | 63 | 64 | 65 | 67 | 71 | 75 | 77 | 79 | 110 | 111 | 112 | 114 => (4, 1),
        23..=26 | 29 | 30 | 51 | 60 | 61 | 70 | 73 | 80 | 81 | 82 => (2, 1),
        27 | 28 | 41 | 50 | 52 => (1, 1),
        113 | 115 => (8, 1),
        116 => (16, 1),
        // UYVY, YUY2: two pixels per block, stored as 16 bits per pixel
        0x5956_5955 | 0x3259_5559 => (2, 1),
        0x3154_5844 => (8, 4),
        0x3254_5844 | 0x3354_5844 | 0x3454_5844 | 0x3554_5844 | 0x3249_5441 => (16, 4),
        _ => return None,
    })
}

/// LockRect / LockBox: hands the guest a low-memory copy of the locked region.
unsafe fn lock_image(c: &Cpu, kind: usize, host: u64, face: u32, level: u32, out: u32, region: u32, flags: u32) -> u32 {
    let boxed = matches!(kind, VOLUME | VOLUMETEXTURE);
    let mut desc = [0u32; 8];
    let d = desc.as_mut_ptr() as u64;
    match kind {
        SURFACE | VOLUME => vcall(host, index(kind, "GetDesc"), &[d]),
        _ => vcall(host, index(kind, "GetLevelDesc"), &[level as u64, d]),
    };
    let (mut w, mut h, mut depth) = if boxed { (desc[4], desc[5], desc[6]) } else { (desc[6], desc[7], 1) };
    if region != 0 {
        let r: [u32; 4] = read(region);
        (w, h) = (r[2] - r[0], r[3] - r[1]);
        if boxed { depth = read::<u32>(region + 20) - read::<u32>(region + 16); }
    }
    let Some((bytes, edge)) = format(desc[0]) else { die(c, &format!("lock of unknown D3DFORMAT {:#x}", desc[0])) };
    let mut locked = [0u64; 2];
    let l = locked.as_mut_ptr() as u64;
    let (r, f) = (region as u64, flags as u64);
    let m = index(kind, if boxed { "LockBox" } else { "LockRect" });
    let hr = match kind {
        SURFACE | VOLUME => vcall(host, m, &[l, r, f]),
        CUBETEXTURE => vcall(host, m, &[face as u64, level as u64, l, r, f]),
        _ => vcall(host, m, &[level as u64, l, r, f]),
    };
    if hr as i32 != 0 { write(out, [0u32; 2]); return hr; }
    let pitch = locked[0] as u32 as usize;
    let slice_pitch = (locked[0] >> 32) as usize;
    let (row, rows) = ((w as usize).div_ceil(edge) * bytes, (h as usize).div_ceil(edge));
    let size = if boxed { slice_pitch * depth as usize } else { pitch * rows };
    let mem = alloc(size as u32, false);
    if mem == 0 { die(c, "out of guest memory locking an image"); }
    let i = Image { host: locked[1], mem, row, rows, pitch, slices: depth as usize, slice_pitch, readonly: flags & READONLY != 0 };
    if flags & DISCARD == 0 { i.copy(false); }
    if boxed { write(out, [pitch as u32, slice_pitch as u32, mem]); } else { write(out, [pitch as u32, mem]); }
    if let Some(old) = state(|s| s.images.insert((host, face, level), i)) { free(old.mem); }
    hr
}
impl Image {
    unsafe fn copy(&self, to_host: bool) {
        for z in 0..self.slices {
            for y in 0..self.rows {
                let off = z * self.slice_pitch + y * self.pitch;
                let (h, g) = ((self.host as *mut u8).add(off), (self.mem as usize as *mut u8).add(off));
                if to_host { std::ptr::copy_nonoverlapping(g, h, self.row) } else { std::ptr::copy_nonoverlapping(h, g, self.row) }
            }
        }
    }
}
unsafe fn unlock_image(host: u64, face: u32, level: u32) {
    if let Some(i) = state(|s| s.images.remove(&(host, face, level))) {
        if !i.readonly { i.copy(true); }
        free(i.mem);
    }
}

unsafe fn lock_buffer(kind: usize, host: u64, a: &[u32]) -> u32 {
    let (off, len, out, flags) = (a[0], a[1], a[2], a[3]);
    let known = state(|s| s.buffers.get(&host).map(|b| (b.mem, b.size)));
    let (mem, size) = known.unwrap_or_else(|| {
        let mut d = [0u32; 6];
        vcall(host, index(kind, "GetDesc"), &[d.as_mut_ptr() as u64]);
        (alloc(d[4], true), d[4])
    });
    if mem == 0 || off > size { return E_FAIL; }
    let mut p = 0u64;
    let hr = vcall(host, index(kind, "Lock"), &[off as u64, len as u64, &mut p as *mut u64 as u64, flags as u64]);
    let len = if len == 0 { size - off } else { len.min(size - off) };
    state(|s| {
        let b = s.buffers.entry(host).or_insert(Buffer { mem, size, locks: vec![] });
        if hr == 0 && flags & READONLY == 0 { b.locks.push((p, off, len)); }
    });
    write(out, if hr == 0 { mem + off } else { 0 });
    hr
}
unsafe fn unlock_buffer(host: u64) {
    let (mem, locks) = state(|s| s.buffers.get_mut(&host).map_or((0, vec![]), |b| (b.mem, std::mem::take(&mut b.locks))));
    for (p, off, len) in locks { std::ptr::copy_nonoverlapping((mem + off) as usize as *const u8, p as *mut u8, len as usize); }
}

/// D3DPRESENT_PARAMETERS: the window handle is wider on the host and moves the tail.
fn host_present(at: u32, focus: u32) -> ([u32; 16], bool) {
    let g: [u32; 14] = read(at);
    let mut h = [0u32; 16];
    h[..7].copy_from_slice(&g[..7]);
    let full = g[8] == 0;
    let hwnd = if g[7] != 0 { g[7] } else { focus };
    *FULL_SIZE.lock().unwrap() = full.then_some((g[0], g[1]));
    let win = sdl::window(hwnd, g[0] as i32, g[1] as i32, full);
    (h[8], h[9]) = (win as u32, (win >> 32) as u32);
    h[10..].copy_from_slice(&g[8..]);
    // Fullscreen is a borderless SDL window that DXVK scales into; no mode switches.
    h[10] = 1;
    h[14] = 0;
    (h, full)
}
/// The driver fills in defaults such as the back buffer size.
fn guest_present(at: u32, h: &[u32; 16]) { for k in 0..5 { write(at + k * 4, h[k as usize]); } }

pub fn name(va: u32) -> Option<String> {
    let i = INTERFACES.get((va.checked_sub(COM_BASE)? >> 12) as usize)?;
    Some(format!("{}::{}", i.0, i.1.get(((va >> 4) & 0xff) as usize)?.name))
}

/// Common screen sizes. Ultrawide ones only count on a display at least that wide in shape.
const SIZES: [(u32, u32); 19] = [(640, 480), (800, 600), (1024, 768), (1152, 864), (1280, 720), (1280, 960), (1280, 1024), (1366, 768), (1600, 900),
    (1600, 1200), (1680, 1050), (1920, 1080), (1920, 1200), (2560, 1080), (2560, 1440), (3440, 1440), (3840, 1600), (3840, 2160), (5120, 1440)];
fn is_wide(m: (u32, u32)) -> bool { m.0 * 9 >= m.1 * 16 - 16 }
fn is_ultrawide(m: (u32, u32)) -> bool { m.0 * 2 > m.1 * 4 }
/// Full screen is a scaled borderless window, so any common size that fits a display works.
fn sizes(displays: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut v: Vec<_> = SIZES.into_iter().filter(|&m| displays.iter().any(|&d| m.0 <= d.0 && m.1 <= d.1 && (!is_ultrawide(m) || is_ultrawide(d)))).collect();
    // The primary display's own size comes last: the game may take the last mode as the best.
    for d in displays.iter().rev() { v.retain(|m| m != d); v.push(*d); }
    v
}
/// What the video settings offer: the displays' own sizes, 16:9 and wider, then the game's original 4:3 ones.
fn menu(displays: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let all = sizes(displays);
    let mut v: Vec<_> = displays.to_vec();
    v.extend(all.iter().rev().filter(|&&m| is_wide(m)));
    v.extend(all.iter().rev().filter(|&&m| matches!(m, (1600, 1200) | (1280, 1024) | (1024, 768) | (800, 600))));
    let mut seen = std::collections::HashSet::new();
    v.retain(|m| seen.insert(*m));
    v
}
fn displays() -> Vec<(u32, u32)> {
    let mut v = sdl::displays();
    v.retain(|d| d.0 >= 640 && d.1 >= 480);
    if v.is_empty() { v.push((1920, 1080)); }
    v
}
fn modes() -> &'static [(u32, u32)] { static M: OnceLock<Vec<(u32, u32)>> = OnceLock::new(); M.get_or_init(|| sizes(&displays())) }
fn desktop() -> (u32, u32) { displays()[0] }

/// The game's text file that lists the resolutions of the video settings, with ours instead.
/// None leaves it alone. SWAT4_RESOLUTIONS=0 keeps the original list.
pub fn menu_resolutions(text: &[u8]) -> Option<Vec<u8>> {
    if std::env::var("SWAT4_RESOLUTIONS").is_ok_and(|v| v == "0") { return None; }
    const KEY: &[u8] = b"\nScreenResolutionChoices=(";
    let start = text.windows(KEY.len()).position(|w| w == KEY)? + KEY.len();
    let end = start + text[start..].iter().position(|&b| b == b')')?;
    sdl::init().ok()?;
    let list = menu(&displays()).iter().map(|m| format!("\"{}x{}\"", m.0, m.1)).collect::<Vec<_>>().join(",");
    eprintln!("[d3d9] resolutions in the menu: {list}");
    Some([&text[..start], list.as_bytes(), &text[end..]].concat())
}

/// Size of the picture the device presents.
static BACK_BUFFER: Mutex<Option<(u32, u32)>> = Mutex::new(None);
/// Size of the last device in full screen, which is what the game believes the display uses.
static FULL_SIZE: Mutex<Option<(u32, u32)>> = Mutex::new(None);

/// Entry point for every COM method call.
pub unsafe fn dispatch(c: &mut Cpu, va: u32) -> u32 {
    let (kind, m) = (((va - COM_BASE) >> 12) as usize, ((va >> 4) & 0xff) as usize);
    let Some(method) = INTERFACES.get(kind).and_then(|i| i.1.get(m)) else { die(c, &format!("bad COM call {va:08x}")) };
    let sp = c.r[ESP];
    let a = std::slice::from_raw_parts((sp + 4) as usize as *const u32, method.args.len() + 1);
    let r = invoke(c, kind, m, method, a);
    if crate::loader::tracing() { eprintln!("[d3d9 {}::{} {:x?} -> {r:x}]", INTERFACES[kind].0, method.name, &a[1..]); }
    c.r[EAX] = r;
    c.r[ESP] = sp + 4 + a.len() as u32 * 4;
    read(sp)
}

unsafe fn invoke(c: &mut Cpu, kind: usize, m: usize, method: &Method, full: &[u32]) -> u32 {
    let host = unwrap(full[0]);
    let a = &full[1..];
    match (kind, method.name) {
        (_, "Release") => {
            let left = vcall(host, m, &[]);
            if left == 0 {
                state(|s| s.forget(host));
            }
            return left;
        }
        (_, "QueryInterface" | "GetContainer") => {
            let mut p = 0u64;
            let hr = vcall(host, m, &[a[0] as u64, &mut p as *mut u64 as u64]);
            if hr != 0 { write(a[1], 0u32); return hr; }
            let known = state(|s| s.proxies.get(&p).copied());
            write(a[1], known.unwrap_or_else(|| die(c, &format!("{}::{} returned an unknown object", INTERFACES[kind].0, method.name))));
            return hr;
        }
        (D3D, "GetAdapterModeCount") => return if matches!(a[1], 22 | 23) { modes().len() as u32 } else { 0 },
        (D3D, "EnumAdapterModes") => {
            let Some(d) = modes().get(a[2] as usize).filter(|_| matches!(a[1], 22 | 23)) else { return 0x8876_086C }; // D3DERR_INVALIDCALL
            write(a[3], [d.0, d.1, 60, a[1]]);
            return 0;
        }
        (D3D | DEVICE, "GetAdapterDisplayMode" | "GetDisplayMode") => {
            let d = FULL_SIZE.lock().unwrap().filter(|_| kind == DEVICE).unwrap_or_else(desktop);
            write(a[1], [d.0, d.1, 60, 22]);
            return 0;
        }
        (D3D, "CreateDevice") => {
            let (mut pp, full) = host_present(a[4], a[2]);
            let win = sdl::window(if a[2] != 0 { a[2] } else { read(a[4] + 28) }, pp[0] as i32, pp[1] as i32, full);
            let mut dev = 0u64;
            let hr = vcall(host, m, &[a[0] as u64, a[1] as u64, win, a[3] as u64, pp.as_mut_ptr() as u64, &mut dev as *mut u64 as u64]);
            if hr == 0 && full { crate::win32::user32::fill_screen(c, if a[2] != 0 { a[2] } else { read(a[4] + 28) }, pp[0], pp[1]); }
            eprintln!("[d3d9] device {}x{} format {} fullscreen {full}: {hr:#x}, game window {:?}", pp[0], pp[1], pp[2], crate::win32::user32::client_size(a[2]));
            if hr == 0 { *BACK_BUFFER.lock().unwrap() = Some((pp[0], pp[1])); }
            guest_present(a[4], &pp);
            write(a[5], if hr == 0 { wrap(DEVICE, dev) } else { 0 });
            return hr;
        }
        (DEVICE, "Reset") => {
            let (mut pp, full) = host_present(a[0], 0);
            let hr = vcall(host, m, &[pp.as_mut_ptr() as u64]);
            if hr == 0 && full { crate::win32::user32::fill_screen(c, sdl::first_window().map_or(0, |w| w.0), pp[0], pp[1]); }
            eprintln!("[d3d9] reset {}x{} fullscreen {full}: {hr:#x}", pp[0], pp[1]);
            if hr == 0 { *BACK_BUFFER.lock().unwrap() = Some((pp[0], pp[1])); }
            guest_present(a[0], &pp);
            return hr;
        }
        (DEVICE, "CreateAdditionalSwapChain") => {
            let (mut pp, _) = host_present(a[0], 0);
            let mut p = 0u64;
            let hr = vcall(host, m, &[pp.as_mut_ptr() as u64, &mut p as *mut u64 as u64]);
            write(a[1], if hr == 0 { wrap(SWAPCHAIN, p) } else { 0 });
            return hr;
        }
        (DEVICE, "GetCreationParameters") => {
            let mut p = [0u32; 6];
            let hr = vcall(host, m, &[p.as_mut_ptr() as u64]);
            write(a[0], [p[0], p[1], sdl::guest_window(p[2] as u64 | (p[3] as u64) << 32), p[4]]);
            return hr;
        }
        (SWAPCHAIN, "GetPresentParameters") => {
            let mut h = [0u32; 16];
            let hr = vcall(host, m, &[h.as_mut_ptr() as u64]);
            write(a[0], [h[0], h[1], h[2], h[3], h[4], h[5], h[6], sdl::guest_window(h[8] as u64 | (h[9] as u64) << 32), h[10], h[11], h[12], h[13], h[14], h[15]]);
            return hr;
        }
        (DEVICE, "Present") => {
            shot::before_present(host);
            // Only the main window with the whole picture; the game has no other.
            if a[..3] == [0; 3] {
                let size = BACK_BUFFER.lock().unwrap().unwrap_or((0, 0));
                if let Some(to) = sdl::picture(size.0 as i32, size.1 as i32) {
                    return vcall(host, m, &[0, to.as_ptr() as u64, 0, 0]);
                }
            }
        }
        (DEVICE, "Clear") => {
            type Clear = unsafe extern "C" fn(u64, u32, u64, u32, u32, f32, u32) -> u32;
            let f = std::mem::transmute::<*const c_void, Clear>(*(*(host as *const *const *const c_void)).add(m));
            return f(host, a[0], a[1] as u64, a[2], a[3], f32::from_bits(a[4]), a[5]);
        }
        (DEVICE, "SetNPatchMode") => return 0,
        (DEVICE, "GetNPatchMode") => { c.top = (c.top + 7) & 7; c.st[c.top as usize] = 0.0; return 0; }
        (VERTEXBUFFER | INDEXBUFFER, "Lock") => return lock_buffer(kind, host, a),
        (VERTEXBUFFER | INDEXBUFFER, "Unlock") => unlock_buffer(host),
        (SURFACE | VOLUME, "LockRect" | "LockBox") => return lock_image(c, kind, host, 0, 0, a[0], a[1], a[2]),
        (SURFACE | VOLUME, "UnlockRect" | "UnlockBox") => unlock_image(host, 0, 0),
        (TEXTURE | VOLUMETEXTURE, "LockRect" | "LockBox") => return lock_image(c, kind, host, 0, a[0], a[1], a[2], a[3]),
        (TEXTURE | VOLUMETEXTURE, "UnlockRect" | "UnlockBox") => unlock_image(host, 0, a[0]),
        (CUBETEXTURE, "LockRect") => return lock_image(c, kind, host, a[0], a[1], a[2], a[3], a[4]),
        (CUBETEXTURE, "UnlockRect") => unlock_image(host, a[0], a[1]),
        // No GDI on this side; callers fall back or report the error.
        (SURFACE, "GetDC") => return E_FAIL,
        _ => {}
    }
    let mut v = [0u64; 9];
    let mut out = 0u64;
    let mut out_at = 0;
    for (k, kindc) in method.args.iter().enumerate() {
        v[k] = match kindc {
            b'.' => a[k] as u64,
            b'i' => unwrap(a[k]),
            b'h' => if a[k] == 0 { 0 } else { sdl::window(a[k], 0, 0, false) },
            b'o' => { out_at = a[k]; if out_at == 0 { 0 } else { &mut out as *mut u64 as u64 } }
            b'0' => 0,
            _ => die(c, &format!("{}::{} is not bridged", INTERFACES[kind].0, method.name)),
        };
    }
    let hr = vcall(host, m, &v[..method.args.len()]);
    // A new object may sit where a dead one was, even one of the same kind.
    if out_at != 0 && hr as i32 >= 0 && method.name.starts_with("Create") { state(|s| s.forget_contents(out)); }
    if out_at != 0 { write(out_at, if hr as i32 >= 0 { wrap(method.out.expect("typed out argument"), out) } else { 0 }); }
    hr
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn menus_follow_the_displays() {
        assert_eq!(menu(&[(1920, 1080)]), [(1920, 1080), (1600, 900), (1366, 768), (1280, 720), (1280, 1024), (1024, 768), (800, 600)]);
        assert_eq!(menu(&[(2560, 1080)])[..3], [(2560, 1080), (1920, 1080), (1600, 900)]);
        assert_eq!(menu(&[(1920, 1080), (2560, 1080)])[..2], [(1920, 1080), (2560, 1080)]);
        assert!(!menu(&[(3840, 2160)]).contains(&(2560, 1080)));
        assert!(menu(&[(3440, 1440)]).contains(&(2560, 1080)));
        assert_eq!(menu(&[(2560, 1600)])[0], (2560, 1600));
        // Everything offered is a mode the game can find.
        for d in [(1920, 1080), (2560, 1080), (5120, 1440), (1366, 768)] { let s = sizes(&[d]); assert!(menu(&[d]).iter().all(|m| s.contains(m))); assert_eq!(*s.last().unwrap(), d); }
    }
}
