//! Operations recompiled code delegates to the runtime.
use crate::guest::*;
use abi::*;

pub fn install(c: &mut Cpu) {
    let t: [(Helper, HelperFn); 8] = [
        (Helper::HostCall, host_call), (Helper::Resolve, resolve), (Helper::Unimplemented, unimplemented),
        (Helper::Fpu, fpu), (Helper::Str, string), (Helper::Cpuid, cpuid), (Helper::Rdtsc, rdtsc),
        (Helper::Hook, hook),
    ];
    for (k, f) in t { c.helpers[k as usize] = Some(f); }
}

/// Label drawing centres each line in its box and skips it when the font is taller than the box.
/// Menus are laid out for 4:3, so on wide screens that hides tab and button names. Give single
/// lines half a box of room above and below: the centre, and so the text, stays where it was.
/// SWAT4_LABEL_FIX=0 restores the original behaviour.
unsafe extern "sysv64" fn hook(_: *mut Cpu, _: u32, esp: u32, _: u32) -> u32 {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("SWAT4_LABEL_FIX").map_or(true, |v| v != "0")) { return 0; }
    let arg = |n: u32| esp + n * 4;
    let (lines, top_aligned): (u32, u32) = (read(read::<u32>(arg(9)) + 4), read(arg(12)));
    if lines == 1 && top_aligned == 0 {
        // The game rounds both; do it first so the centre does not shift.
        let (y, h) = (read::<f32>(arg(4)).round_ties_even(), read::<f32>(arg(6)).round_ties_even());
        let room = (h / 2.0).floor().max(0.0);
        write(arg(4), y - room);
        write(arg(6), h + 2.0 * room);
    }
    0
}

const RECENT: usize = 32;
thread_local! { static CALLS: std::cell::Cell<([[u32; 5]; RECENT], usize)> = const { std::cell::Cell::new(([[0; 5]; RECENT], 0)) }; }
/// Remembers this thread's latest host calls for the crash report.
fn record(va: u32, sp: u32) {
    CALLS.with(|c| {
        // SAFETY: thread local, and nothing else touches it during this write.
        let (ring, n) = unsafe { &mut *c.as_ptr() };
        ring[*n % RECENT] = [va, read(sp), read(sp + 4), read(sp + 8), read(sp + 12)];
        *n += 1;
    });
}
fn recent() {
    let (ring, n) = CALLS.get();
    eprintln!("  latest host calls, newest first:");
    for k in 1..=n.min(RECENT) {
        let [va, ret, a, b, d] = ring[(n - k) % RECENT];
        eprintln!("    {} ({a:x}, {b:x}, {d:x}) from {}", crate::d3d9::name(va).unwrap_or_else(|| crate::loader::describe(va)), crate::loader::describe(ret));
    }
}
pub fn dump(c: &Cpu) {
    recent();
    let r = &c.r;
    eprintln!("  eax={:08x} ecx={:08x} edx={:08x} ebx={:08x}\n  esp={:08x} ebp={:08x} esi={:08x} edi={:08x}",
        r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]);
    // Return addresses still on the guest stack.
    let top: u32 = read(c.fs_base + 4);
    let mut shown = 0;
    let mut sp = r[ESP] & !3;
    while sp < top && sp > 0x10000 && shown < 24 {
        let v: u32 = read(sp);
        if crate::loader::is_code(v) { eprintln!("  [{sp:08x}] {}", crate::loader::describe(v)); shown += 1; }
        sp += 4;
    }
}
/// Lets the guest CRT write out buffered files (the engine log) before we stop.
pub fn flush_guest() {
    static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if ONCE.swap(true, std::sync::atomic::Ordering::SeqCst) { return; }
    let Some(f) = crate::loader::guest_export("msvcr71.dll", "fflush") else { return };
    // A stuck CRT lock must not keep a failed process alive.
    crate::os::exit_after(3);
    // A fresh context: the failing thread's state is evidence, not a place to run code.
    let _ = call(&mut new_cpu(), f, &[0]);
}
pub fn die(c: &Cpu, what: &str) -> ! {
    eprintln!("\nfatal: {what}");
    dump(c);
    flush_guest();
    std::process::exit(70)
}

