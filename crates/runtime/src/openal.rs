//! OpenAL32.dll through the host's OpenAL Soft. All functions are cdecl.
use crate::guest::*;
use crate::loader;
use abi::*;
use std::collections::HashMap;
use std::ffi::{c_void, CString};
use std::sync::{Mutex, OnceLock};

/// (name, arguments, result). `i` 32-bit value or guest pointer, `f` float, `d` double,
/// `h` device or context, `s` string result, `v` nothing.
const FUNCS: &[(&str, &str, char)] = &[
    ("alEnable", "i", 'v'), ("alDisable", "i", 'v'), ("alIsEnabled", "i", 'i'),
    ("alGetBoolean", "i", 'i'), ("alGetInteger", "i", 'i'), ("alGetFloat", "i", 'f'), ("alGetDouble", "i", 'd'),
    ("alGetBooleanv", "ii", 'v'), ("alGetIntegerv", "ii", 'v'), ("alGetFloatv", "ii", 'v'), ("alGetDoublev", "ii", 'v'),
    ("alGetString", "i", 's'), ("alGetError", "", 'i'), ("alIsExtensionPresent", "i", 'i'), ("alGetEnumValue", "i", 'i'),
    ("alListeneri", "ii", 'v'), ("alListenerf", "if", 'v'), ("alListener3f", "ifff", 'v'), ("alListenerfv", "ii", 'v'),
    ("alGetListeneri", "ii", 'v'), ("alGetListenerf", "ii", 'v'), ("alGetListener3f", "iiii", 'v'), ("alGetListenerfv", "ii", 'v'),
    ("alGenSources", "ii", 'v'), ("alDeleteSources", "ii", 'v'), ("alIsSource", "i", 'i'),
    ("alSourcei", "iii", 'v'), ("alSourcef", "iif", 'v'), ("alSource3f", "iifff", 'v'), ("alSourcefv", "iii", 'v'),
    ("alGetSourcei", "iii", 'v'), ("alGetSourcef", "iii", 'v'), ("alGetSource3f", "iiiii", 'v'), ("alGetSourcefv", "iii", 'v'),
    ("alSourcePlayv", "ii", 'v'), ("alSourcePausev", "ii", 'v'), ("alSourceStopv", "ii", 'v'), ("alSourceRewindv", "ii", 'v'),
    ("alSourcePlay", "i", 'v'), ("alSourcePause", "i", 'v'), ("alSourceStop", "i", 'v'), ("alSourceRewind", "i", 'v'),
    ("alGenBuffers", "ii", 'v'), ("alDeleteBuffers", "ii", 'v'), ("alIsBuffer", "i", 'i'), ("alBufferData", "iiiii", 'v'),
    ("alGetBufferi", "iii", 'v'), ("alGetBufferf", "iii", 'v'),
    ("alSourceQueueBuffers", "iii", 'v'), ("alSourceUnqueueBuffers", "iii", 'v'),
    ("alDistanceModel", "i", 'v'), ("alDopplerFactor", "f", 'v'), ("alDopplerVelocity", "f", 'v'),
    ("alcOpenDevice", "i", 'h'), ("alcCloseDevice", "h", 'i'), ("alcCreateContext", "hi", 'h'), ("alcMakeContextCurrent", "h", 'i'),
    ("alcProcessContext", "h", 'v'), ("alcSuspendContext", "h", 'v'), ("alcDestroyContext", "h", 'v'), ("alcGetError", "h", 'i'),
    ("alcGetCurrentContext", "", 'h'), ("alcGetContextsDevice", "h", 'h'), ("alcGetString", "hi", 's'), ("alcGetIntegerv", "hiii", 'v'),
    ("alcIsExtensionPresent", "hi", 'i'), ("alcGetEnumValue", "hi", 'i'),
    ("alcCaptureOpenDevice", "iiii", 'h'), ("alcCaptureCloseDevice", "h", 'i'), ("alcCaptureStart", "h", 'v'), ("alcCaptureStop", "h", 'v'),
    ("alcCaptureSamples", "hii", 'v'),
];

fn library() -> *mut c_void {
    static L: OnceLock<usize> = OnceLock::new();
    *L.get_or_init(|| unsafe { libc::dlopen(c"libopenal.so.1".as_ptr(), libc::RTLD_NOW) } as usize) as *mut c_void
}
pub fn available() -> bool { !library().is_null() }

