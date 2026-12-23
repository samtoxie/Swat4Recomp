//! Lifts one guest function (everything reachable from an entry without a call)
//! from x86 to Cranelift IR.

use crate::analysis::{branch_target, Analysis};
use abi::*;
use cranelift_codegen::ir::condcodes::{FloatCC, IntCC};
use cranelift_codegen::ir::{types::*, *};
use cranelift_codegen::isa::{CallConv, TargetFrontendConfig};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use iced_x86::{Code, ConditionCode, FlowControl, Instruction, Mnemonic as M, OpKind, Register, RflagsBits as F};
use pe::Image;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::mem::offset_of;

/// Name index of the per-module "no recompiled code here" thunk; function N is index N + 1.
pub const HOST_THUNK: u32 = 0;

pub fn guest_sig() -> Signature {
    let mut s = Signature::new(CallConv::Tail);
    s.params.push(AbiParam::new(I64));
    s.returns.push(AbiParam::new(I32));
    s
}
pub fn helper_sig() -> Signature {
    let mut s = Signature::new(CallConv::SystemV);
    s.params.push(AbiParam::new(I64));
    s.params.extend([AbiParam::new(I32); 3]);
    s.returns.push(AbiParam::new(I32));
    s
}
pub fn helper_off(h: Helper) -> i32 {
    (offset_of!(Cpu, helpers) + h as usize * 8) as i32
}

const STATE: MemFlagsData = MemFlagsData::trusted();
const GUEST: MemFlagsData = MemFlagsData::new().with_notrap();
const FLAGS: [u32; 5] = [F::CF, F::PF, F::ZF, F::SF, F::OF];

/// Index in `HOOKS` of the function at `entry`.
pub fn hook(img: &Image, entry: u32) -> Option<usize> {
    let code = img.mem.get(entry as usize..)?;
    HOOKS.iter().position(|(_, p)| code.len() >= p.len() && p.iter().zip(code).all(|(p, c)| p.is_none_or(|p| p == *c)))
}

fn flag_reads(i: &Instruction) -> u32 { i.rflags_read() }
fn flag_kills(i: &Instruction) -> u32 {
    if matches!(i.flow_control(), FlowControl::Call | FlowControl::IndirectCall) { return !0; }
    let by_cl = matches!(i.mnemonic(), M::Shl | M::Sal | M::Shr | M::Sar | M::Rol | M::Ror | M::Rcl | M::Rcr | M::Shld | M::Shrd)
        && i.op_kind(i.op_count() - 1) == OpKind::Register;
    // Count of zero leaves flags alone.
    if by_cl || i.has_rep_prefix() || i.has_repne_prefix() { 0 } else { i.rflags_modified() }
}

struct Body {
    insns: BTreeMap<u32, Instruction>,
    leaders: BTreeSet<u32>,
    live_out: HashMap<u32, u32>,
}

fn collect(img: &Image, a: &Analysis, entry: u32) -> Body {
    let mut insns = BTreeMap::new();
    let mut leaders = BTreeSet::from([entry]);
    let mut succ: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut work = vec![entry];
    let foreign = |r: u32| r != entry && a.entries.contains(&r);
    while let Some(start) = work.pop() {
        let mut r = start;
        while !insns.contains_key(&r) && !foreign(r) {
            let Some(i) = a.insns.get(&r) else { break };
            insns.insert(r, *i);
            let next = r + i.len() as u32;
            let mut s = vec![];
            let mut falls = false;
            match i.flow_control() {
                FlowControl::ConditionalBranch => {
                    let t = branch_target(i).unwrap().wrapping_sub(img.base);
                    leaders.insert(t);
                    leaders.insert(next);
                    work.push(t);
                    s = vec![t, next];
                    falls = true;
                }
                FlowControl::UnconditionalBranch => {
                    let t = branch_target(i).unwrap().wrapping_sub(img.base);
                    leaders.insert(t);
                    work.push(t);
                    s.push(t);
                }
                FlowControl::IndirectBranch => {
                    if let Some((_, t)) = a.tables.get(&r) {
                        leaders.extend(t);
                        work.extend(t);
                        s.extend(t);
                    }
                }
                FlowControl::Return => {}
                _ => { s.push(next); falls = true; }
            }
            succ.insert(r, s);
            if !falls { break; }
            r = next;
        }
        leaders.insert(start);
    }
    // Backward flag liveness; flags are dead across calls and function boundaries.
    let mut live_in: HashMap<u32, u32> = HashMap::new();
    let mut live_out: HashMap<u32, u32> = HashMap::new();
    let mut changed = true;
    while changed {
        changed = false;
        for (&r, i) in insns.iter().rev() {
            let out = succ[&r].iter().fold(0, |m, s| m | live_in.get(s).copied().unwrap_or(0));
            let inn = flag_reads(i) | (out & !flag_kills(i));
            live_out.insert(r, out);
            if live_in.insert(r, inn) != Some(inn) { changed = true; }
        }
    }
    Body { insns, leaders, live_out }
}

#[derive(Clone, Copy)]
enum Place { Reg(Register), Mem(Value, Type) }

struct Lifter<'a, 'b> {
    b: FunctionBuilder<'b>,
    img: &'a Image,
    a: &'a Analysis,
    ids: &'a HashMap<u32, u32>,
    entry: u32,
    cpu: Value,
    regs: [Option<Variable>; 8],
    flags: [Variable; 5],
    fpu: Option<(Variable, Variable)>,
    entry_esp: Value,
    blocks: BTreeMap<u32, Block>,
    exits: BTreeMap<u32, Block>,
    refs: HashMap<u32, FuncRef>,
    gsig: SigRef,
    hsig: SigRef,
    live: u32,
    unimplemented: &'a mut Vec<(M, u32)>,
}

fn reg_slot(r: Register) -> Option<(usize, Type, bool)> {
    let n = r as u32;
    let within = |base: Register| n.wrapping_sub(base as u32);
    if within(Register::EAX) < 8 { return Some((within(Register::EAX) as usize, I32, false)); }
    if within(Register::AX) < 8 { return Some((within(Register::AX) as usize, I16, false)); }
    if within(Register::AL) < 4 { return Some((within(Register::AL) as usize, I8, false)); }
    if within(Register::AH) < 4 { return Some((within(Register::AH) as usize, I8, true)); }
    None
}
fn st_index(r: Register) -> i64 { (r as i64) - (Register::ST0 as i64) }

/// Marks an instruction this lifter has no translation for.
struct Unsupported;
type Done = Result<bool, Unsupported>;
/// Block continues / block was terminated.
const NEXT: Done = Ok(false);
const END: Done = Ok(true);

