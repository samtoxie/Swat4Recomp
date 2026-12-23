//! Files. Guest paths live under C:\SWAT4, mapped to the game folder; every
//! write goes to an overlay directory so the original installation stays intact.
use super::sync::{self, Object};
use super::{apis, put_text, set_error, text};
use crate::guest::*;
use abi::*;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

pub const ROOT: &str = "C:\\SWAT4";
struct Fs { base: PathBuf, over: PathBuf, cwd: Mutex<String>, dirs: Mutex<HashMap<PathBuf, Arc<HashMap<String, String>>>> }
static FS: OnceLock<Fs> = OnceLock::new();
/// Marks a file of the original game as deleted.
const WHITEOUT: &str = ".deleted.";

/// `image_dir` is `<game>/<Content dir>/System`. Returns the guest path of that directory.
pub fn init(image_dir: &Path) -> Result<String, String> {
    let dir = image_dir.canonicalize().map_err(|e| format!("{}: {e}", image_dir.display()))?;
    let content = dir.parent().ok_or("image directory has no parent")?;
    let base = content.parent().ok_or("image directory has no grandparent")?.to_path_buf();
    let over = match std::env::var_os("SWAT4_DATA") {
        Some(p) => PathBuf::from(p),
        None => match (std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME")) {
            (Some(x), _) => PathBuf::from(x).join("swatrecomp"),
            (_, Some(h)) => PathBuf::from(h).join(".local/share/swatrecomp"),
            _ => return Err("set SWAT4_DATA to a writable directory".into()),
        },
    };
    fs::create_dir_all(&over).map_err(|e| format!("{}: {e}", over.display()))?;
    let name = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
    let guest = format!("{ROOT}\\{}\\{}", name(content), name(&dir));
    let _ = FS.set(Fs { base, over, cwd: Mutex::new(guest.clone()), dirs: Mutex::default() });
    Ok(guest)
}
fn fsys() -> &'static Fs { FS.get().expect("file system not initialised") }