pub unsafe extern "sysv64" fn host_call(c: *mut Cpu, _: u32, _: u32, _: u32) -> u32 {
    let c = &mut *c;
    let va = c.eip;
    record(va, c.r[ESP]);
    if va >= crate::input::COM_BASE { return crate::input::dispatch(c, va); }
    if va >= crate::d3d9::COM_BASE { return crate::d3d9::dispatch(c, va); }
    let Some(imp) = crate::loader::host_import(va) else {
        die(c, &format!("call to {} which has no recompiled code", crate::loader::describe(va)));
    };
    let Some(f) = imp.func else { die(c, &format!("unimplemented import {}!{}", imp.dll, imp.name)); };
    let sp = c.r[ESP];
    let args = std::slice::from_raw_parts((sp + 4) as usize as *const u32, imp.nargs as usize);
    if crate::loader::tracing() { eprintln!("[{}!{} {:x?}]", imp.dll, imp.name, args); }
    match f(c, args) {
        Ok(v) => {
            c.r[EAX] = v;
            c.r[ESP] = sp + 4 + imp.nargs * 4;
            read(sp)
        }
        Err(Unwind(eip)) => eip,
    }
}

unsafe extern "sysv64" fn resolve(c: *mut Cpu, mut eip: u32, expected: u32, entry_esp: u32) -> u32 {
    let c = &mut *c;
    // The guest frame that owns the current stack pointer runs the continuation.
    while eip != expected && c.r[ESP] < entry_esp { eip = enter(c, eip); }
    eip
}

unsafe extern "sysv64" fn unimplemented(c: *mut Cpu, at: u32, _: u32, _: u32) -> u32 {
    let b = bytes(at, 8);
    die(&*c, &format!("untranslated instruction at {} bytes {b:02x?}", crate::loader::describe(at)))
}

unsafe extern "sysv64" fn cpuid(c: *mut Cpu, _: u32, _: u32, _: u32) -> u32 {
    let c = &mut *c;
    // A Pentium-class CPU without MMX/SSE/3DNow!: the game then uses its x87 paths.
    let (a, b, cx, d) = match c.r[EAX] {
        0 => (1, u32::from_le_bytes(*b"Genu"), u32::from_le_bytes(*b"ntel"), u32::from_le_bytes(*b"ineI")),
        1 => (0x633, 0, 0, 1 | 1 << 4 | 1 << 8),
        _ => (0, 0, 0, 0),
    };
    c.r[EAX] = a; c.r[EBX] = b; c.r[ECX] = cx; c.r[EDX] = d;
    0
}
unsafe extern "sysv64" fn rdtsc(c: *mut Cpu, _: u32, _: u32, _: u32) -> u32 {
    let t = std::arch::x86_64::_rdtsc();
    (*c).r[EAX] = t as u32;
    (*c).r[EDX] = (t >> 32) as u32;
    0
}