pub fn lift(
    img: &Image, a: &Analysis, ids: &HashMap<u32, u32>, entry: u32,
    func: &mut Function, fctx: &mut FunctionBuilderContext, unimplemented: &mut Vec<(M, u32)>, cfg: TargetFrontendConfig,
) {
    let body = collect(img, a, entry);
    func.signature = guest_sig();
    let mut b = FunctionBuilder::new(func, fctx);
    let first = b.create_block();
    b.append_block_params_for_function_params(first);
    b.switch_to_block(first);
    let cpu = b.block_params(first)[0];

    let mut used = [false; 8];
    used[ESP] = true;
    let mut uses_fpu = false;
    for i in body.insns.values() {
        for k in 0..i.op_count() {
            if i.op_kind(k) == OpKind::Register {
                if let Some((n, ..)) = reg_slot(i.op_register(k)) { used[n] = true; }
            }
        }
        for r in [i.memory_base(), i.memory_index()] {
            if let Some((n, ..)) = reg_slot(r) { used[n] = true; }
        }
        let extra: &[usize] = match i.mnemonic() {
            M::Mul | M::Imul | M::Div | M::Idiv | M::Cdq | M::Cwd | M::Cwde | M::Cbw | M::Rdtsc | M::Fnstsw
            | M::Cmpxchg | M::Sahf | M::Lahf => &[EAX, EDX],
            M::Cpuid => &[EAX, EBX, ECX, EDX],
            M::Leave => &[EBP],
            M::Pushad | M::Popad => &[0, 1, 2, 3, 4, 5, 6, 7],
            M::Loop | M::Loope | M::Loopne | M::Jecxz => &[ECX],
            M::Xlatb => &[EAX, EBX],
            _ if i.is_string_instruction() => &[EAX, ECX, ESI, EDI],
            _ => &[],
        };
        for &n in extra { used[n] = true; }
        uses_fpu |= format!("{:?}", i.mnemonic()).starts_with('F') && i.mnemonic() != M::Femms;
    }
    let regs: [Option<Variable>; 8] = std::array::from_fn(|n| used[n].then(|| b.declare_var(I32)));
    let flags = std::array::from_fn(|_| b.declare_var(I8));
    let zero = b.ins().iconst(I8, 0);
    for f in flags { b.def_var(f, zero); }
    let fpu = uses_fpu.then(|| (b.declare_var(I32), b.declare_var(I32)));
    let gsig = b.import_signature(guest_sig());
    let hsig = b.import_signature(helper_sig());
    let mut blocks = BTreeMap::new();
    for &l in &body.leaders {
        if body.insns.contains_key(&l) { blocks.insert(l, b.create_block()); }
    }
    let mut l = Lifter {
        b, img, a, ids, entry, cpu, regs, flags, fpu, entry_esp: cpu, blocks, exits: BTreeMap::new(),
        refs: HashMap::new(), gsig, hsig, live: 0, unimplemented,
    };
    l.reload();
    l.entry_esp = l.reg(ESP);
    if let Some(k) = hook(img, entry) {
        let (k, esp) = (l.c32(k as u32), l.entry_esp);
        l.helper(Helper::Hook, [k, esp, esp]);
    }
    let start = l.target(entry);
    l.b.ins().jump(start, &[]);

    let starts: Vec<(u32, Block)> = l.blocks.iter().map(|(&r, &b)| (r, b)).collect();
    for (start, block) in starts {
        l.b.switch_to_block(block);
        let mut r = start;
        loop {
            let Some(i) = body.insns.get(&r) else {
                let t = l.target(r);
                l.b.ins().jump(t, &[]);
                break;
            };
            l.live = body.live_out[&r];
            match l.insn(r, i) {
                Ok(true) => break,
                Ok(false) => {}
                Err(Unsupported) => {
                    l.unimplemented.push((i.mnemonic(), r));
                    l.trap(r);
                    break;
                }
            }
            r += i.len() as u32;
            if l.blocks.contains_key(&r) {
                let t = l.target(r);
                l.b.ins().jump(t, &[]);
                break;
            }
        }
    }
    // Edges leaving this function body: tail calls, or code discovery never decoded.
    for (r, block) in std::mem::take(&mut l.exits) {
        l.b.switch_to_block(block);
        if l.ids.contains_key(&r) {
            l.sync();
            let f = l.func(r);
            let cpu = l.cpu;
            l.b.ins().return_call(f, &[cpu]);
        } else {
            l.trap(r);
        }
    }
    l.b.seal_all_blocks();
    l.b.finalize(cfg);
}

impl Lifter<'_, '_> {
    // ---- state ----
    fn reg(&mut self, n: usize) -> Value { self.b.use_var(self.regs[n].expect("register not marked used")) }
    fn set_reg(&mut self, n: usize, v: Value) { self.b.def_var(self.regs[n].expect("register not marked used"), v) }
    fn c32(&mut self, v: u32) -> Value { self.b.ins().iconst(I32, v as i64) }
    fn state(&mut self, off: usize) -> Value { self.b.ins().load(I32, STATE, self.cpu, off as i32) }
    fn set_state(&mut self, off: usize, v: Value) { self.b.ins().store(STATE, v, self.cpu, off as i32); }

    fn sync(&mut self) {
        for n in 0..8 {
            if self.regs[n].is_some() { let v = self.reg(n); self.set_state(offset_of!(Cpu, r) + n * 4, v); }
        }
        self.sync_fpu();
    }
    fn sync_fpu(&mut self) {
        if let Some((top, fsw)) = self.fpu {
            let (t, s) = (self.b.use_var(top), self.b.use_var(fsw));
            self.set_state(offset_of!(Cpu, top), t);
            self.set_state(offset_of!(Cpu, fsw), s);
        }
    }
    fn reload(&mut self) {
        for n in 0..8 {
            if self.regs[n].is_some() { let v = self.state(offset_of!(Cpu, r) + n * 4); self.set_reg(n, v); }
        }
        self.reload_fpu();
    }
    fn reload_fpu(&mut self) {
        if let Some((top, fsw)) = self.fpu {
            let t = self.state(offset_of!(Cpu, top));
            let s = self.state(offset_of!(Cpu, fsw));
            self.b.def_var(top, t);
            self.b.def_var(fsw, s);
        }
    }

    fn func(&mut self, rva: u32) -> FuncRef { let n = self.ids[&rva] + 1; self.func_index(n) }
    fn func_index(&mut self, n: u32) -> FuncRef {
        if let Some(&r) = self.refs.get(&n) { return r; }
        let name = self.b.func.declare_imported_user_function(UserExternalName::new(0, n));
        let r = self.b.import_function(ExtFuncData {
            name: ExternalName::user(name), signature: self.gsig, colocated: true, patchable: false,
        });
        self.refs.insert(n, r);
        r
    }
    fn helper(&mut self, h: Helper, args: [Value; 3]) -> Value {
        let f = self.b.ins().load(I64, STATE, self.cpu, helper_off(h));
        let c = self.b.ins().call_indirect(self.hsig, f, &[self.cpu, args[0], args[1], args[2]]);
        self.b.inst_results(c)[0]
    }
    fn trap(&mut self, rva: u32) {
        self.sync();
        let at = self.c32(self.img.base.wrapping_add(rva));
        self.helper(Helper::Unimplemented, [at; 3]);
        self.b.ins().trap(TrapCode::unwrap_user(1));
    }
    /// Block for a branch to `rva`, internal or leaving the function.
    fn target(&mut self, rva: u32) -> Block {
        if let Some(&b) = self.blocks.get(&rva) {
            if rva == self.entry || !self.a.entries.contains(&rva) { return b; }
        }
        if let Some(&b) = self.exits.get(&rva) { return b; }
        let b = self.b.create_block();
        self.exits.insert(rva, b);
        b
    }

    // ---- memory and operands ----
    fn host(&mut self, a: Value) -> Value { self.b.ins().uextend(I64, a) }
    fn load(&mut self, t: Type, a: Value) -> Value { let p = self.host(a); self.b.ins().load(t, GUEST, p, 0) }
    fn store(&mut self, a: Value, v: Value) { let p = self.host(a); self.b.ins().store(GUEST, v, p, 0); }

