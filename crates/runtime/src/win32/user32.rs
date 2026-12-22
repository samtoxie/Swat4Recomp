//! Windows and messages. Windows are bookkeeping only for now: nothing is shown.
use super::{apis, put_text, set_error, text};
use crate::guest::*;
use crate::loader;
use abi::*;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

pub const SCREEN: (i32, i32) = (1920, 1080);
const DESKTOP: u32 = 0x1_0000;

#[derive(Clone, Default)]
struct Class { name: String, raw: [u32; 12], atom: u32 }
#[derive(Clone, Default)]
struct Window {
    class: Class, proc: u32, text: String, style: u32, ex: u32, id: u32, parent: u32, inst: u32, user: u32, thread: u32,
    /// Screen coordinates: x, y, w, h. There is no non-client area.
    rect: [i32; 4],
    extra: Vec<u32>, props: HashMap<String, u32>, disabled: bool, dialog: bool,
}
#[derive(Clone, Copy)]
struct Msg { hwnd: u32, msg: u32, w: u32, l: u32, time: u32 }
#[derive(Default)]
struct State {
    classes: HashMap<String, Class>, windows: HashMap<u32, Window>, queues: HashMap<u32, VecDeque<Msg>>, quit: HashMap<u32, u32>,
    next: u32, focus: u32, active: u32, capture: u32, cursor: (i32, i32), cursor_shape: u32, show: i32, atoms: HashMap<String, u32>,
}
static STATE: Mutex<Option<State>> = Mutex::new(None);
struct Guard(MutexGuard<'static, Option<State>>);
impl std::ops::Deref for Guard { type Target = State; fn deref(&self) -> &State { self.0.as_ref().unwrap() } }
impl std::ops::DerefMut for Guard { fn deref_mut(&mut self) -> &mut State { self.0.as_mut().unwrap() } }
/// Never hold this across a guest call.
fn st() -> Guard {
    let mut g = STATE.lock().unwrap();
    g.get_or_insert_with(|| {
        let mut s = State { next: 0x1_0100, ..State::default() };
        for n in ["Button", "Edit", "Static", "ListBox", "ComboBox", "ScrollBar", "RichEdit", "RICHEDIT20W", "msctls_trackbar32", "msctls_progress32", "SysListView32", "SysTreeView32", "SysTabControl32", "ToolbarWindow32", "tooltips_class32", "#32770"] {
            let mut raw = [0; 12];
            raw[0] = 48;
            raw[4] = 32;
            s.classes.insert(n.to_lowercase(), Class { name: n.into(), raw, atom: 0 });
        }
        s
    });
    Guard(g)
}
fn tid(c: &Cpu) -> u32 { read(c.fs_base + 0x24) }
fn default_proc(wide: bool) -> u32 { loader::host_proc("user32.dll", if wide { "DefWindowProcW" } else { "DefWindowProcA" }) }

fn atom(name: &str) -> u32 {
    let mut s = st();
    let n = s.atoms.len() as u32 + 0xC000;
    *s.atoms.entry(name.to_lowercase()).or_insert(n)
}
fn class_name(a: u32, wide: bool) -> String {
    if a >= 0x10000 { return text(a, wide); }
    st().classes.values().find(|c| c.atom == a).map_or(String::new(), |c| c.name.clone())
}
fn register_class(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    let raw: [u32; 12] = std::array::from_fn(|k| read(a[0] + k as u32 * 4));
    let name = text(raw[10], wide);
    if st().classes.contains_key(&name.to_lowercase()) { set_error(c, 1410); return Ok(0); }
    let at = atom(&name);
    st().classes.insert(name.to_lowercase(), Class { name, raw, atom: at });
    Ok(at)
}
fn class_info(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    let Some(k) = st().classes.get(&class_name(a[1], wide).to_lowercase()).cloned() else {
        if loader::tracing() { eprintln!("[user32] no class {:?}", class_name(a[1], wide)); }
        set_error(c, 1411);
        return Ok(0);
    };
    for (i, v) in k.raw.into_iter().enumerate().skip(1) { write(a[2] + i as u32 * 4, v); }
    if k.raw[2] == 0 { write(a[2] + 8, default_proc(wide)); }
    write(a[2] + 40, a[1]);
    Ok(1)
}

fn send(c: &mut Cpu, h: u32, msg: u32, w: u32, l: u32) -> HostResult {
    let Some(p) = st().windows.get(&h).map(|x| x.proc) else { return Ok(0) };
    call(c, p, &[h, msg, w, l])
}
pub fn client_size(h: u32) -> Option<(i32, i32)> { st().windows.get(&h).map(|w| (w.rect[2], w.rect[3])) }
/// Client position to screen position.
pub fn set_cursor(h: u32, x: i32, y: i32) {
    let mut s = st();
    let o = s.windows.get(&h).map_or((0, 0), |w| (w.rect[0], w.rect[1]));
    s.cursor = (x + o.0, y + o.1);
}
pub fn cursor(h: u32) -> (i32, i32) {
    let s = st();
    let o = s.windows.get(&h).map_or((0, 0), |w| (w.rect[0], w.rect[1]));
    (s.cursor.0 - o.0, s.cursor.1 - o.1)
}
pub fn post(h: u32, msg: u32, w: u32, l: u32) -> u32 {
    let mut s = st();
    let Some(t) = s.windows.get(&h).map(|x| x.thread) else { return 0 };
    s.queues.entry(t).or_default().push_back(Msg { hwnd: h, msg, w, l, time: super::time::millis() });
    1
}

fn create(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    let name = class_name(a[1], wide);
    let Some(class) = st().classes.get(&name.to_lowercase()).cloned() else {
        eprintln!("[user32] unknown window class {name:?}");
        set_error(c, 1407);
        return Ok(0);
    };
    let title = if a[2] == 0 { String::new() } else { text(a[2], wide) };
    let [mut x, mut y, mut w, mut hh] = [a[4], a[5], a[6], a[7]].map(|v| v as i32);
    if x == i32::MIN { (x, y) = (0, 0); }
    if w == i32::MIN { (w, hh) = (1024, 768); }
    let proc = if class.raw[2] == 0 { default_proc(wide) } else { class.raw[2] };
    let h = {
        let mut s = st();
        if a[3] & 0x4000_0000 != 0 { if let Some(p) = s.windows.get(&a[8]) { x += p.rect[0]; y += p.rect[1]; } }
        s.next += 4;
        let h = s.next;
        let extra = vec![0; (class.raw[4] as usize).div_ceil(4)];
        s.windows.insert(h, Window { class, proc, text: title, style: a[3], ex: a[0], id: a[9], parent: a[8], inst: a[10],
            thread: tid(c), rect: [x, y, w, hh], extra, ..Window::default() });
        h
    };
    // CREATESTRUCT on the guest stack.
    let esp = c.r[ESP];
    let cs = esp - 64;
    for (k, v) in [a[11], a[10], a[9], a[8], hh as u32, w as u32, y as u32, x as u32, a[3], a[2], a[1], a[0]].into_iter().enumerate() { write(cs + k as u32 * 4, v); }
    c.r[ESP] = cs;
    let ok = send(c, h, 0x81, 0, cs)? != 0 && send(c, h, 1, 0, cs)? as i32 != -1;
    c.r[ESP] = esp;
    if !ok { st().windows.remove(&h); return Ok(0); }
    send(c, h, 5, 0, size_param(w, hh))?;
    send(c, h, 3, 0, size_param(x, y))?;
    if a[3] & 0x1000_0000 != 0 { show(c, h, true)?; }
    Ok(h)
}
fn size_param(a: i32, b: i32) -> u32 { (a as u32 & 0xffff) | (b as u32) << 16 }
fn show(c: &mut Cpu, h: u32, on: bool) -> HostResult {
    let was = { let mut s = st();
        let Some(w) = s.windows.get_mut(&h) else { return Ok(0) };
        let was = w.style & 0x1000_0000 != 0;
        if on { w.style |= 0x1000_0000 } else { w.style &= !0x1000_0000 }
        was };
    if was != on {
        send(c, h, 0x18, on as u32, 0)?;
        let top = st().windows.get(&h).is_some_and(|w| w.style & 0x4000_0000 == 0);
        if on && top { activate(c, h)?; }
    }
    Ok(was as u32)
}
fn activate(c: &mut Cpu, h: u32) -> HostResult {
    let old = std::mem::replace(&mut st().active, h);
    if old != h {
        if old != 0 { send(c, old, 6, 0, h)?; }
        send(c, h, 0x1c, 1, 0)?;
        send(c, h, 6, 1, old)?;
        focus(c, h)?;
    }
    Ok(old)
}
fn focus(c: &mut Cpu, h: u32) -> HostResult {
    let old = std::mem::replace(&mut st().focus, h);
    if old != h {
        if old != 0 { send(c, old, 8, h, 0)?; }
        if h != 0 { send(c, h, 7, old, 0)?; }
    }
    Ok(old)
}
fn destroy(c: &mut Cpu, h: u32) -> HostResult {
    if !st().windows.contains_key(&h) { return Ok(0); }
    send(c, h, 2, 0, 0)?;
    let kids: Vec<u32> = st().windows.iter().filter(|(_, w)| w.parent == h && w.style & 0x4000_0000 != 0).map(|(&k, _)| k).collect();
    for k in kids { destroy(c, k)?; }
    send(c, h, 0x82, 0, 0)?;
    let mut s = st();
    s.windows.remove(&h);
    for q in s.queues.values_mut() { q.retain(|m| m.hwnd != h); }
    if s.focus == h { s.focus = 0; }
    if s.active == h { s.active = 0; }
    if s.capture == h { s.capture = 0; }
    Ok(1)
}
/// Direct3D makes the window cover the screen when it enters full screen; the game relies on it
/// for mouse positions.
pub fn fill_screen(c: &mut Cpu, h: u32, w: u32, height: u32) {
    // SWP_NOZORDER | SWP_NOACTIVATE. A stray unwind out of WM_SIZE cannot be passed on from here.
    if set_pos(c, h, [0, 0, w as i32, height as i32], 0x14).is_err() { crate::helpers::die(c, "unwind out of a full screen resize"); }
}
fn set_pos(c: &mut Cpu, h: u32, r: [i32; 4], flags: u32) -> HostResult {
    let (old, new) = { let mut s = st();
        let base = match s.windows.get(&h) { Some(w) if w.style & 0x4000_0000 != 0 => s.windows.get(&w.parent).map_or([0; 4], |p| p.rect), Some(_) => [0; 4], None => return Ok(0) };
        let w = s.windows.get_mut(&h).unwrap();
        let old = w.rect;
        if flags & 2 == 0 { w.rect[0] = r[0] + base[0]; w.rect[1] = r[1] + base[1]; }
        if flags & 1 == 0 { w.rect[2] = r[2]; w.rect[3] = r[3]; }
        (old, w.rect) };
    if old[..2] != new[..2] { send(c, h, 3, 0, size_param(new[0], new[1]))?; }
    if old[2..] != new[2..] { send(c, h, 5, 0, size_param(new[2], new[3]))?; }
    if flags & 0x40 != 0 { show(c, h, true)?; }
    if flags & 0x80 != 0 { show(c, h, false)?; }
    Ok(1)
}

fn def_proc(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    let (h, w, l) = (a[0], a[2], a[3]);
    Ok(match a[1] {
        0x81 | 0x14 => 1,
        0x0c => { let t = if l == 0 { String::new() } else { text(l, wide) }; if let Some(x) = st().windows.get_mut(&h) { x.text = t; } 1 }
        0x0d => { let t = st().windows.get(&h).map_or(String::new(), |x| x.text.clone());
            let keep: String = t.chars().take(w.saturating_sub(1) as usize).collect();
            if w == 0 { 0 } else { put_text(&keep, l, w, wide) } }
        0x0e => st().windows.get(&h).map_or(0, |x| x.text.encode_utf16().count() as u32),
        0x10 => { destroy(c, h)?; 0 }
        _ => 0,
    })
}
fn peek(c: &mut Cpu, a: &[u32]) -> HostResult {
    crate::input::pump();
    let t = tid(c);
    let mut s = st();
    let q = s.queues.entry(t).or_default();
    let hit = q.iter().position(|m| (a[1] == 0 || m.hwnd == a[1]) && (a[3] == 0 || (a[2]..=a[3]).contains(&m.msg)));
    let m = match hit {
        Some(k) => { let m = q[k]; if a[4] & 1 != 0 { q.remove(k); } m }
        None => match s.quit.get(&t).copied() {
            Some(code) => { if a[4] & 1 != 0 { s.quit.remove(&t); } Msg { hwnd: 0, msg: 0x12, w: code, l: 0, time: super::time::millis() } }
            None => return Ok(0),
        },
    };
    let pt = s.cursor;
    for (k, v) in [m.hwnd, m.msg, m.w, m.l, m.time, pt.0 as u32, pt.1 as u32].into_iter().enumerate() { write(a[0] + k as u32 * 4, v); }
    Ok(1)
}
fn dispatch(c: &mut Cpu, a: &[u32]) -> HostResult { let m: [u32; 4] = read(a[0]); if m[0] == 0 { Ok(0) } else { send(c, m[0], m[1], m[2], m[3]) } }

fn get_long(c: &mut Cpu, a: &[u32]) -> HostResult {
    let s = st();
    let Some(w) = s.windows.get(&a[0]) else { set_error(c, 1400); return Ok(0) };
    Ok(match a[1] as i32 { -4 => w.proc, -6 => w.inst, -8 => w.parent, -12 => w.id, -16 => w.style, -20 => w.ex, -21 => w.user,
        n if n >= 0 => w.extra.get(n as usize / 4).copied().unwrap_or(0), _ => 0 })
}
fn set_long(c: &mut Cpu, a: &[u32]) -> HostResult {
    let mut s = st();
    let Some(w) = s.windows.get_mut(&a[0]) else { set_error(c, 1400); return Ok(0) };
    let slot = match a[1] as i32 { -4 => &mut w.proc, -6 => &mut w.inst, -8 => &mut w.parent, -12 => &mut w.id, -16 => &mut w.style, -20 => &mut w.ex, -21 => &mut w.user,
        n => match w.extra.get_mut(n.max(0) as usize / 4) { Some(x) => x, None => { set_error(c, 1413); return Ok(0) } } };
    Ok(std::mem::replace(slot, a[2]))
}
/// Modal dialogs cannot be shown yet: report failure, as Windows does for a missing template.
fn modal(c: &mut Cpu, a: &[u32]) -> HostResult {
    eprintln!("[user32] skipped modal dialog {:#x} from {}", a[1], loader::describe(read(c.r[ESP])));
    Ok(0xffff_ffff)
}
fn pointer() { let v = { let s = st(); s.show >= 0 && s.cursor_shape != 0 }; crate::sdl::pointer(v); }
fn put_rect(at: u32, r: [i32; 4]) { for (k, v) in r.into_iter().enumerate() { write(at + k as u32 * 4, v); } }
fn rect_of(h: u32) -> Option<[i32; 4]> { if h == DESKTOP || h == 0 { Some([0, 0, SCREEN.0, SCREEN.1]) } else { st().windows.get(&h).map(|w| w.rect) } }
fn translate(a: &[u32], sign: i32) -> HostResult {
    let Some(r) = rect_of(a[0]) else { return Ok(0) };
    let p: [i32; 2] = read(a[1]);
    write(a[1], [p[0] + sign * r[0], p[1] + sign * r[1]]);
    Ok(1)
}
/// Dialogs have no visible controls; GetDlgItem invents them so guests can talk to them.
fn dialog(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    let class = st().classes["#32770"].clone();
    let h = { let mut s = st();
        s.next += 4;
        let h = s.next;
        let mut extra = vec![0; 8];
        extra[1] = a[3];
        s.windows.insert(h, Window { class, proc: default_proc(wide), parent: a[2], inst: a[0], thread: tid(c), rect: [0, 0, 400, 300], extra, dialog: true, ..Window::default() });
        h };
    if a[3] != 0 { call(c, a[3], &[h, 0x110, 0, a[4]])?; }
    Ok(h)
}
fn dialog_item(c: &mut Cpu, a: &[u32]) -> HostResult {
    let mut s = st();
    if let Some((&h, _)) = s.windows.iter().find(|(_, w)| w.parent == a[0] && w.id == a[1]) { return Ok(h); }
    if !s.windows.get(&a[0]).is_some_and(|w| w.dialog) { return Ok(0); }
    s.next += 4;
    let h = s.next;
    let class = s.classes["static"].clone();
    s.windows.insert(h, Window { class, proc: loader::host_proc("user32.dll", "DefWindowProcA"), parent: a[0], id: a[1], style: 0x4000_0000, thread: tid(c), extra: vec![0; 8], ..Window::default() });
    Ok(h)
}
fn message_box(a: &[u32], wide: bool) -> HostResult {
    let t = |p: u32| if p == 0 { String::new() } else { text(p, wide) };
    eprintln!("[message box] {}: {}", t(a[2]), t(a[1]));
    Ok(match a[3] & 0xf { 4 | 3 => 6, 2 => 3, 5 => 2, _ => 1 })
}
fn metric(n: u32) -> u32 {
    match n { 0 | 16 | 61 | 78 => SCREEN.0 as u32, 1 | 17 | 62 | 79 => SCREEN.1 as u32, 11 | 12 | 13 | 14 => 32, 19 => 1, 43 => 3, 49 | 50 => 16, 75 => 1, 80 => 1, _ => 0 }
}
fn find_window(a: &[u32], wide: bool) -> HostResult {
    let class = (a[2] != 0).then(|| class_name(a[2], wide).to_lowercase());
    let title = (a[3] != 0).then(|| text(a[3], wide));
    let s = st();
    let mut hits: Vec<u32> = s.windows.iter().filter(|(&h, w)| h > a[1] && (a[0] == 0 || w.parent == a[0])
        && class.as_ref().is_none_or(|k| *k == w.class.name.to_lowercase()) && title.as_ref().is_none_or(|t| *t == w.text)).map(|(&h, _)| h).collect();
    hits.sort();
    Ok(hits.first().copied().unwrap_or(0))
}
fn prop_name(a: u32, wide: bool) -> String { if a < 0x10000 { format!("#{a}") } else { text(a, wide).to_lowercase() } }
fn related(a: &[u32]) -> HostResult {
    let s = st();
    let mut kids: Vec<u32> = s.windows.iter().filter(|(_, w)| w.parent == a[0]).map(|(&h, _)| h).collect();
    kids.sort();
    Ok(match a[1] { 4 => s.windows.get(&a[0]).map_or(0, |w| w.parent), 5 => kids.first().copied().unwrap_or(0), _ => 0 })
}
static FAKE: AtomicU32 = AtomicU32::new(0x50_0000);
/// Opaque handle for icons, cursors, menus and GDI objects.
pub fn fake_handle() -> u32 { FAKE.fetch_add(4, Ordering::Relaxed) }

apis! { "user32.dll";
    "RegisterClassExA"(1) |c, a| register_class(c, a, false);
    "RegisterClassExW"(1) |c, a| register_class(c, a, true);
    "UnregisterClassA"(2) |_, a| { let n = class_name(a[0], false).to_lowercase(); Ok(st().classes.remove(&n).is_some() as u32) };
    "UnregisterClassW"(2) |_, a| { let n = class_name(a[0], true).to_lowercase(); Ok(st().classes.remove(&n).is_some() as u32) };
    "GetClassInfoExA"(3) |c, a| class_info(c, a, false);
    "GetClassInfoExW"(3) |c, a| class_info(c, a, true);
    "CreateWindowExA"(12) |c, a| create(c, a, false);
    "CreateWindowExW"(12) |c, a| create(c, a, true);
    "DestroyWindow"(1) |c, a| destroy(c, a[0]);
    "DefWindowProcA"(4) |c, a| def_proc(c, a, false);
    "DefWindowProcW"(4) |c, a| def_proc(c, a, true);
    "DefMDIChildProcA"(4) |c, a| def_proc(c, a, false);
    "DefMDIChildProcW"(4) |c, a| def_proc(c, a, true);
    "CallWindowProcA"(5) |c, a| if a[0] == 0 { Ok(0) } else { call(c, a[0], &a[1..5]) };
    "CallWindowProcW"(5) |c, a| if a[0] == 0 { Ok(0) } else { call(c, a[0], &a[1..5]) };
    "SendMessageA"(4) |c, a| send(c, a[0], a[1], a[2], a[3]);
    "SendMessageW"(4) |c, a| send(c, a[0], a[1], a[2], a[3]);
    "PostMessageA"(4) |_, a| Ok(post(a[0], a[1], a[2], a[3]));
    "PostMessageW"(4) |_, a| Ok(post(a[0], a[1], a[2], a[3]));
    "PostQuitMessage"(1) |c, a| { st().quit.insert(tid(c), a[0]); Ok(0) };
    "PeekMessageA"(5) peek;
    "PeekMessageW"(5) peek;
    "TranslateMessage"(1) |_, _| Ok(0);
    "DispatchMessageA"(1) dispatch;
    "DispatchMessageW"(1) dispatch;
    "GetMessageTime"(0) |_, _| Ok(super::time::millis());
    "RegisterWindowMessageA"(1) |_, a| Ok(atom(&cstr(a[0])));
    "RegisterWindowMessageW"(1) |_, a| Ok(atom(&wstr(a[0])));
    "FindWindowExA"(4) |_, a| find_window(a, false);
    "FindWindowExW"(4) |_, a| find_window(a, true);
    "GetWindowLongA"(2) get_long;
    "GetWindowLongW"(2) get_long;
    "SetWindowLongA"(3) set_long;
    "SetWindowLongW"(3) set_long;
    "ShowWindow"(2) |c, a| show(c, a[0], a[1] != 0);
    "UpdateWindow"(1) |_, _| Ok(1);
    "SetWindowPos"(7) |c, a| set_pos(c, a[0], [a[2], a[3], a[4], a[5]].map(|v| v as i32), a[6]);
    "MoveWindow"(6) |c, a| set_pos(c, a[0], [a[1], a[2], a[3], a[4]].map(|v| v as i32), 0);
    "BringWindowToTop"(1) |_, _| Ok(1);
    "GetWindowRect"(2) |_, a| Ok(match rect_of(a[0]) { Some(r) => { put_rect(a[1], [r[0], r[1], r[0] + r[2], r[1] + r[3]]); 1 } None => 0 });
    "GetClientRect"(2) |_, a| Ok(match rect_of(a[0]) { Some(r) => { put_rect(a[1], [0, 0, r[2], r[3]]); 1 } None => 0 });
    "AdjustWindowRect"(3) |_, _| Ok(1);
    "AdjustWindowRectEx"(4) |_, _| Ok(1);
    "ClientToScreen"(2) |_, a| translate(a, 1);
    "ScreenToClient"(2) |_, a| translate(a, -1);
    "MapWindowPoints"(4) |_, a| {
        let (Some(f), Some(t)) = (rect_of(a[0]), rect_of(a[1])) else { return Ok(0) };
        let d = [f[0] - t[0], f[1] - t[1]];
        for k in 0..a[3] { let p: [i32; 2] = read(a[2] + k * 8); write(a[2] + k * 8, [p[0] + d[0], p[1] + d[1]]); }
        Ok(size_param(d[0], d[1]))
    };
    "WindowFromPoint"(2) |_, a| {
        let (x, y) = (a[0] as i32, a[1] as i32);
        Ok(st().windows.iter().filter(|(_, w)| w.style & 0x1000_0000 != 0 && x >= w.rect[0] && y >= w.rect[1] && x < w.rect[0] + w.rect[2] && y < w.rect[1] + w.rect[3]).map(|(&h, _)| h).max().unwrap_or(0))
    };
    "EnumChildWindows"(3) |c, a| {
        let mut kids: Vec<u32> = st().windows.iter().filter(|(_, w)| w.parent == a[0]).map(|(&h, _)| h).collect();
        kids.sort();
        for h in kids { if call(c, a[1], &[h, a[2]])? == 0 { break; } }
        Ok(1)
    };
    "MapVirtualKeyA"(2) |_, a| Ok(crate::input::map_key(a[0], a[1]));
    "MapVirtualKeyW"(2) |_, a| Ok(crate::input::map_key(a[0], a[1]));
    "GetKeyNameTextW"(3) |_, a| {
        let n: String = crate::input::key_name(a[0]).chars().take(a[2].saturating_sub(1) as usize).collect();
        put_text(&n, a[1], a[2], true);
        Ok(n.chars().count() as u32)
    };
    "GetMenuState"(3) |_, _| Ok(0xffff_ffff);
    "IsWindow"(1) |_, a| Ok(st().windows.contains_key(&a[0]) as u32);
    "IsIconic"(1) |_, _| Ok(0);
    "IsZoomed"(1) |_, _| Ok(0);
    "IsWindowEnabled"(1) |_, a| Ok(st().windows.get(&a[0]).is_some_and(|w| !w.disabled) as u32);
    "EnableWindow"(2) |_, a| Ok(st().windows.get_mut(&a[0]).map_or(0, |w| std::mem::replace(&mut w.disabled, a[1] == 0) as u32));
    "GetDesktopWindow"(0) |_, _| Ok(DESKTOP);
    "GetParent"(1) |_, a| Ok(st().windows.get(&a[0]).map_or(0, |w| w.parent));
    "SetParent"(2) |_, a| Ok(st().windows.get_mut(&a[0]).map_or(0, |w| std::mem::replace(&mut w.parent, a[1])));
    "GetWindow"(2) |_, a| related(a);
    "GetWindowTextA"(3) |c, a| send(c, a[0], 0xd, a[2], a[1]);
    "GetWindowThreadProcessId"(2) |_, a| { if a[1] != 0 { write(a[1], std::process::id()); } Ok(st().windows.get(&a[0]).map_or(0, |w| w.thread)) };
    "AttachThreadInput"(3) |_, _| Ok(1);
    "GetPropA"(2) |_, a| { let n = prop_name(a[1], false); Ok(st().windows.get(&a[0]).and_then(|w| w.props.get(&n).copied()).unwrap_or(0)) };
    "GetPropW"(2) |_, a| { let n = prop_name(a[1], true); Ok(st().windows.get(&a[0]).and_then(|w| w.props.get(&n).copied()).unwrap_or(0)) };
    "SetPropA"(3) |_, a| { let n = prop_name(a[1], false); Ok(st().windows.get_mut(&a[0]).map(|w| w.props.insert(n, a[2])).is_some() as u32) };
    "SetPropW"(3) |_, a| { let n = prop_name(a[1], true); Ok(st().windows.get_mut(&a[0]).map(|w| w.props.insert(n, a[2])).is_some() as u32) };
    "RemovePropA"(2) |_, a| { let n = prop_name(a[1], false); Ok(st().windows.get_mut(&a[0]).and_then(|w| w.props.remove(&n)).unwrap_or(0)) };
    "RemovePropW"(2) |_, a| { let n = prop_name(a[1], true); Ok(st().windows.get_mut(&a[0]).and_then(|w| w.props.remove(&n)).unwrap_or(0)) };
    "CreateDialogParamA"(5) |c, a| dialog(c, a, false);
    "CreateDialogParamW"(5) |c, a| dialog(c, a, true);
    "DialogBoxParamA"(5) modal;
    "DialogBoxParamW"(5) modal;
    "EndDialog"(2) |_, _| Ok(1);
    "GetDlgItem"(2) dialog_item;
    "GetDlgCtrlID"(1) |_, a| Ok(st().windows.get(&a[0]).map_or(0, |w| w.id));
    "MessageBoxA"(4) |_, a| message_box(a, false);
    "MessageBoxW"(4) |_, a| message_box(a, true);
    "MessageBeep"(1) |_, _| Ok(1);
    "GetSystemMetrics"(1) |_, a| Ok(metric(a[0]));
    "SystemParametersInfoA"(4) |_, _| Ok(1);
    "SystemParametersInfoW"(4) |_, _| Ok(1);
    "GetSysColor"(1) |_, _| Ok(0x00c0_c0c0);
    "GetSysColorBrush"(1) |_, a| Ok(0x4f_0000 + a[0]);
    "GetFocus"(0) |_, _| Ok(st().focus);
    "SetFocus"(1) |c, a| focus(c, a[0]);
    "GetActiveWindow"(0) |_, _| Ok(st().active);
    "SetActiveWindow"(1) |c, a| activate(c, a[0]);
    "GetForegroundWindow"(0) |_, _| Ok(st().active);
    "SetForegroundWindow"(1) |c, a| { activate(c, a[0])?; Ok(1) };
    "GetCapture"(0) |_, _| Ok(st().capture);
    "SetCapture"(1) |_, a| Ok(std::mem::replace(&mut st().capture, a[0]));
    "ReleaseCapture"(0) |_, _| { st().capture = 0; Ok(1) };
    "ClipCursor"(1) |_, _| Ok(1);
    "GetCursorPos"(1) |_, a| { let p = st().cursor; write(a[0], [p.0, p.1]); Ok(1) };
    "SetCursorPos"(2) |_, a| { st().cursor = (a[0] as i32, a[1] as i32); Ok(1) };
    "GetCursor"(0) |_, _| Ok(st().cursor_shape);
    "SetCursor"(1) |_, a| { let old = std::mem::replace(&mut st().cursor_shape, a[0]); if (old == 0) != (a[0] == 0) { pointer(); } Ok(old) };
    "ShowCursor"(1) |_, a| { let mut s = st(); s.show += if a[0] != 0 { 1 } else { -1 }; let n = s.show; drop(s); pointer(); Ok(n as u32) };
    "GetKeyState"(1) |_, a| Ok(if crate::input::key_down(a[0]) { 0xffff_8000 } else { 0 });
    "GetAsyncKeyState"(1) |_, a| Ok(if crate::input::key_down(a[0]) { 0xffff_8000 } else { 0 });
    "SetKeyboardState"(1) |_, _| Ok(1);
    "UnregisterHotKey"(2) |_, _| Ok(1);
    "LoadCursorA"(2) |_, _| Ok(fake_handle());
    "LoadCursorW"(2) |_, _| Ok(fake_handle());
    "LoadIconA"(2) |_, _| Ok(fake_handle());
    "LoadIconW"(2) |_, _| Ok(fake_handle());
    "LoadImageA"(6) |_, _| Ok(fake_handle());
    "LoadMenuA"(2) |_, _| Ok(fake_handle());
    "LoadMenuW"(2) |_, _| Ok(fake_handle());
    "DestroyMenu"(1) |_, _| Ok(1);
    "GetMenu"(1) |_, _| Ok(0);
    "SetMenu"(2) |_, _| Ok(1);
    "GetDC"(1) |_, _| Ok(fake_handle());
    "ReleaseDC"(2) |_, _| Ok(1);
    "BeginPaint"(2) |_, a| { put_bytes(a[1], &[0; 64]); let h = fake_handle(); write(a[1], h); Ok(h) };
    "EndPaint"(2) |_, _| Ok(1);
    "InvalidateRect"(3) |_, _| Ok(1);
    "ValidateRect"(2) |_, _| Ok(1);
    "GetUpdateRect"(3) |_, _| Ok(0);
    "FillRect"(3) |_, _| Ok(1);
    "FrameRect"(3) |_, _| Ok(1);
    // No clipboard: opening it fails, so the rest is never reached with real data.
    "OpenClipboard"(1) |_, _| Ok(0);
    "CloseClipboard"(0) |_, _| Ok(1);
    "EmptyClipboard"(0) |_, _| Ok(0);
    "GetClipboardData"(1) |_, _| Ok(0);
    "SetClipboardData"(2) |_, _| Ok(0);
}
