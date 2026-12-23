//! Contract between recompiled code and the runtime.
//!
//! Guest addresses are host addresses: the runtime maps guest memory in the low
//! 4 GiB. A recompiled function takes `*mut Cpu` and returns the guest address
//! it returned to; callers compare that with the expected return address, and
//! call `Helper::Resolve` on mismatch (exceptions, longjmp).

/// Guest VA -> host code pointer, indexed by address. Sparse, 32 GiB of address space.
pub const DISPATCH_TABLE: u64 = 0x2000_0000_0000;

pub const EAX: usize = 0;
pub const ECX: usize = 1;
pub const EDX: usize = 2;
pub const EBX: usize = 3;
pub const ESP: usize = 4;
pub const EBP: usize = 5;
pub const ESI: usize = 6;
pub const EDI: usize = 7;

/// Recompiled code uses the System V convention on every system, so it is the same everywhere.
pub type HelperFn = unsafe extern "sysv64" fn(*mut Cpu, u32, u32, u32) -> u32;

#[repr(C)]
pub struct Cpu {
    pub r: [u32; 8],
    /// Target of the indirect call in progress.
    pub eip: u32,
    pub fs_base: u32,
    /// Direction flag: 0 or 1.
    pub df: u32,
    /// x87 stack top, 0..8.
    pub top: u32,
    /// x87 status word, condition bits only (C0..C3).
    pub fsw: u32,
    pub fcw: u32,
    pub mxcsr: u32,
    pub _pad: u32,
    pub st: [f64; 8],
    pub helpers: [Option<HelperFn>; 16],
}

#[repr(u32)]
#[derive(Clone, Copy, Debug)]
pub enum Helper {
    /// Indirect call to an address with no recompiled code (`cpu.eip`).
    HostCall = 0,
    /// (eip, expected, entry_esp) -> eip
    Resolve = 1,
    /// (instruction address)
    Unimplemented = 2,
    /// (op, address, _) -> op-specific
    Fpu = 3,
    /// (op, element size, rep kind) -> eflags
    Str = 4,
    Cpuid = 5,
    /// Sets edx:eax.
    Rdtsc = 6,
    /// (hook, esp): runs at the entry of a function matched by `HOOKS`; may edit its stack arguments.
    Hook = 7,
}

/// Functions of the game that the runtime adjusts, found by the bytes at their entry (None = any).
pub static HOOKS: [(&str, &[Option<u8>]); 1] = [
    // UGUIStyles::DrawText(canvas, state, x, y, w, h, alpha, justify, lines, ...)
    ("label drawing", &{
        const X: Option<u8> = None;
        const fn b(v: u8) -> Option<u8> { Some(v) }
        [b(0x55), b(0x8b), b(0xec), b(0x6a), b(0xff), b(0x68), X, X, X, X, b(0x64), b(0xa1), b(0), b(0), b(0), b(0), b(0x50),
         b(0x64), b(0x89), b(0x25), b(0), b(0), b(0), b(0), b(0x81), b(0xec), b(0x38), b(1), b(0), b(0),
         b(0x8b), b(0x45), b(0x28), b(0x8b), b(0x40), b(4), b(0x85), b(0xc0)]
    }),
];

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum FpuOp {
    Fistp16, Fistp32, Fistp64, Frndint, Fsin, Fcos, Fsincos, Fptan, Fpatan, Fyl2x, F2xm1,
    Fscale, Fprem, Fprem1, Fxam, Fnstenv, Fldenv, Fld80, Fstp80, Fninit,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StrOp { Movs, Stos, Cmps, Scas, Lods }

#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rep { None, Rep, Repne }

macro_rules! op_from_u32 {
    ($($t:ident $last:ident),*) => {$(impl $t {
        pub fn from_u32(v: u32) -> Self {
            assert!(v <= $t::$last as u32);
            // SAFETY: fieldless repr(u32) enum with contiguous discriminants, range checked.
            unsafe { std::mem::transmute(v) }
        }
    })*};
}
op_from_u32!(FpuOp Fninit, StrOp Lods, Rep Repne);

pub const CF: u32 = 1;
pub const PF: u32 = 4;
pub const ZF: u32 = 0x40;
pub const SF: u32 = 0x80;
pub const OF: u32 = 0x800;

/// Recompiled module file: this header, `count` pairs of (guest VA, offset in the code) as u32, then,
/// from a multiple of `CODE_ALIGN`, `size` bytes of position independent code. All numbers little endian.
pub const CODE_MAGIC: [u8; 8] = *b"SWATRC01";
pub const CODE_ALIGN: usize = 0x10000;
#[repr(C)]
#[derive(Clone, Copy)]
pub struct CodeHeader {
    pub magic: [u8; 8],
    pub count: u32,
    /// Offset in the code of `recomp_enter(cpu, host code) -> eip`.
    pub enter: u32,
    pub size: u64,
}
/// Where the code starts in a file with `count` functions.
pub fn code_start(count: usize) -> usize { (std::mem::size_of::<CodeHeader>() + count * 8).next_multiple_of(CODE_ALIGN) }
/// File name of a recompiled module.
pub fn code_file(module: &str) -> String { format!("{module}.code") }
