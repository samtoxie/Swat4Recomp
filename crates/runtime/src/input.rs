//! Keyboard and mouse: SDL events (or a test script) become window messages, key
//! state and DirectInput 8 data.
use crate::guest::*;
use crate::helpers::die;
use crate::win32::{time::millis, user32};
use crate::sdl;
use abi::*;
use std::collections::VecDeque;
use std::sync::Mutex;

/// (USB HID scancode, PC scancode with 0x80 for extended keys = DirectInput code, virtual key)
const KEYS: &[(u16, u8, u8)] = &[
    (4, 0x1e, b'A'), (5, 0x30, b'B'), (6, 0x2e, b'C'), (7, 0x20, b'D'), (8, 0x12, b'E'), (9, 0x21, b'F'), (10, 0x22, b'G'), (11, 0x23, b'H'),
    (12, 0x17, b'I'), (13, 0x24, b'J'), (14, 0x25, b'K'), (15, 0x26, b'L'), (16, 0x32, b'M'), (17, 0x31, b'N'), (18, 0x18, b'O'), (19, 0x19, b'P'),
    (20, 0x10, b'Q'), (21, 0x13, b'R'), (22, 0x1f, b'S'), (23, 0x14, b'T'), (24, 0x16, b'U'), (25, 0x2f, b'V'), (26, 0x11, b'W'), (27, 0x2d, b'X'),
    (28, 0x15, b'Y'), (29, 0x2c, b'Z'), (30, 2, b'1'), (31, 3, b'2'), (32, 4, b'3'), (33, 5, b'4'), (34, 6, b'5'), (35, 7, b'6'), (36, 8, b'7'),
    (37, 9, b'8'), (38, 10, b'9'), (39, 11, b'0'), (40, 0x1c, 0x0d), (41, 1, 0x1b), (42, 0x0e, 8), (43, 0x0f, 9), (44, 0x39, 0x20),
    (45, 0x0c, 0xbd), (46, 0x0d, 0xbb), (47, 0x1a, 0xdb), (48, 0x1b, 0xdd), (49, 0x2b, 0xdc), (51, 0x27, 0xba), (52, 0x28, 0xde), (53, 0x29, 0xc0),
    (54, 0x33, 0xbc), (55, 0x34, 0xbe), (56, 0x35, 0xbf), (57, 0x3a, 0x14), (58, 0x3b, 0x70), (59, 0x3c, 0x71), (60, 0x3d, 0x72), (61, 0x3e, 0x73),
    (62, 0x3f, 0x74), (63, 0x40, 0x75), (64, 0x41, 0x76), (65, 0x42, 0x77), (66, 0x43, 0x78), (67, 0x44, 0x79), (68, 0x57, 0x7a), (69, 0x58, 0x7b),
    (70, 0xb7, 0x2c), (71, 0x46, 0x91), (72, 0xc5, 0x13), (73, 0xd2, 0x2d), (74, 0xc7, 0x24), (75, 0xc9, 0x21), (76, 0xd3, 0x2e), (77, 0xcf, 0x23),
    (78, 0xd1, 0x22), (79, 0xcd, 0x27), (80, 0xcb, 0x25), (81, 0xd0, 0x28), (82, 0xc8, 0x26), (83, 0x45, 0x90), (84, 0xb5, 0x6f), (85, 0x37, 0x6a),
    (86, 0x4a, 0x6d), (87, 0x4e, 0x6b), (88, 0x9c, 0x0d), (89, 0x4f, 0x61), (90, 0x50, 0x62), (91, 0x51, 0x63), (92, 0x4b, 0x64), (93, 0x4c, 0x65),
    (94, 0x4d, 0x66), (95, 0x47, 0x67), (96, 0x48, 0x68), (97, 0x49, 0x69), (98, 0x52, 0x60), (99, 0x53, 0x6e), (100, 0x56, 0xe2),
    (224, 0x1d, 0x11), (225, 0x2a, 0x10), (226, 0x38, 0x12), (228, 0x9d, 0x11), (229, 0x36, 0x10), (230, 0xb8, 0x12),
];

/// DIDEVICEOBJECTDATA: offset, data, time, sequence, app data
type Data = [u32; 5];
#[derive(Default)]
struct Device { mouse: bool, acquired: bool, size: u32, buffer: usize, queue: VecDeque<Data>, moved: [i32; 3], relative_axes: bool }
struct State { vk: [bool; 256], dik: [bool; 256], buttons: [bool; 8], devices: Vec<Device>, seq: u32, script: Option<VecDeque<(u32, String)>> }
static STATE: Mutex<State> = Mutex::new(State { vk: [false; 256], dik: [false; 256], buttons: [false; 8], devices: vec![], seq: 0, script: None });

