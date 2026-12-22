//! Loads images at their recompiled addresses and links imports.
use crate::guest::*;
use abi::*;
use pe::{ExportTarget, Image, ImportName};
use std::collections::HashMap;
use std::ffi::CString;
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
    /// Where build-dxvk.sh leaves its library.
    pub dxvk: std::path::PathBuf,
}
static PROCESS: OnceLock<Process> = OnceLock::new();
const MAX_HOST: usize = 4096;
/// Filled once per entry, read without locking on every host call.
static HOST: [OnceLock<HostImport>; MAX_HOST] = [const { OnceLock::new() }; MAX_HOST];
static HOST_INDEX: Mutex<Option<HashMap<(String, String), u32>>> = Mutex::new(None);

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

unsafe fn attach(so: &Path) -> Result<(), String> {
    let e = |w: &str| format!("{}: {w}: {}", so.display(), std::ffi::CStr::from_ptr(libc::dlerror()).to_string_lossy());
    // dlopen needs a path with a slash to not search the library path.
    let path = so.canonicalize().map_err(|e| format!("{}: {e}", so.display()))?;
    let c = CString::new(path.to_string_lossy().as_bytes()).unwrap();
    let h = libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
    if h.is_null() { return Err(e("dlopen")); }
    let sym = |n: &std::ffi::CStr| { let p = libc::dlsym(h, n.as_ptr()); if p.is_null() { Err(e("dlsym")) } else { Ok(p) } };
    let count = *(sym(c"RECOMP_COUNT")? as *const u64) as usize;
    for f in std::slice::from_raw_parts(sym(c"RECOMP_FUNCS")? as *const FuncEntry, count) {
        *((DISPATCH_TABLE + f.va * 8) as *mut *const u8) = f.host;
    }
    let _ = ENTER.set(std::mem::transmute::<*mut libc::c_void, EnterFn>(sym(c"recomp_enter")?));
    Ok(())
}

pub fn boot(dir: &Path, build: &Path, args: &[String]) -> Result<(), String> {
    let guest_dir = crate::win32::files::init(dir)?;
    let table = unsafe { libc::mmap(DISPATCH_TABLE as *mut _, 8 << 32, libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED_NOREPLACE, -1, 0) };
    if table as u64 != DISPATCH_TABLE { return Err("cannot reserve the dispatch table".into()); }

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
        unsafe { attach(&build.join(format!("{name}.so")))?; }
        let by_name = image.exports.iter().enumerate().filter_map(|(k, e)| e.name.clone().map(|n| (n, k))).collect();
        modules.push(Module { name: name.into(), base, image, by_name, started: AtomicBool::new(false) });
    }
    let exe = modules.first().ok_or("empty manifest")?.name.clone();
    let mut command_line = format!("\"{guest_dir}\\{exe}\"");
    for a in args { command_line += " "; command_line += a; }
    let p = Process { modules, command_line, guest_dir, dxvk: build.join("../dxvk/lib/libdxvk_d3d9.so.0") };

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
    unsafe extern "C" fn on_fault(sig: i32, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        libc::signal(sig, libc::SIG_DFL);
        let u = &*(ctx as *const libc::ucontext_t);
        let rip = u.uc_mcontext.gregs[libc::REG_RIP as usize] as u64;
        eprintln!("\nfatal: signal {sig} accessing {:p}, host pc {rip:x} in {}", (*info).si_addr(), containing(rip));
        // Registers are as of the last call boundary.
        let c = FAULT_CPU.get();
        if !c.is_null() { crate::helpers::dump(&*c); }
        libc::_exit(71);
    }
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_fault as unsafe extern "C" fn(i32, *mut libc::siginfo_t, *mut libc::c_void) as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
        for s in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE] { libc::sigaction(s, &sa, std::ptr::null_mut()); }
        sa.sa_sigaction = on_where as unsafe extern "C" fn(i32, *mut libc::siginfo_t, *mut libc::c_void) as usize;
        libc::sigaction(libc::SIGUSR1, &sa, std::ptr::null_mut());
        if MAIN_THREAD.swap(libc::pthread_self() as u64, Ordering::SeqCst) == 0 { crate::prof::start(libc::pthread_self()); }
    }
}
/// SIGTERM/SIGINT: say where the main guest thread is, flush its files, exit.
/// Must run before any other thread starts, so they inherit the signal mask.
pub fn watch_signals() {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        std::thread::spawn(move || {
            let mut sig = 0;
            libc::sigwait(&set, &mut sig);
            crate::prof::report();
            eprintln!("\nstopped by signal {sig}");
            let t = MAIN_THREAD.load(Ordering::SeqCst);
            if t != 0 && PROCESS.get().is_some() {
                libc::pthread_kill(t as libc::pthread_t, libc::SIGUSR1);
                std::thread::sleep(std::time::Duration::from_millis(500));
                crate::helpers::flush_guest();
            }
            libc::_exit(128 + sig);
        });
    }
}
static MAIN_THREAD: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
unsafe extern "C" fn on_where(_: i32, _: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    let u = &*(ctx as *const libc::ucontext_t);
    eprintln!("main guest thread in {}", containing(u.uc_mcontext.gregs[libc::REG_RIP as usize] as u64));
    let c = FAULT_CPU.get();
    if !c.is_null() { crate::helpers::dump(&*c); }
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