    fn ea(&mut self, i: &Instruction) -> Result<Value, Unsupported> {
        let mut v = self.c32(i.memory_displacement32());
        for (r, scale) in [(i.memory_base(), 1), (i.memory_index(), i.memory_index_scale())] {
            if r == Register::None { continue; }
            let Some((n, I32, _)) = reg_slot(r) else { return Err(Unsupported) };
            let mut x = self.reg(n);
            if scale > 1 { x = self.b.ins().ishl_imm_u(x, scale.trailing_zeros() as i64); }
            v = self.b.ins().iadd(x, v);
        }
        match i.memory_segment() {
            Register::FS => { let f = self.state(offset_of!(Cpu, fs_base)); v = self.b.ins().iadd(v, f); }
            Register::GS => return Err(Unsupported),
            _ => {}
        }
        Ok(v)
    }
    fn read_reg(&mut self, r: Register) -> Result<Value, Unsupported> {
        let (n, t, high) = reg_slot(r).ok_or(Unsupported)?;
        let mut v = self.reg(n);
        if high { v = self.b.ins().ushr_imm_u(v, 8); }
        Ok(if t == I32 { v } else { self.b.ins().ireduce(t, v) })
    }
    fn write_reg(&mut self, r: Register, v: Value) -> Result<(), Unsupported> {
        let (n, t, high) = reg_slot(r).ok_or(Unsupported)?;
        if t == I32 { self.set_reg(n, v); return Ok(()); }
        let mut x = self.b.ins().uextend(I32, v);
        let mut mask = if t == I8 { 0xffu32 } else { 0xffff };
        if high { x = self.b.ins().ishl_imm_u(x, 8); mask = 0xff00; }
        let old = self.reg(n);
        let m = self.c32(!mask);
        let keep = self.b.ins().band(old, m);
        let new = self.b.ins().bor(keep, x);
        self.set_reg(n, new);
        Ok(())
    }
    fn place(&mut self, i: &Instruction, k: u32) -> Result<Place, Unsupported> {
        Ok(match i.op_kind(k) {
            OpKind::Register => Place::Reg(i.op_register(k)),
            OpKind::Memory => {
                let t = match i.memory_size().size() { 1 => I8, 2 => I16, 4 => I32, _ => return Err(Unsupported) };
                Place::Mem(self.ea(i)?, t)
            }
            _ => return Err(Unsupported),
        })
    }
    fn get(&mut self, p: Place) -> Result<Value, Unsupported> {
        match p { Place::Reg(r) => self.read_reg(r), Place::Mem(a, t) => Ok(self.load(t, a)) }
    }
    fn put(&mut self, p: Place, v: Value) -> Result<(), Unsupported> {
        match p { Place::Reg(r) => self.write_reg(r, v), Place::Mem(a, _) => { self.store(a, v); Ok(()) } }
    }
    fn read(&mut self, i: &Instruction, k: u32) -> Result<Value, Unsupported> {
        let imm = |s: &mut Self, t: Type, v: u64| {
            let v = if t == I32 { v as u32 as i64 } else { (v & ((1 << t.bits()) - 1)) as i64 };
            Ok(s.b.ins().iconst(t, v))
        };
        match i.op_kind(k) {
            OpKind::Immediate8 => imm(self, I8, i.immediate8() as u64),
            OpKind::Immediate8_2nd => imm(self, I8, i.immediate8_2nd() as u64),
            OpKind::Immediate16 => imm(self, I16, i.immediate16() as u64),
            OpKind::Immediate32 => imm(self, I32, i.immediate32() as u64),
            OpKind::Immediate8to16 => imm(self, I16, i.immediate8to16() as u64),
            OpKind::Immediate8to32 => imm(self, I32, i.immediate8to32() as u64),
            _ => { let p = self.place(i, k)?; self.get(p) }
        }
    }
    fn push(&mut self, v: Value) {
        let sp = self.reg(ESP);
        let n = self.b.func.dfg.value_type(v).bytes();
        let sp = self.b.ins().iadd_imm_s(sp, -(n as i64));
        self.store(sp, v);
        self.set_reg(ESP, sp);
    }
    fn pop(&mut self, t: Type) -> Value {
        let sp = self.reg(ESP);
        let v = self.load(t, sp);
        let sp = self.b.ins().iadd_imm_s(sp, t.bytes() as i64);
        self.set_reg(ESP, sp);
        v
    }

    // ---- flags ----
    fn flag(&mut self, f: u32) -> Value { let k = FLAGS.iter().position(|&x| x == f).unwrap(); self.b.use_var(self.flags[k]) }
    fn wants(&self, f: u32) -> bool { self.live & f != 0 }
    fn set_flag(&mut self, f: u32, v: Value) { let k = FLAGS.iter().position(|&x| x == f).unwrap(); self.b.def_var(self.flags[k], v); }
    fn flag_const(&mut self, f: u32, v: bool) { if self.wants(f) { let c = self.b.ins().iconst(I8, v as i64); self.set_flag(f, c); } }
    fn parity(&mut self, r: Value) -> Value {
        let t = self.b.func.dfg.value_type(r);
        let low = if t == I8 { r } else { self.b.ins().ireduce(I8, r) };
        let n = self.b.ins().popcnt(low);
        let odd = self.b.ins().band_imm_u(n, 1);
        self.b.ins().bxor_imm_u(odd, 1)
    }
    fn flags_zsp(&mut self, r: Value) {
        if self.wants(F::ZF) { let v = self.b.ins().icmp_imm_s(IntCC::Equal, r, 0); self.set_flag(F::ZF, v); }
        if self.wants(F::SF) { let v = self.msb(r); self.set_flag(F::SF, v); }
        if self.wants(F::PF) { let v = self.parity(r); self.set_flag(F::PF, v); }
    }
    fn msb(&mut self, r: Value) -> Value { self.b.ins().icmp_imm_s(IntCC::SignedLessThan, r, 0) }
    fn flags_logic(&mut self, r: Value) {
        self.flags_zsp(r);
        self.flag_const(F::CF, false);
        self.flag_const(F::OF, false);
    }
    fn flags_add(&mut self, a: Value, b: Value, r: Value, carry: Option<Value>) {
        self.flags_zsp(r);
        if self.wants(F::CF) {
            let mut c = self.b.ins().icmp(IntCC::UnsignedLessThan, r, a);
            if let Some(cin) = carry {
                let eq = self.b.ins().icmp(IntCC::Equal, r, a);
                let x = self.b.ins().band(eq, cin);
                c = self.b.ins().bor(c, x);
            }
            self.set_flag(F::CF, c);
        }
        if self.wants(F::OF) {
            let x = self.b.ins().bxor(a, r);
            let y = self.b.ins().bxor(b, r);
            let z = self.b.ins().band(x, y);
            let v = self.msb(z);
            self.set_flag(F::OF, v);
        }
    }
    fn flags_sub(&mut self, a: Value, b: Value, r: Value, borrow: Option<Value>) {
        self.flags_zsp(r);
        if self.wants(F::CF) {
            let mut c = self.b.ins().icmp(IntCC::UnsignedLessThan, a, b);
            if let Some(bin) = borrow {
                let eq = self.b.ins().icmp(IntCC::Equal, a, b);
                let x = self.b.ins().band(eq, bin);
                c = self.b.ins().bor(c, x);
            }
            self.set_flag(F::CF, c);
        }
        if self.wants(F::OF) {
            let x = self.b.ins().bxor(a, b);
            let y = self.b.ins().bxor(a, r);
            let z = self.b.ins().band(x, y);
            let v = self.msb(z);
            self.set_flag(F::OF, v);
        }
    }
    fn pack_flags(&mut self) -> Value {
        // Bit 1 always reads as one, IF is set in user mode.
        let mut v = self.c32(0x202);
        for (f, bit) in [(F::CF, CF), (F::PF, PF), (F::ZF, ZF), (F::SF, SF), (F::OF, OF)] {
            let x = self.flag(f);
            let x = self.b.ins().uextend(I32, x);
            let x = self.b.ins().ishl_imm_u(x, bit.trailing_zeros() as i64);
            v = self.b.ins().bor(v, x);
        }
        v
    }
    fn unpack_flags(&mut self, v: Value, which: u32) {
        for (f, bit) in [(F::CF, CF), (F::PF, PF), (F::ZF, ZF), (F::SF, SF), (F::OF, OF)] {
            if which & f == 0 || !self.wants(f) { continue; }
            let x = self.b.ins().ushr_imm_u(v, bit.trailing_zeros() as i64);
            let x = self.b.ins().ireduce(I8, x);
            let x = self.b.ins().band_imm_u(x, 1);
            self.set_flag(f, x);
        }
    }
    fn concat(&mut self, lo: Value, hi: Value) -> Value {
        let t = self.b.func.dfg.value_type(lo);
        let wide = if t == I16 { I32 } else { I64 };
        let (l, h) = (self.b.ins().uextend(wide, lo), self.b.ins().uextend(wide, hi));
        let h = self.b.ins().ishl_imm_u(h, t.bits() as i64);
        self.b.ins().bor(h, l)
    }
    fn not(&mut self, v: Value) -> Value { self.b.ins().bxor_imm_u(v, 1) }
    fn cond(&mut self, c: ConditionCode) -> Result<Value, Unsupported> {
        use ConditionCode as C;
        let (base, negate) = match c {
            C::o => (C::o, false), C::no => (C::o, true),
            C::b => (C::b, false), C::ae => (C::b, true),
            C::e => (C::e, false), C::ne => (C::e, true),
            C::be => (C::be, false), C::a => (C::be, true),
            C::s => (C::s, false), C::ns => (C::s, true),
            C::p => (C::p, false), C::np => (C::p, true),
            C::l => (C::l, false), C::ge => (C::l, true),
            C::le => (C::le, false), C::g => (C::le, true),
            C::None => return Err(Unsupported),
        };
        let v = match base {
            C::o => self.flag(F::OF),
            C::b => self.flag(F::CF),
            C::e => self.flag(F::ZF),
            C::s => self.flag(F::SF),
            C::p => self.flag(F::PF),
            C::be => { let (a, b) = (self.flag(F::CF), self.flag(F::ZF)); self.b.ins().bor(a, b) }
            _ => {
                let (s, o) = (self.flag(F::SF), self.flag(F::OF));
                let l = self.b.ins().bxor(s, o);
                if base == C::le { let z = self.flag(F::ZF); self.b.ins().bor(l, z) } else { l }
            }
        };
        Ok(if negate { self.not(v) } else { v })
    }

