use abi::DISPATCH_TABLE;
use std::ffi::{c_void, CStr};
use std::fs::File;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::Diagnostics::Debug::*;
use windows_sys::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTime};

// ---- memory ----
/// Maps zeroed memory at an exact address (a multiple of 64 KiB).
pub fn map_at(at: u64, size: u64) -> bool {
    let p = unsafe { VirtualAlloc(at as *const _, size as usize, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
    if p.is_null() { return false; }
    // Windows rounds the address down.
    if p as u64 != at { unsafe { VirtualFree(p, 0, MEM_RELEASE) }; return false; }
    true
}
/// Maps zeroed memory below 2 GiB, always aligned to 64 KiB. Like Linux's MAP_32BIT it starts at 1 GiB,
/// out of the way of the images; the rest is for when that is full.
pub fn map_low(size: u32, _aligned: bool) -> Option<u32> {
    let size = size.checked_next_multiple_of(0x1000)?;
    [0x4000_0000usize, 0x1_0000].into_iter().find_map(|low| {
        let mut limits = MEM_ADDRESS_REQUIREMENTS { LowestStartingAddress: low as *mut _, HighestEndingAddress: 0x7ffd_ffff as *mut _, Alignment: 0 };
        let mut p: MEM_EXTENDED_PARAMETER = unsafe { std::mem::zeroed() };
        p.Anonymous1._bitfield = MemExtendedParameterAddressRequirements as u64;
        p.Anonymous2.Pointer = &mut limits as *mut _ as *mut _;
        let r = unsafe { VirtualAlloc2(null_mut(), null(), size as usize, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE, &mut p, 1) };
        (!r.is_null()).then_some(r as usize as u32)
    })
}
/// Only whole mappings can be released.
pub fn unmap(p: u32, _size: u32) { unsafe { VirtualFree(p as usize as *mut _, 0, MEM_RELEASE); } }
/// Gives the memory back; it reads as zero afterwards.
pub fn discard(p: u32, size: u32) {
    unsafe {
        VirtualFree(p as usize as *mut _, size as usize, MEM_DECOMMIT);
        VirtualAlloc(p as usize as *const _, size as usize, MEM_COMMIT, PAGE_READWRITE);
    }
}
fn query(at: usize) -> Option<MEMORY_BASIC_INFORMATION> {
    let mut m: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    (unsafe { VirtualQuery(at as *const _, &mut m, size_of::<MEMORY_BASIC_INFORMATION>()) } != 0).then_some(m)
}
/// Whether whole pages are mapped, without touching them.
pub fn readable(page: u32, len: usize) -> bool {
    let (mut at, end) = (page as usize, page as usize + len);
    while at < end {
        match query(at) {
            Some(m) if m.State == MEM_COMMIT && m.Protect & (PAGE_NOACCESS | PAGE_GUARD) == 0 => at = m.BaseAddress as usize + m.RegionSize,
            _ => return false,
        }
    }
    true
}
const TABLE_SIZE: u64 = 8 << 32;
/// The dispatch table: 32 GiB of address space, of which little is ever used.
/// `on_exception` commits the parts that are touched.
pub fn reserve_table() -> bool {
    unsafe {
        let p = VirtualAlloc(DISPATCH_TABLE as *const _, TABLE_SIZE as usize, MEM_RESERVE, PAGE_READWRITE);
        p as u64 == DISPATCH_TABLE && !AddVectoredExceptionHandler(1, Some(on_exception)).is_null()
    }
}
/// Start of each block of recompiled code.
static CODE: Mutex<Vec<usize>> = Mutex::new(vec![]);
/// Loads `size` bytes of code from a file.
pub fn map_code(f: &File, offset: u64, size: usize) -> std::io::Result<*const u8> {
    use std::os::windows::fs::FileExt;
    unsafe {
        let p = VirtualAlloc(null(), size.max(1), MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) as *mut u8;
        if p.is_null() { return Err(std::io::Error::last_os_error()); }
        let b = std::slice::from_raw_parts_mut(p, size);
        let mut n = 0;
        while n < size {
            match f.seek_read(&mut b[n..], offset + n as u64)? { 0 => return Err(std::io::ErrorKind::UnexpectedEof.into()), k => n += k }
        }
        let mut old = 0;
        if VirtualProtect(p as *const _, size.max(1), PAGE_EXECUTE_READ, &mut old) == 0 { return Err(std::io::Error::last_os_error()); }
        FlushInstructionCache(GetCurrentProcess(), p as *const _, size);
        CODE.lock().unwrap().push(p as usize);
        Ok(p)
    }
}

// ---- waiting ----
/// Sleeps while `a` holds `v`, for at most a millisecond.
pub fn wait_address(a: &AtomicI32, v: i32) { unsafe { WaitOnAddress(a.as_ptr() as *const _, &v as *const _ as *const _, 4, 1); } }
pub fn wake_address(a: &AtomicI32) { unsafe { WakeByAddressSingle(a.as_ptr() as *const _) } }

// ---- libraries ----
pub const SDL: &str = "SDL3.dll";
/// The name OpenAL Soft ships its 64-bit library under.
pub const OPENAL: &str = "soft_oal.dll";
/// DXVK's if it lies next to swat4.exe, else the system's.
pub const D3D9: [&str; 1] = ["d3d9.dll"];
fn wide(s: &str) -> Vec<u16> { s.encode_utf16().chain([0]).collect() }
/// Null if it cannot be loaded.
pub fn open_library(name: &str) -> *mut c_void { unsafe { LoadLibraryW(wide(name).as_ptr()) } }
pub fn symbol(lib: *mut c_void, name: &CStr) -> *mut c_void {
    if lib.is_null() { return lib; }
    unsafe { GetProcAddress(lib, name.as_ptr() as *const u8) }.map_or(null_mut(), |f| f as *mut c_void)
}

// ---- other ----
/// Seconds east of UTC at a Unix time.
pub fn utc_offset(t: i64) -> i64 {
    const EPOCH: i64 = 11_644_473_600;
    let ticks = ((t + EPOCH) * 10_000_000) as u64;
    unsafe {
        let (mut utc, mut local, mut out) = (std::mem::zeroed(), std::mem::zeroed(), FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 });
        let ft = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
        if FileTimeToSystemTime(&ft, &mut utc) == 0 || SystemTimeToTzSpecificLocalTime(null(), &utc, &mut local) == 0 || SystemTimeToFileTime(&local, &mut out) == 0 { return 0; }
        ((out.dwHighDateTime as i64) << 32 | out.dwLowDateTime as i64) / 10_000_000 - EPOCH - t
    }
}
pub fn random(b: &mut [u8]) -> bool { unsafe { BCryptGenRandom(null_mut(), b.as_mut_ptr(), b.len() as u32, BCRYPT_USE_SYSTEM_PREFERRED_RNG) == 0 } }
/// A file that disappears when closed.
pub fn memory_file() -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    static N: AtomicU32 = AtomicU32::new(0);
    let name = format!("swat4-{}-{}.tmp", std::process::id(), N.fetch_add(1, Ordering::Relaxed));
    std::fs::OpenOptions::new().read(true).write(true).create_new(true).attributes(FILE_ATTRIBUTE_TEMPORARY).custom_flags(FILE_FLAG_DELETE_ON_CLOSE).open(std::env::temp_dir().join(name))
}
pub fn make_writable(p: &std::path::Path) {
    if let Ok(m) = std::fs::metadata(p) {
        let mut m = m.permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        m.set_readonly(false);
        let _ = std::fs::set_permissions(p, m);
    }
}
/// Default place for settings, logs and saves.
pub fn data_dir() -> Option<PathBuf> { Some(PathBuf::from(std::env::var_os("LOCALAPPDATA")?).join("swatrecomp")) }