pub fn key_down(vk: u32) -> bool { STATE.lock().unwrap().vk.get(vk as usize).copied().unwrap_or(false) }

impl State {
    fn data(&mut self, mouse: bool, ofs: u32, value: u32) {
        self.seq += 1;
        let rec = [ofs, value, millis(), self.seq, 0];
        for d in self.devices.iter_mut().filter(|d| d.mouse == mouse && d.acquired && d.buffer > 0) {
            if d.queue.len() < d.buffer { d.queue.push_back(rec); }
        }
    }
}

/// MapVirtualKey
pub fn map_key(code: u32, how: u32) -> u32 {
    let hit = |f: &dyn Fn(&&(u16, u8, u8)) -> bool| KEYS.iter().find(f);
    match how {
        0 => hit(&|k| k.2 as u32 == code).map_or(0, |k| k.1 as u32 & 0x7f),
        1 | 3 => hit(&|k| k.1 as u32 == code).map_or(0, |k| k.2 as u32),
        2 => match code { 0x30..=0x39 | 0x41..=0x5a | 0x20 | 0x0d | 8 | 9 | 0x1b => code,
            0xba => b';' as u32, 0xbb => b'=' as u32, 0xbc => b',' as u32, 0xbd => b'-' as u32, 0xbe => b'.' as u32, 0xbf => b'/' as u32,
            0xc0 => b'`' as u32, 0xdb => b'[' as u32, 0xdc => b'\\' as u32, 0xdd => b']' as u32, 0xde => b'\'' as u32, _ => 0 },
        _ => 0,
    }
}
/// GetKeyNameText for the scancode in bits 16-24 of `l`.
pub fn key_name(l: u32) -> String {
    let dik = (l >> 16 & 0x7f) as u8 | (l >> 17 & 0x80) as u8;
    let Some(&(hid, _, vk)) = KEYS.iter().find(|k| k.1 == dik) else { return String::new() };
    match hid {
        58..=69 => format!("F{}", hid - 57),
        89..=98 => format!("Num {}", (hid - 88) % 10),
        40 => "Enter".into(), 41 => "Esc".into(), 42 => "Backspace".into(), 43 => "Tab".into(), 44 => "Space".into(), 57 => "Caps Lock".into(),
        70 => "Print Screen".into(), 71 => "Scroll Lock".into(), 72 => "Pause".into(), 73 => "Insert".into(), 74 => "Home".into(), 75 => "Page Up".into(),
        76 => "Delete".into(), 77 => "End".into(), 78 => "Page Down".into(), 79 => "Right".into(), 80 => "Left".into(), 81 => "Down".into(), 82 => "Up".into(),
        83 => "Num Lock".into(), 84 => "Num /".into(), 85 => "Num *".into(), 86 => "Num -".into(), 87 => "Num +".into(), 88 => "Num Enter".into(), 99 => "Num Del".into(),
        224 => "Ctrl".into(), 225 => "Shift".into(), 226 => "Alt".into(), 228 => "Right Ctrl".into(), 229 => "Right Shift".into(), 230 => "Right Alt".into(),
        _ => char::from_u32(map_key(vk as u32, 2)).filter(|&ch| ch != '\0').map_or(String::new(), String::from),
    }
}