    // ---- control flow ----
    fn finish_call(&mut self, eip: Value, ret: Value) {
        let (slow, up, cont) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(slow);
        self.b.set_cold_block(up);
        let ok = self.b.ins().icmp(IntCC::Equal, eip, ret);
        self.b.ins().brif(ok, cont, &[], slow, &[]);
        self.b.switch_to_block(slow);
        let esp = self.entry_esp;
        let e2 = self.helper(Helper::Resolve, [eip, ret, esp]);
        let ok = self.b.ins().icmp(IntCC::Equal, e2, ret);
        self.b.ins().brif(ok, cont, &[], up, &[]);
        self.b.switch_to_block(up);
        self.b.ins().return_(&[e2]);
        self.b.switch_to_block(cont);
        self.reload();
    }
    /// Host code for guest address `t`; also records it in `cpu.eip`.
    fn lookup(&mut self, t: Value) -> Value {
        self.set_state(offset_of!(Cpu, eip), t);
        let x = self.host(t);
        let x = self.b.ins().ishl_imm_u(x, 3);
        let base = self.b.ins().iconst(I64, DISPATCH_TABLE as i64);
        let p = self.b.ins().iadd(base, x);
        let f = self.b.ins().load(I64, STATE, p, 0);
        let thunk = self.func_index(HOST_THUNK);
        let thunk = self.b.ins().func_addr(I64, thunk);
        self.b.ins().select(f, f, thunk)
    }

    fn shift(&mut self, i: &Instruction) -> Done {
        let p = self.place(i, 0)?;
        let a = self.get(p)?;
        let t = self.b.func.dfg.value_type(a);
        let bits = t.bits() as i64;
        let imm = match i.op_kind(1) { OpKind::Immediate8 => Some(i.immediate8() as i64 & 31), _ => None };
        if imm == Some(0) { return NEXT; }
        let c8 = self.read(i, 1)?;
        let c = self.b.ins().band_imm_u(c8, 31);
        let c = self.b.ins().uextend(I64, c);
        let m = i.mnemonic();
        let wide = if m == M::Sar { self.b.ins().sextend(I64, a) } else { self.b.ins().uextend(I64, a) };
        let bit = |s: &mut Self, v: Value, n: Value| {
            let x = s.b.ins().ushr(v, n);
            let x = s.b.ins().ireduce(I8, x);
            s.b.ins().band_imm_u(x, 1)
        };
        let less = self.b.ins().iadd_imm_s(c, -1);
        let (r, cf, of);
        match m {
            M::Shl | M::Sal => {
                let w = self.b.ins().ishl(wide, c);
                r = self.b.ins().ireduce(t, w);
                let n = self.b.ins().iconst(I64, bits);
                cf = bit(self, w, n);
                let s = self.msb(r);
                of = self.b.ins().bxor(s, cf);
            }
            M::Shr => {
                let w = self.b.ins().ushr(wide, c);
                r = self.b.ins().ireduce(t, w);
                cf = bit(self, wide, less);
                of = self.msb(a);
            }
            M::Sar => {
                let w = self.b.ins().sshr(wide, c);
                r = self.b.ins().ireduce(t, w);
                let x = self.b.ins().sshr(wide, less);
                let x = self.b.ins().ireduce(I8, x);
                cf = self.b.ins().band_imm_u(x, 1);
                of = self.b.ins().iconst(I8, 0);
            }
            M::Rol => {
                r = self.b.ins().rotl(a, c);
                let x = if t == I8 { r } else { self.b.ins().ireduce(I8, r) };
                cf = self.b.ins().band_imm_u(x, 1);
                let s = self.msb(r);
                of = self.b.ins().bxor(s, cf);
            }
            M::Ror => {
                r = self.b.ins().rotr(a, c);
                cf = self.msb(r);
                let x = self.b.ins().ishl_imm_u(r, 1);
                let s = self.msb(x);
                of = self.b.ins().bxor(s, cf);
            }
            // Only the by-one forms are used (64-bit shifts and divides in the CRT).
            M::Rcr if imm == Some(1) => {
                let old = self.flag(F::CF);
                let hi = if t == I8 { old } else { self.b.ins().uextend(t, old) };
                let hi = self.b.ins().ishl_imm_u(hi, bits - 1);
                let lo = self.b.ins().ushr_imm_u(a, 1);
                r = self.b.ins().bor(hi, lo);
                let x = if t == I8 { a } else { self.b.ins().ireduce(I8, a) };
                cf = self.b.ins().band_imm_u(x, 1);
                let s = self.msb(a);
                of = self.b.ins().bxor(s, old);
            }
            M::Rcl if imm == Some(1) => {
                let old = self.flag(F::CF);
                let lo = if t == I8 { old } else { self.b.ins().uextend(t, old) };
                let hi = self.b.ins().ishl_imm_u(a, 1);
                r = self.b.ins().bor(hi, lo);
                cf = self.msb(a);
                let s = self.msb(r);
                of = self.b.ins().bxor(s, cf);
            }
            _ => return Err(Unsupported),
        }
        self.put(p, r)?;
        let rotate = matches!(m, M::Rol | M::Ror | M::Rcl | M::Rcr);
        self.shift_flags(r, cf, of, (imm.is_none()).then_some(c), rotate);
        NEXT
    }
    /// Commits shift flags; with a variable count they only change when it is nonzero.
    fn shift_flags(&mut self, r: Value, cf: Value, of: Value, count: Option<Value>, only_co: bool) {
        let old: Vec<Value> = FLAGS.iter().map(|&f| self.flag(f)).collect();
        if !only_co { self.flags_zsp(r); }
        if self.wants(F::CF) { self.set_flag(F::CF, cf); }
        if self.wants(F::OF) { self.set_flag(F::OF, of); }
        if let Some(c) = count {
            for (k, &f) in FLAGS.iter().enumerate() {
                if self.wants(f) {
                    let new = self.flag(f);
                    let v = self.b.ins().select(c, new, old[k]);
                    self.set_flag(f, v);
                }
            }
        }
    }

