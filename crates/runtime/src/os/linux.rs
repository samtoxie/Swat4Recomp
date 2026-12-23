use crate::guest::read;
use abi::DISPATCH_TABLE;
use std::ffi::{c_void, CStr, CString};
use std::fs::File;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};

// ---- memory ----
const RW: i32 = libc::PROT_READ | libc::PROT_WRITE;
const LAZY: i32 = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;

/// Maps zeroed memory at an exact address.
pub fn map_at(at: u64, size: u64) -> bool {
    let p = unsafe { libc::mmap(at as *mut _, size as usize, RW, LAZY | libc::MAP_FIXED_NOREPLACE, -1, 0) };
    if p == libc::MAP_FAILED { return false; }
    // Old kernels treat the address as a hint.
    if p as u64 != at { unsafe { libc::munmap(p, size as usize) }; return false; }
    true
}
/// Maps zeroed memory below 2 GiB. `aligned` asks for 64 KiB alignment.
pub fn map_low(size: u32, aligned: bool) -> Option<u32> {
    let slack = if aligned { 0x10000 } else { 0 };
    let p = unsafe { libc::mmap(std::ptr::null_mut(), size.checked_add(slack)? as usize, RW, LAZY | libc::MAP_32BIT, -1, 0) };
    if p == libc::MAP_FAILED { return None; }
    let raw = p as usize as u32;
    if !aligned { return Some(raw); }
    let p = (raw + 0xffff) & !0xffff;
    // Trim the slack on both sides.
    if p > raw { unmap(raw, p - raw); }
    if raw + slack > p { unmap(p + size, raw + slack - p); }
    Some(p)
}
pub fn unmap(p: u32, size: u32) { unsafe { libc::munmap(p as usize as *mut _, size as usize); } }
/// Gives the memory back; it reads as zero afterwards.
pub fn discard(p: u32, size: u32) { unsafe { libc::madvise(p as usize as *mut _, size as usize, libc::MADV_DONTNEED); } }
/// Whether whole pages are mapped, without touching them.
pub fn readable(page: u32, len: usize) -> bool { unsafe { libc::msync(page as usize as *mut _, len, libc::MS_ASYNC) == 0 } }
/// The dispatch table: 32 GiB of address space, of which little is ever used.
pub fn reserve_table() -> bool { map_at(DISPATCH_TABLE, 8 << 32) }
/// Maps `size` bytes of code from a file.
pub fn map_code(f: &File, offset: u64, size: usize) -> std::io::Result<*const u8> {
    use std::os::fd::AsRawFd;
    let p = unsafe { libc::mmap(std::ptr::null_mut(), size, libc::PROT_READ | libc::PROT_EXEC, libc::MAP_PRIVATE, f.as_raw_fd(), offset as i64) };
    if p == libc::MAP_FAILED { return Err(std::io::Error::last_os_error()); }
    Ok(p as *const u8)
}

// ---- waiting ----
/// Sleeps while `a` holds `v`, for at most a millisecond.
pub fn wait_address(a: &AtomicI32, v: i32) {
    let t = libc::timespec { tv_sec: 0, tv_nsec: 1_000_000 };
    unsafe { libc::syscall(libc::SYS_futex, a.as_ptr(), libc::FUTEX_WAIT | libc::FUTEX_PRIVATE_FLAG, v, &t) };
}
pub fn wake_address(a: &AtomicI32) { unsafe { libc::syscall(libc::SYS_futex, a.as_ptr(), libc::FUTEX_WAKE | libc::FUTEX_PRIVATE_FLAG, 1) }; }

// ---- libraries ----
pub const SDL: &str = "libSDL3.so.0";
pub const OPENAL: &str = "libopenal.so.1";
/// Where build-dxvk.sh leaves its library, from the build directory of the game; then the system's.
pub const D3D9: [&str; 2] = ["../dxvk/lib/libdxvk_d3d9.so.0", "libdxvk_d3d9.so.0"];
/// Null if it cannot be loaded.
pub fn open_library(name: &str) -> *mut c_void {
    let n = CString::new(name).unwrap();
    unsafe { libc::dlopen(n.as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL) }
}
pub fn symbol(lib: *mut c_void, name: &CStr) -> *mut c_void { if lib.is_null() { lib } else { unsafe { libc::dlsym(lib, name.as_ptr()) } } }

// ---- other ----
/// Seconds east of UTC at a Unix time.
pub fn utc_offset(t: i64) -> i64 { unsafe { let mut o: libc::tm = std::mem::zeroed(); libc::localtime_r(&t, &mut o); o.tm_gmtoff } }
pub fn random(b: &mut [u8]) -> bool { unsafe { libc::getrandom(b.as_mut_ptr() as *mut _, b.len(), 0) == b.len() as isize } }
/// An unnamed file that disappears when closed.
pub fn memory_file() -> std::io::Result<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: a new descriptor that nothing else owns.
    match unsafe { libc::memfd_create(c"swat4".as_ptr(), libc::MFD_CLOEXEC) } { -1 => Err(std::io::Error::last_os_error()), fd => Ok(unsafe { File::from_raw_fd(fd) }) }
}
pub fn make_writable(p: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o644));
}
/// Default place for settings, logs and saves.
pub fn data_dir() -> Option<PathBuf> {
    let var = |n: &str| std::env::var_os(n).map(PathBuf::from);
    Some(var("XDG_DATA_HOME").or_else(|| Some(var("HOME")?.join(".local/share")))?.join("swatrecomp"))
}

