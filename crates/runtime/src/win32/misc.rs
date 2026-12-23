//! Registry, COM basics and one-off functions from smaller DLLs.
use super::{put_text, text};
use crate::guest::*;
use std::collections::HashMap;
use std::sync::Mutex;

/// Registry for this run only: (path, value name) -> (type, data).
#[derive(Default)]
struct Registry { keys: HashMap<String, HashMap<String, (u32, Vec<u8>)>>, open: HashMap<u32, String>, next: u32 }
static REG: Mutex<Option<Registry>> = Mutex::new(None);

fn reg<T>(f: impl FnOnce(&mut Registry) -> T) -> T { f(REG.lock().unwrap().get_or_insert_with(Registry::default)) }
fn path(r: &Registry, h: u32, sub: u32) -> String {
    let root = match h { 0x8000_0000 => "hkcr".into(), 0x8000_0001 => "hkcu".into(), 0x8000_0002 => "hklm".into(), _ => r.open.get(&h).cloned().unwrap_or_default() };
    if sub == 0 { root } else { format!("{root}\\{}", cstr(sub).to_lowercase()) }
}
fn open_key(h: u32, sub: u32, out: u32, create: bool) -> HostResult {
    reg(|r| {
        let p = path(r, h, sub);
        if crate::loader::tracing() { eprintln!("[registry {} {p}]", if create { "create" } else { "open" }); }
        if create { r.keys.entry(p.clone()).or_default(); } else if !r.keys.contains_key(&p) { return Ok(2); }
        r.next += 4;
        let k = 0x60_0000 + r.next;
        r.open.insert(k, p);
        write(out, k);
        Ok(0)
    })
}
fn query(a: &[u32]) -> HostResult {
    let name = if a[1] == 0 { String::new() } else { cstr(a[1]).to_lowercase() };
    reg(|r| {
        let p = path(r, a[0], 0);
        let Some((t, v)) = r.keys.get(&p).and_then(|k| k.get(&name)) else { return Ok(2) };
        if a[3] != 0 { write(a[3], *t); }
        if a[5] == 0 { return Ok(0); }
        let cap: u32 = read(a[5]);
        write(a[5], v.len() as u32);
        if a[4] == 0 { return Ok(0); }
        if cap < v.len() as u32 { return Ok(234); }
        put_bytes(a[4], v);
        Ok(0)
    })
}
fn name_into(s: &str, buf: u32, size: u32, wide: bool) -> HostResult {
    let n = put_text(s, buf, read(size), wide);
    write(size, n + 1);
    Ok(1)
}
fn random(at: u32, n: u32) -> u32 {
    let mut b = vec![0; n as usize];
    let ok = crate::os::random(&mut b);
    if ok { put_bytes(at, &b); }
    ok as u32
}