/// Absolute, normalised guest path.
fn full(p: &str) -> String {
    let p = p.replace('/', "\\");
    let abs = if p.as_bytes().get(1) == Some(&b':') { p } else if p.starts_with('\\') { format!("C:{p}") } else { format!("{}\\{p}", fsys().cwd.lock().unwrap()) };
    let mut out: Vec<&str> = vec![];
    for part in abs.split('\\').filter(|s| !s.is_empty() && *s != ".") {
        if part == ".." { if out.len() > 1 { out.pop(); } } else { out.push(part); }
    }
    if out.len() == 1 { format!("{}\\", out[0]) } else { out.join("\\") }
}
/// Path components below the game root; None outside it.
fn relative(p: &str) -> Option<Vec<String>> {
    let f = full(p);
    let rest = f.get(..ROOT.len()).filter(|h| h.eq_ignore_ascii_case(ROOT)).map(|_| &f[ROOT.len()..])?;
    if !rest.is_empty() && !rest.starts_with('\\') { return None; }
    Some(rest.split('\\').filter(|s| !s.is_empty()).map(String::from).collect())
}
fn listing(dir: &Path) -> Arc<HashMap<String, String>> {
    let mut g = fsys().dirs.lock().unwrap();
    g.entry(dir.into()).or_insert_with(|| {
        Arc::new(fs::read_dir(dir).into_iter().flatten().flatten().map(|e| {
            let n = e.file_name().to_string_lossy().into_owned();
            (n.to_lowercase(), n)
        }).collect())
    }).clone()
}
fn changed() { fsys().dirs.lock().unwrap().clear(); }
/// Follows `parts` under `root` ignoring case. The second value tells if it all exists.
fn follow(root: &Path, parts: &[String]) -> (PathBuf, bool) {
    let mut p = root.to_path_buf();
    let mut ok = true;
    for part in parts {
        match ok.then(|| listing(&p).get(&part.to_lowercase()).cloned()).flatten() {
            Some(n) => p.push(n),
            None => { ok = false; p.push(part); }
        }
    }
    (p, ok)
}
fn whiteout(parts: &[String]) -> Option<Vec<String>> {
    let (last, dir) = parts.split_last()?;
    let mut v = dir.to_vec();
    v.push(format!("{WHITEOUT}{}", last.to_lowercase()));
    Some(v)
}
/// Host path of an existing guest file or directory.
pub fn locate(p: &str) -> Option<PathBuf> {
    let parts = relative(p)?;
    let f = fsys();
    let (over, ok) = follow(&f.over, &parts);
    if ok { return Some(over); }
    if whiteout(&parts).is_some_and(|w| follow(&f.over, &w).1) { return None; }
    let (base, ok) = follow(&f.base, &parts);
    ok.then_some(base)
}
/// Overlay path to write to, with parents created if the guest can see them.
fn writable(p: &str, copy: bool) -> Result<PathBuf, u32> {
    let parts = relative(p).ok_or(3u32)?;
    let f = fsys();
    let old = locate(p);
    let (_, dir) = parts.split_last().ok_or(5u32)?;
    if old.is_none() && locate(&format!("{ROOT}\\{}", dir.join("\\"))).is_none() { return Err(3); }
    // Spell each component as the overlay already does, else as the game does, else
    // as given; otherwise two spellings of one directory would coexist.
    let (_, exists) = follow(&f.over, &parts);
    let (mut to, mut base) = (f.over.clone(), f.base.clone());
    for part in &parts {
        let low = part.to_lowercase();
        let in_base = listing(&base).get(&low).cloned();
        let name = listing(&to).get(&low).cloned().or(in_base.clone()).unwrap_or_else(|| part.clone());
        base.push(in_base.unwrap_or_else(|| part.clone()));
        to.push(name);
    }
    fs::create_dir_all(to.parent().unwrap()).map_err(|_| 5u32)?;
    if copy && !exists { if let Some(o) = old.filter(|o| o.is_file()) {
        fs::copy(&o, &to).map_err(|_| 5u32)?;
        // Installed files are often read-only; the overlay copy must not be.
        let _ = OpenOptions::new().append(true).open(&to).is_err().then(|| {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&to, fs::Permissions::from_mode(0o644))
        });
    } }
    if let Some(w) = whiteout(&parts) { let (w, ok) = follow(&f.over, &w); if ok { let _ = fs::remove_file(w); } }
    changed();
    Ok(to)
}
fn remove(p: &str) -> Result<(), u32> {
    let parts = relative(p).ok_or(3u32)?;
    let host = locate(p).ok_or(2u32)?;
    if host.is_dir() { return Err(5); }
    let f = fsys();
    if host.starts_with(&f.over) { fs::remove_file(&host).map_err(|_| 5u32)?; }
    changed();
    if follow(&f.base, &parts).1 {
        let w = f.over.join(whiteout(&parts).unwrap().iter().collect::<PathBuf>());
        fs::create_dir_all(w.parent().unwrap()).and_then(|_| File::create(w)).map_err(|_| 5u32)?;
    }
    changed();
    Ok(())
}
fn copy(from: &str, to: &str, keep: bool) -> Result<(), u32> {
    let src = locate(from).ok_or(2u32)?;
    if keep && locate(to).is_some() { return Err(80); }
    let dst = writable(to, false)?;
    if src == dst { return Ok(()); }
    let data = fs::read(src).map_err(|_| 5u32)?;
    fs::write(dst, data).map_err(|_| 5u32)?;
    changed();
    Ok(())
}
fn done(c: &Cpu, r: Result<(), u32>) -> HostResult { Ok(match r { Ok(()) => 1, Err(e) => { set_error(c, e); 0 } }) }