// ---- process ----
/// Ends the process after some seconds, whatever it is stuck in.
pub fn exit_after(seconds: u32) { unsafe { libc::alarm(seconds); } }

type Handler = unsafe extern "C" fn(i32, *mut libc::siginfo_t, *mut c_void);
unsafe fn handle(signals: &[i32], f: Handler) {
    let mut sa: libc::sigaction = std::mem::zeroed();
    sa.sa_sigaction = f as usize;
    sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
    for &s in signals { libc::sigaction(s, &sa, std::ptr::null_mut()); }
}
unsafe fn pc(ctx: *mut c_void) -> u64 { (*(ctx as *const libc::ucontext_t)).uc_mcontext.gregs[libc::REG_RIP as usize] as u64 }

static MAIN_THREAD: AtomicU64 = AtomicU64::new(0);
/// Reports faults through `loader::report_fault`. The first caller is the main guest thread.
pub fn install_fault_handler() {
    unsafe extern "C" fn on_fault(sig: i32, info: *mut libc::siginfo_t, ctx: *mut c_void) {
        libc::signal(sig, libc::SIG_DFL);
        crate::loader::report_fault(&format!("signal {sig}"), (*info).si_addr() as u64, pc(ctx));
        libc::_exit(71);
    }
    unsafe extern "C" fn on_where(_: i32, _: *mut libc::siginfo_t, ctx: *mut c_void) { crate::loader::report_where(pc(ctx), true); }
    unsafe {
        handle(&[libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE], on_fault);
        handle(&[libc::SIGUSR1], on_where);
        if MAIN_THREAD.swap(libc::pthread_self() as u64, Ordering::SeqCst) == 0 { crate::prof::start(libc::pthread_self()); }
    }
}
/// SIGTERM/SIGINT: say where the main guest thread is, flush its files, exit.
/// Must run before any other thread starts, so they inherit the signal mask.
pub fn watch_stop() {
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
            if t != 0 && crate::loader::loaded() {
                libc::pthread_kill(t as libc::pthread_t, libc::SIGUSR1);
                std::thread::sleep(std::time::Duration::from_millis(500));
                crate::helpers::flush_guest();
            }
            libc::_exit(128 + sig);
        });
    }
}

/// Sockets. SOCKET values are file descriptors; sockaddr has the same layout on both systems.
pub mod net {
    use super::*;
    use crate::guest::write;
    pub type Net = Result<u32, u32>;