unsafe extern "sysv64" fn string(c: *mut Cpu, op: u32, size: u32, rep: u32) -> u32 {
    let c = &mut *c;
    let (op, rep) = (StrOp::from_u32(op), Rep::from_u32(rep));
    let mut flags = c.eip;
    let step = if c.df != 0 { size.wrapping_neg() } else { size };
    let mut n = if rep == Rep::None { 1 } else { c.r[ECX] };
    let get = |a: u32| -> u32 { match size { 1 => read::<u8>(a) as u32, 2 => read::<u16>(a) as u32, _ => read(a) } };
    let put = |a: u32, v: u32| match size { 1 => write(a, v as u8), 2 => write(a, v as u16), _ => write(a, v) };
    let mask = if size == 4 { !0 } else { (1u32 << (size * 8)) - 1 };
    let (si, di) = (c.r[ESI], c.r[EDI]);
    if n > 0 && c.df == 0 && op == StrOp::Movs && (di <= si || di - si >= n * size) {
        std::ptr::copy(si as usize as *const u8, di as usize as *mut u8, (n * size) as usize);
        c.r[ESI] = si + n * size; c.r[EDI] = di + n * size;
        if rep != Rep::None { c.r[ECX] = 0; }
        return flags;
    }
    while n > 0 {
        let (s, d) = (c.r[ESI], c.r[EDI]);
        let mut cmp = None;
        match op {
            StrOp::Movs => put(d, get(s)),
            StrOp::Stos => put(d, c.r[EAX]),
            StrOp::Lods => c.r[EAX] = (c.r[EAX] & !mask) | get(s),
            StrOp::Cmps => cmp = Some((get(s), get(d))),
            StrOp::Scas => cmp = Some((c.r[EAX] & mask, get(d))),
        }
        if matches!(op, StrOp::Movs | StrOp::Lods | StrOp::Cmps) { c.r[ESI] = s.wrapping_add(step); }
        if op != StrOp::Lods { c.r[EDI] = d.wrapping_add(step); }
        n -= 1;
        if let Some((a, b)) = cmp {
            let r = a.wrapping_sub(b) & mask;
            let sign = mask ^ (mask >> 1);
            flags = if a < b { CF } else { 0 } | if r == 0 { ZF } else { 0 } | if r & sign != 0 { SF } else { 0 }
                | if (a ^ b) & (a ^ r) & sign != 0 { OF } else { 0 } | if (r as u8).count_ones() % 2 == 0 { PF } else { 0 };
            if (rep == Rep::Rep && a != b) || (rep == Rep::Repne && a == b) { break; }
        }
    }
    if rep != Rep::None { c.r[ECX] = n; }
    flags
}

fn round(v: f64, fcw: u32) -> f64 {
    match fcw >> 10 & 3 { 0 => v.round_ties_even(), 1 => v.floor(), 2 => v.ceil(), _ => v.trunc() }
}
fn from_f80(b: &[u8]) -> f64 {
    let m = u64::from_le_bytes(b[..8].try_into().unwrap());
    let se = u16::from_le_bytes([b[8], b[9]]);
    let e = (se & 0x7fff) as i32;
    let v = if e == 0x7fff { if m << 1 == 0 { f64::INFINITY } else { f64::NAN } } else { scale(m as f64, e - 16383 - 63) };
    if se & 0x8000 != 0 { -v } else { v }
}
fn to_f80(v: f64) -> [u8; 10] {
    let b = v.to_bits();
    let sign = ((b >> 63) as u16) << 15;
    let (e, f) = ((b >> 52 & 0x7ff) as i32, b & ((1 << 52) - 1));
    let (e, m) = match (e, f) {
        (0, 0) => (0, 0),
        (0, _) => { let z = f.leading_zeros(); (16383 - 1022 - (z as i32 - 11), f << z) }
        (0x7ff, _) => (0x7fff, 1 << 63 | f << 11),
        _ => (e - 1023 + 16383, 1 << 63 | f << 11),
    };
    let mut o = [0; 10];
    o[..8].copy_from_slice(&m.to_le_bytes());
    o[8..].copy_from_slice(&(e as u16 | sign).to_le_bytes());
    o
}
fn scale(mut v: f64, mut n: i32) -> f64 {
    while n > 1000 && v != 0.0 && v.is_finite() { v *= 2f64.powi(1000); n -= 1000; }
    while n < -1000 && v != 0.0 { v *= 2f64.powi(-1000); n += 1000; }
    v * 2f64.powi(n)
}