macro_rules! table { ($id:ident; $($dll:literal $name:literal ($n:literal) $f:expr;)*) => { pub static $id: &[super::Api] = &[$(($dll, $name, $n, $f)),*]; }; }
table! { ADVAPI32;
    "advapi32.dll" "RegOpenKeyA"(3) |_, a| open_key(a[0], a[1], a[2], false);
    "advapi32.dll" "RegOpenKeyExA"(5) |_, a| open_key(a[0], a[1], a[4], false);
    "advapi32.dll" "RegCreateKeyExA"(9) |_, a| { if a[8] != 0 { write(a[8], 1u32); } open_key(a[0], a[1], a[7], true) };
    "advapi32.dll" "RegQueryValueExA"(6) |_, a| query(a);
    "advapi32.dll" "RegSetValueExA"(6) |_, a| {
        let name = if a[1] == 0 { String::new() } else { cstr(a[1]).to_lowercase() };
        reg(|r| { let p = path(r, a[0], 0); r.keys.entry(p).or_default().insert(name, (a[3], bytes(a[4], a[5]).to_vec())); });
        Ok(0)
    };
    "advapi32.dll" "RegDeleteKeyA"(2) |_, a| Ok(reg(|r| { let p = path(r, a[0], a[1]); if r.keys.remove(&p).is_some() { 0 } else { 2 } }));
    "advapi32.dll" "RegCloseKey"(1) |_, a| { reg(|r| r.open.remove(&a[0])); Ok(0) };
    "advapi32.dll" "GetUserNameA"(2) |_, a| name_into("Player", a[0], a[1], false);
    "advapi32.dll" "GetUserNameW"(2) |_, a| name_into("Player", a[0], a[1], true);
    "advapi32.dll" "CryptAcquireContextA"(5) |_, a| { write(a[0], 1u32); Ok(1) };
    "advapi32.dll" "CryptGenRandom"(3) |_, a| Ok(random(a[2], a[1]));
    "advapi32.dll" "CryptReleaseContext"(2) |_, _| Ok(1);
}
fn no_launch(a: &[u32], wide: bool) -> HostResult {
    eprintln!("[shell32] not opening {:?}", text(a[2], wide));
    Ok(2)
}
/// BSTR: UTF-16 text preceded by its byte length.
fn bstr(src: u32) -> u32 {
    if src == 0 { return 0; }
    let n = (0..).find(|&k| read::<u16>(src + k * 2) == 0).unwrap() * 2;
    let p = alloc(n + 6, true);
    write(p, n);
    put_bytes(p + 4, bytes(src, n));
    p + 4
}
fn variant_clear(v: u32) -> HostResult {
    if read::<u16>(v) == 8 { let s: u32 = read(v + 8); if s != 0 { free(s - 4); } }
    write(v, 0u16);
    Ok(0)
}
table! { OTHER;
    "dinput8.dll" "DirectInput8Create"(5) crate::input::create;
    // DirectSoundCaptureCreate, for voice chat: DSERR_NODRIVER
    "dsound.dll" "#6"(3) |_, a| { write(a[1], 0u32); Ok(0x8878_0078) };
    "d3d9.dll" "Direct3DCreate9"(1) |c, a| crate::d3d9::create(c, a[0]);
    "oleaut32.dll" "#2"(1) |_, a| Ok(bstr(a[0]));
    "oleaut32.dll" "#6"(1) |_, a| { if a[0] != 0 { free(a[0] - 4); } Ok(0) };
    "oleaut32.dll" "#8"(1) |_, a| { write(a[0], 0u16); Ok(0) };
    "oleaut32.dll" "#9"(1) |_, a| variant_clear(a[0]);
    "ole32.dll" "CoInitialize"(1) |_, _| Ok(0);
    "ole32.dll" "CoUninitialize"(0) |_, _| Ok(0);
    "ole32.dll" "CoTaskMemFree"(1) |_, a| { free(a[0]); Ok(0) };
    "ole32.dll" "CoCreateGuid"(1) |_, a| Ok(if random(a[0], 16) != 0 { 0 } else { 0x8000_4005 });
    // REGDB_E_CLASSNOTREG
    "ole32.dll" "CoCreateInstance"(5) |_, a| { if a[4] != 0 { write(a[4], 0u32); } Ok(0x8004_0154) };
    "shell32.dll" "ShellExecuteA"(6) |_, a| no_launch(a, false);
    "shell32.dll" "ShellExecuteW"(6) |_, a| no_launch(a, true);
    "shell32.dll" "Shell_NotifyIconA"(2) |_, _| Ok(1);
    "shell32.dll" "Shell_NotifyIconW"(2) |_, _| Ok(1);
    "winmm.dll" "timeBeginPeriod"(1) |_, _| Ok(0);
    "winmm.dll" "timeEndPeriod"(1) |_, _| Ok(0);
    "winmm.dll" "timeGetTime"(0) |_, _| Ok(super::time::millis());
    // Only used to report video memory; the caller handles failure.
    "ddraw.dll" "DirectDrawCreate"(3) |_, a| { write(a[1], 0u32); Ok(0x8000_4005) };
    // COMCTL32 ordinal 17: InitCommonControls
    "comctl32.dll" "#17"(0) |_, _| Ok(0);
    "imm32.dll" "ImmAssociateContext"(2) |_, _| Ok(0);
    "imm32.dll" "ImmCreateContext"(0) |_, _| Ok(0);
    "imm32.dll" "ImmDestroyContext"(1) |_, _| Ok(1);
    "imm32.dll" "ImmGetContext"(1) |_, _| Ok(0);
    "imm32.dll" "ImmReleaseContext"(2) |_, _| Ok(1);
}