fn key(hwnd: u32, scancode: u32, down: bool, repeat: bool) {
    let Some(&(_, dik, vk)) = KEYS.iter().find(|k| k.0 as u32 == scancode) else { return };
    let alt = {
        let mut s = STATE.lock().unwrap();
        s.vk[vk as usize] = down;
        if !repeat { s.dik[dik as usize] = down; s.data(false, dik as u32, if down { 0x80 } else { 0 }); }
        s.vk[0x12]
    };
    let l = 1 | (dik as u32 & 0x7f) << 16 | (dik as u32 & 0x80) << 17 | (repeat as u32) << 30 | if down { 0 } else { 3 << 30 };
    user32::post(hwnd, if down { 0x100 } else { 0x101 } + if alt { 4 } else { 0 }, vk as u32, l);
    // SDL reports printable text itself, but not the control characters.
    if down && matches!(vk, 8 | 9 | 0x0d | 0x1b) { user32::post(hwnd, 0x102, vk as u32, l); }
}
fn modifiers() -> u32 {
    let s = STATE.lock().unwrap();
    s.buttons[0] as u32 | (s.buttons[1] as u32) << 1 | (s.vk[0x10] as u32) << 2 | (s.vk[0x11] as u32) << 3 | (s.buttons[2] as u32) << 4
}
fn motion(hwnd: u32, x: i32, y: i32, dx: i32, dy: i32) {
    {
        let mut s = STATE.lock().unwrap();
        for d in s.devices.iter_mut().filter(|d| d.mouse) { d.moved[0] += dx; d.moved[1] += dy; }
        if dx != 0 { s.data(true, 0, dx as u32); }
        if dy != 0 { s.data(true, 4, dy as u32); }
    }
    user32::set_cursor(hwnd, x, y);
    user32::post(hwnd, 0x200, modifiers(), (x as u32 & 0xffff) | (y as u32) << 16);
}
/// `n`: 0 left, 1 right, 2 middle, 3.. extra
fn button(hwnd: u32, n: usize, down: bool, x: i32, y: i32) {
    { let mut s = STATE.lock().unwrap(); if n >= 8 { return; } s.buttons[n] = down; s.vk[[1, 2, 4, 5, 6, 0, 0, 0][n]] = down; s.data(true, 12 + n as u32, if down { 0x80 } else { 0 }); }
    let l = (x as u32 & 0xffff) | (y as u32) << 16;
    let m = match n { 0 => 0x201, 1 => 0x204, 2 => 0x207, _ => 0x20b } + !down as u32;
    user32::post(hwnd, m, modifiers() | if n > 2 { (n as u32 - 2) << 16 } else { 0 }, l);
}
fn wheel(hwnd: u32, clicks: i32, x: i32, y: i32) {
    { let mut s = STATE.lock().unwrap(); for d in s.devices.iter_mut().filter(|d| d.mouse) { d.moved[2] += clicks * 120; } s.data(true, 8, (clicks * 120) as u32); }
    user32::post(hwnd, 0x20a, ((clicks * 120) as u32) << 16 | modifiers(), (x as u32 & 0xffff) | (y as u32) << 16);
}

/// Drains host events. Called whenever the guest looks at its message queue.
pub fn pump() {
    run_script();
    while let Some(e) = sdl::poll() {
        let u = |at: usize| u32::from_ne_bytes(e[at..at + 4].try_into().unwrap());
        let f = |at: usize| f32::from_ne_bytes(e[at..at + 4].try_into().unwrap());
        if u(0) == 0x100 { continue; } // SDL_QUIT follows the window's own close event
        let Some((hwnd, map)) = sdl::event_window(u(16)) else { continue };
        let pos = |x: f32, y: f32| map.to_guest(x, y);
        match u(0) {
            0x300 | 0x301 => key(hwnd, u(24), e[36] != 0, e[37] != 0),
            0x303 => {
                let p = u64::from_ne_bytes(e[24..32].try_into().unwrap()) as *const std::ffi::c_char;
                for w in unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().encode_utf16() { user32::post(hwnd, 0x102, w as u32, 1); }
            }
            0x400 => {
                // A captured pointer has no position of its own; the game's cursor moves by the deltas.
                let (mut x, mut y) = pos(f(28), f(32));
                if sdl::grabbed() {
                    let (at, d) = (user32::cursor(hwnd), ((f(36) * map.scale.0) as i32, (f(40) * map.scale.1) as i32));
                    let size = user32::client_size(hwnd).unwrap_or((800, 600));
                    (x, y) = ((at.0 + d.0).clamp(0, size.0 - 1), (at.1 + d.1).clamp(0, size.1 - 1));
                }
                motion(hwnd, x, y, f(36) as i32, f(40) as i32); }
            0x401 | 0x402 => { let (x, y) = if sdl::grabbed() { user32::cursor(hwnd) } else { pos(f(28), f(32)) }; button(hwnd, match e[24] { 1 => 0, 2 => 2, 3 => 1, n => n as usize - 1 }, e[25] != 0, x, y); }
            0x403 => { let (x, y) = if sdl::grabbed() { user32::cursor(hwnd) } else { pos(f(36), f(40)) }; wheel(hwnd, f(28) as i32, x, y); }
            0x20f => { let held: Vec<u16> = { let s = STATE.lock().unwrap(); KEYS.iter().filter(|k| s.dik[k.1 as usize]).map(|k| k.0).collect() };
                // Keys released while another window has focus would stay stuck.
                for k in held { key(hwnd, k as u32, false, false); } }
            0x210 => { user32::post(hwnd, 0x10, 0, 0); }
            _ => {}
        }
    }
}