    fn insn(&mut self, rva: u32, i: &Instruction) -> Done {
        let m = i.mnemonic();
        let next = self.img.base.wrapping_add(rva + i.len() as u32);
        let next_rva = rva + i.len() as u32;
        if i.is_string_instruction() { return self.string(i); }
        if self.fpu.is_some() && m != M::Femms && format!("{m:?}").starts_with('F') { return self.x87(i); }
        match m {
            M::Nop | M::Wait | M::Prefetchnta | M::Prefetcht0 | M::Prefetchw | M::Sfence | M::Emms | M::Femms => {}
            M::Mov => { let v = self.read(i, 1)?; let p = self.place(i, 0)?; self.put(p, v)?; }
            M::Lea => { let v = self.ea(i)?; let r = i.op0_register();
                let v = if reg_slot(r).ok_or(Unsupported)?.1 == I16 { self.b.ins().ireduce(I16, v) } else { v };
                self.write_reg(r, v)?; }
            M::Movzx | M::Movsx => {
                let v = self.read(i, 1)?;
                let t = reg_slot(i.op0_register()).ok_or(Unsupported)?.1;
                let v = if self.b.func.dfg.value_type(v) == t { v }
                    else if m == M::Movzx { self.b.ins().uextend(t, v) } else { self.b.ins().sextend(t, v) };
                self.write_reg(i.op0_register(), v)?;
            }
            M::Push => { let v = self.read(i, 0)?; self.push(v); }
            M::Pop => {
                let t = match i.op0_kind() {
                    OpKind::Register => reg_slot(i.op0_register()).ok_or(Unsupported)?.1,
                    _ => if i.memory_size().size() == 4 { I32 } else { I16 },
                };
                let v = self.pop(t);
                let p = self.place(i, 0)?;
                self.put(p, v)?;
            }
            M::Pushad => { let sp = self.reg(ESP); for n in 0..8 { let v = if n == ESP { sp } else { self.reg(n) }; self.push(v); } }
            M::Popad => for n in (0..8).rev() { let v = self.pop(I32); if n != ESP { self.set_reg(n, v); } },
            M::Leave => { let v = self.reg(EBP); self.set_reg(ESP, v); let v = self.pop(I32); self.set_reg(EBP, v); }
            M::Add | M::Adc | M::Sub | M::Sbb | M::And | M::Or | M::Xor | M::Cmp | M::Test => {
                let p = self.place(i, 0)?;
                let y = self.read(i, 1)?;
                if i.has_lock_prefix() {
                    let Place::Mem(a, t) = p else { return Err(Unsupported) };
                    let op = match m {
                        M::Add => AtomicRmwOp::Add, M::Sub => AtomicRmwOp::Sub, M::And => AtomicRmwOp::And,
                        M::Or => AtomicRmwOp::Or, M::Xor => AtomicRmwOp::Xor, _ => return Err(Unsupported),
                    };
                    let h = self.host(a);
                    let x = self.b.ins().atomic_rmw(t, GUEST, op, h, y);
                    match m {
                        M::Add => { let r = self.b.ins().iadd(x, y); self.flags_add(x, y, r, None); }
                        M::Sub => { let r = self.b.ins().isub(x, y); self.flags_sub(x, y, r, None); }
                        M::And => { let r = self.b.ins().band(x, y); self.flags_logic(r); }
                        M::Or => { let r = self.b.ins().bor(x, y); self.flags_logic(r); }
                        _ => { let r = self.b.ins().bxor(x, y); self.flags_logic(r); }
                    }
                    return NEXT;
                }
                let x = self.get(p)?;
                let t = self.b.func.dfg.value_type(x);
                let carry = matches!(m, M::Adc | M::Sbb).then(|| self.flag(F::CF));
                let wide = carry.map(|c| if t == I8 { c } else { self.b.ins().uextend(t, c) });
                let r = match m {
                    M::Add => self.b.ins().iadd(x, y),
                    M::Adc => { let r = self.b.ins().iadd(x, y); self.b.ins().iadd(r, wide.unwrap()) }
                    M::Sub | M::Cmp => self.b.ins().isub(x, y),
                    M::Sbb => { let r = self.b.ins().isub(x, y); self.b.ins().isub(r, wide.unwrap()) }
                    M::And | M::Test => self.b.ins().band(x, y),
                    M::Or => self.b.ins().bor(x, y),
                    _ => self.b.ins().bxor(x, y),
                };
                match m {
                    M::Add | M::Adc => self.flags_add(x, y, r, carry),
                    M::Sub | M::Sbb | M::Cmp => self.flags_sub(x, y, r, carry),
                    _ => self.flags_logic(r),
                }
                if !matches!(m, M::Cmp | M::Test) { self.put(p, r)?; }
            }
            M::Inc | M::Dec => {
                let p = self.place(i, 0)?;
                let d = if m == M::Inc { 1 } else { -1 };
                let (x, r);
                if i.has_lock_prefix() {
                    let Place::Mem(a, t) = p else { return Err(Unsupported) };
                    let h = self.host(a);
                    let one = self.b.ins().iconst(t, 1);
                    let op = if m == M::Inc { AtomicRmwOp::Add } else { AtomicRmwOp::Sub };
                    x = self.b.ins().atomic_rmw(t, GUEST, op, h, one);
                    r = self.b.ins().iadd_imm_s(x, d);
                } else {
                    x = self.get(p)?;
                    r = self.b.ins().iadd_imm_s(x, d);
                    self.put(p, r)?;
                }
                self.flags_zsp(r);
                if self.wants(F::OF) {
                    // Overflow iff the sign flipped in the direction of travel.
                    let (a, b) = if m == M::Inc { (r, x) } else { (x, r) };
                    let nb = self.b.ins().bnot(b);
                    let z = self.b.ins().band(a, nb);
                    let v = self.msb(z);
                    self.set_flag(F::OF, v);
                }
            }
            M::Neg => {
                let p = self.place(i, 0)?;
                let x = self.get(p)?;
                let zero = { let t = self.b.func.dfg.value_type(x); self.b.ins().iconst(t, 0) };
                let r = self.b.ins().ineg(x);
                self.flags_sub(zero, x, r, None);
                self.put(p, r)?;
            }
            M::Not => { let p = self.place(i, 0)?; let x = self.get(p)?; let r = self.b.ins().bnot(x); self.put(p, r)?; }
            M::Shl | M::Sal | M::Shr | M::Sar | M::Rol | M::Ror | M::Rcl | M::Rcr => return self.shift(i),
            M::Shld | M::Shrd => {
                let p = self.place(i, 0)?;
                let a = self.get(p)?;
                let b = self.read(i, 1)?;
                if self.b.func.dfg.value_type(a) != I32 { return Err(Unsupported); }
                let c8 = self.read(i, 2)?;
                let c = self.b.ins().band_imm_u(c8, 31);
                let c = self.b.ins().uextend(I64, c);
                let (hi, lo) = if m == M::Shld { (a, b) } else { (b, a) };
                let w = self.concat(lo, hi);
                let (r, cf);
                if m == M::Shld {
                    let x = self.b.ins().ishl(w, c);
                    let x = self.b.ins().ushr_imm_u(x, 32);
                    r = self.b.ins().ireduce(I32, x);
                    let a64 = self.b.ins().uextend(I64, a);
                    let x = self.b.ins().ishl(a64, c);
                    let x = self.b.ins().ushr_imm_u(x, 32);
                    let x = self.b.ins().ireduce(I8, x);
                    cf = self.b.ins().band_imm_u(x, 1);
                } else {
                    let x = self.b.ins().ushr(w, c);
                    r = self.b.ins().ireduce(I32, x);
                    let n = self.b.ins().iadd_imm_s(c, -1);
                    let x = self.b.ins().ushr(w, n);
                    let x = self.b.ins().ireduce(I8, x);
                    cf = self.b.ins().band_imm_u(x, 1);
                }
                self.put(p, r)?;
                let x = self.b.ins().bxor(a, r);
                let of = self.msb(x);
                self.shift_flags(r, cf, of, Some(c), false);
            }
            M::Imul if i.op_count() > 1 => {
                let (x, y) = if i.op_count() == 3 { (self.read(i, 1)?, self.read(i, 2)?) } else { (self.read(i, 0)?, self.read(i, 1)?) };
                let r = self.b.ins().imul(x, y);
                if self.wants(F::CF) || self.wants(F::OF) {
                    let (a, b) = (self.b.ins().sextend(I64, x), self.b.ins().sextend(I64, y));
                    let w = self.b.ins().imul(a, b);
                    let s = self.b.ins().sextend(I64, r);
                    let v = self.b.ins().icmp(IntCC::NotEqual, w, s);
                    self.set_flag(F::CF, v);
                    self.set_flag(F::OF, v);
                }
                self.write_reg(i.op0_register(), r)?;
            }
            M::Mul | M::Imul => {
                let y = self.read(i, 0)?;
                let t = self.b.func.dfg.value_type(y);
                let acc = match t { I8 => Register::AL, I16 => Register::AX, _ => Register::EAX };
                let x = self.read_reg(acc)?;
                let ext = |s: &mut Self, v| if m == M::Mul { s.b.ins().uextend(I64, v) } else { s.b.ins().sextend(I64, v) };
                let (a, b) = (ext(self, x), ext(self, y));
                let w = self.b.ins().imul(a, b);
                let lo = self.b.ins().ireduce(t, w);
                if t == I8 {
                    let ax = self.b.ins().ireduce(I16, w);
                    self.write_reg(Register::AX, ax)?;
                } else {
                    let h = self.b.ins().ushr_imm_u(w, t.bits() as i64);
                    let h = self.b.ins().ireduce(t, h);
                    self.write_reg(acc, lo)?;
                    self.write_reg(if t == I16 { Register::DX } else { Register::EDX }, h)?;
                }
                if self.wants(F::CF) || self.wants(F::OF) {
                    let s = ext(self, lo);
                    let v = self.b.ins().icmp(IntCC::NotEqual, w, s);
                    self.set_flag(F::CF, v);
                    self.set_flag(F::OF, v);
                }
            }
            M::Div | M::Idiv => {
                let y = self.read(i, 0)?;
                let t = self.b.func.dfg.value_type(y);
                let signed = m == M::Idiv;
                let n = match t {
                    I8 => { let ax = self.read_reg(Register::AX)?; if signed { self.b.ins().sextend(I64, ax) } else { self.b.ins().uextend(I64, ax) } }
                    I16 => {
                        let (l, h) = (self.read_reg(Register::AX)?, self.read_reg(Register::DX)?);
                        let x = self.concat(l, h);
                        if signed { self.b.ins().sextend(I64, x) } else { self.b.ins().uextend(I64, x) }
                    }
                    _ => { let (l, h) = (self.reg(EAX), self.reg(EDX)); self.concat(l, h) }
                };
                let d = if signed { self.b.ins().sextend(I64, y) } else { self.b.ins().uextend(I64, y) };
                let (q, r) = if signed { (self.b.ins().sdiv(n, d), self.b.ins().srem(n, d)) } else { (self.b.ins().udiv(n, d), self.b.ins().urem(n, d)) };
                let (q, r) = (self.b.ins().ireduce(t, q), self.b.ins().ireduce(t, r));
                let (rq, rr) = match t { I8 => (Register::AL, Register::AH), I16 => (Register::AX, Register::DX), _ => (Register::EAX, Register::EDX) };
                self.write_reg(rq, q)?;
                self.write_reg(rr, r)?;
            }
            M::Cdq => { let v = self.reg(EAX); let v = self.b.ins().sshr_imm_u(v, 31); self.set_reg(EDX, v); }
            M::Cwd => { let v = self.read_reg(Register::AX)?; let v = self.b.ins().sshr_imm_u(v, 15); self.write_reg(Register::DX, v)?; }
            M::Cwde => { let v = self.read_reg(Register::AX)?; let v = self.b.ins().sextend(I32, v); self.set_reg(EAX, v); }
            M::Cbw => { let v = self.read_reg(Register::AL)?; let v = self.b.ins().sextend(I16, v); self.write_reg(Register::AX, v)?; }
            M::Bswap => { let v = self.read(i, 0)?; let v = self.b.ins().bswap(v); self.write_reg(i.op0_register(), v)?; }
            M::Bt | M::Bts | M::Btr | M::Btc => {
                let mut p = self.place(i, 0)?;
                // With a register index, memory is a bit string: the signed index picks the word too.
                if let (Place::Mem(a, t), OpKind::Register) = (p, i.op1_kind()) {
                    let n = self.read(i, 1)?;
                    let n = if t == I32 { n } else { self.b.ins().sextend(I32, n) };
                    let word = self.b.ins().sshr_imm_u(n, t.bits().trailing_zeros() as i64);
                    let off = self.b.ins().ishl_imm_u(word, t.bytes().trailing_zeros() as i64);
                    p = Place::Mem(self.b.ins().iadd(a, off), t);
                }
                let x = self.get(p)?;
                let t = self.b.func.dfg.value_type(x);
                let n = self.read(i, 1)?;
                let n = self.b.ins().band_imm_u(n, t.bits() as i64 - 1);
                let one = self.b.ins().iconst(t, 1);
                let mask = self.b.ins().ishl(one, n);
                let hit = self.b.ins().band(x, mask);
                let c = self.b.ins().icmp_imm_s(IntCC::NotEqual, hit, 0);
                self.set_flag(F::CF, c);
                match m {
                    M::Bts => { let r = self.b.ins().bor(x, mask); self.put(p, r)?; }
                    M::Btr => { let k = self.b.ins().bnot(mask); let r = self.b.ins().band(x, k); self.put(p, r)?; }
                    M::Btc => { let r = self.b.ins().bxor(x, mask); self.put(p, r)?; }
                    _ => {}
                }
            }
            M::Xchg => {
                let p = self.place(i, 0)?;
                let q = self.place(i, 1)?;
                let (p, q) = if matches!(q, Place::Mem(..)) { (q, p) } else { (p, q) };
                let y = self.get(q)?;
                let x = match p {
                    Place::Mem(a, t) => { let h = self.host(a); self.b.ins().atomic_rmw(t, GUEST, AtomicRmwOp::Xchg, h, y) }
                    _ => { let x = self.get(p)?; self.put(p, y)?; x }
                };
                self.put(q, x)?;
            }
            M::Xadd => {
                let p = self.place(i, 0)?;
                let y = self.read(i, 1)?;
                let x = match p {
                    Place::Mem(a, t) => { let h = self.host(a); self.b.ins().atomic_rmw(t, GUEST, AtomicRmwOp::Add, h, y) }
                    _ => return Err(Unsupported),
                };
                let r = self.b.ins().iadd(x, y);
                self.flags_add(x, y, r, None);
                self.write_reg(i.op1_register(), x)?;
            }
            M::Cmpxchg => {
                let Place::Mem(a, I32) = self.place(i, 0)? else { return Err(Unsupported) };
                let y = self.read(i, 1)?;
                let e = self.reg(EAX);
                let h = self.host(a);
                let x = self.b.ins().atomic_cas(GUEST, h, e, y);
                let r = self.b.ins().isub(e, x);
                self.flags_sub(e, x, r, None);
                self.set_reg(EAX, x);
            }
            M::Pushfd => { let v = self.pack_flags(); self.push(v); }
            M::Popfd => { let v = self.pop(I32); self.unpack_flags(v, !0); }
            M::Sahf => { let v = self.read_reg(Register::AH)?; let v = self.b.ins().uextend(I32, v); self.unpack_flags(v, !F::OF); }
            M::Lahf => { let v = self.pack_flags(); let v = self.b.ins().ireduce(I8, v); self.write_reg(Register::AH, v)?; }
            M::Clc | M::Stc => self.flag_const(F::CF, m == M::Stc),
            M::Cmc => { let v = self.flag(F::CF); let v = self.not(v); self.set_flag(F::CF, v); }
            M::Cld | M::Std => { let v = self.c32((m == M::Std) as u32); self.set_state(offset_of!(Cpu, df), v); }
            M::Xlatb => {
                let al = self.read_reg(Register::AL)?;
                let x = self.b.ins().uextend(I32, al);
                let b = self.reg(EBX);
                let a = self.b.ins().iadd(b, x);
                let v = self.load(I8, a);
                self.write_reg(Register::AL, v)?;
            }
            M::Cpuid => { self.sync(); let z = self.c32(0); self.helper(Helper::Cpuid, [z; 3]); self.reload(); }
            M::Rdtsc => { self.sync(); let z = self.c32(0); self.helper(Helper::Rdtsc, [z; 3]); self.reload(); }

            M::Jmp if i.op0_kind() == OpKind::NearBranch32 => {
                let t = self.target(i.near_branch32().wrapping_sub(self.img.base));
                self.b.ins().jump(t, &[]);
                return END;
            }
            M::Jmp => {
                if let Some((first, targets)) = self.a.tables.get(&rva) {
                    let a = self.ea(i)?;
                    let start = self.c32(self.img.base + first);
                    let off = self.b.ins().isub(a, start);
                    let idx = self.b.ins().ushr_imm_u(off, 2);
                    let bad = self.b.create_block();
                    let calls: Vec<Block> = targets.iter().map(|&t| self.target(t)).collect();
                    let calls: Vec<BlockCall> = calls.into_iter().map(|t| self.b.func.dfg.block_call(t, &[])).collect();
                    let default = self.b.func.dfg.block_call(bad, &[]);
                    let jt = self.b.create_jump_table(JumpTableData::new(default, &calls));
                    self.b.ins().br_table(idx, jt);
                    self.b.switch_to_block(bad);
                    self.trap(rva);
                    return END;
                }
                let t = self.read(i, 0)?;
                self.sync();
                let (up, go) = (self.b.create_block(), self.b.create_block());
                // Jumping with our own frame already gone means an exception handler is
                // resuming an outer frame: hand the address up to its host frame.
                let esp = self.reg(ESP);
                let gone = self.b.ins().icmp(IntCC::UnsignedGreaterThan, esp, self.entry_esp);
                self.b.ins().brif(gone, up, &[], go, &[]);
                self.b.switch_to_block(up);
                self.b.ins().return_(&[t]);
                self.b.switch_to_block(go);
                let f = self.lookup(t);
                self.b.ins().return_call_indirect(self.gsig, f, &[self.cpu]);
                return END;
            }
            M::Call => {
                let ret = self.c32(next);
                let c = if i.op0_kind() == OpKind::NearBranch32 {
                    let t = i.near_branch32().wrapping_sub(self.img.base);
                    if !self.ids.contains_key(&t) { return Err(Unsupported); }
                    self.push(ret);
                    self.sync();
                    let f = self.func(t);
                    self.b.ins().call(f, &[self.cpu])
                } else {
                    let t = self.read(i, 0)?;
                    self.push(ret);
                    self.sync();
                    let f = self.lookup(t);
                    self.b.ins().call_indirect(self.gsig, f, &[self.cpu])
                };
                let eip = self.b.inst_results(c)[0];
                self.finish_call(eip, ret);
            }
            M::Ret => {
                let eip = self.pop(I32);
                if i.op_count() == 1 {
                    let sp = self.reg(ESP);
                    let sp = self.b.ins().iadd_imm_s(sp, i.immediate16() as i64);
                    self.set_reg(ESP, sp);
                }
                self.sync();
                self.b.ins().return_(&[eip]);
                return END;
            }
            _ if i.flow_control() == FlowControl::ConditionalBranch => {
                let c = match m {
                    M::Jecxz => { let c = self.reg(ECX); self.b.ins().icmp_imm_s(IntCC::Equal, c, 0) }
                    M::Loop | M::Loope | M::Loopne => {
                        let c = self.reg(ECX);
                        let c = self.b.ins().iadd_imm_s(c, -1);
                        self.set_reg(ECX, c);
                        let nz = self.b.ins().icmp_imm_s(IntCC::NotEqual, c, 0);
                        if m == M::Loop { nz } else {
                            let z = self.flag(F::ZF);
                            let z = if m == M::Loopne { self.not(z) } else { z };
                            self.b.ins().band(nz, z)
                        }
                    }
                    _ => self.cond(i.condition_code())?,
                };
                let t = self.target(i.near_branch32().wrapping_sub(self.img.base));
                let e = self.target(next_rva);
                self.b.ins().brif(c, t, &[], e, &[]);
                return END;
            }
            _ if i.condition_code() != ConditionCode::None => {
                let c = self.cond(i.condition_code())?;
                if format!("{m:?}").starts_with("Set") {
                    let p = self.place(i, 0)?;
                    self.put(p, c)?;
                } else if format!("{m:?}").starts_with("Cmov") {
                    let y = self.read(i, 1)?;
                    let x = self.read(i, 0)?;
                    let v = self.b.ins().select(c, y, x);
                    self.write_reg(i.op0_register(), v)?;
                } else {
                    return Err(Unsupported);
                }
            }
            _ => return Err(Unsupported),
        }
        NEXT
    }

