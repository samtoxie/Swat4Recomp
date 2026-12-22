//! Win32, one file per area. Anything missing stops the program with its name.
use crate::guest::*;
use crate::loader::HostFn;

pub mod files;
pub mod gdi32;
pub mod kernel32;
pub mod misc;
pub mod sync;
pub mod time;
pub mod user32;
pub mod winsock;

/// (dll, name, stdcall argument count, implementation)
pub type Api = (&'static str, &'static str, u32, HostFn);

macro_rules! apis {
    ($dll:literal; $($name:literal ($n:literal) $f:expr;)*) => { pub static APIS: &[$crate::win32::Api] = &[$(($dll, $name, $n, $f)),*]; };
}
pub(crate) use apis;

pub fn find(dll: &str, name: &str) -> Option<&'static Api> {
    // cdecl, so no arguments are popped; the bridge reads them itself.
    static OPENAL: Api = ("openal32.dll", "", 0, crate::openal::call_al);
    if dll == "openal32.dll" { return crate::openal::find(name).then_some(&OPENAL); }
    let tables: [&[Api]; 11] = [crate::bink::TABLE, kernel32::APIS, files::APIS, sync::APIS, time::APIS, user32::APIS, gdi32::APIS, misc::ADVAPI32, misc::OTHER, winsock::SHARED, winsock::SPLIT];
    tables.into_iter().flatten().find(|a| a.0 == dll && a.1 == name)
}

pub fn set_error(c: &abi::Cpu, e: u32) { write(c.fs_base + 0x34, e) }
pub fn text(a: u32, wide: bool) -> String { if wide { wstr(a) } else { cstr(a) } }
/// Writes a terminated string; returns its length, or the needed size if it does not fit.
pub fn put_text(s: &str, buf: u32, cap: u32, wide: bool) -> u32 {
    let n = if wide { s.encode_utf16().count() } else { s.chars().count() } as u32;
    if n >= cap { return n + 1; }
    if wide { for (k, v) in s.encode_utf16().chain([0]).enumerate() { write(buf + k as u32 * 2, v); } }
    else { for (k, ch) in s.chars().chain(['\0']).enumerate() { write(buf + k as u32, kernel32::narrow(ch as u16).unwrap_or(b'?')); } }
    n
}
