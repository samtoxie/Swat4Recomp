//! Guest memory, heap, threads and calls into recompiled code.
use crate::os;
use abi::*;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

/// Exception resumption passing through host frames; carries the guest address to resume.
pub struct Unwind(pub u32);
pub type HostResult = Result<u32, Unwind>;

pub type EnterFn = unsafe extern "sysv64" fn(*mut Cpu, *const u8) -> u32;
pub static ENTER: OnceLock<EnterFn> = OnceLock::new();

/// Return address used for calls made by the runtime. Never mapped.
const HOST_RETURN: u32 = 0xEFFF_FFF0;

pub fn read<T: Copy>(a: u32) -> T { unsafe { (a as usize as *const T).read_unaligned() } }
pub fn write<T: Copy>(a: u32, v: T) { unsafe { (a as usize as *mut T).write_unaligned(v) } }
pub fn bytes<'a>(a: u32, n: u32) -> &'a [u8] {
    if n == 0 { return &[]; }
    unsafe { std::slice::from_raw_parts(a as usize as *const u8, n as usize) }
}
pub fn put_bytes(a: u32, b: &[u8]) { unsafe { std::ptr::copy(b.as_ptr(), a as usize as *mut u8, b.len()) } }
pub fn cstr(a: u32) -> String {
    let n = (0..).find(|&k| read::<u8>(a + k) == 0).unwrap();
    bytes(a, n).iter().map(|&c| c as char).collect()
}
pub fn wstr(a: u32) -> String {
    let v: Vec<u16> = (0..).map(|k| read::<u16>(a + k * 2)).take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&v)
}

/// Maps zeroed guest memory; `at` of 0 lets the runtime choose.
pub fn map(at: u32, size: u32) -> Option<u32> { if at == 0 { os::map_low(size, false) } else { os::map_at(at as u64, size as u64).then_some(at) } }
/// Like `map`, with the 64 KiB alignment VirtualAlloc guarantees.
pub fn map_aligned(size: u32) -> Option<u32> { os::map_low(size, true) }

// ---- heap: power-of-two-ish size classes with a host-side size table ----
#[derive(Default)]
struct Heap { free: BTreeMap<u32, Vec<u32>>, live: HashMap<u32, (u32, u32)>, bump: u32, end: u32 }
static HEAP: Mutex<Option<Heap>> = Mutex::new(None);

pub fn alloc(size: u32, zero: bool) -> u32 {
    let mut g = HEAP.lock().unwrap();
    let h = g.get_or_insert_with(Heap::default);
    let Some(class) = size.max(16).checked_next_power_of_two() else { return 0 };
    // Quarter steps keep waste under 25% for larger blocks.
    let class = if class >= 256 { (class / 8 * 5..=class).step_by((class / 8) as usize).find(|&c| c >= size).unwrap_or(class) } else { class };
    let class = (class + 15) & !15;
    let p = if class >= 1 << 20 {
        match map(0, class) { Some(p) => p, None => return 0 }
    } else if let Some(p) = h.free.get_mut(&class).and_then(Vec::pop) { p } else {
        if h.end - h.bump < class {
            match map(0, 16 << 20) { Some(p) => { h.bump = p; h.end = p + (16 << 20); } None => return 0 }
        }
        h.bump += class;
        h.bump - class
    };
    h.live.insert(p, (size, class));
    drop(g);
    if zero { unsafe { std::ptr::write_bytes(p as usize as *mut u8, 0, size as usize) } }
    p
}
pub fn heap_size(p: u32) -> Option<u32> { HEAP.lock().unwrap().as_ref()?.live.get(&p).map(|x| x.0) }
pub fn free(p: u32) -> bool {
    let mut g = HEAP.lock().unwrap();
    let Some(h) = g.as_mut() else { return false };
    let Some((_, class)) = h.live.remove(&p) else { return false };
    if class >= 1 << 20 { os::unmap(p, class); } else { h.free.entry(class).or_default().push(p); }
    true
}
pub fn realloc(p: u32, size: u32, zero: bool) -> u32 {
    let Some(old) = heap_size(p) else { return 0 };
    let n = alloc(size, zero);
    if n != 0 { put_bytes(n, bytes(p, old.min(size))); free(p); }
    n
}

// ---- threads ----
static NEXT_TID: AtomicU32 = AtomicU32::new(0x100);
pub const STACK: u32 = 4 << 20;

pub fn new_cpu() -> Box<Cpu> {
    let base = map(0, STACK).expect("guest stack");
    let teb = map(0, 0x2000).expect("TEB");
    let top = base + STACK;
    write::<u32>(teb, 0xffff_ffff); // no SEH handlers yet
    write::<u32>(teb + 4, top);
    write::<u32>(teb + 8, base);
    write::<u32>(teb + 0x18, teb);
    write::<u32>(teb + 0x20, std::process::id());
    write::<u32>(teb + 0x24, NEXT_TID.fetch_add(4, Ordering::Relaxed));
    let mut c = Box::new(Cpu {
        r: [0; 8], eip: 0, fs_base: teb, df: 0, top: 0, fsw: 0, fcw: 0x27f, mxcsr: 0x1f80, _pad: 0,
        st: [0.0; 8], helpers: [None; 16],
    });
    c.r[ESP] = top - 64;
    crate::helpers::install(&mut c);
    c
}

/// Unmaps a finished thread's stack and TEB.
pub fn release_cpu(c: &Cpu) {
    let base: u32 = read(c.fs_base + 8);
    os::unmap(base, STACK);
    os::unmap(c.fs_base, 0x2000);
}

pub fn host_code(va: u32) -> *const u8 {
    unsafe { *((DISPATCH_TABLE + va as u64 * 8) as *const *const u8) }
}

/// Runs guest code at `va` until it returns somewhere.
pub fn enter(c: &mut Cpu, va: u32) -> u32 {
    let f = host_code(va);
    if f.is_null() {
        c.eip = va;
        return unsafe { crate::helpers::host_call(c, 0, 0, 0) };
    }
    unsafe { ENTER.get().expect("no recompiled module loaded")(c, f) }
}

/// Calls a guest function (stdcall or cdecl) from the host.
pub fn call(c: &mut Cpu, va: u32, args: &[u32]) -> HostResult {
    let esp = c.r[ESP];
    let mut sp = esp;
    for a in args.iter().rev() { sp -= 4; write(sp, *a); }
    sp -= 4;
    write(sp, HOST_RETURN);
    c.r[ESP] = sp;
    let mut eip = enter(c, va);
    while eip != HOST_RETURN {
        if c.r[ESP] >= esp { return Err(Unwind(eip)); }
        eip = enter(c, eip);
    }
    c.r[ESP] = esp;
    Ok(c.r[EAX])
}