    fn string(&mut self, i: &Instruction) -> Done {
        let (op, size) = match i.code() {
            Code::Movsb_m8_m8 => (StrOp::Movs, 1), Code::Movsw_m16_m16 => (StrOp::Movs, 2), Code::Movsd_m32_m32 => (StrOp::Movs, 4),
            Code::Stosb_m8_AL => (StrOp::Stos, 1), Code::Stosw_m16_AX => (StrOp::Stos, 2), Code::Stosd_m32_EAX => (StrOp::Stos, 4),
            Code::Cmpsb_m8_m8 => (StrOp::Cmps, 1), Code::Cmpsw_m16_m16 => (StrOp::Cmps, 2), Code::Cmpsd_m32_m32 => (StrOp::Cmps, 4),
            Code::Scasb_AL_m8 => (StrOp::Scas, 1), Code::Scasw_AX_m16 => (StrOp::Scas, 2), Code::Scasd_EAX_m32 => (StrOp::Scas, 4),
            Code::Lodsb_AL_m8 => (StrOp::Lods, 1), Code::Lodsw_AX_m16 => (StrOp::Lods, 2), Code::Lodsd_EAX_m32 => (StrOp::Lods, 4),
            _ => return Err(Unsupported),
        };
        let rep = if i.has_repne_prefix() { Rep::Repne } else if i.has_rep_prefix() { Rep::Rep } else { Rep::None };
        if rep == Rep::None && matches!(op, StrOp::Movs | StrOp::Stos) {
            let t = match size { 1 => I8, 2 => I16, _ => I32 };
            let df = self.state(offset_of!(Cpu, df));
            let back = self.b.ins().imul_imm_u(df, 2 * size);
            let sz = self.c32(size as u32);
            let step = self.b.ins().isub(sz, back);
            let v = if op == StrOp::Movs {
                let s = self.reg(ESI);
                let v = self.load(t, s);
                let s = self.b.ins().iadd(s, step);
                self.set_reg(ESI, s);
                v
            } else {
                self.read_reg(match size { 1 => Register::AL, 2 => Register::AX, _ => Register::EAX })?
            };
            let d = self.reg(EDI);
            self.store(d, v);
            let d = self.b.ins().iadd(d, step);
            self.set_reg(EDI, d);
            return NEXT;
        }
        // A zero-count compare must leave flags as they were.
        let before = self.pack_flags();
        self.sync();
        self.set_state(offset_of!(Cpu, eip), before);
        let args = [op as u32, size as u32, rep as u32].map(|v| self.c32(v));
        let fl = self.helper(Helper::Str, args);
        self.reload();
        if matches!(op, StrOp::Cmps | StrOp::Scas) { self.unpack_flags(fl, !0); }
        NEXT
    }

