//! Code discovery: finds every function entry and jump table in an image.
//!
//! Relocations tell us exactly where absolute addresses live, so code pointers
//! are found rather than guessed. Images without relocations (the .exe) fall
//! back to treating any in-range aligned dword / immediate as a candidate.

use iced_x86::{Decoder, DecoderOptions, FlowControl, Instruction, Mnemonic, OpKind, Register};
use pe::{ExportTarget, Image};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub struct Analysis {
    /// Function entry RVAs (anything reachable by call or stored pointer).
    pub entries: BTreeSet<u32>,
    /// `jmp [reg*4+table]` instruction RVA -> (RVA of first slot, target RVAs).
    pub tables: HashMap<u32, (u32, Vec<u32>)>,
    pub insns: BTreeMap<u32, Instruction>,
    /// Indirect jumps that are neither jump tables nor plain memory/register tail calls.
    pub odd_jumps: Vec<u32>,
    pub invalid: Vec<u32>,
}

pub fn decode(img: &Image, rva: u32) -> Instruction {
    let end = (rva as usize + 16).min(img.mem.len());
    let mut d = Decoder::with_ip(32, &img.mem[rva as usize..end], (img.base + rva) as u64, DecoderOptions::NONE);
    d.decode()
}

pub fn branch_target(i: &Instruction) -> Option<u32> {
    (i.op_count() > 0 && i.op0_kind() == OpKind::NearBranch32).then(|| i.near_branch32())
}

fn jump_table(img: &Image, i: &Instruction) -> Option<(u32, Vec<u32>)> {
    if i.op0_kind() != OpKind::Memory || i.memory_index_scale() != 4 || i.memory_index() == Register::None {
        return None;
    }
    let mut slot = i.memory_displacement32().wrapping_sub(img.base);
    if !img.is_code(slot) { return None; }
    // Tables indexed from 1 have a base one slot early, pointing at other bytes.
    if !is_table_slot(img, slot) { slot = slot.wrapping_add(4); }
    if !is_table_slot(img, slot) {
        // memmove-style tables are indexed by a negative count from their end.
        let end = i.memory_displacement32().wrapping_sub(img.base);
        slot = (end.saturating_sub(32)..=end.saturating_sub(4)).step_by(4).find(|&s| is_table_slot(img, s))?;
    }
    // The base can also sit between two tables, with negative indices reaching
    // into the lower one. Extra targets are harmless; missing ones are not.
    while !img.relocs.is_empty() && slot >= 4 && is_table_slot(img, slot - 4) { slot -= 4; }
    let first = slot;
    let mut out = vec![];
    while is_table_slot(img, slot) {
        out.push(img.u32(slot).ok()?.wrapping_sub(img.base));
        slot += 4;
    }
    (!out.is_empty()).then_some((first, out))
}

fn is_table_slot(img: &Image, slot: u32) -> bool {
    (img.relocs.is_empty() || img.relocs.contains(&slot))
        && img.u32(slot).is_ok_and(|v| img.is_code(v.wrapping_sub(img.base)))
}

/// Is this a call to an imported setjmp, directly or through a `jmp [iat]` thunk?
/// longjmp resumes after such calls, so those points must be enterable.
fn calls_setjmp(img: &Image, slots: &BTreeSet<u32>, i: &Instruction) -> bool {
    let through_iat = |i: &Instruction| i.op0_kind() == OpKind::Memory && i.memory_base() == Register::None
        && i.memory_index() == Register::None && slots.contains(&i.memory_displacement32().wrapping_sub(img.base));
    match i.flow_control() {
        FlowControl::IndirectCall => through_iat(i),
        FlowControl::Call => branch_target(i).map(|t| t.wrapping_sub(img.base)).is_some_and(|t| {
            img.is_code(t) && { let j = decode(img, t); j.mnemonic() == Mnemonic::Jmp && through_iat(&j) }
        }),
        _ => false,
    }
}

