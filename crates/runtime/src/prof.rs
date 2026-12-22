//! SWAT4_PROF=<seconds before the end>: samples the main guest thread every millisecond and
//! prints the hottest functions when the program is stopped.
use crate::loader;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

const DEPTH: usize = 24;
const MAX: usize = 1 << 15;
static SAMPLES: [[AtomicU64; DEPTH]; MAX] = [const { [const { AtomicU64::new(0) }; DEPTH] }; MAX];
static COUNT: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn on_prof(_: i32, _: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
    let g = &(*(ctx as *const libc::ucontext_t)).uc_mcontext.gregs;
    let (rip, mut rbp, rsp) = (g[libc::REG_RIP as usize] as u64, g[libc::REG_RBP as usize] as u64, g[libc::REG_RSP as usize] as u64);
    let s = &SAMPLES[COUNT.fetch_add(1, Ordering::Relaxed) % MAX];
    s[0].store(rip, Ordering::Relaxed);
    let mut low = rsp;
    for slot in &s[1..] {
        // Recompiled code keeps frame pointers; anything implausible ends the walk.
        if rbp <= low || rbp - low > 1 << 20 || rbp & 7 != 0 { slot.store(0, Ordering::Relaxed); continue; }
        slot.store(*((rbp + 8) as *const u64), Ordering::Relaxed);
        low = rbp;
        rbp = *(rbp as *const u64);
    }
}
pub fn start(main: libc::pthread_t) {
    if std::env::var_os("SWAT4_PROF").is_none() { return; }
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_prof as unsafe extern "C" fn(i32, *mut libc::siginfo_t, *mut libc::c_void) as usize;
        sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_RESTART;
        libc::sigaction(libc::SIGPROF, &sa, std::ptr::null_mut());
    }
    let main = main as u64;
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_millis(1));
        unsafe { libc::pthread_kill(main as libc::pthread_t, libc::SIGPROF); }
    });
}
fn name(pc: u64, cache: &mut HashMap<u64, String>) -> String {
    cache.entry(pc).or_insert_with(|| {
        let n = loader::containing(pc);
        if n != "the runtime" { return n.split(") +").next().unwrap().split(" +").next().unwrap().to_string(); }
        unsafe {
            let mut i: libc::Dl_info = std::mem::zeroed();
            if libc::dladdr(pc as *const _, &mut i) == 0 { return "?".into(); }
            let s = |p: *const libc::c_char| if p.is_null() { String::new() } else { std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned() };
            let sym = s(i.dli_sname);
            // Our own binary has no dynamic symbols: give the offset for `nm`.
            let sym = if sym.is_empty() { format!("+{:x}", pc - i.dli_fbase as u64) } else { sym };
            format!("{} {sym}", s(i.dli_fname).rsplit('/').next().unwrap())
        }
    }).clone()
}
pub fn report() {
    let n = COUNT.load(Ordering::Relaxed);
    if n == 0 { return; }
    let secs: usize = std::env::var("SWAT4_PROF").ok().and_then(|v| v.parse().ok()).unwrap_or(10);
    let take = n.min(MAX).min(secs * 1000);
    let mut cache = HashMap::new();
    let (mut own, mut all): (HashMap<String, usize>, HashMap<String, usize>) = Default::default();
    for k in n - take..n {
        let mut seen: Vec<String> = SAMPLES[k % MAX].iter().map(|a| a.load(Ordering::Relaxed)).filter(|&p| p != 0).map(|p| name(p, &mut cache)).collect();
        *own.entry(seen[0].clone()).or_default() += 1;
        seen.sort();
        seen.dedup();
        for s in seen { *all.entry(s).or_default() += 1; }
    }
    for (title, m) in [("own time", own), ("including callees", all)] {
        let mut v: Vec<_> = m.into_iter().collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1));
        eprintln!("[prof] {title}, {take} samples");
        for (s, k) in v.iter().take(if title == "own time" { 1500 } else { 45 }) { eprintln!("[prof] {:5.1}% {s}", *k as f64 * 100.0 / take as f64); }
    }
}