/// The client reads its list of screen resolutions from SwatGame.int; it gets one that fits the displays.
/// The files on disk stay as they are.
fn adjusted(path: &Path, f: File) -> std::io::Result<File> {
    let client = crate::loader::process().modules.iter().any(|m| m.name.eq_ignore_ascii_case("Swat4X.exe"));
    if !client || !path.file_name().is_some_and(|n| n.eq_ignore_ascii_case("SwatGame.int")) { return Ok(f); }
    let Some(new) = crate::d3d9::menu_resolutions(&fs::read(path)?) else { return Ok(f) };
    use std::os::fd::FromRawFd;
    // SAFETY: a new descriptor that nothing else owns.
    let mut m = match unsafe { libc::memfd_create(c"SwatGame.int".as_ptr(), libc::MFD_CLOEXEC) } { -1 => return Ok(f), fd => unsafe { File::from_raw_fd(fd) } };
    m.write_all(&new)?;
    m.rewind()?;
    Ok(m)
}
fn create_file(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    let name = text(a[0], wide);
    let (write, how) = (a[1] & 0x4000_0000 != 0 || a[1] & 0x1000_0000 != 0, a[4]);
    let found = locate(&name);
    let fail = |e: u32| { set_error(c, e); Ok(u32::MAX) };
    if crate::loader::tracing() || crate::loader::tracing_sound() { eprintln!("[open {name} write={write} how={how} -> {found:?}]"); }
    match (&found, how) {
        (Some(_), 1) => return fail(80),
        (None, 3 | 5) => return fail(2),
        // FILE_FLAG_BACKUP_SEMANTICS opens directories; used as a permission check.
        (Some(p), 3) if p.is_dir() && a[5] & 0x0200_0000 != 0 => return Ok(sync::add(Object::Directory)),
        (Some(p), _) if p.is_dir() => return fail(5),
        _ => {}
    }
    let truncate = matches!(how, 2 | 5);
    let r = if write || found.is_none() {
        match writable(&name, !truncate) {
            Ok(p) => { let r = OpenOptions::new().read(true).write(true).create(true).truncate(truncate).open(p); changed(); r }
            Err(e) => return fail(e),
        }
    } else { File::open(found.as_ref().unwrap()).and_then(|f| adjusted(found.as_ref().unwrap(), f)) };
    match r {
        Ok(f) => { set_error(c, if found.is_some() && matches!(how, 2 | 4) { 183 } else { 0 }); Ok(sync::add(Object::File(Mutex::new(f)))) }
        Err(_) => fail(5),
    }
}
fn with_file<T>(c: &Cpu, h: u32, f: impl FnOnce(&mut File) -> std::io::Result<T>) -> Option<T> {
    let o = sync::get(h);
    let r = match o.as_deref() { Some(Object::File(m)) => f(&mut m.lock().unwrap()).ok(), _ => None };
    if r.is_none() { set_error(c, 6); }
    r
}
fn read_file(c: &mut Cpu, a: &[u32]) -> HostResult {
    let r = with_file(c, a[0], |f| {
        // SAFETY: the guest owns this buffer for the duration of the call.
        let buf = unsafe { std::slice::from_raw_parts_mut(a[1] as usize as *mut u8, a[2] as usize) };
        let mut n = 0;
        while n < buf.len() { match f.read(&mut buf[n..])? { 0 => break, k => n += k } }
        Ok(n as u32)
    });
    if a[3] != 0 { write(a[3], r.unwrap_or(0)); }
    Ok(r.is_some() as u32)
}
fn write_file(c: &mut Cpu, a: &[u32]) -> HostResult {
    let b = if a[2] == 0 { &[][..] } else { bytes(a[1], a[2]) };
    let ok = match a[0] {
        0x11 => std::io::stdout().write_all(b).and_then(|_| std::io::stdout().flush()).is_ok(),
        0x12 => std::io::stderr().write_all(b).is_ok(),
        h => with_file(c, h, |f| f.write_all(b)).is_some(),
    };
    if a[3] != 0 { write(a[3], if ok { a[2] } else { 0 }); }
    Ok(ok as u32)
}
fn set_pointer(c: &mut Cpu, a: &[u32]) -> HostResult {
    let hi = if a[2] != 0 { read::<i32>(a[2]) as i64 } else { a[1] as i32 as i64 >> 32 };
    let off = hi << 32 | a[1] as i64;
    match with_file(c, a[0], |f| f.seek(match a[3] { 0 => SeekFrom::Start(off as u64), 1 => SeekFrom::Current(off), _ => SeekFrom::End(off) })) {
        Some(p) => { if a[2] != 0 { write(a[2], (p >> 32) as u32); } set_error(c, 0); Ok(p as u32) }
        None => Ok(u32::MAX),
    }
}

