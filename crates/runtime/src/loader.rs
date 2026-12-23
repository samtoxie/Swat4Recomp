//! Loads images at their recompiled addresses and links imports.
use crate::guest::*;
use crate::os;
use abi::*;
use pe::{ExportTarget, Image, ImportName};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

/// Imports provided by the host get fake addresses here, 16 bytes apart.
const HOST_BASE: u32 = 0xF000_0000;

pub type HostFn = fn(&mut Cpu, &[u32]) -> HostResult;
pub struct HostImport { pub dll: String, pub name: String, pub nargs: u32, pub func: Option<HostFn> }

pub struct Module {
    pub name: String,
    pub base: u32,
    pub image: Image,
    by_name: HashMap<String, usize>,
    started: AtomicBool,
}
pub struct Process {
    pub modules: Vec<Module>,
    pub command_line: String,
    /// Guest path of the executable's directory.
    pub guest_dir: String,
    /// Directory of the recompiled code.
    pub build: std::path::PathBuf,
}
static PROCESS: OnceLock<Process> = OnceLock::new();
const MAX_HOST: usize = 4096;
/// Filled once per entry, read without locking on every host call.
static HOST: [OnceLock<HostImport>; MAX_HOST] = [const { OnceLock::new() }; MAX_HOST];
static HOST_INDEX: Mutex<Option<HashMap<(String, String), u32>>> = Mutex::new(None);

pub fn loaded() -> bool { PROCESS.get().is_some() }
pub fn process() -> &'static Process { PROCESS.get().expect("process not loaded") }
pub fn tracing() -> bool { static T: OnceLock<bool> = OnceLock::new(); *T.get_or_init(|| std::env::var("SWAT4_TRACE").is_ok_and(|v| v != "sound")) }
/// SWAT4_TRACE=sound: only file opens and OpenAL calls.
pub fn tracing_sound() -> bool { static T: OnceLock<bool> = OnceLock::new(); *T.get_or_init(|| std::env::var("SWAT4_TRACE").is_ok_and(|v| v == "sound")) }

pub fn host_import(va: u32) -> Option<&'static HostImport> {
    if va < HOST_BASE { return None; }
    HOST.get(((va - HOST_BASE) / 16) as usize)?.get()
}
fn host_address(dll: &str, name: &str) -> u32 {
    let mut g = HOST_INDEX.lock().unwrap();
    let index = g.get_or_insert_with(HashMap::new);
    let n = index.len();
    *index.entry((dll.into(), name.into())).or_insert_with(|| {
        let api = crate::win32::find(dll, name);
        let h = HostImport { dll: dll.into(), name: name.into(), nargs: api.map_or(0, |a| a.2), func: api.map(|a| a.3) };
        assert!(HOST[n].set(h).is_ok(), "host import slot reused");
        HOST_BASE + n as u32 * 16
    })
}

pub fn is_code(va: u32) -> bool {
    PROCESS.get().is_some_and(|p| p.modules.iter().any(|m| va >= m.base && m.image.is_code(va - m.base)))
}
/// "Core.dll+1234 (nearest export)" for diagnostics.
pub fn describe(va: u32) -> String {
    if let Some(h) = host_import(va) { return format!("{}!{}", h.dll, h.name); }
    let Some(m) = PROCESS.get().and_then(|p| p.modules.iter().find(|m| va >= m.base && va - m.base < m.image.mem.len() as u32)) else {
        return format!("{va:08x}");
    };
    let rva = va - m.base;
    let near = m.image.exports.iter().filter_map(|e| match (&e.target, &e.name) {
        (ExportTarget::Rva(r), Some(n)) if *r <= rva => Some((*r, n)), _ => None,
    }).max_by_key(|x| x.0);
    match near {
        Some((r, n)) => format!("{}+{rva:x} ({n}+{:x})", m.name, rva - r),
        None => format!("{}+{rva:x}", m.name),
    }
}