struct Entry { args: &'static str, ret: char, f: usize }
fn table() -> &'static HashMap<&'static str, Entry> {
    static T: OnceLock<HashMap<&'static str, Entry>> = OnceLock::new();
    T.get_or_init(|| FUNCS.iter().filter_map(|&(n, args, ret)| {
        let s = CString::new(n).unwrap();
        let f = unsafe { libc::dlsym(library(), s.as_ptr()) } as usize;
        (f != 0).then_some((n, Entry { args, ret, f }))
    }).collect())
}
/// 64-bit host pointers behind small guest tokens.
static HANDLES: Mutex<Vec<u64>> = Mutex::new(vec![]);
fn token(p: u64) -> u32 {
    if p == 0 { return 0; }
    let mut g = HANDLES.lock().unwrap();
    let k = g.iter().position(|&x| x == p).unwrap_or_else(|| { g.push(p); g.len() - 1 });
    0x70_0000 + k as u32 * 4
}
fn host(t: u32) -> u64 { if t == 0 { 0 } else { HANDLES.lock().unwrap().get((t.wrapping_sub(0x70_0000) / 4) as usize).copied().unwrap_or(0) } }

/// Strings (possibly double-NUL lists) are copied once; the guest may keep the pointer.
unsafe fn string(p: *const u8, list: bool) -> u32 {
    if p.is_null() { return 0; }
    static S: Mutex<Option<HashMap<Vec<u8>, u32>>> = Mutex::new(None);
    let mut n = 0;
    while *p.add(n) != 0 || (list && *p.add(n + 1) != 0) { n += 1; }
    let mut b = std::slice::from_raw_parts(p, n).to_vec();
    b.extend([0, 0]);
    let mut g = S.lock().unwrap();
    *g.get_or_insert_with(HashMap::new).entry(b.clone()).or_insert_with(|| { let q = alloc(b.len() as u32, false); put_bytes(q, &b); q })
}

/// Buffers queued before they were given data, per source. The game starts speech that way and
/// fills the buffers once the file has been read. OpenAL of 2005 took them and finished them at
/// once; OpenAL Soft refuses the whole call, so they are kept here and reported as processed.
static EMPTY: Mutex<Option<HashMap<u32, Vec<u32>>>> = Mutex::new(None);

/// Handles the part of a source call that concerns empty buffers; Some = nothing left to do.
fn empties(name: &str, a: &[u64; 6]) -> Option<u32> {
    let mut g = EMPTY.lock().unwrap();
    let map = g.get_or_insert_with(HashMap::new);
    let (source, n) = (a[0] as u32, a[1] as i32 as i64);
    match name {
        "alSourceQueueBuffers" => {
            let get = function::<unsafe extern "C" fn(u32, i32, *mut i32)>("alGetBufferi")?;
            let is = function::<unsafe extern "C" fn(u32) -> u8>("alIsBuffer")?;
            let ids: Vec<u32> = (0..n.max(0) as u32).map(|k| read(a[2] as u32 + k * 4)).collect();
            let blank = |b: u32| unsafe {
                let mut rate = 0;
                b != 0 && is(b) != 0 && { get(b, 0x2001, &mut rate); rate == 0 } // AL_FREQUENCY
            };
            // Only whole batches: a mixed one never happens and would change the order.
            if ids.is_empty() || !ids.iter().all(|&b| blank(b)) { return None; }
            map.entry(source).or_default().extend(ids);
            Some(0)
        }
        "alSourceUnqueueBuffers" => {
            let held = map.get_mut(&source).filter(|h| !h.is_empty())?;
            let take = held.len().min(n.max(0) as usize);
            for (k, b) in held.drain(..take).enumerate() { write(a[2] as u32 + k as u32 * 4, b); }
            let rest = n - take as i64;
            if rest > 0 {
                let f = function::<unsafe extern "C" fn(u32, i32, *mut u32)>("alSourceUnqueueBuffers")?;
                unsafe { f(source, rest as i32, (a[2] as usize + take * 4) as *mut u32); }
            }
            Some(0)
        }
        // AL_BUFFERS_QUEUED, AL_BUFFERS_PROCESSED
        "alGetSourcei" if matches!(a[1], 0x1015 | 0x1016) => {
            let held = map.get(&source).map_or(0, |h| h.len()) as i32;
            if held == 0 { return None; }
            let f = function::<unsafe extern "C" fn(u32, i32, *mut i32)>("alGetSourcei")?;
            let mut v = 0;
            unsafe { f(source, a[1] as i32, &mut v); }
            write(a[2] as u32, v + held);
            Some(0)
        }
        // AL_BUFFER: replaces the queue
        "alSourcei" if a[1] == 0x1009 => { map.remove(&source); None }
        "alDeleteSources" => { for k in 0..a[0] as u32 { map.remove(&read::<u32>(a[1] as u32 + k * 4)); } None }
        _ => None,
    }
}

pub fn call_al(c: &mut Cpu, _: &[u32]) -> HostResult {
    let name = loader::host_import(c.eip).expect("called through an import").name.as_str();
    let sp = c.r[ESP] + 4;
    if matches!(name, "alGetProcAddress" | "alcGetProcAddress") {
        let n = cstr(read(sp + if name == "alcGetProcAddress" { 4 } else { 0 }));
        return Ok(loader::host_proc("openal32.dll", &n));
    }
    let Some(e) = table().get(name) else { crate::helpers::die(c, &format!("host OpenAL has no {name}")) };
    let (mut ints, mut floats) = ([0u64; 6], [0f64; 4]);
    let (mut ni, mut nf, mut at) = (0, 0, sp);
    for k in e.args.bytes() {
        let v: u32 = read(at);
        at += 4;
        match k {
            // A float travels in the low half of its vector register.
            b'f' => { floats[nf] = f64::from_bits(v as u64); nf += 1; }
            b'h' => { ints[ni] = host(v); ni += 1; }
            _ => { ints[ni] = v as u64; ni += 1; }
        }
    }
    // Device names are Windows ones ("DirectSound3D"); always use the host's default.
    if name == "alcOpenDevice" { ints[0] = 0; }
    if name.starts_with("alSource") || name.starts_with("alGetSourcei") || name == "alDeleteSources" {
        if let Some(v) = empties(name, &ints) { return Ok(v); }
    }
    type Int = unsafe extern "C" fn(u64, u64, u64, u64, u64, u64, f64, f64, f64, f64) -> u64;
    type Flt = unsafe extern "C" fn(u64) -> f32;
    type Dbl = unsafe extern "C" fn(u64) -> f64;
    unsafe {
        if matches!(e.ret, 'f' | 'd') {
            let v = if e.ret == 'f' { std::mem::transmute::<usize, Flt>(e.f)(ints[0]) as f64 } else { std::mem::transmute::<usize, Dbl>(e.f)(ints[0]) };
            c.top = (c.top + 7) & 7;
            c.st[c.top as usize] = v;
            return Ok(0);
        }
        if loader::tracing_sound() && name != "alGetError" && !name.starts_with("alGetSource") && !name.starts_with("alListener") {
            let after = function::<unsafe extern "C" fn() -> i32>("alGetError").map_or(0, |f| f());
            eprintln!("[{} {name} {:x?} {:?} pending={after:x}]", crate::win32::time::millis(), &ints[..ni], floats[..nf].iter().map(|f| f32::from_bits(f.to_bits() as u32)).collect::<Vec<_>>());
        }
        let r = std::mem::transmute::<usize, Int>(e.f)(ints[0], ints[1], ints[2], ints[3], ints[4], ints[5], floats[0], floats[1], floats[2], floats[3]);
        Ok(match e.ret { 'h' => token(r), 's' => string(r as *const u8, name == "alcGetString" && ints[0] == 0), _ => r as u32 })
    }
}
pub fn find(name: &str) -> bool { matches!(name, "alGetProcAddress" | "alcGetProcAddress") || table().contains_key(name) }

// ---- Movie sound, on whatever context the game has made current ----
fn function<T: Copy>(name: &str) -> Option<T> {
    let e = table().get(name)?;
    // SAFETY: callers name the C signature of the function they ask for.
    Some(unsafe { std::mem::transmute_copy::<usize, T>(&e.f) })
}
type Ints = unsafe extern "C" fn(u32, i32, i32);
type Floats = unsafe extern "C" fn(u32, i32, f32);
type One = unsafe extern "C" fn(u32);
type Names = unsafe extern "C" fn(i32, *mut u32);

/// (source, buffer) for 16-bit stereo samples, or zeros when there is no sound.
pub fn movie_sound(pcm: &[u8], rate: i32) -> (u32, u32) {
    type Current = unsafe extern "C" fn() -> *mut c_void;
    type Data = unsafe extern "C" fn(u32, i32, *const u8, i32, i32);
    let all = || Some((function::<Current>("alcGetCurrentContext")?, function::<Names>("alGenSources")?, function::<Names>("alGenBuffers")?, function::<Data>("alBufferData")?, function::<Ints>("alSourcei")?));
    let Some((current, sources, buffers, data, set)) = all() else { return (0, 0) };
    let (mut s, mut b) = (0, 0);
    unsafe {
        if current().is_null() { return (0, 0); }
        sources(1, &mut s);
        buffers(1, &mut b);
        if s != 0 && b != 0 {
            data(b, 0x1103, pcm.as_ptr(), pcm.len() as i32 & !3, rate); // AL_FORMAT_STEREO16
            set(s, 0x1009, b as i32); // AL_BUFFER
            set(s, 0x202, 1); // AL_SOURCE_RELATIVE
        }
    }
    (s, b)
}
pub fn movie_volume(source: u32, on: bool) {
    if source != 0 { if let Some(f) = function::<Floats>("alSourcef") { unsafe { f(source, 0x100a, if on { 1.0 } else { 0.0 }) } } } // AL_GAIN
}
pub fn movie_play(source: u32, on: bool) { movie_volume(source, on); movie_pause(source, false); }
pub fn movie_pause(source: u32, pause: bool) {
    if source != 0 { if let Some(f) = function::<One>(if pause { "alSourcePause" } else { "alSourcePlay" }) { unsafe { f(source) } } }
}
pub fn movie_delete(mut source: u32, mut buffer: u32) {
    if source == 0 { return; }
    let (Some(stop), Some(s), Some(b)) = (function::<One>("alSourceStop"), function::<Names>("alDeleteSources"), function::<Names>("alDeleteBuffers")) else { return };
    unsafe { stop(source); s(1, &mut source); b(1, &mut buffer); }
}