fn attributes(p: &Path) -> Option<(u32, u64, u64)> {
    let m = fs::metadata(p).ok()?;
    let t = m.modified().ok().map_or(0, super::time::from_system);
    Some(if m.is_dir() { (0x10, 0, t) } else { (0x80, m.len(), t) })
}
fn get_attributes(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    match locate(&text(a[0], wide)).and_then(|p| attributes(&p)) { Some(x) => Ok(x.0), None => { set_error(c, 2); Ok(u32::MAX) } }
}
fn put_info(at: u32, (attr, size, t): (u32, u64, u64)) {
    write(at, attr);
    for k in 0..3 { write(at + 4 + k * 8, t); }
    write(at + 28, (size >> 32) as u32);
    write(at + 32, size as u32);
}
fn get_attributes_ex(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    match locate(&text(a[0], wide)).and_then(|p| attributes(&p)) { Some(x) => { put_info(a[2], x); Ok(1) } None => { set_error(c, 2); Ok(0) } }
}

fn matches(pat: &[char], s: &[char]) -> bool {
    match pat.first() {
        None => s.is_empty(),
        Some('*') => (0..=s.len()).any(|k| matches(&pat[1..], &s[k..])),
        Some('?') => !s.is_empty() && matches(&pat[1..], &s[1..]),
        Some(c) => s.first() == Some(c) && matches(&pat[1..], &s[1..]),
    }
}
type Found = (String, (u32, u64, u64));
fn put_found(at: u32, f: &Found, wide: bool) {
    put_bytes(at, &[0; 44]);
    put_info(at, f.1);
    put_text(&f.0, at + 44, 260, wide);
    let alt = at + 44 + if wide { 520 } else { 260 };
    if wide { write(alt, 0u16) } else { write(alt, 0u8) }
}
fn find_first(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    let p = full(&text(a[0], wide));
    let (dir, pat) = p.rsplit_once('\\').unwrap_or((&p, "*"));
    let pat = if pat == "*.*" { "*".into() } else { pat.to_lowercase() };
    let pat: Vec<char> = pat.chars().collect();
    let mut names: BTreeMap<String, Found> = BTreeMap::new();
    if let Some(parts) = relative(dir) {
        let f = fsys();
        for root in [&f.base, &f.over] {
            let (d, ok) = follow(root, &parts);
            if !ok { continue; }
            for (low, n) in listing(&d).iter() {
                if let Some(gone) = low.strip_prefix(WHITEOUT) { names.remove(gone); continue; }
                if matches(&pat, &low.chars().collect::<Vec<_>>()) {
                    if let Some(x) = attributes(&d.join(n)) { names.insert(low.clone(), (n.clone(), x)); }
                }
            }
        }
    }
    let mut v: Vec<Found> = names.into_values().rev().collect();
    let Some(first) = v.pop() else { set_error(c, 2); return Ok(u32::MAX) };
    put_found(a[1], &first, wide);
    Ok(sync::add(Object::Find(Mutex::new(v))))
}
fn find_next(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    let o = sync::get(a[0]);
    let Some(Object::Find(m)) = o.as_deref() else { set_error(c, 6); return Ok(0) };
    let next = m.lock().unwrap().pop();
    match next { Some(f) => { put_found(a[1], &f, wide); Ok(1) } None => { set_error(c, 18); Ok(0) } }
}
fn set_cwd(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    let p = full(&text(a[0], wide));
    if !locate(&p).is_some_and(|h| h.is_dir()) { set_error(c, 3); return Ok(0); }
    *fsys().cwd.lock().unwrap() = p;
    Ok(1)
}
fn full_path(a: &[u32], wide: bool) -> HostResult {
    let f = full(&text(a[0], wide));
    let n = put_text(&f, a[2], a[1], wide);
    if a[3] != 0 {
        let at = f.rfind('\\').map_or(0, |k| k as u32 + 1);
        write(a[3], if at >= n { 0 } else { a[2] + at * if wide { 2 } else { 1 } });
    }
    Ok(n)
}
fn make_dir(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    let p = text(a[0], wide);
    if locate(&p).is_some() { set_error(c, 183); return Ok(0); }
    let r = writable(&p, false).and_then(|h| fs::create_dir(h).map_err(|_| 5));
    changed();
    done(c, r)
}
fn remove_dir(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    let r = locate(&text(a[0], wide)).ok_or(3).and_then(|p| if p.starts_with(&fsys().over) { fs::remove_dir(p).map_err(|_| 145) } else { Err(5) });
    changed();
    done(c, r)
}
fn move_file(c: &mut Cpu, a: &[u32], wide: bool) -> HostResult {
    let (f, t) = (text(a[0], wide), text(a[1], wide));
    let r = copy(&f, &t, true).and_then(|_| remove(&f));
    done(c, r)
}
/// Read-only or copy-on-write file mapping, copied into guest memory.
fn map_view(c: &mut Cpu, a: &[u32]) -> HostResult {
    let o = sync::get(a[0]);
    let Some(Object::Mapping(m)) = o.as_deref() else { set_error(c, 6); return Ok(0) };
    let mut f = m.lock().unwrap();
    let mut v = vec![];
    if a[1] & 2 != 0 && a[1] & 1 == 0 { crate::helpers::die(c, "writable file mappings are not implemented"); }
    if f.seek(SeekFrom::Start((a[2] as u64) << 32 | a[3] as u64)).and_then(|_| f.read_to_end(&mut v)).is_err() { return Ok(0); }
    if a[4] != 0 { v.truncate(a[4] as usize); }
    let p = alloc(v.len() as u32, false);
    if p != 0 { put_bytes(p, &v); }
    Ok(p)
}
fn temp_name(c: &mut Cpu, a: &[u32]) -> HostResult {
    let n = if a[2] != 0 { a[2] } else { std::process::id() & 0xffff };
    let s = format!("{}\\{:.3}{n:X}.tmp", cstr(a[0]).trim_end_matches('\\'), cstr(a[1]));
    if a[2] == 0 { if let Err(e) = writable(&s, false).and_then(|p| File::create(p).map_err(|_| 5)) { set_error(c, e); return Ok(0); } changed(); }
    put_text(&s, a[3], 260, false);
    Ok(n)
}