// ---- process ----
fn exit_now(code: u32) -> ! { unsafe { TerminateProcess(GetCurrentProcess(), code); } std::process::abort() }
/// Ends the process after some seconds, whatever it is stuck in.
pub fn exit_after(seconds: u32) { std::thread::spawn(move || { std::thread::sleep(std::time::Duration::from_secs(seconds as u64)); exit_now(142) }); }

/// Address a memory fault was about, else 0.
unsafe fn fault_address(r: &EXCEPTION_RECORD) -> u64 {
    if matches!(r.ExceptionCode, EXCEPTION_ACCESS_VIOLATION | EXCEPTION_IN_PAGE_ERROR) { r.ExceptionInformation[1] as u64 } else { 0 }
}
unsafe fn fatal(r: &EXCEPTION_RECORD) -> ! {
    // A fault while reporting one.
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Ordering::SeqCst) { exit_now(71) }
    crate::loader::report_fault(&format!("exception {:08x}", r.ExceptionCode as u32), fault_address(r), r.ExceptionAddress as u64);
    exit_now(71)
}
/// Sees every exception first: grows the dispatch table, and reports faults of the game and the runtime.
/// Other libraries may handle theirs.
unsafe extern "system" fn on_exception(e: *mut EXCEPTION_POINTERS) -> i32 {
    let r = &*(*e).ExceptionRecord;
    let at = fault_address(r);
    if r.ExceptionCode == EXCEPTION_ACCESS_VIOLATION && (DISPATCH_TABLE..DISPATCH_TABLE + TABLE_SIZE).contains(&at)
        && !VirtualAlloc((at & !0xffff) as *const _, 0x10000, MEM_COMMIT, PAGE_READWRITE).is_null() { return EXCEPTION_CONTINUE_EXECUTION; }
    if !matches!(r.ExceptionCode, EXCEPTION_ACCESS_VIOLATION | EXCEPTION_IN_PAGE_ERROR | EXCEPTION_ILLEGAL_INSTRUCTION | EXCEPTION_PRIV_INSTRUCTION
        | EXCEPTION_INT_DIVIDE_BY_ZERO | EXCEPTION_INT_OVERFLOW | EXCEPTION_STACK_OVERFLOW) { return EXCEPTION_CONTINUE_SEARCH; }
    // Jumps to nowhere have no allocation.
    let base = query(r.ExceptionAddress as usize).map_or(0, |m| m.AllocationBase as usize);
    if base == 0 || base == GetModuleHandleW(null()) as usize || CODE.try_lock().is_ok_and(|c| c.contains(&base)) { fatal(r) }
    EXCEPTION_CONTINUE_SEARCH
}
unsafe extern "system" fn on_unhandled(e: *const EXCEPTION_POINTERS) -> i32 { fatal(&*(*e).ExceptionRecord) }

