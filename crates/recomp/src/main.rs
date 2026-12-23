//! recomp <game System dir> <output dir> <module list file>
//!
//! Emits one file of host code (see `abi::CodeHeader`) per game module plus `manifest.txt` with the load
//! address each module was recompiled for.
mod analysis;
mod lift;

use abi::{CodeHeader, CODE_MAGIC, HOOKS};
use cranelift_codegen::ir::{types::*, *};
use cranelift_codegen::isa::{CallConv, OwnedTargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{binemit::Reloc, control::ControlPlane, Context, RelocTarget};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use iced_x86::Mnemonic;
use pe::Image;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

type Res<T> = Result<T, String>;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [game, out, list] = args.as_slice() else {
        eprintln!("usage: recomp <game System dir> <output dir> <module list>");
        std::process::exit(2);
    };
    if let Err(e) = run(Path::new(game), Path::new(out), Path::new(list)) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

fn run(game: &Path, out: &Path, list: &Path) -> Res<()> {
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let names: Vec<String> = std::fs::read_to_string(list).map_err(|e| e.to_string())?
        .lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).map(String::from).collect();
    let mut images = names.iter().map(|n| {
        let f = std::fs::read(game.join(n)).map_err(|e| format!("{n}: {e}"))?;
        Image::parse(&f).map_err(|e| format!("{n}: {e}"))
    }).collect::<Res<Vec<_>>>()?;
    assign_bases(&names, &mut images)?;

    let mut manifest = String::new();
    for (n, i) in names.iter().zip(&images) { manifest += &format!("{n} {:08x}\n", i.base); }
    std::fs::write(out.join("manifest.txt"), manifest).map_err(|e| e.to_string())?;

    let missing = names.par_iter().zip(&images).map(|(n, img)| compile(n, img, out)).collect::<Res<Vec<_>>>()?;
    let mut total: BTreeMap<String, usize> = BTreeMap::new();
    for (m, _) in missing.iter().flatten() { *total.entry(format!("{m:?}")).or_default() += 1; }
    let mut t: Vec<_> = total.into_iter().collect();
    t.sort_by_key(|x| std::cmp::Reverse(x.1));
    println!("untranslated sites (trap if reached): {}", t.iter().map(|(m, n)| format!("{m}:{n}")).collect::<Vec<_>>().join(" "));
    Ok(())
}

/// Keep preferred bases where possible; move colliding modules to a free area.
fn assign_bases(names: &[String], images: &mut [Image]) -> Res<()> {
    let mut taken: Vec<(u32, u32)> = vec![];
    let mut next = 0x2000_0000u32;
    // Images that cannot move go first.
    let mut order: Vec<usize> = (0..images.len()).collect();
    order.sort_by_key(|&k| !images[k].relocs.is_empty());
    for k in order {
        let size = images[k].mem.len() as u32;
        let base = images[k].base;
        if taken.iter().any(|&(b, s)| base < b + s && b < base + size) {
            images[k].rebase(next).map_err(|e| format!("{}: {e}", names[k]))?;
            next += (size + 0x1ffff) & !0xffff;
        }
        taken.push((images[k].base, size));
    }
    Ok(())
}

fn isa() -> OwnedTargetIsa {
    // Not "pic": that goes through a linker's address table. References inside a module are relative either way,
    // so the code still runs anywhere; `finish` rejects anything else.
    let mut f = settings::builder();
    for (k, v) in [("opt_level", "speed"), ("is_pic", "false"), ("enable_probestack", "true"), ("probestack_strategy", "inline"), ("unwind_info", "false"), ("preserve_frame_pointers", "true"),
        ("enable_verifier", if std::env::var_os("RECOMP_VERIFY").is_some() { "true" } else { "false" })] {
        f.set(k, v).unwrap();
    }
    // The same code runs on every system; see `abi::HelperFn`.
    cranelift_codegen::isa::lookup("x86_64-unknown-linux-gnu".parse().unwrap()).unwrap().finish(settings::Flags::new(f)).unwrap()
}

/// Code, calls to other functions as (offset, function index), alignment.
type Compiled = (Vec<u8>, Vec<(u32, u32)>, usize);

fn finish(ctx: &mut Context, isa: &OwnedTargetIsa, what: &str) -> Res<Compiled> {
    let c = ctx.compile(&**isa, &mut ControlPlane::default()).map_err(|e| format!("{what}: {:?}", e.inner))?;
    let (code, align) = (c.code_buffer().to_vec(), c.buffer.min_alignment as usize);
    let relocs = c.buffer.relocs().to_vec();
    let calls = relocs.iter().map(|r| match (&r.target, r.kind) {
        (RelocTarget::ExternalName(ExternalName::User(n)), Reloc::X86CallPCRel4 | Reloc::X86PCRel4) if r.addend == -4 =>
            Ok((r.offset, ctx.func.params.user_named_funcs()[*n].index)),
        _ => Err(format!("{what}: unexpected relocation {r:?}")),
    }).collect::<Res<_>>()?;
    Ok((code, calls, align))
}

