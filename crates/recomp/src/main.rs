//! recomp <game System dir> <output dir> <module list file>
//!
//! Emits one shared library per game module plus `manifest.txt` with the load
//! address each module was recompiled for.
mod analysis;
mod lift;

use abi::HOOKS;
use cranelift_codegen::ir::{types::*, *};
use cranelift_codegen::isa::{CallConv, OwnedTargetIsa};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_codegen::{control::ControlPlane, Context};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, FuncId, Linkage, Module, ModuleReloc};
use cranelift_object::{ObjectBuilder, ObjectModule};
use iced_x86::Mnemonic;
use pe::Image;
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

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
    let mut f = settings::builder();
    for (k, v) in [("opt_level", "speed"), ("is_pic", "true"), ("enable_probestack", "false"), ("unwind_info", "false"), ("preserve_frame_pointers", "true"),
        ("enable_verifier", if std::env::var_os("RECOMP_VERIFY").is_some() { "true" } else { "false" })] {
        f.set(k, v).unwrap();
    }
    cranelift_codegen::isa::lookup(target_lexicon::Triple::host()).unwrap().finish(settings::Flags::new(f)).unwrap()
}

type Compiled = (Vec<u8>, Vec<ModuleReloc>, u64);

fn finish(ctx: &mut Context, isa: &OwnedTargetIsa, what: &str) -> Res<Compiled> {
    let r = ctx.compile(&**isa, &mut ControlPlane::default()).map(|c| {
        (c.code_buffer().to_vec(), c.buffer.relocs().to_vec(), c.buffer.min_alignment as u64)
    }).map_err(|e| format!("{what}: {:?}", e.inner))?;
    let relocs = r.1.iter().map(|x| ModuleReloc::from_mach_reloc(x, &ctx.func, FuncId::from_u32(0))).collect();
    Ok((r.0, relocs, r.2))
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

    let builder = ObjectBuilder::new(isa.clone(), name, cranelift_module::default_libcall_names()).map_err(|e| e.to_string())?;
    let mut m = ObjectModule::new(builder);
    let err = |e: cranelift_module::ModuleError| e.to_string();
    // Function ids must match lift::HOST_THUNK and `index + 1`.
    let thunk = m.declare_function("host_thunk", Linkage::Local, &lift::guest_sig()).map_err(err)?;
    assert_eq!(thunk.as_u32(), lift::HOST_THUNK);
    let ids: Vec<FuncId> = entries.iter().map(|r| {
        m.declare_function(&format!("f_{:08x}", img.base + r), Linkage::Local, &lift::guest_sig()).map_err(err)
    }).collect::<Res<_>>()?;

    let mut missing = vec![];
    for (id, ((code, relocs, align), mut miss)) in ids.iter().zip(results) {
        m.define_function_bytes(*id, align.max(16), &code, &relocs).map_err(err)?;
        missing.append(&mut miss);
    }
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
    let (c, r, al) = finish(&mut ctx, &isa, "host_thunk")?;
    m.define_function_bytes(thunk, al, &c, &r).map_err(err)?;
    ctx.clear();
    {   // C ABI entry point for the runtime: recomp_enter(cpu, host_fn) -> eip
        let mut sig = Signature::new(CallConv::SystemV);
        sig.params.extend([AbiParam::new(I64); 2]);
        sig.returns.push(AbiParam::new(I32));
        let id = m.declare_function("recomp_enter", Linkage::Export, &sig).map_err(err)?;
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
        let (c, r, al) = finish(&mut ctx, &isa, "recomp_enter")?;
        m.define_function_bytes(id, al, &c, &r).map_err(err)?;
    }

    let mut table = vec![0u8; entries.len() * 16];
    let mut d = DataDescription::new();
    for (k, r) in entries.iter().enumerate() {
        table[k * 16..k * 16 + 8].copy_from_slice(&((img.base + r) as u64).to_le_bytes());
        let f = m.declare_func_in_data(ids[k], &mut d);
        d.write_function_addr(k as u32 * 16 + 8, f);
    }
    d.define(table.into_boxed_slice());
    d.set_align(16);
    let id = m.declare_data("RECOMP_FUNCS", Linkage::Export, true, false).map_err(err)?;
    m.define_data(id, &d).map_err(err)?;
    let mut d = DataDescription::new();
    d.define((entries.len() as u64).to_le_bytes().into());
    d.set_align(8);
    let id = m.declare_data("RECOMP_COUNT", Linkage::Export, false, false).map_err(err)?;
    m.define_data(id, &d).map_err(err)?;

    let obj: PathBuf = out.join(format!("{name}.o"));
    std::fs::write(&obj, m.finish().emit().map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    let so = out.join(format!("{name}.so"));
    let st = std::process::Command::new("cc").args(["-shared", "-nostdlib", "-Wl,-z,noexecstack", "-o"]).arg(&so).arg(&obj)
        .status().map_err(|e| format!("cc: {e}"))?;
    if !st.success() { return Err(format!("linking {name} failed")); }
    std::fs::remove_file(&obj).map_err(|e| e.to_string())?;
    println!("{name:<30} base {:08x}  {:>6} functions  {:>5} KiB", img.base, entries.len(),
        std::fs::metadata(&so).map(|m| m.len() / 1024).unwrap_or(0));
    Ok(missing)
}
