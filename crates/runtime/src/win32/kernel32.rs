//! The part of kernel32 implemented so far. Anything missing stops with its name.
use crate::guest::*;
use super::{apis, put_text, set_error, text};
use crate::loader;
use abi::*;
use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

fn teb(c: &Cpu, off: u32) -> u32 { c.fs_base + off }
fn atomic<'a>(a: u32) -> &'a AtomicI32 { unsafe { &*(a as usize as *const AtomicI32) } }
/// Host-owned strings the guest may keep a pointer to.
fn leak(s: &str, wide: bool) -> u32 {
    let p = alloc((s.len() as u32 + 2) * 2, true);
    put_text(s, p, u32::MAX, wide);
    p
}

// ---- code pages: Windows-1252, the only one the game needs ----
const HIGH: [u16; 32] = [0x20AC, 0x81, 0x201A, 0x192, 0x201E, 0x2026, 0x2020, 0x2021, 0x2C6, 0x2030, 0x160, 0x2039, 0x152, 0x8D, 0x17D, 0x8F,
    0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x2DC, 0x2122, 0x161, 0x203A, 0x153, 0x9D, 0x17E, 0x178];
fn widen(b: u8) -> u16 { if (0x80..0xa0).contains(&b) { HIGH[b as usize - 0x80] } else { b as u16 } }
pub fn narrow(w: u16) -> Option<u8> {
    if let Some(k) = HIGH.iter().position(|&h| h == w) { return Some(0x80 + k as u8); }
    (w < 0x100 && !(0x80..0xa0).contains(&w)).then_some(w as u8)
}
fn mbtowc(c: &mut Cpu, a: &[u32]) -> HostResult {
    let (cp, src, len, dst, cap) = (a[0], a[2], a[3], a[4], a[5]);
    let n = if len == u32::MAX { (0..).find(|&k| read::<u8>(src + k) == 0).unwrap() + 1 } else { len };
    let out: Vec<u16> = if cp == 65001 { String::from_utf8_lossy(bytes(src, n)).encode_utf16().collect() }
        else { bytes(src, n).iter().map(|&b| widen(b)).collect() };
    if cap == 0 { return Ok(out.len() as u32); }
    if out.len() as u32 > cap { set_error(c, 122); return Ok(0); }
    for (k, v) in out.iter().enumerate() { write(dst + k as u32 * 2, *v); }
    Ok(out.len() as u32)
}
fn wctomb(c: &mut Cpu, a: &[u32]) -> HostResult {
    let (cp, src, len, dst, cap, def, used) = (a[0], a[2], a[3], a[4], a[5], a[6], a[7]);
    let n = if len == u32::MAX { (0..).find(|&k| read::<u16>(src + k * 2) == 0).unwrap() + 1 } else { len };
    let w: Vec<u16> = (0..n).map(|k| read(src + k * 2)).collect();
    let mut lost = false;
    let out: Vec<u8> = if cp == 65001 { String::from_utf16_lossy(&w).into_bytes() } else {
        let d = if def != 0 { read::<u8>(def) } else { b'?' };
        w.iter().map(|&x| narrow(x).unwrap_or_else(|| { lost = true; d })).collect()
    };
    if used != 0 { write(used, lost as u32); }
    if cap == 0 { return Ok(out.len() as u32); }
    if out.len() as u32 > cap { set_error(c, 122); return Ok(0); }
    put_bytes(dst, &out);
    Ok(out.len() as u32)
}
/// CT_CTYPE1 bits.
fn ctype(w: u16) -> u16 {
    let Some(ch) = char::from_u32(w as u32) else { return 0 };
    let mut t = 0x200; // C1_DEFINED
    if ch.is_uppercase() { t |= 1; }
    if ch.is_lowercase() { t |= 2; }
    if ch.is_ascii_digit() || matches!(w, 0xb2 | 0xb3 | 0xb9) { t |= 4; }
    if matches!(w, 9..=13 | 0x20 | 0x85 | 0xa0) { t |= 8; }
    if ch.is_control() { t |= 0x20; }
    if matches!(w, 9 | 0x20 | 0xa0) { t |= 0x40; }
    if ch.is_ascii_hexdigit() { t |= 0x80; }
    if ch.is_alphabetic() { t |= 0x100; }
    if ch.is_ascii_punctuation() || (matches!(w, 0xa1..=0xbf | 0xd7 | 0xf7) && !ch.is_alphabetic()) { t |= 0x10; }
    t
}
fn map_case(w: u16, flags: u32) -> u16 {
    let Some(ch) = char::from_u32(w as u32) else { return w };
    let one = |mut i: Box<dyn Iterator<Item = char>>| match (i.next(), i.next()) { (Some(x), None) if (x as u32) < 0x10000 => x as u16, _ => w };
    if flags & 0x100 != 0 { one(Box::new(ch.to_lowercase())) } else if flags & 0x200 != 0 { one(Box::new(ch.to_uppercase())) } else { w }
}