unsafe extern "sysv64" fn fpu(c: *mut Cpu, op: u32, addr: u32, _: u32) -> u32 {
    let c = &mut *c;
    const C0: u32 = 0x100; const C1: u32 = 0x200; const C2: u32 = 0x400; const C3: u32 = 0x4000;
    let top = c.top as usize;
    let (s0, s1) = (top, (top + 1) & 7);
    let x = c.st[s0];
    let push = |c: &mut Cpu, v: f64| { c.top = (c.top + 7) & 7; c.st[c.top as usize] = v; };
    match FpuOp::from_u32(op) {
        FpuOp::Fistp16 => { let v = round(x, c.fcw); write(addr, if v >= -32768.0 && v < 32768.0 { v as i16 } else { i16::MIN }); }
        FpuOp::Fistp32 => { let v = round(x, c.fcw); write(addr, if v >= -2147483648.0 && v < 2147483648.0 { v as i32 } else { i32::MIN }); }
        FpuOp::Fistp64 => { let v = round(x, c.fcw); write(addr, if v.abs() < 9223372036854775808.0 { v as i64 } else { i64::MIN }); }
        FpuOp::Frndint => c.st[s0] = round(x, c.fcw),
        FpuOp::Fsin => { c.st[s0] = x.sin(); c.fsw &= !C2; }
        FpuOp::Fcos => { c.st[s0] = x.cos(); c.fsw &= !C2; }
        FpuOp::Fsincos => { c.st[s0] = x.sin(); push(c, x.cos()); c.fsw &= !C2; }
        FpuOp::Fptan => { c.st[s0] = x.tan(); push(c, 1.0); c.fsw &= !C2; }
        FpuOp::Fpatan => { c.st[s1] = c.st[s1].atan2(x); c.top = s1 as u32; }
        FpuOp::Fyl2x => { c.st[s1] *= x.log2(); c.top = s1 as u32; }
        FpuOp::F2xm1 => c.st[s0] = (x * std::f64::consts::LN_2).exp_m1(),
        FpuOp::Fscale => c.st[s0] = scale(x, c.st[s1].trunc().clamp(-40000.0, 40000.0) as i32),
        FpuOp::Fprem | FpuOp::Fprem1 => {
            let y = c.st[s1];
            let q = if op == FpuOp::Fprem as u32 { c.st[s0] = x % y; (x / y).trunc() } else { let q = (x / y).round_ties_even(); c.st[s0] = x - q * y; q };
            let q = (q.abs() % 8.0) as u32;
            c.fsw = if q & 4 != 0 { C0 } else { 0 } | if q & 2 != 0 { C3 } else { 0 } | if q & 1 != 0 { C1 } else { 0 };
        }
        FpuOp::Fxam => {
            use std::num::FpCategory::*;
            c.fsw = match x.classify() { Nan => C0, Infinite => C0 | C2, Zero => C3, Subnormal => C2 | C3, Normal => C2 }
                | if x.is_sign_negative() { C1 } else { 0 };
        }
        FpuOp::Fnstenv => {
            let env = [c.fcw | 0xffff_0000, c.fsw | c.top << 11 | 0xffff_0000, 0xffff_ffff, 0, 0, 0, 0xffff_0000];
            for (k, v) in env.into_iter().enumerate() { write(addr + k as u32 * 4, v); }
        }
        FpuOp::Fldenv => {
            c.fcw = read::<u16>(addr) as u32;
            let sw = read::<u16>(addr + 4) as u32;
            c.fsw = sw & (C0 | C1 | C2 | C3);
            c.top = sw >> 11 & 7;
        }
        FpuOp::Fld80 => push(c, from_f80(bytes(addr, 10))),
        FpuOp::Fstp80 => { put_bytes(addr, &to_f80(x)); c.top = s1 as u32; }
        FpuOp::Fninit => { c.fcw = 0x37f; c.fsw = 0; c.top = 0; }
    }
    0
}