    fn winerr(e: i32) -> u32 {
        match e {
            libc::EWOULDBLOCK | libc::EINPROGRESS => 10035, libc::EALREADY => 10037, libc::ENOTSOCK | libc::EBADF => 10038,
            libc::EMSGSIZE => 10040, libc::EADDRINUSE => 10048, libc::EADDRNOTAVAIL => 10049, libc::ENETDOWN => 10050,
            libc::ENETUNREACH => 10051, libc::ECONNABORTED => 10053, libc::ECONNRESET | libc::EPIPE => 10054, libc::ENOBUFS => 10055,
            libc::EISCONN => 10056, libc::ENOTCONN => 10057, libc::ETIMEDOUT => 10060, libc::ECONNREFUSED => 10061,
            libc::EHOSTUNREACH => 10065, libc::EACCES => 10013, libc::EFAULT => 10014, libc::EINTR => 10004, _ => 10022,
        }
    }
    fn check(r: isize) -> Net { if r < 0 { Err(winerr(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))) } else { Ok(r as u32) } }
    fn ptr<T>(a: u32) -> *mut T { a as usize as *mut T }
    /// Winsock and Linux only share the plain option layout for these.
    fn option(level: u32, name: u32) -> Result<(i32, i32), u32> {
        Ok(match (level, name) {
            (6, 1) => (libc::IPPROTO_TCP, libc::TCP_NODELAY),
            (0xffff, n) => (libc::SOL_SOCKET, match n { 4 => libc::SO_REUSEADDR, 8 => libc::SO_KEEPALIVE, 0x20 => libc::SO_BROADCAST, 0x1001 => libc::SO_SNDBUF,
                0x1002 => libc::SO_RCVBUF, 0x1007 => libc::SO_ERROR, _ => return Err(10042) }),
            _ => return Err(10042),
        })
    }
    pub fn getsockopt(a: &[u32]) -> Net {
        let (l, n) = option(a[1], a[2])?;
        let r = check(unsafe { libc::getsockopt(a[0] as i32, l, n, ptr(a[3]), ptr(a[4])) } as isize);
        if n == libc::SO_ERROR { let e: i32 = read(a[3]); write(a[3], if e == 0 { 0 } else { winerr(e) }); }
        r
    }
    pub fn setsockopt(a: &[u32]) -> Net {
        // SO_LINGER has 16-bit fields on Windows.
        if (a[1], a[2]) == (0xffff, 0x80) {
            let l = libc::linger { l_onoff: read::<u16>(a[3]) as i32, l_linger: read::<u16>(a[3] + 2) as i32 };
            return check(unsafe { libc::setsockopt(a[0] as i32, libc::SOL_SOCKET, libc::SO_LINGER, &l as *const _ as *const _, 8) } as isize);
        }
        // ~SO_LINGER (SO_DONTLINGER) is already the default behaviour.
        if (a[1], a[2]) == (0xffff, !0x80) { return Ok(0); }
        let (l, n) = option(a[1], a[2])?;
        check(unsafe { libc::setsockopt(a[0] as i32, l, n, ptr(a[3]), a[4]) } as isize)
    }
    pub fn ioctl(a: &[u32]) -> Net {
        let op = match a[1] { 0x8004_667e => libc::FIONBIO, 0x4004_667f => libc::FIONREAD, _ => return Err(10022) };
        check(unsafe { libc::ioctl(a[0] as i32, op, ptr::<i32>(a[2])) } as isize)
    }
    /// Which of the read, write and error sockets are ready. No timeout waits forever.
    pub fn select(sets: &[Vec<u32>; 3], timeout: Option<[i32; 2]>) -> Result<[Vec<u32>; 3], u32> {
        let events = [libc::POLLIN, libc::POLLOUT, libc::POLLPRI];
        let mut p: Vec<libc::pollfd> = sets.iter().zip(events).flat_map(|(s, ev)| s.iter().map(move |&fd| libc::pollfd { fd: fd as i32, events: ev, revents: 0 })).collect();
        let ms = timeout.map_or(-1, |t| t[0] * 1000 + (t[1] + 999) / 1000);
        check(unsafe { libc::poll(p.as_mut_ptr(), p.len() as u64, ms) } as isize)?;
        let mut out = [vec![], vec![], vec![]];
        let mut k = 0;
        for ((s, ev), o) in sets.iter().zip(events).zip(&mut out) {
            let want = if ev == libc::POLLPRI { ev | libc::POLLERR } else { ev | libc::POLLHUP };
            for &fd in s { if p[k].revents & want != 0 { o.push(fd); } k += 1; }
        }
        Ok(out)
    }
    pub fn accept(a: &[u32]) -> Net { check(unsafe { libc::accept(a[0] as i32, ptr(a[1]), ptr(a[2])) } as isize) }
    pub fn bind(a: &[u32]) -> Net { check(unsafe { libc::bind(a[0] as i32, ptr(a[1]), a[2]) } as isize) }
    pub fn close(a: &[u32]) -> Net { check(unsafe { libc::close(a[0] as i32) } as isize) }
    pub fn connect(a: &[u32]) -> Net { check(unsafe { libc::connect(a[0] as i32, ptr(a[1]), a[2]) } as isize) }
    pub fn getpeername(a: &[u32]) -> Net { check(unsafe { libc::getpeername(a[0] as i32, ptr(a[1]), ptr(a[2])) } as isize) }
    pub fn getsockname(a: &[u32]) -> Net { check(unsafe { libc::getsockname(a[0] as i32, ptr(a[1]), ptr(a[2])) } as isize) }
    pub fn listen(a: &[u32]) -> Net { check(unsafe { libc::listen(a[0] as i32, a[1] as i32) } as isize) }
    pub fn recv(a: &[u32]) -> Net { check(unsafe { libc::recv(a[0] as i32, ptr(a[1]), a[2] as usize, a[3] as i32 & 3) }) }
    pub fn recvfrom(a: &[u32]) -> Net { check(unsafe { libc::recvfrom(a[0] as i32, ptr(a[1]), a[2] as usize, a[3] as i32 & 3, ptr(a[4]), ptr(a[5])) }) }
    pub fn send(a: &[u32]) -> Net { check(unsafe { libc::send(a[0] as i32, ptr(a[1]), a[2] as usize, a[3] as i32 & 1 | libc::MSG_NOSIGNAL) }) }
    pub fn sendto(a: &[u32]) -> Net { check(unsafe { libc::sendto(a[0] as i32, ptr(a[1]), a[2] as usize, libc::MSG_NOSIGNAL, ptr(a[4]), a[5]) }) }
    pub fn shutdown(a: &[u32]) -> Net { check(unsafe { libc::shutdown(a[0] as i32, a[1] as i32) } as isize) }
    pub fn socket(a: &[u32]) -> Net { check(unsafe { libc::socket(a[0] as i32, a[1] as i32 & 0xf, a[2] as i32) } as isize) }
}