impl Module {
    fn export(&self, n: &ImportName) -> Option<&ExportTarget> {
        match n {
            ImportName::Name(n) => self.by_name.get(n).map(|&k| &self.image.exports[k].target),
            ImportName::Ordinal(o) => self.image.exports.iter().find(|e| e.ordinal == *o as u32).map(|e| &e.target),
        }
    }
}
pub fn find_module<'a>(p: &'a Process, name: &str) -> Option<&'a Module> {
    let file = name.rsplit(['\\', '/']).next().unwrap().to_ascii_lowercase();
    let file = if file.contains('.') { file } else { file + ".dll" };
    p.modules.iter().find(|m| m.name.to_ascii_lowercase() == file)
}
pub fn proc_address(m: &Module, n: &ImportName) -> Option<u32> {
    match m.export(n)? {
        ExportTarget::Rva(r) => Some(m.base + r),
        ExportTarget::Forward(_) => None,
    }
}
pub fn guest_export(dll: &str, name: &str) -> Option<u32> {
    let m = find_module(PROCESS.get()?, dll)?;
    m.started.load(Ordering::SeqCst).then(|| proc_address(m, &ImportName::Name(name.into())))?
}
/// GetProcAddress on a system DLL: only what the runtime really implements.
pub fn host_proc(dll: &str, name: &str) -> u32 {
    if crate::win32::find(dll, name).is_some() { host_address(dll, name) } else { 0 }
}

/// Maps a module's recompiled code and enters its functions in the dispatch table.
fn attach(path: &Path) -> Result<(), String> {
    let e = |e: std::io::Error| format!("{}: {e}", path.display());
    let mut f = std::fs::File::open(path).map_err(e)?;
    let mut h = [0u8; std::mem::size_of::<CodeHeader>()];
    f.read_exact(&mut h).map_err(e)?;
    // SAFETY: plain numbers, any bytes will do.
    let h: CodeHeader = unsafe { std::ptr::read_unaligned(h.as_ptr() as *const _) };
    if h.magic != CODE_MAGIC { return Err(format!("{}: made by another version, run recomp again", path.display())); }
    let mut table = vec![0u8; h.count as usize * 8];
    f.read_exact(&mut table).map_err(e)?;
    let start = code_start(h.count as usize) as u64;
    if f.metadata().map_err(e)?.len() < start + h.size { return Err(format!("{}: incomplete, run recomp again", path.display())); }
    let code = os::map_code(&f, start, h.size as usize).map_err(e)?;
    for r in table.chunks_exact(8) {
        let n = |k: usize| u32::from_le_bytes(r[k..k + 4].try_into().unwrap()) as u64;
        // SAFETY: the table covers every 32-bit address, and offsets are the recompiler's.
        unsafe { *((DISPATCH_TABLE + n(0) * 8) as *mut *const u8) = code.add(n(4) as usize); }
    }
    let _ = ENTER.set(unsafe { std::mem::transmute::<*const u8, EnterFn>(code.add(h.enter as usize)) });
    Ok(())
}

