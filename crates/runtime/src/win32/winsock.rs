//! Winsock 1.1/2 over the host's sockets.
use super::{put_text, set_error, Api};
use crate::guest::*;
use crate::loader::HostFn;
use crate::os::net;
use abi::*;
use std::net::ToSocketAddrs;

fn check(c: &Cpu, r: net::Net) -> HostResult { Ok(r.unwrap_or_else(|e| { set_error(c, e); u32::MAX })) }
/// fd_set here is a count followed by up to 64 sockets.
fn select(c: &mut Cpu, a: &[u32]) -> HostResult {
    let list = |at: u32| -> Vec<u32> { if at == 0 { vec![] } else { (0..read::<u32>(at).min(64)).map(|k| read(at + 4 + k * 4)).collect() } };
    let ready = match net::select(&[list(a[1]), list(a[2]), list(a[3])], (a[4] != 0).then(|| read(a[4]))) { Ok(r) => r, Err(e) => return check(c, Err(e)) };
    for (&at, fds) in a[1..4].iter().zip(&ready).filter(|x| *x.0 != 0) {
        write(at, fds.len() as u32);
        for (k, &fd) in fds.iter().enumerate() { write(at + 4 + k as u32 * 4, fd); }
    }
    Ok(ready.iter().map(|r| r.len() as u32).sum())
}
fn gethostbyname(c: &mut Cpu, a: &[u32]) -> HostResult {
    let name = cstr(a[0]);
    let ip = (name.as_str(), 0u16).to_socket_addrs().ok().and_then(|mut i| i.find_map(|s| match s { std::net::SocketAddr::V4(v) => Some(v.ip().octets()), _ => None }));
    let Some(ip) = ip else { set_error(c, 11001); return Ok(0) };
    thread_local! { static ENT: u32 = alloc(512, true); }
    let e = ENT.with(|e| *e);
    // hostent, then alias list (empty), address list, address, name
    write(e, e + 64); write(e + 4, e + 16); write(e + 8, 2u16); write(e + 10, 4u16); write(e + 12, e + 20);
    write(e + 20, e + 32); write(e + 24, 0u32); write(e + 32, ip);
    put_text(&name, e + 64, 440, false);
    Ok(e)
}
fn inet_addr(a: &[u32]) -> HostResult { Ok(cstr(a[0]).parse::<std::net::Ipv4Addr>().map_or(u32::MAX, |i| u32::from_ne_bytes(i.octets()))) }
fn inet_ntoa(a: &[u32]) -> HostResult {
    thread_local! { static BUF: u32 = alloc(16, true); }
    let b = BUF.with(|b| *b);
    put_text(&std::net::Ipv4Addr::from(a[0].to_ne_bytes()).to_string(), b, 16, false);
    Ok(b)
}
fn is_set(a: &[u32]) -> HostResult { Ok((0..read::<u32>(a[1]).min(64)).any(|k| read::<u32>(a[1] + 4 + k * 4) == a[0]) as u32) }
fn startup(a: &[u32]) -> HostResult {
    put_bytes(a[1], &[0; 400]);
    write(a[1], a[0] as u16); write(a[1] + 2, 0x202u16);
    put_text("WinSock 2.0", a[1] + 4, 257, false);
    write(a[1] + 390, 32767u16); write(a[1] + 392, 65467u16);
    Ok(0)
}

/// Functions with the same ordinal in wsock32 and ws2_32.
macro_rules! both { ($($o:literal ($n:literal) $f:expr;)*) => { &[$(("wsock32.dll", $o, $n, $f as HostFn), ("ws2_32.dll", $o, $n, $f as HostFn)),*] } }
pub static SHARED: &[Api] = both! {
    "#1"(3) |c, a| check(c, net::accept(a));
    "#2"(3) |c, a| check(c, net::bind(a));
    "#3"(1) |c, a| check(c, net::close(a));
    "#4"(3) |c, a| check(c, net::connect(a));
    "#5"(3) |c, a| check(c, net::getpeername(a));
    "#6"(3) |c, a| check(c, net::getsockname(a));
    "#7"(5) |c, a| check(c, net::getsockopt(a));
    "#8"(1) |_, a| Ok(a[0].to_be());
    "#9"(1) |_, a| Ok((a[0] as u16).to_be() as u32);
    "#13"(2) |c, a| check(c, net::listen(a));
    "#14"(1) |_, a| Ok(u32::from_be(a[0]));
    "#15"(1) |_, a| Ok(u16::from_be(a[0] as u16) as u32);
    "#16"(4) |c, a| check(c, net::recv(a));
    "#17"(6) |c, a| check(c, net::recvfrom(a));
    "#18"(5) select;
    "#19"(4) |c, a| check(c, net::send(a));
    "#20"(6) |c, a| check(c, net::sendto(a));
    "#21"(5) |c, a| check(c, net::setsockopt(a));
    "#22"(2) |c, a| check(c, net::shutdown(a));
    "#23"(3) |c, a| check(c, net::socket(a));
    "#52"(1) gethostbyname;
    "#57"(2) |_, a| { put_text("localhost", a[0], a[1], false); Ok(0) };
    "#111"(0) |c, _| Ok(read(c.fs_base + 0x34));
    "#112"(1) |c, a| { set_error(c, a[0]); Ok(0) };
    "#115"(2) |_, a| startup(a);
    "#116"(0) |_, _| Ok(0);
    "#151"(2) |_, a| is_set(a);
};
/// Ordinals 10-12 are shuffled between the two.
pub static SPLIT: &[Api] = &[
    ("wsock32.dll", "#10", 1, |_, a| inet_addr(a)), ("wsock32.dll", "#11", 1, |_, a| inet_ntoa(a)), ("wsock32.dll", "#12", 3, |c, a| check(c, net::ioctl(a))),
    ("ws2_32.dll", "#10", 3, |c, a| check(c, net::ioctl(a))), ("ws2_32.dll", "#11", 1, |_, a| inet_addr(a)), ("ws2_32.dll", "#12", 1, |_, a| inet_ntoa(a)),
];