    // ---- x87 ----
    fn st_addr(&mut self, n: i64) -> Value {
        let top = self.b.use_var(self.fpu.unwrap().0);
        let k = self.b.ins().iadd_imm_s(top, n);
        let k = self.b.ins().band_imm_u(k, 7);
        let k = self.b.ins().ishl_imm_u(k, 3);
        let k = self.b.ins().uextend(I64, k);
        self.b.ins().iadd(self.cpu, k)
    }
    fn st(&mut self, n: i64) -> Value { let p = self.st_addr(n); self.b.ins().load(F64, STATE, p, offset_of!(Cpu, st) as i32) }
    fn set_st(&mut self, n: i64, v: Value) { let p = self.st_addr(n); self.b.ins().store(STATE, v, p, offset_of!(Cpu, st) as i32); }
    fn move_top(&mut self, d: i64) {
        let var = self.fpu.unwrap().0;
        let t = self.b.use_var(var);
        let t = self.b.ins().iadd_imm_s(t, d);
        let t = self.b.ins().band_imm_u(t, 7);
        self.b.def_var(var, t);
    }
    fn fpush(&mut self, v: Value) { self.move_top(-1); self.set_st(0, v); }
    fn fmem(&mut self, i: &Instruction, int: bool) -> Result<Value, Unsupported> {
        let a = self.ea(i)?;
        Ok(match (int, i.memory_size().size()) {
            (false, 4) => { let v = self.load(F32, a); self.b.ins().fpromote(F64, v) }
            (false, 8) => self.load(F64, a),
            (true, n @ (2 | 4 | 8)) => { let v = self.load(match n { 2 => I16, 4 => I32, _ => I64 }, a);
                let v = if n == 2 { self.b.ins().sextend(I32, v) } else { v };
                self.b.ins().fcvt_from_sint(F64, v) }
            _ => return Err(Unsupported),
        })
    }
    fn fpu_helper(&mut self, op: FpuOp, addr: Option<Value>) {
        self.sync_fpu();
        let o = self.c32(op as u32);
        let a = addr.unwrap_or(o);
        self.helper(Helper::Fpu, [o, a, o]);
        self.reload_fpu();
    }
    fn fcompare(&mut self, a: Value, b: Value) -> [Value; 3] {
        let un = self.b.ins().fcmp(FloatCC::Unordered, a, b);
        let lt = self.b.ins().fcmp(FloatCC::UnorderedOrLessThan, a, b);
        let eq = self.b.ins().fcmp(FloatCC::UnorderedOrEqual, a, b);
        [lt, un, eq]
    }