// ---- critical sections: OwningThread is the lock word ----
fn enter_cs(c: &mut Cpu, a: &[u32]) -> HostResult {
    let me: i32 = read(teb(c, 0x24));
    let owner = atomic(a[0] + 12);
    if owner.load(Ordering::Relaxed) != me {
        while let Err(o) = owner.compare_exchange(0, me, Ordering::Acquire, Ordering::Relaxed) {
            let t = libc::timespec { tv_sec: 0, tv_nsec: 1_000_000 };
            unsafe { libc::syscall(libc::SYS_futex, owner.as_ptr(), libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG, o, &t) };
        }
    }
    write(a[0] + 8, read::<u32>(a[0] + 8) + 1);
    Ok(0)
}
fn leave_cs(_: &mut Cpu, a: &[u32]) -> HostResult {
    let n = read::<u32>(a[0] + 8).wrapping_sub(1);
    write(a[0] + 8, n);
    if n == 0 {
        let owner = atomic(a[0] + 12);
        owner.store(0, Ordering::Release);
        unsafe { libc::syscall(libc::SYS_futex, owner.as_ptr(), libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG, 1) };
    }
    Ok(0)
}

static RESERVED: Mutex<Option<HashMap<u32, u32>>> = Mutex::new(None);
fn virtual_alloc(c: &mut Cpu, a: &[u32]) -> HostResult {
    let mut g = RESERVED.lock().unwrap();
    let r = g.get_or_insert_with(HashMap::new);
    // Reserving already commits lazily, so committing inside a reservation is a no-op.
    if a[0] != 0 && r.iter().any(|(&b, &s)| a[0] >= b && a[0] - b < s) { return Ok(a[0] & !0xfff); }
    let size = (a[1] + 0xffff) & !0xffff;
    match if a[0] == 0 { map_aligned(size) } else { map(a[0], size) } {
        Some(p) => { r.insert(p, size); Ok(p) }
        None => { set_error(c, 8); Ok(0) }
    }
}
static TLS_NEXT: AtomicU32 = AtomicU32::new(1);
fn module_name(h: u32) -> Option<String> {
    let p = loader::process();
    let m = if h == 0 { p.modules.first() } else { p.modules.iter().find(|m| m.base == h) }?;
    Some(format!("{}\\{}", p.guest_dir, m.name))
}
/// System DLL handles are fake; they only need to be recognisable.
const SYSTEM: [&str; 16] = ["kernel32.dll", "user32.dll", "advapi32.dll", "ntdll.dll", "gdi32.dll", "ole32.dll", "oleaut32.dll", "shell32.dll",
    "riched32.dll", "riched20.dll", "winmm.dll", "ws2_32.dll", "wsock32.dll", "comctl32.dll", "imm32.dll", "openal32.dll"];