pub fn analyze(img: &Image) -> Analysis {
    let setjmp: BTreeSet<u32> = img.imports.iter()
        .filter(|i| matches!(&i.name, pe::ImportName::Name(n) if n.starts_with("_setjmp"))).map(|i| i.slot).collect();
    let mut a = Analysis {
        entries: BTreeSet::new(), tables: HashMap::new(), insns: BTreeMap::new(),
        odd_jumps: vec![], invalid: vec![],
    };
    let mut work = vec![];
    if img.entry != 0 { a.entries.insert(img.entry); }
    for e in &img.exports {
        if let ExportTarget::Rva(r) = e.target {
            if img.is_code(r) { a.entries.insert(r); }
        }
    }
    // Pointers stored in data: vtables, callbacks, EH unwind funclets.
    if img.relocs.is_empty() {
        for s in img.sections.iter().filter(|s| !s.exec && s.name != ".rsrc") {
            for rva in (s.rva..(s.rva + s.size).saturating_sub(3)).step_by(4) {
                let t = img.u32(rva).unwrap_or(0).wrapping_sub(img.base);
                if img.is_code(t) { a.entries.insert(t); }
            }
        }
    } else {
        for &r in img.relocs.iter().filter(|&&r| !img.is_code(r)) {
            let t = img.u32(r).unwrap_or(0).wrapping_sub(img.base);
            if img.is_code(t) { a.entries.insert(t); }
        }
    }
    work.extend(a.entries.iter().copied());

    while let Some(start) = work.pop() {
        let mut rva = start;
        // An address constant at an instruction boundary is a jump table that
        // follows a call that never returns.
        while img.is_code(rva) && !a.insns.contains_key(&rva) && !img.relocs.contains(&rva) {
            let i = decode(img, rva);
            // Far branches never occur in Win32 user code: treat them as undecodable.
            let near = matches!(i.flow_control(), FlowControl::ConditionalBranch | FlowControl::UnconditionalBranch | FlowControl::Call);
            if i.is_invalid() || (near && branch_target(&i).is_none()) { a.invalid.push(rva); break; }
            a.insns.insert(rva, i);
            // Code addresses taken as immediates (EH handlers, callbacks, catch continuations).
            for k in 0..i.op_count() {
                if i.op_kind(k) == OpKind::Immediate32 {
                    let t = i.immediate32().wrapping_sub(img.base);
                    let end = rva + i.len() as u32;
                    let is_ptr = img.relocs.is_empty() || (rva..end).any(|r| {
                        img.relocs.contains(&r) && img.u32(r) == Ok(i.immediate32())
                    });
                    if is_ptr && img.is_code(t) && a.entries.insert(t) { work.push(t); }
                }
            }
            let next = rva + i.len() as u32;
            if !setjmp.is_empty() && calls_setjmp(img, &setjmp, &i) { a.entries.insert(next); }
            match i.flow_control() {
                FlowControl::Next | FlowControl::IndirectCall => {}
                FlowControl::ConditionalBranch => work.push(branch_target(&i).unwrap().wrapping_sub(img.base)),
                FlowControl::UnconditionalBranch => {
                    work.push(branch_target(&i).unwrap().wrapping_sub(img.base));
                    break;
                }
                FlowControl::Call => {
                    let t = branch_target(&i).unwrap().wrapping_sub(img.base);
                    a.entries.insert(t);
                    work.push(t);
                }
                FlowControl::IndirectBranch => {
                    if let Some(t) = jump_table(img, &i) {
                        work.extend(&t.1);
                        a.tables.insert(rva, t);
                    } else if i.op0_kind() == OpKind::Memory && i.memory_index() != Register::None {
                        a.odd_jumps.push(rva);
                    }
                    break;
                }
                FlowControl::Interrupt if i.mnemonic() != Mnemonic::Int3 => {}
                _ => break,
            }
            rva = next;
        }
    }
    a
}