    fn x87(&mut self, i: &Instruction) -> Done {
        let m = i.mnemonic();
        let mem = i.op_count() > 0 && i.op0_kind() == OpKind::Memory;
        let int = matches!(m, M::Fiadd | M::Fisub | M::Fisubr | M::Fimul | M::Fidiv | M::Fidivr | M::Ficom | M::Ficomp | M::Fild);
        match m {
            M::Fld if mem && i.memory_size().size() == 10 => { let a = self.ea(i)?; self.fpu_helper(FpuOp::Fld80, Some(a)); }
            M::Fld | M::Fild if mem => { let v = self.fmem(i, int)?; self.fpush(v); }
            M::Fld => { let r = if i.op_count() == 2 { i.op1_register() } else { i.op0_register() }; let v = self.st(st_index(r)); self.fpush(v); }
            M::Fst | M::Fstp => {
                if mem && i.memory_size().size() == 10 {
                    let a = self.ea(i)?;
                    self.fpu_helper(FpuOp::Fstp80, Some(a));
                    return NEXT;
                }
                let v = self.st(0);
                if mem {
                    let a = self.ea(i)?;
                    let v = if i.memory_size().size() == 4 { self.b.ins().fdemote(F32, v) } else { v };
                    self.store(a, v);
                } else {
                    self.set_st(st_index(i.op0_register()), v);
                }
                if m == M::Fstp { self.move_top(1); }
            }
            M::Fist | M::Fistp => {
                let a = self.ea(i)?;
                let op = match i.memory_size().size() { 2 => FpuOp::Fistp16, 4 => FpuOp::Fistp32, _ => FpuOp::Fistp64 };
                self.fpu_helper(op, Some(a));
                if m == M::Fistp { self.move_top(1); }
            }
            M::Fld1 | M::Fldz | M::Fldpi | M::Fldl2e | M::Fldl2t | M::Fldlg2 | M::Fldln2 => {
                use std::f64::consts::*;
                let c = match m { M::Fld1 => 1.0, M::Fldz => 0.0, M::Fldpi => PI, M::Fldl2e => LOG2_E, M::Fldl2t => LOG2_10, M::Fldlg2 => LOG10_2, _ => LN_2 };
                let v = self.b.ins().f64const(c);
                self.fpush(v);
            }
            M::Fadd | M::Faddp | M::Fsub | M::Fsubp | M::Fsubr | M::Fsubrp | M::Fmul | M::Fmulp | M::Fdiv | M::Fdivp | M::Fdivr | M::Fdivrp
            | M::Fiadd | M::Fisub | M::Fisubr | M::Fimul | M::Fidiv | M::Fidivr => {
                let (dst, y) = if mem { (0, self.fmem(i, int)?) } else {
                    let d = st_index(i.op0_register());
                    (d, self.st(st_index(i.op1_register())))
                };
                let x = self.st(dst);
                let r = match m {
                    M::Fadd | M::Faddp | M::Fiadd => self.b.ins().fadd(x, y),
                    M::Fmul | M::Fmulp | M::Fimul => self.b.ins().fmul(x, y),
                    M::Fsub | M::Fsubp | M::Fisub => self.b.ins().fsub(x, y),
                    M::Fsubr | M::Fsubrp | M::Fisubr => self.b.ins().fsub(y, x),
                    M::Fdiv | M::Fdivp | M::Fidiv => self.b.ins().fdiv(x, y),
                    _ => self.b.ins().fdiv(y, x),
                };
                self.set_st(dst, r);
                if matches!(m, M::Faddp | M::Fsubp | M::Fsubrp | M::Fmulp | M::Fdivp | M::Fdivrp) { self.move_top(1); }
            }
            M::Fcom | M::Fcomp | M::Fcompp | M::Fucom | M::Fucomp | M::Fucompp | M::Ficom | M::Ficomp | M::Ftst => {
                let y = if mem { self.fmem(i, int)? }
                    else if m == M::Ftst { self.b.ins().f64const(0.0) }
                    else if i.op_count() == 2 { self.st(st_index(i.op1_register())) }
                    else { self.st(1) };
                let x = self.st(0);
                let c = self.fcompare(x, y);
                let mut v = self.c32(0);
                for (bit, sh) in c.into_iter().zip([8, 10, 14]) {
                    let b = self.b.ins().uextend(I32, bit);
                    let b = self.b.ins().ishl_imm_u(b, sh);
                    v = self.b.ins().bor(v, b);
                }
                self.b.def_var(self.fpu.unwrap().1, v);
                match m { M::Fcomp | M::Fucomp | M::Ficomp => self.move_top(1), M::Fcompp | M::Fucompp => self.move_top(2), _ => {} }
            }
            M::Fcomi | M::Fcomip | M::Fucomi | M::Fucomip => {
                let (x, y) = (self.st(0), self.st(st_index(i.op1_register())));
                let [lt, un, eq] = self.fcompare(x, y);
                self.set_flag(F::CF, lt);
                self.set_flag(F::PF, un);
                self.set_flag(F::ZF, eq);
                self.flag_const(F::OF, false);
                self.flag_const(F::SF, false);
                if matches!(m, M::Fcomip | M::Fucomip) { self.move_top(1); }
            }
            M::Fnstsw => {
                let (top, fsw) = self.fpu.unwrap();
                let (t, s) = (self.b.use_var(top), self.b.use_var(fsw));
                let t = self.b.ins().ishl_imm_u(t, 11);
                let v = self.b.ins().bor(t, s);
                let v = self.b.ins().ireduce(I16, v);
                let p = self.place(i, 0)?;
                self.put(p, v)?;
            }
            M::Fldcw => { let a = self.ea(i)?; let v = self.load(I16, a); let v = self.b.ins().uextend(I32, v); self.set_state(offset_of!(Cpu, fcw), v); }
            M::Fnstcw => { let a = self.ea(i)?; let v = self.state(offset_of!(Cpu, fcw)); let v = self.b.ins().ireduce(I16, v); self.store(a, v); }
            M::Fchs => { let v = self.st(0); let v = self.b.ins().fneg(v); self.set_st(0, v); }
            M::Fabs => { let v = self.st(0); let v = self.b.ins().fabs(v); self.set_st(0, v); }
            M::Fsqrt => { let v = self.st(0); let v = self.b.ins().sqrt(v); self.set_st(0, v); }
            M::Fxch => {
                let n = if i.op_count() == 2 { st_index(i.op1_register()) } else { st_index(i.op0_register()) };
                let (x, y) = (self.st(0), self.st(n));
                self.set_st(0, y);
                self.set_st(n, x);
            }
            M::Ffree | M::Fnclex | M::Fnop => {}
            M::Fincstp => self.move_top(1),
            M::Fdecstp => self.move_top(-1),
            M::Frndint => self.fpu_helper(FpuOp::Frndint, None),
            M::Fsin => self.fpu_helper(FpuOp::Fsin, None),
            M::Fcos => self.fpu_helper(FpuOp::Fcos, None),
            M::Fsincos => self.fpu_helper(FpuOp::Fsincos, None),
            M::Fptan => self.fpu_helper(FpuOp::Fptan, None),
            M::Fpatan => self.fpu_helper(FpuOp::Fpatan, None),
            M::Fyl2x => self.fpu_helper(FpuOp::Fyl2x, None),
            M::F2xm1 => self.fpu_helper(FpuOp::F2xm1, None),
            M::Fscale => self.fpu_helper(FpuOp::Fscale, None),
            M::Fprem => self.fpu_helper(FpuOp::Fprem, None),
            M::Fprem1 => self.fpu_helper(FpuOp::Fprem1, None),
            M::Fxam => self.fpu_helper(FpuOp::Fxam, None),
            M::Fninit => self.fpu_helper(FpuOp::Fninit, None),
            M::Fnstenv => { let a = self.ea(i)?; self.fpu_helper(FpuOp::Fnstenv, Some(a)); }
            M::Fldenv => { let a = self.ea(i)?; self.fpu_helper(FpuOp::Fldenv, Some(a)); }
            _ => return Err(Unsupported),
        }
        NEXT
    }
}