static MAIN_THREAD: AtomicU32 = AtomicU32::new(0);
/// Reports faults through `loader::report_fault`. The first caller is the main guest thread.
pub fn install_fault_handler() {
    unsafe {
        SetUnhandledExceptionFilter(Some(on_unhandled));
        let _ = MAIN_THREAD.compare_exchange(0, GetCurrentThreadId(), Ordering::SeqCst, Ordering::SeqCst);
    }
}
#[repr(align(16))]
struct Aligned(CONTEXT);
/// Where the main guest thread is running.
unsafe fn main_pc() -> Option<u64> {
    let id = MAIN_THREAD.load(Ordering::SeqCst);
    let t = OpenThread(THREAD_GET_CONTEXT | THREAD_SUSPEND_RESUME, 0, id);
    if id == 0 || t.is_null() { return None; }
    let mut c = Aligned(std::mem::zeroed());
    c.0.ContextFlags = CONTEXT_CONTROL_AMD64;
    SuspendThread(t);
    let ok = GetThreadContext(t, &mut c.0) != 0;
    // Resume before printing: it may hold a lock that needs.
    ResumeThread(t);
    CloseHandle(t);
    ok.then_some(c.0.Rip)
}
/// Ctrl+C, Ctrl+Break, closing the console: say where the main guest thread is, flush its files, exit.
pub fn watch_stop() {
    unsafe extern "system" fn on_ctrl(kind: u32) -> i32 {
        eprintln!("\nstopped by console event {kind}");
        if crate::loader::loaded() {
            if let Some(pc) = main_pc() { crate::loader::report_where(pc, false); }
            crate::helpers::flush_guest();
        }
        exit_now(128 + 2)
    }
    unsafe { SetConsoleCtrlHandler(Some(on_ctrl), 1); }
}

/// Sockets. The guest's constants and structures are Winsock's own, so arguments pass straight through.
/// Handles fit in 32 bits.
pub mod net {
    use std::sync::Once;
    use windows_sys::Win32::Networking::WinSock as ws;
    pub type Net = Result<u32, u32>;