fn get_module(c: &Cpu, name: &str) -> u32 {
    let p = loader::process();
    if let Some(m) = loader::find_module(p, name) { return m.base; }
    let l = name.rsplit(['\\', '/']).next().unwrap().to_ascii_lowercase();
    // The game's bundled OpenAL is replaced by the host's as well.
    let l = if l == "defopenal32.dll" { "openal32.dll".into() } else { l };
    match SYSTEM.iter().position(|s| *s == l || s.strip_suffix(".dll") == Some(&l)) {
        Some(k) if l.starts_with("openal") && !crate::openal::available() => { let _ = k; set_error(c, 126); 0 }
        Some(k) => 0xE000_0000 + k as u32 * 0x10000,
        None => { set_error(c, 126); 0 }
    }
}
fn load_library(c: &mut Cpu, name: &str) -> HostResult {
    let h = get_module(c, name);
    if let Some(m) = loader::process().modules.iter().find(|m| m.base == h) { loader::start(c, m); }
    Ok(h)
}
fn get_proc(c: &mut Cpu, a: &[u32]) -> HostResult {
    let r = if a[0] >= 0xE000_0000 {
        let n = (a[0] - 0xE000_0000) as usize / 0x10000;
        if a[1] < 0x10000 || n >= SYSTEM.len() { 0 } else { loader::host_proc(SYSTEM[n], &cstr(a[1])) }
    } else if let Some(m) = loader::process().modules.iter().find(|m| m.base == a[0]) {
        let n = if a[1] < 0x10000 { pe::ImportName::Ordinal(a[1] as u16) } else { pe::ImportName::Name(cstr(a[1])) };
        loader::proc_address(m, &n).unwrap_or(0)
    } else { 0 };
    if r == 0 { set_error(c, 127); }
    Ok(r)
}
fn version(p: u32, wide: bool) -> HostResult {
    // Windows XP SP2
    for (k, v) in [5u32, 1, 2600, 2].into_iter().enumerate() { write(p + 4 + k as u32 * 4, v); }
    put_text("Service Pack 2", p + 20, 128, wide);
    if read::<u32>(p) >= if wide { 284 } else { 156 } { let q = p + if wide { 276 } else { 148 }; write(q, 2u32); write(q + 4, 0x0101_0000u32); }
    Ok(1)
}
fn readable(a: u32, n: u32) -> bool {
    if n == 0 { return true; }
    if a < 0x10000 { return false; }
    let first = a & !0xfff;
    let len = (a as u64 + n as u64 - first as u64).next_multiple_of(0x1000);
    // msync reports ENOMEM for unmapped pages without touching them.
    unsafe { libc::msync(first as usize as *mut _, len as usize, libc::MS_ASYNC) == 0 }
}

/// MEMORY_BASIC_INFORMATION. The CRT uses this to validate exception tables, so
/// image sections must report their real protection.
fn virtual_query(a: &[u32]) -> HostResult {
    let page = a[0] & !0xfff;
    let v: [u32; 7] = if let Some(m) = loader::process().modules.iter().find(|m| page >= m.base && page - m.base < m.image.mem.len() as u32) {
        let s = m.image.sections.iter().find(|s| page - m.base >= s.rva && page - m.base < (s.rva + s.size + 0xfff) & !0xfff);
        let prot = match s { Some(s) if s.exec => 0x20, Some(s) if s.write => 4, _ => 2 };
        let end = s.map_or(page + 0x1000, |s| m.base + ((s.rva + s.size + 0xfff) & !0xfff));
        [s.map_or(m.base, |s| m.base + s.rva), m.base, 0x80, end - page, 0x1000, prot, 0x100_0000]
    } else if readable(page, 1) { [page, page, 4, 0x1000, 0x1000, 4, 0x2_0000] } else { [page, 0, 0, 0x1000, 0x1_0000, 1, 0] };
    for (k, x) in [page, v[1], v[2], v[3], v[4], v[5], v[6]].into_iter().enumerate() { write(a[1] + k as u32 * 4, x); }
    Ok(28)
}
fn virtual_free(a: &[u32]) -> HostResult {
    let Some(size) = RESERVED.lock().unwrap().as_mut().and_then(|r| if a[2] & 0x8000 != 0 { r.remove(&a[0]) } else { Some(a[1]) }) else { return Ok(0) };
    unsafe {
        if a[2] & 0x8000 != 0 { libc::munmap(a[0] as usize as *mut _, size as usize); }
        else { libc::madvise((a[0] & !0xfff) as usize as *mut _, size as usize, libc::MADV_DONTNEED); }
    }
    Ok(1)
}
fn format_message(a: &[u32], wide: bool) -> HostResult {
    let s = format!("Windows error {}", a[2]);
    if a[0] & 0x100 != 0 { write(a[4], leak(&s, wide)); return Ok(s.len() as u32); }
    Ok(put_text(&s, a[4], a[5], wide))
}
fn locale(a: &[u32], wide: bool) -> HostResult {
    let s = match a[1] & 0xffff { 1 => "0409", 2 => "English (United States)", 3 => "ENU", 0x59 => "en", 0x5a => "US", 0x1001 => "English", 0x1002 => "United States",
        0x0b | 0x1004 => if a[1] & 0xffff == 0x0b { "437" } else { "1252" }, 0x0e | 0x16 => ".", 0x0f | 0x17 | 0x0c => ",", 0x10 | 0x18 => "3;0", 0x11 | 0x19 => "2", 0x14 => "$", 0x15 => "USD",
        0x1d => "/", 0x1e => ":", 0x1f => "M/d/yyyy", 0x20 => "dddd, MMMM dd, yyyy", 0x1003 => "h:mm:ss tt", 0x28 => "AM", 0x29 => "PM", 0x51 => "-", 0x50 => "", _ => return Ok(0) };
    if a[3] == 0 { return Ok(s.len() as u32 + 1); }
    let n = put_text(s, a[2], a[3], wide);
    Ok(if n > s.len() as u32 { 0 } else { n + 1 })
}