fn compile(name: &str, img: &Image, out: &Path) -> Res<Vec<(Mnemonic, u32)>> {
    let a = analysis::analyze(img);
    let entries: Vec<u32> = a.entries.iter().copied().collect();
    let ids: HashMap<u32, u32> = entries.iter().enumerate().map(|(k, &r)| (r, k as u32)).collect();
    for &e in &entries {
        if let Some(k) = lift::hook(img, e) { println!("{name}+{e:x}: hooked for {}", HOOKS[k].0); }
    }
    let isa = isa();
    let results: Vec<(Compiled, Vec<(Mnemonic, u32)>)> = entries.par_iter().map_init(
        || (Context::new(), FunctionBuilderContext::new()),
        |(ctx, fctx), &e| {
            ctx.clear();
            let mut missing = vec![];
            lift::lift(img, &a, &ids, e, &mut ctx.func, fctx, &mut missing, isa.frontend_config());
            Ok((finish(ctx, &isa, &format!("{name}+{e:#x}"))?, missing))
        },
    ).collect::<Res<Vec<_>>>()?;

    let mut missing = vec![];
    // Function N of a call is `starts[N]`: lift::HOST_THUNK first, then the entries in order.
    let mut parts: Vec<Compiled> = vec![];
    for (c, mut miss) in results { parts.push(c); missing.append(&mut miss); }
    let mut ctx = Context::new();
    let mut fctx = FunctionBuilderContext::new();
    {   // Calls Helper::HostCall for anything the dispatch table does not know.
        ctx.func.signature = lift::guest_sig();
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
        let k = b.create_block();
        b.append_block_params_for_function_params(k);
        b.switch_to_block(k);
        let cpu = b.block_params(k)[0];
        let sig = b.import_signature(lift::helper_sig());
        let f = b.ins().load(I64, MemFlagsData::trusted(), cpu, lift::helper_off(abi::Helper::HostCall));
        let z = b.ins().iconst(I32, 0);
        let c = b.ins().call_indirect(sig, f, &[cpu, z, z, z]);
        let r = b.inst_results(c)[0];
        b.ins().return_(&[r]);
        b.seal_all_blocks();
        b.finalize(isa.frontend_config());
    }
    assert_eq!(lift::HOST_THUNK, 0);
    parts.insert(0, finish(&mut ctx, &isa, "host_thunk")?);
    ctx.clear();
    {   // C ABI entry point for the runtime: recomp_enter(cpu, host_fn) -> eip
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.extend([AbiParam::new(I64); 2]);
        sig.returns.push(AbiParam::new(I32));
        ctx.func.signature = sig;
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
        let k = b.create_block();
        b.append_block_params_for_function_params(k);
        b.switch_to_block(k);
        let (cpu, f) = (b.block_params(k)[0], b.block_params(k)[1]);
        let g = b.import_signature(lift::guest_sig());
        let c = b.ins().call_indirect(g, f, &[cpu]);
        let r = b.inst_results(c)[0];
        b.ins().return_(&[r]);
        b.seal_all_blocks();
        b.finalize(isa.frontend_config());
        parts.push(finish(&mut ctx, &isa, "recomp_enter")?);
    }

    let mut code: Vec<u8> = vec![];
    let mut starts = vec![];
    for (c, _, align) in &parts {
        code.resize(code.len().next_multiple_of((*align).max(16)), 0xcc);
        starts.push(code.len() as u32);
        code.extend_from_slice(c);
    }
    for ((_, calls, _), &start) in parts.iter().zip(&starts) {
        for &(at, to) in calls {
            let at = start + at;
            let rel = starts[to as usize].wrapping_sub(at + 4);
            code[at as usize..at as usize + 4].copy_from_slice(&rel.to_le_bytes());
        }
    }
    let h = CodeHeader { magic: CODE_MAGIC, count: entries.len() as u32, enter: *starts.last().unwrap(), size: code.len() as u64 };
    let mut file = h.magic.to_vec();
    file.extend(h.count.to_le_bytes());
    file.extend(h.enter.to_le_bytes());
    file.extend(h.size.to_le_bytes());
    for (r, at) in entries.iter().zip(&starts[1..]) { file.extend((img.base + r).to_le_bytes()); file.extend(at.to_le_bytes()); }
    file.resize(abi::code_start(entries.len()), 0);
    file.extend(code);
    // A running game keeps the old file mapped, so replace it instead of writing into it.
    let to = out.join(abi::code_file(name));
    let new = out.join(format!("{name}.new"));
    std::fs::write(&new, &file).and_then(|_| std::fs::rename(&new, &to)).map_err(|e| format!("{}: {e}", to.display()))?;
    println!("{name:<30} base {:08x}  {:>6} functions  {:>5} KiB", img.base, entries.len(),
        file.len() / 1024);
    Ok(missing)
}