    fn check(r: i32) -> Net { if r == ws::SOCKET_ERROR { Err(unsafe { ws::WSAGetLastError() } as u32) } else { Ok(r as u32) } }
    fn handle(s: ws::SOCKET) -> Net { if s == ws::INVALID_SOCKET { check(ws::SOCKET_ERROR) } else { Ok(s as u32) } }
    fn s(a: &[u32]) -> ws::SOCKET { a[0] as ws::SOCKET }
    fn ptr<T>(a: u32) -> *mut T { a as usize as *mut T }

    pub fn getsockopt(a: &[u32]) -> Net { check(unsafe { ws::getsockopt(s(a), a[1] as i32, a[2] as i32, ptr(a[3]), ptr(a[4])) }) }
    pub fn setsockopt(a: &[u32]) -> Net { check(unsafe { ws::setsockopt(s(a), a[1] as i32, a[2] as i32, ptr(a[3]), a[4] as i32) }) }
    pub fn ioctl(a: &[u32]) -> Net { check(unsafe { ws::ioctlsocket(s(a), a[1] as i32, ptr(a[2])) }) }
    /// Which of the read, write and error sockets are ready. No timeout waits forever.
    pub fn select(sets: &[Vec<u32>; 3], timeout: Option<[i32; 2]>) -> Result<[Vec<u32>; 3], u32> {
        let mut f = sets.each_ref().map(|v| {
            let mut f = ws::FD_SET { fd_count: v.len() as u32, fd_array: [0; 64] };
            for (to, &from) in f.fd_array.iter_mut().zip(v) { *to = from as usize; }
            f
        });
        let t = timeout.map(|t| ws::TIMEVAL { tv_sec: t[0], tv_usec: t[1] });
        let [r, w, e] = f.each_mut().map(|x| if x.fd_count == 0 { std::ptr::null_mut() } else { x as *mut _ });
        check(unsafe { ws::select(0, r, w, e, t.as_ref().map_or(std::ptr::null(), |t| t as *const _)) })?;
        Ok(f.map(|x| x.fd_array[..x.fd_count as usize].iter().map(|&s| s as u32).collect()))
    }
    pub fn accept(a: &[u32]) -> Net { handle(unsafe { ws::accept(s(a), ptr(a[1]), ptr(a[2])) }) }
    pub fn bind(a: &[u32]) -> Net { check(unsafe { ws::bind(s(a), ptr(a[1]), a[2] as i32) }) }
    pub fn close(a: &[u32]) -> Net { check(unsafe { ws::closesocket(s(a)) }) }
    pub fn connect(a: &[u32]) -> Net { check(unsafe { ws::connect(s(a), ptr(a[1]), a[2] as i32) }) }
    pub fn getpeername(a: &[u32]) -> Net { check(unsafe { ws::getpeername(s(a), ptr(a[1]), ptr(a[2])) }) }
    pub fn getsockname(a: &[u32]) -> Net { check(unsafe { ws::getsockname(s(a), ptr(a[1]), ptr(a[2])) }) }
    pub fn listen(a: &[u32]) -> Net { check(unsafe { ws::listen(s(a), a[1] as i32) }) }
    pub fn recv(a: &[u32]) -> Net { check(unsafe { ws::recv(s(a), ptr(a[1]), a[2] as i32, a[3] as i32) }) }
    pub fn recvfrom(a: &[u32]) -> Net { check(unsafe { ws::recvfrom(s(a), ptr(a[1]), a[2] as i32, a[3] as i32, ptr(a[4]), ptr(a[5])) }) }
    pub fn send(a: &[u32]) -> Net { check(unsafe { ws::send(s(a), ptr(a[1]), a[2] as i32, a[3] as i32) }) }
    pub fn sendto(a: &[u32]) -> Net { check(unsafe { ws::sendto(s(a), ptr(a[1]), a[2] as i32, a[3] as i32, ptr(a[4]), a[5] as i32) }) }
    pub fn shutdown(a: &[u32]) -> Net { check(unsafe { ws::shutdown(s(a), a[1] as i32) }) }
    pub fn socket(a: &[u32]) -> Net {
        static START: Once = Once::new();
        START.call_once(|| unsafe { let mut d = std::mem::zeroed(); ws::WSAStartup(0x202, &mut d); });
        handle(unsafe { ws::socket(a[0] as i32, a[1] as i32, a[2] as i32) })
    }
}