apis! { "kernel32.dll";
    "CreateFileA"(7) |c, a| create_file(c, a, false);
    "CreateFileW"(7) |c, a| create_file(c, a, true);
    "ReadFile"(5) read_file;
    "WriteFile"(5) write_file;
    "SetFilePointer"(4) set_pointer;
    "SetEndOfFile"(1) |c, a| Ok(with_file(c, a[0], |f| { let p = f.stream_position()?; f.set_len(p) }).is_some() as u32);
    "GetFileSize"(2) |c, a| Ok(match with_file(c, a[0], |f| f.metadata()) { Some(m) => { if a[1] != 0 { write(a[1], (m.len() >> 32) as u32); } m.len() as u32 } None => u32::MAX });
    "FlushFileBuffers"(1) |_, _| Ok(1);
    "GetFileType"(1) |_, a| Ok(if (0x10..0x13).contains(&a[0]) { 3 } else { matches!(sync::get(a[0]).as_deref(), Some(Object::File(_))) as u32 });
    "GetFileAttributesA"(1) |c, a| get_attributes(c, a, false);
    "GetFileAttributesW"(1) |c, a| get_attributes(c, a, true);
    "GetFileAttributesExA"(3) |c, a| get_attributes_ex(c, a, false);
    "GetFileAttributesExW"(3) |c, a| get_attributes_ex(c, a, true);
    "SetFileAttributesA"(2) |_, a| Ok(locate(&cstr(a[0])).is_some() as u32);
    "SetFileAttributesW"(2) |_, a| Ok(locate(&wstr(a[0])).is_some() as u32);
    "FindFirstFileA"(2) |c, a| find_first(c, a, false);
    "FindFirstFileW"(2) |c, a| find_first(c, a, true);
    "FindNextFileA"(2) |c, a| find_next(c, a, false);
    "FindNextFileW"(2) |c, a| find_next(c, a, true);
    "FindClose"(1) |_, a| Ok(sync::close(a[0]));
    "DeleteFileA"(1) |c, a| { let r = remove(&cstr(a[0])); done(c, r) };
    "DeleteFileW"(1) |c, a| { let r = remove(&wstr(a[0])); done(c, r) };
    "CopyFileA"(3) |c, a| { let r = copy(&cstr(a[0]), &cstr(a[1]), a[2] != 0); done(c, r) };
    "CopyFileW"(3) |c, a| { let r = copy(&wstr(a[0]), &wstr(a[1]), a[2] != 0); done(c, r) };
    "MoveFileA"(2) |c, a| move_file(c, a, false);
    "MoveFileW"(2) |c, a| move_file(c, a, true);
    "CreateDirectoryA"(2) |c, a| make_dir(c, a, false);
    "CreateDirectoryW"(2) |c, a| make_dir(c, a, true);
    "RemoveDirectoryA"(1) |c, a| remove_dir(c, a, false);
    "RemoveDirectoryW"(1) |c, a| remove_dir(c, a, true);
    "GetCurrentDirectoryA"(2) |_, a| Ok(put_text(&fsys().cwd.lock().unwrap(), a[1], a[0], false));
    "GetCurrentDirectoryW"(2) |_, a| Ok(put_text(&fsys().cwd.lock().unwrap(), a[1], a[0], true));
    "SetCurrentDirectoryA"(1) |c, a| set_cwd(c, a, false);
    "SetCurrentDirectoryW"(1) |c, a| set_cwd(c, a, true);
    "GetFullPathNameA"(4) |_, a| full_path(a, false);
    "GetFullPathNameW"(4) |_, a| full_path(a, true);
    "GetDriveTypeA"(1) |_, _| Ok(3);
    "GetDriveTypeW"(1) |_, _| Ok(3);
    "GetLogicalDrives"(0) |_, _| Ok(4);
    "GetDiskFreeSpaceExW"(4) |_, a| { for &p in &a[1..4] { if p != 0 { write(p, 64u64 << 30); } } Ok(1) };
    "GetVolumeInformationA"(8) |_, a| {
        if a[1] != 0 { put_text("SWAT4", a[1], a[2], false); }
        for (k, v) in [(3, 0x5357_4154u32), (4, 255), (5, 7)] { if a[k] != 0 { write(a[k], v); } }
        if a[6] != 0 { put_text("NTFS", a[6], a[7], false); }
        Ok(1)
    };
    "GetTempPathW"(2) |_, a| Ok(put_text(&format!("{ROOT}\\"), a[1], a[0], true));
    "GetTempFileNameA"(4) temp_name;
    "GetWindowsDirectoryA"(2) |_, a| Ok(put_text("C:\\WINDOWS", a[0], a[1], false));
    "GetWindowsDirectoryW"(2) |_, a| Ok(put_text("C:\\WINDOWS", a[0], a[1], true));
    "GetSystemDirectoryA"(2) |_, a| Ok(put_text("C:\\WINDOWS\\system32", a[0], a[1], false));
    "GetSystemDirectoryW"(2) |_, a| Ok(put_text("C:\\WINDOWS\\system32", a[0], a[1], true));
    "CreateFileMappingA"(6) |c, a| match with_file(c, a[0], |f| f.try_clone()) { Some(f) => Ok(sync::add(Object::Mapping(Mutex::new(f)))), None => Ok(0) };
    "MapViewOfFile"(5) map_view;
    "UnmapViewOfFile"(1) |_, a| Ok(free(a[0]) as u32);
}