apis! { "kernel32.dll";
    "VirtualFree"(3) |_, a| virtual_free(a);
    "VirtualProtect"(4) |_, a| { write(a[3], 4u32); Ok(1) };
    "VirtualQuery"(3) |_, a| virtual_query(a);
    "LoadLibraryExW"(3) |c, a| load_library(c, &wstr(a[0]));
    "FormatMessageA"(7) |_, a| format_message(a, false);
    "FormatMessageW"(7) |_, a| format_message(a, true);
    "GetLocaleInfoA"(4) |_, a| locale(a, false);
    "GetLocaleInfoW"(4) |_, a| locale(a, true);
    "EnumSystemLocalesA"(2) |_, _| Ok(1);
    "IsValidLocale"(2) |_, a| Ok((a[0] == 0x409) as u32);
    "GetSystemDefaultLangID"(0) |_, _| Ok(0x409);
    "GetComputerNameA"(2) |_, a| { let n = put_text("SWAT4", a[0], read(a[1]), false); write(a[1], n); Ok(1) };
    "GetComputerNameW"(2) |_, a| { let n = put_text("SWAT4", a[0], read(a[1]), true); write(a[1], n); Ok(1) };
    "GetProcessWorkingSetSize"(3) |_, a| { write(a[1], 0x32000u32); write(a[2], 0x159000u32); Ok(1) };
    "GlobalMemoryStatus"(1) |_, a| { for (k, v) in [32u32, 25, 0x7fff_f000, 0x5000_0000, 0x7fff_f000, 0x6000_0000, 0x7ffe_0000, 0x6000_0000].into_iter().enumerate() { write(a[0] + k as u32 * 4, v); } Ok(0) };
    "SetConsoleCtrlHandler"(2) |_, _| Ok(1);
    "SetErrorMode"(1) |_, _| Ok(0);
    "LocalFree"(1) |_, a| { free(a[0]); Ok(0) };
    "CreateProcessA"(10) |c, _| { set_error(c, 2); Ok(0) };
    "CreateProcessW"(10) |c, _| { set_error(c, 2); Ok(0) };
    "MulDiv"(3) |_, a| { let (x, y, z) = (a[0] as i32 as i64, a[1] as i32 as i64, a[2] as i32 as i64); Ok(if z == 0 { u32::MAX } else { let p = x * y; let h = z.abs() / 2; ((if p < 0 { -((-p + h) / z.abs()) } else { (p + h) / z.abs() }) * z.signum()) as u32 }) };
    "lstrlenA"(1) |_, a| Ok(if a[0] == 0 { 0 } else { cstr(a[0]).chars().count() as u32 });
    "lstrcmpiA"(2) |_, a| Ok(cstr(a[0]).to_lowercase().cmp(&cstr(a[1]).to_lowercase()) as i32 as u32);
    "lstrcmpiW"(2) |_, a| Ok(wstr(a[0]).to_lowercase().cmp(&wstr(a[1]).to_lowercase()) as i32 as u32);
    "GlobalAddAtomW"(1) |_, _| Ok(0xC123);
    "GlobalDeleteAtom"(1) |_, _| Ok(0);
    "GetVersionExA"(1) |_, a| version(a[0], false);
    "GetVersionExW"(1) |_, a| version(a[0], true);
    "GetModuleHandleA"(1) |c, a| Ok(if a[0] == 0 { loader::process().modules[0].base } else { get_module(c, &cstr(a[0])) });
    "GetModuleHandleW"(1) |c, a| Ok(if a[0] == 0 { loader::process().modules[0].base } else { get_module(c, &wstr(a[0])) });
    "GetModuleFileNameA"(3) |_, a| Ok(module_name(a[0]).map_or(0, |n| put_text(&n, a[1], a[2], false)));
    "GetModuleFileNameW"(3) |_, a| Ok(module_name(a[0]).map_or(0, |n| put_text(&n, a[1], a[2], true)));
    "LoadLibraryA"(1) |c, a| load_library(c, &text(a[0], false));
    "LoadLibraryW"(1) |c, a| load_library(c, &wstr(a[0]));
    "FreeLibrary"(1) |_, _| Ok(1);
    "GetProcAddress"(2) get_proc;
    "DisableThreadLibraryCalls"(1) |_, _| Ok(1);
    "GetCommandLineA"(0) |_, _| { static P: OnceLock<u32> = OnceLock::new(); Ok(*P.get_or_init(|| leak(&loader::process().command_line, false))) };
    "GetCommandLineW"(0) |_, _| { static P: OnceLock<u32> = OnceLock::new(); Ok(*P.get_or_init(|| leak(&loader::process().command_line, true))) };
    "GetEnvironmentStrings"(0) |_, _| Ok(leak("", false));
    "GetEnvironmentStringsW"(0) |_, _| Ok(leak("", true));
    "FreeEnvironmentStringsA"(1) |_, a| Ok(free(a[0]) as u32);
    "FreeEnvironmentStringsW"(1) |_, a| Ok(free(a[0]) as u32);
    "GetEnvironmentVariableA"(3) |c, _| { set_error(c, 203); Ok(0) };
    "GetStartupInfoA"(1) |_, a| { put_bytes(a[0], &[0; 68]); write(a[0], 68u32); Ok(0) };
    "GetStdHandle"(1) |_, a| Ok(match a[0] as i32 { -10 => 0x10, -11 => 0x11, -12 => 0x12, _ => u32::MAX });
    "SetHandleCount"(1) |_, a| Ok(a[0]);

    "GetLastError"(0) |c, _| Ok(read(teb(c, 0x34)));
    "SetLastError"(1) |c, a| { set_error(c, a[0]); Ok(0) };
    "GetCurrentProcess"(0) |_, _| Ok(u32::MAX);
    "GetCurrentThread"(0) |_, _| Ok(u32::MAX - 1);
    "GetCurrentProcessId"(0) |_, _| Ok(std::process::id());
    "GetCurrentThreadId"(0) |c, _| Ok(read(teb(c, 0x24)));
    "ExitProcess"(1) |_, a| { let _ = std::io::stdout().flush(); std::process::exit(a[0] as i32) };
    "TerminateProcess"(2) |_, a| std::process::exit(a[1] as i32);

    "TlsAlloc"(0) |_, _| Ok(TLS_NEXT.fetch_add(1, Ordering::Relaxed));
    "TlsFree"(1) |_, _| Ok(1);
    "TlsGetValue"(1) |c, a| { set_error(c, 0); Ok(if a[0] < 64 { read(teb(c, 0xe10) + a[0] * 4) } else { 0 }) };
    "TlsSetValue"(2) |c, a| Ok(if a[0] < 64 { write(teb(c, 0xe10) + a[0] * 4, a[1]); 1 } else { 0 });

    "InitializeCriticalSection"(1) |_, a| { put_bytes(a[0], &[0; 24]); write(a[0] + 4, -1i32); Ok(0) };
    "DeleteCriticalSection"(1) |_, _| Ok(0);
    "EnterCriticalSection"(1) enter_cs;
    "LeaveCriticalSection"(1) leave_cs;
    "InterlockedIncrement"(1) |_, a| Ok(atomic(a[0]).fetch_add(1, Ordering::SeqCst).wrapping_add(1) as u32);
    "InterlockedDecrement"(1) |_, a| Ok(atomic(a[0]).fetch_sub(1, Ordering::SeqCst).wrapping_sub(1) as u32);
    "InterlockedExchange"(2) |_, a| Ok(atomic(a[0]).swap(a[1] as i32, Ordering::SeqCst) as u32);
    "InterlockedCompareExchange"(3) |_, a| Ok(match atomic(a[0]).compare_exchange(a[2] as i32, a[1] as i32, Ordering::SeqCst, Ordering::SeqCst) { Ok(v) | Err(v) => v as u32 });

    "HeapCreate"(3) |_, _| Ok(0x00E0_0000);
    "HeapDestroy"(1) |_, _| Ok(1);
    "HeapAlloc"(3) |_, a| Ok(alloc(a[2], a[1] & 8 != 0));
    "HeapFree"(3) |_, a| Ok((a[2] == 0 || free(a[2])) as u32);
    "HeapReAlloc"(4) |_, a| Ok(if a[1] & 0x10 != 0 { 0 } else { realloc(a[2], a[3], a[1] & 8 != 0) });
    "HeapSize"(3) |_, a| Ok(heap_size(a[2]).unwrap_or(u32::MAX));
    "HeapValidate"(3) |_, _| Ok(1);
    "VirtualAlloc"(4) virtual_alloc;
    "GlobalAlloc"(2) |_, a| Ok(alloc(a[1], a[0] & 0x40 != 0));
    "GlobalLock"(1) |_, a| Ok(a[0]);
    "GlobalUnlock"(1) |_, _| Ok(1);
    "IsBadReadPtr"(2) |_, a| Ok(!readable(a[0], a[1]) as u32);
    "IsBadWritePtr"(2) |_, a| Ok(!readable(a[0], a[1]) as u32);
    "IsBadCodePtr"(1) |_, a| Ok(!readable(a[0], 1) as u32);

    // Not a Windows export: the handler of the dispatcher's own SEH frame. ExceptionContinueSearch.
    "SwatRecompNestedHandler"(0) |_, _| Ok(1);
    "RaiseException"(4) |c, a| { let v: Vec<u32> = (0..a[2].min(15)).map(|k| read(a[3] + k * 4)).collect(); crate::seh::raise(c, a[0], a[1], &v) };
    "RtlUnwind"(4) |c, a| crate::seh::unwind(c, a[0], a[2], a[3]);
    "SetUnhandledExceptionFilter"(1) |_, _| Ok(0);

    "GetSystemInfo"(1) |_, a| { let v = [0u32, 0x1000, 0x10000, 0x7ffe_ffff, 1, 1, 586, 0x10000, 6]; for (k, x) in v.into_iter().enumerate() { write(a[0] + k as u32 * 4, x); } Ok(0) };
    "OutputDebugStringA"(1) |_, a| { eprintln!("[debug] {}", cstr(a[0])); Ok(0) };
    "OutputDebugStringW"(1) |_, a| { eprintln!("[debug] {}", wstr(a[0])); Ok(0) };
    "IsProcessorFeaturePresent"(1) |_, _| Ok(0);

    "GetACP"(0) |_, _| Ok(1252);
    "GetOEMCP"(0) |_, _| Ok(437);
    "GetCPInfo"(2) |_, a| { put_bytes(a[1], &[0; 18]); write(a[1], 1u32); write(a[1] + 4, b'?'); Ok(1) };
    "IsValidCodePage"(1) |_, a| Ok(matches!(a[0], 1252 | 437 | 65001) as u32);
    "GetUserDefaultLCID"(0) |_, _| Ok(0x409);
    "GetThreadLocale"(0) |_, _| Ok(0x409);
    "MultiByteToWideChar"(6) mbtowc;
    "WideCharToMultiByte"(8) wctomb;
    "GetStringTypeW"(4) |_, a| { for k in 0..a[2] { write(a[3] + k * 2, if a[0] == 1 { ctype(read(a[1] + k * 2)) } else { 0 }); } Ok(1) };
    "GetStringTypeA"(5) |_, a| { for k in 0..a[3] { write(a[4] + k * 2, if a[1] == 1 { ctype(widen(read(a[2] + k))) } else { 0 }); } Ok(1) };
    "LCMapStringW"(6) |_, a| {
        let n = if a[3] == u32::MAX { wstr(a[2]).encode_utf16().count() as u32 + 1 } else { a[3] };
        if a[5] == 0 { return Ok(n); }
        if a[5] < n { return Ok(0); }
        for k in 0..n { write(a[4] + k * 2, map_case(read(a[2] + k * 2), a[1])); }
        Ok(n)
    };
    "LCMapStringA"(6) |_, a| {
        let n = if a[3] == u32::MAX { cstr(a[2]).chars().count() as u32 + 1 } else { a[3] };
        if a[5] == 0 { return Ok(n); }
        if a[5] < n { return Ok(0); }
        for k in 0..n { let b: u8 = read(a[2] + k); write(a[4] + k, narrow(map_case(widen(b), a[1])).unwrap_or(b)); }
        Ok(n)
    };
}