/// SWAT4_INPUT="6000 click 320 240; 8000 key 40": test input at times in ms after the first window.
/// Commands: move x y, look dx dy (raw motion), down, up (left button), press/release <USB scancode>, shot.
fn run_script() {
    let Some((hwnd, since)) = sdl::first_window() else { return };
    static LAST: Mutex<String> = Mutex::new(String::new());
    let mut last = LAST.lock().unwrap();
    loop {
        let cmd = {
            let mut s = STATE.lock().unwrap();
            let q = s.script.get_or_insert_with(|| std::env::var("SWAT4_INPUT").unwrap_or_default().split(';').filter_map(|c| {
                let (t, c) = c.trim().split_once(' ')?;
                Some((t.parse().ok()?, c.to_string()))
            }).collect());
            if q.front().is_none_or(|c| since.elapsed().as_millis() < c.0 as u128) { return; }
            q.pop_front().unwrap().1
        };
        if *last != cmd { eprintln!("[input] {cmd}"); last.clone_from(&cmd); }
        let v: Vec<i32> = cmd.split(' ').skip(1).filter_map(|n| n.parse().ok()).collect();
        let at = user32::cursor(hwnd);
        match (cmd.split(' ').next(), v.as_slice()) {
            (Some("move"), &[x, y]) => {
                // Glide like a hand: half the distance per step. The game mixes positions with
                // raw deltas, so a jump would put its hover point somewhere else.
                let step = |d: i32| if d.abs() < 4 { d } else { d / 2 };
                let (dx, dy) = (step(x - at.0), step(y - at.1));
                motion(hwnd, at.0 + dx, at.1 + dy, dx, dy);
                if (at.0 + dx, at.1 + dy) != (x, y) {
                    STATE.lock().unwrap().script.get_or_insert_default().push_front((0, cmd));
                    return;
                }
            }
            (Some("look"), &[dx, dy]) => motion(hwnd, at.0, at.1, dx, dy),
            (Some("shot"), _) => crate::d3d9::shot::request(),
            // These go through SDL's queue, like the real thing.
            (Some(what @ ("down" | "up")), _) => {
                let Some((_, map)) = sdl::first_map() else { return };
                let (down, to) = (what == "down", map.to_host(at.0, at.1));
                let mut e = [1, down as u8, 1, 0].to_vec();
                for v in [to.0, to.1] { e.extend(v.to_ne_bytes()); }
                sdl::push(if down { 0x401 } else { 0x402 }, &e);
            }
            (Some(what @ ("press" | "release")), &[k]) => {
                let down = what == "press";
                let mut e = [0u8; 14];
                e[..4].copy_from_slice(&k.to_ne_bytes());
                e[12] = down as u8;
                sdl::push(if down { 0x300 } else { 0x301 }, &e);
            }
            _ => eprintln!("[input] not understood"),
        }
    }
}

// ---- DirectInput 8 ----
pub const COM_BASE: u32 = 0xF110_0000;
const DI_METHODS: &[u32] = &[3, 1, 1, 4, 5, 2, 3, 3, 4, 6, 5];
const DEV_METHODS: &[u32] = &[3, 1, 1, 2, 4, 3, 3, 1, 1, 3, 5, 2, 2, 3, 4, 2, 3, 4, 5, 4, 3, 2, 2, 4, 2, 1, 5, 5, 5, 4, 4, 2];
const E_NOTIMPL: u32 = 0x8000_4001;

/// Proxy: { vtable, device index }
fn object(kind: u32, index: u32) -> u32 {
    let n = if kind == 0 { DI_METHODS.len() } else { DEV_METHODS.len() } as u32;
    let p = alloc(8 + n * 4, false);
    write(p, p + 8);
    write(p + 4, index);
    for m in 0..n { write(p + 8 + m * 4, COM_BASE + (kind << 12) + m * 16); }
    p
}
pub fn create(_: &mut Cpu, a: &[u32]) -> HostResult { write(a[3], object(0, 0)); Ok(0) }