pub fn boot(dir: &Path, build: &Path, args: &[String]) -> Result<(), String> {
    let guest_dir = crate::win32::files::init(dir)?;
    if !os::reserve_table() { return Err("cannot reserve the dispatch table".into()); }

    let manifest = std::fs::read_to_string(build.join("manifest.txt")).map_err(|e| format!("manifest.txt: {e} (run recomp first)"))?;
    let mut modules = vec![];
    for line in manifest.lines() {
        let (name, base) = line.rsplit_once(' ').ok_or("bad manifest")?;
        let base = u32::from_str_radix(base, 16).map_err(|e| e.to_string())?;
        let file = std::fs::read(dir.join(name)).map_err(|e| format!("{name}: {e}"))?;
        let mut image = Image::parse(&file).map_err(|e| format!("{name}: {e}"))?;
        image.rebase(base).map_err(|e| format!("{name}: {e}"))?;
        let size = (image.mem.len() as u32 + 0xfff) & !0xfff;
        map(base, size).ok_or_else(|| format!("{name}: address {base:08x} is not free"))?;
        put_bytes(base, &image.mem);
        attach(&build.join(code_file(name)))?;
        let by_name = image.exports.iter().enumerate().filter_map(|(k, e)| e.name.clone().map(|n| (n, k))).collect();
        modules.push(Module { name: name.into(), base, image, by_name, started: AtomicBool::new(false) });
    }
    let exe = modules.first().ok_or("empty manifest")?.name.clone();
    let mut command_line = format!("\"{guest_dir}\\{exe}\"");
    for a in args { command_line += " "; command_line += a; }
    let p = Process { modules, command_line, guest_dir, build: build.into() };

    for m in &p.modules {
        for i in &m.image.imports {
            let addr = match find_module(&p, &i.dll) {
                Some(t) => proc_address(t, &i.name).ok_or_else(|| format!("{}: {} does not export {:?}", m.name, i.dll, i.name))?,
                None => {
                    let n = match &i.name { ImportName::Name(n) => n.clone(), ImportName::Ordinal(o) => format!("#{o}") };
                    host_address(&i.dll, &n)
                }
            };
            write(m.base + i.slot, addr);
        }
    }
    let _ = PROCESS.set(p);
    let mut cpu = new_cpu();
    install_fault_handler(&mut cpu);
    start(&mut cpu, &process().modules[0]);
    Err("the program returned from its entry point without calling ExitProcess".into())
}

/// Runs entry points, dependencies first.
pub fn start(c: &mut Cpu, m: &Module) {
    if m.started.swap(true, Ordering::SeqCst) { return; }
    for i in &m.image.imports {
        if let Some(d) = find_module(process(), &i.dll) { start(c, d); }
    }
    if m.image.entry == 0 { return; }
    if tracing() { eprintln!("[start {}]", m.name); }
    let args: &[u32] = if m.image.is_dll { &[m.base, 1, 1] } else { &[] };
    match call(c, m.base + m.image.entry, args) {
        Ok(0) if m.image.is_dll => crate::helpers::die(c, &format!("{}: DllMain failed", m.name)),
        Ok(_) => {}
        Err(Unwind(e)) => crate::helpers::die(c, &format!("{}: stray unwind to {e:08x}", m.name)),
    }
}

// ---- host faults: report and stop ----
thread_local! { static FAULT_CPU: std::cell::Cell<*mut Cpu> = const { std::cell::Cell::new(std::ptr::null_mut()) }; }
pub fn set_fault_cpu(c: &mut Cpu) { FAULT_CPU.set(c); }

pub fn install_fault_handler(c: &mut Cpu) {
    set_fault_cpu(c);
    os::install_fault_handler();
}
/// Describes a host fault on this thread; the caller ends the process.
pub fn report_fault(what: &str, address: u64, pc: u64) {
    eprintln!("\nfatal: {what} accessing {address:#x}, host pc {pc:x} in {}", containing(pc));
    // Registers are as of the last call boundary.
    let c = FAULT_CPU.get();
    if !c.is_null() { crate::helpers::dump(unsafe { &*c }); }
}
/// Describes where the main guest thread is. Its registers are only known on that thread itself.
pub fn report_where(pc: u64, own: bool) {
    eprintln!("main guest thread in {}", containing(pc));
    let c = FAULT_CPU.get();
    if own && !c.is_null() { crate::helpers::dump(unsafe { &*c }); }
}

/// Guest function whose host code is closest below `pc`.
pub fn containing(pc: u64) -> String {
    static STARTS: OnceLock<Vec<(u64, u32)>> = OnceLock::new();
    let v = STARTS.get_or_init(|| {
        let mut v: Vec<(u64, u32)> = process().modules.iter().flat_map(|m| m.base..m.base + m.image.mem.len() as u32)
            .map(|va| (host_code(va) as u64, va)).filter(|x| x.0 != 0).collect();
        v.sort_unstable();
        v
    });
    match v[..v.partition_point(|x| x.0 <= pc)].last() {
        Some(&(h, va)) if pc - h <= 1 << 20 => format!("{} +{:x} host bytes", describe(va), pc - h),
        _ => "the runtime".into(),
    }
}
