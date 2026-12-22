//! Handles, threads and waitable objects.
use super::{apis, set_error, text};
use crate::guest::*;
use abi::*;
use std::collections::HashMap;
use std::fs::File;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Default)]
pub struct Signal { state: Mutex<State>, wake: Condvar }
#[derive(Default)]
struct State { count: u32, max: u32, manual: bool, owner: u32, depth: u32, exit: u32, suspended: bool }

pub enum Object {
    File(Mutex<File>),
    Mapping(Mutex<File>),
    Directory,
    Find(Mutex<Vec<(String, (u32, u64, u64))>>),
    /// `count` > 0 means signalled.
    Event(Signal), Semaphore(Signal), Mutant(Signal), Thread(Signal),
}
static HANDLES: Mutex<Option<(u32, HashMap<u32, Arc<Object>>)>> = Mutex::new(None);
static NAMES: Mutex<Option<HashMap<String, std::sync::Weak<Object>>>> = Mutex::new(None);

pub fn add(o: Object) -> u32 { add_shared(Arc::new(o)) }
fn add_shared(o: Arc<Object>) -> u32 {
    let mut g = HANDLES.lock().unwrap();
    let (next, map) = g.get_or_insert_with(|| (0x100, HashMap::new()));
    *next += 4;
    map.insert(*next, o);
    *next
}
pub fn get(h: u32) -> Option<Arc<Object>> { HANDLES.lock().unwrap().as_ref()?.1.get(&h).cloned() }
pub fn close(h: u32) -> u32 { HANDLES.lock().unwrap().as_mut().is_some_and(|g| g.1.remove(&h).is_some()) as u32 }

fn named(c: &Cpu, name: u32, wide: bool, make: impl FnOnce() -> Object) -> u32 {
    set_error(c, 0);
    if name == 0 { return add(make()); }
    let n = text(name, wide);
    let mut g = NAMES.lock().unwrap();
    let m = g.get_or_insert_with(HashMap::new);
    if let Some(o) = m.get(&n).and_then(|w| w.upgrade()) { set_error(c, 183); return add_shared(o); }
    let o = Arc::new(make());
    m.insert(n, Arc::downgrade(&o));
    add_shared(o)
}
fn signal(count: u32, max: u32, manual: bool) -> Signal {
    Signal { state: Mutex::new(State { count, max, manual, ..State::default() }), wake: Condvar::new() }
}
fn tid(c: &Cpu) -> u32 { read(c.fs_base + 0x24) }

fn wait(c: &mut Cpu, a: &[u32]) -> HostResult {
    let Some(o) = get(a[0]) else { set_error(c, 6); return Ok(u32::MAX) };
    let (s, mutant) = match &*o {
        Object::Event(s) | Object::Semaphore(s) | Object::Thread(s) => (s, false),
        Object::Mutant(s) => (s, true),
        _ => { set_error(c, 6); return Ok(u32::MAX); }
    };
    let end = (a[1] != u32::MAX).then(|| Instant::now() + Duration::from_millis(a[1] as u64));
    let me = tid(c);
    let mut g = s.state.lock().unwrap();
    loop {
        if g.count > 0 || (mutant && g.owner == me) {
            if mutant { g.count = 0; g.owner = me; g.depth += 1; } else if !g.manual { g.count -= 1; }
            return Ok(0);
        }
        g = match end {
            None => s.wake.wait(g).unwrap(),
            Some(t) => {
                let now = Instant::now();
                if now >= t { return Ok(258); }
                s.wake.wait_timeout(g, t - now).unwrap().0
            }
        };
    }
}
fn set(h: u32, f: impl FnOnce(&mut State) -> bool) -> u32 {
    let o = get(h);
    let Some(Object::Event(s) | Object::Semaphore(s) | Object::Mutant(s) | Object::Thread(s)) = o.as_deref() else { return 0 };
    let ok = f(&mut s.state.lock().unwrap());
    s.wake.notify_all();
    ok as u32
}

/// "Resume address" of a finished thread: unwinds every frame up to the thread's start.
const THREAD_EXIT: u32 = 0xEFFF_FFE0;

