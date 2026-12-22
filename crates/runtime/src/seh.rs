//! Win32 structured exception dispatch over the guest's fs:[0] chain.
use crate::guest::*;
use abi::*;

const UNWINDING: u32 = 2;
const EXIT_UNWIND: u32 = 4;
const END: u32 = 0xffff_ffff;

/// EXCEPTION_RECORD is 80 bytes, CONTEXT 0x2cc.
fn with_record(c: &mut Cpu, code: u32, flags: u32, args: &[u32], f: impl FnOnce(&mut Cpu, u32, u32) -> HostResult) -> HostResult {
    let saved = c.r;
    let ctx = (saved[ESP] - 0x2cc - 80) & !15;
    let rec = ctx + 0x2cc;
    unsafe { std::ptr::write_bytes(ctx as usize as *mut u8, 0, 0x2cc + 80) };
    write(rec, code);
    write(rec + 4, flags);
    write(rec + 12, read::<u32>(saved[ESP])); // raise site
    write(rec + 16, args.len() as u32);
    for (k, a) in args.iter().enumerate() { write(rec + 20 + k as u32 * 4, *a); }
    write(ctx, 0x10007u32);
    for (off, n) in [(0x9c, EDI), (0xa0, ESI), (0xa4, EBX), (0xa8, EDX), (0xac, ECX), (0xb0, EAX), (0xb4, EBP), (0xc4, ESP)] {
        write(ctx + off, saved[n]);
    }
    write(ctx + 0xb8, read::<u32>(saved[ESP]));
    c.r[ESP] = ctx - 64;
    let r = f(c, rec, ctx)?;
    c.r = saved;
    Ok(r)
}

/// Calls a frame handler the way Windows does: with a frame of the dispatcher's own at the
/// head of the chain. The C++ runtime relinks that frame when it enters a catch block, so
/// without it the catching frame would end up pointing at itself.
fn run_handler(c: &mut Cpu, rec: u32, frame: u32, ctx: u32) -> HostResult {
    let (own, disp) = (ctx - 32, ctx - 16);
    let head: u32 = read(c.fs_base);
    write(own, head);
    write(own + 4, crate::loader::host_proc("kernel32.dll", "SwatRecompNestedHandler"));
    write(c.fs_base, own);
    let r = call(c, read(frame + 4), &[rec, frame, ctx, disp])?;
    write(c.fs_base, head);
    Ok(r)
}

/// SWAT4_THROWS=<n>: describes the first n exceptions.
fn log(c: &Cpu, code: u32, args: &[u32]) {
    use std::sync::{atomic::{AtomicU32, Ordering}, OnceLock};
    static MAX: OnceLock<u32> = OnceLock::new();
    static COUNT: AtomicU32 = AtomicU32::new(0);
    if COUNT.fetch_add(1, Ordering::Relaxed) >= *MAX.get_or_init(|| std::env::var("SWAT4_THROWS").ok().and_then(|n| n.parse().ok()).unwrap_or(0)) { return; }
    let mut what = String::new();
    if code == 0xE06D_7363 && args.len() == 3 && args[2] != 0 {
        // ThrowInfo -> CatchableTypeArray -> first CatchableType -> TypeDescriptor name
        let first: u32 = read(read::<u32>(args[2] + 12) + 4);
        let name = cstr(read::<u32>(first + 4) + 8);
        what = format!("{name} object {:08x}", read::<u32>(args[1]));
        if name.contains("PAG") || name.contains("PBG") || name == "._W" { what += &format!(" {:?}", wstr(read(args[1]))); }
    }
    eprintln!("[throw {code:08x} {what} esp={:08x}]", c.r[ESP]);
    let mut frame: u32 = read(c.fs_base);
    for _ in 0..12 {
        if frame == END { break; }
        eprintln!("    frame {frame:08x} state {:x} handler {}", read::<u32>(frame + 8), crate::loader::describe(read(frame + 4)));
        frame = read(frame);
    }
    for k in 0..200 {
        let v: u32 = read(c.r[ESP] + k * 4);
        let d = crate::loader::describe(v);
        if d.contains('+') && !d.starts_with("msvcr71") { eprintln!("      {d}"); }
    }
}

pub fn raise(c: &mut Cpu, code: u32, flags: u32, args: &[u32]) -> HostResult {
    log(c, code, args);
    with_record(c, code, flags & 1, args, |c, rec, ctx| {
        let mut frame: u32 = read(c.fs_base);
        while frame != END {
            match run_handler(c, rec, frame, ctx)? {
                0 => return Ok(0), // ExceptionContinueExecution
                1 => {}
                d => crate::helpers::die(c, &format!("exception {code:#x}: handler returned disposition {d}")),
            }
            frame = read(frame);
        }
        crate::helpers::die(c, &format!("unhandled guest exception {code:#x} {:x?}", bytes(rec + 20, 16)))
    })
}

/// RtlUnwind: runs termination handlers up to `target`, then returns to its caller.
pub fn unwind(c: &mut Cpu, target: u32, record: u32, value: u32) -> HostResult {
    let flags = UNWINDING | if target == 0 { EXIT_UNWIND } else { 0 };
    with_record(c, 0xC000_0027, flags, &[], |c, own, ctx| {
        let rec = if record != 0 { write(record + 4, read::<u32>(record + 4) | flags); record } else { own };
        let mut frame: u32 = read(c.fs_base);
        while frame != END && frame != target {
            run_handler(c, rec, frame, ctx)?;
            frame = read(frame);
            write(c.fs_base, frame);
        }
        Ok(value)
    })
}