pub fn dispatch(c: &mut Cpu, va: u32) -> u32 {
    let (kind, m) = ((va - COM_BASE) >> 12, ((va >> 4) & 0xff) as usize);
    let table = if kind == 0 { DI_METHODS } else { DEV_METHODS };
    let Some(&n) = table.get(m) else { die(c, &format!("bad DirectInput call {va:08x}")) };
    let sp = c.r[ESP];
    let a = unsafe { std::slice::from_raw_parts((sp + 4) as usize as *const u32, n as usize) };
    let r = if kind == 0 { interface(c, m, a) } else { device(c, m, a) };
    c.r[EAX] = r;
    c.r[ESP] = sp + 4 + n * 4;
    read(sp)
}
fn interface(c: &mut Cpu, m: usize, a: &[u32]) -> u32 {
    match m {
        0 => { write(a[2], a[0]); 0 }
        1 | 2 => 1,
        3 => {
            let mouse = match read::<u32>(a[1]) { 0x6f1d_2b60 => true, 0x6f1d_2b61 => false, _ => { write(a[2], 0u32); return 0x8004_0154; } };
            let mut s = STATE.lock().unwrap();
            s.devices.push(Device { mouse, relative_axes: true, size: if mouse { 16 } else { 256 }, ..Device::default() });
            write(a[2], object(1, s.devices.len() as u32 - 1));
            0
        }
        // Only game controllers are ever enumerated, and none are supported yet.
        4 => 0,
        7 => 0,
        _ => die(c, &format!("IDirectInput8 method {m} is not implemented")),
    }
}
fn device(c: &mut Cpu, m: usize, a: &[u32]) -> u32 {
    let mut s = STATE.lock().unwrap();
    let k = read::<u32>(a[0] + 4) as usize;
    let (dik, buttons) = (s.dik, s.buttons);
    let d = &mut s.devices[k];
    match m {
        0 => { write(a[2], a[0]); 0 }
        1 | 2 => 1,
        3 => {
            let size: u32 = read(a[1]);
            put_bytes(a[1] + 4, &vec![0; size as usize - 4]);
            write(a[1] + 4, 5u32); // attached, emulated-free
            write(a[1] + 8, if d.mouse { 0x112u32 } else { 0x413 });
            write(a[1] + 12, if d.mouse { 3u32 } else { 0 });
            write(a[1] + 16, if d.mouse { 8u32 } else { 128 });
            0
        }
        4 => 0,
        5 => { // GetProperty: DIPROPDWORD value at 16
            let v = match a[1] { 1 => d.buffer as u32, 2 => d.relative_axes as u32, 3 => 1, _ => return E_NOTIMPL };
            write(a[2] + 16, v);
            0
        }
        6 => { let v: u32 = read(a[2] + 16); match a[1] { 1 => d.buffer = v as usize, 2 => d.relative_axes = v != 0, _ => {} } 0 }
        7 => { let was = std::mem::replace(&mut d.acquired, true); let mouse = d.mouse; if !was { d.queue.clear(); d.moved = [0; 3]; } drop(s); if mouse { sdl::grab(true); } was as u32 }
        8 => { let was = std::mem::replace(&mut d.acquired, false); let mouse = d.mouse; drop(s); if mouse { sdl::grab(false); } !was as u32 }
        9 => {
            if !d.acquired { return 0x8007_000c; } // DIERR_NOTACQUIRED
            if d.mouse {
                let n = a[1].min(20) as usize;
                let mut b = [0u8; 20];
                for (k, v) in std::mem::take(&mut d.moved).into_iter().enumerate() { b[k * 4..k * 4 + 4].copy_from_slice(&v.to_le_bytes()); }
                for (k, &p) in buttons.iter().enumerate() { b[12 + k] = if p { 0x80 } else { 0 }; }
                put_bytes(a[2], &b[..n]);
            } else {
                put_bytes(a[2], &dik.map(|p| if p { 0x80 } else { 0 })[..a[1].min(256) as usize]);
            }
            0
        }
        10 => {
            if !d.acquired { return 0x8007_000c; }
            let want = read::<u32>(a[3]) as usize;
            let n = want.min(d.queue.len());
            if a[2] != 0 {
                for k in 0..n { let r = d.queue[k]; put_bytes(a[2] + k as u32 * a[1], unsafe { std::slice::from_raw_parts(r.as_ptr() as *const u8, a[1].min(20) as usize) }); }
            }
            if a[4] & 1 == 0 { d.queue.drain(..n); } // DIGDD_PEEK
            write(a[3], n as u32);
            0
        }
        11 => { d.size = read(a[1] + 12); 0 }
        12 | 13 | 25 => 0,
        _ => { drop(s); die(c, &format!("IDirectInputDevice8 method {m} is not implemented")) }
    }
}