fn create_thread(_: &mut Cpu, a: &[u32]) -> HostResult {
    let (start, param) = (a[2], a[3]);
    let obj = Arc::new(Object::Thread(Signal {
        state: Mutex::new(State { manual: true, exit: 259, suspended: a[4] & 4 != 0, ..State::default() }), wake: Condvar::new(),
    }));
    let cpu = new_cpu();
    if a[5] != 0 { write(a[5], tid(&cpu)); }
    let h = add_shared(obj.clone());
    // SAFETY: the Cpu is handed over whole; only the new thread uses it.
    struct Hand(Box<Cpu>);
    unsafe impl Send for Hand {}
    let hand = Hand(cpu);
    let t = std::thread::Builder::new().stack_size(64 << 20).spawn(move || {
        let hand = hand;
        let Hand(mut c) = hand;
        let Object::Thread(s) = &*obj else { unreachable!() };
        let mut g = s.state.lock().unwrap();
        while g.suspended { g = s.wake.wait(g).unwrap(); }
        drop(g);
        crate::loader::set_fault_cpu(&mut c);
        let code = match call(&mut c, start, &[param]) {
            Ok(v) => v,
            Err(Unwind(THREAD_EXIT)) => c.r[EAX],
            Err(Unwind(e)) => crate::helpers::die(&c, &format!("stray unwind to {e:08x} left a thread")),
        };
        let mut g = s.state.lock().unwrap();
        g.exit = code;
        g.count = 1;
        drop(g);
        s.wake.notify_all();
        release_cpu(&c);
    });
    Ok(if t.is_ok() { h } else { close(h); 0 })
}
fn exit_thread(c: &mut Cpu, a: &[u32]) -> HostResult {
    c.r[EAX] = a[0];
    // Every guest frame is now "gone", so all host frames return.
    c.r[ESP] = read(c.fs_base + 4);
    Err(Unwind(THREAD_EXIT))
}
fn exit_code(a: &[u32]) -> HostResult {
    let o = get(a[0]);
    let Some(Object::Thread(s)) = o.as_deref() else { return Ok(0) };
    write(a[1], s.state.lock().unwrap().exit);
    Ok(1)
}

apis! { "kernel32.dll";
    "CloseHandle"(1) |_, a| Ok(close(a[0]));
    "WaitForSingleObject"(2) wait;
    "CreateEventA"(4) |c, a| Ok(named(c, a[3], false, || Object::Event(signal(a[2].min(1), 1, a[1] != 0))));
    "CreateEventW"(4) |c, a| Ok(named(c, a[3], true, || Object::Event(signal(a[2].min(1), 1, a[1] != 0))));
    "OpenEventW"(3) |c, a| {
        let o = NAMES.lock().unwrap().as_ref().and_then(|m| m.get(&wstr(a[2]))?.upgrade());
        Ok(match o { Some(o) => add_shared(o), None => { set_error(c, 2); 0 } })
    };
    "SetEvent"(1) |_, a| Ok(set(a[0], |s| { s.count = 1; true }));
    "ResetEvent"(1) |_, a| Ok(set(a[0], |s| { s.count = 0; true }));
    "CreateSemaphoreW"(4) |c, a| Ok(named(c, a[3], true, || Object::Semaphore(signal(a[1], a[2], false))));
    "ReleaseSemaphore"(3) |_, a| Ok(set(a[0], |s| {
        if s.count + a[1] > s.max { return false; }
        if a[2] != 0 { write(a[2], s.count); }
        s.count += a[1];
        true
    }));
    "CreateMutexA"(3) |c, a| { let h = named(c, a[2], false, || Object::Mutant(signal(1, 1, false))); own(c, h, a[1]) };
    "CreateMutexW"(3) |c, a| { let h = named(c, a[2], true, || Object::Mutant(signal(1, 1, false))); own(c, h, a[1]) };
    "ReleaseMutex"(1) |_, a| Ok(set(a[0], |s| { s.depth = s.depth.saturating_sub(1); if s.depth == 0 { s.owner = 0; s.count = 1; } true }));
    "CreateThread"(6) create_thread;
    "ExitThread"(1) exit_thread;
    "ResumeThread"(1) |_, a| { let mut was = 0; set(a[0], |s| { was = s.suspended as u32; s.suspended = false; true }); Ok(was) };
    "GetExitCodeThread"(2) |_, a| exit_code(a);
    "SetThreadPriority"(2) |_, _| Ok(1);
}
/// Applies bInitialOwner to a freshly created mutex.
fn own(c: &mut Cpu, h: u32, initial: u32) -> HostResult {
    if initial != 0 && read::<u32>(c.fs_base + 0x34) != 183 { wait(c, &[h, 0])?; }
    Ok(h)
}
