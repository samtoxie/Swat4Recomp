//! Winsock 1.1/2 over BSD sockets. SOCKET values are host file descriptors.
use super::{put_text, set_error, Api};
use crate::guest::*;
use crate::loader::HostFn;
use abi::*;
use std::net::ToSocketAddrs;

const FAIL: HostResult = Ok(u32::MAX);
fn winerr(e: i32) -> u32 {
    match e {
        libc::EWOULDBLOCK | libc::EINPROGRESS => 10035, libc::EALREADY => 10037, libc::ENOTSOCK | libc::EBADF => 10038,
        libc::EMSGSIZE => 10040, libc::EADDRINUSE => 10048, libc::EADDRNOTAVAIL => 10049, libc::ENETDOWN => 10050,
        libc::ENETUNREACH => 10051, libc::ECONNABORTED => 10053, libc::ECONNRESET | libc::EPIPE => 10054, libc::ENOBUFS => 10055,
        libc::EISCONN => 10056, libc::ENOTCONN => 10057, libc::ETIMEDOUT => 10060, libc::ECONNREFUSED => 10061,
        libc::EHOSTUNREACH => 10065, libc::EACCES => 10013, libc::EFAULT => 10014, libc::EINTR => 10004, _ => 10022,
    }
}
fn check(c: &Cpu, r: isize) -> HostResult {
    if r < 0 { set_error(c, winerr(std::io::Error::last_os_error().raw_os_error().unwrap_or(0))); FAIL } else { Ok(r as u32) }
}
fn ptr<T>(a: u32) -> *mut T { a as usize as *mut T }
/// Winsock and Linux only share the plain option layout for these.
fn option(level: u32, name: u32) -> Option<(i32, i32)> {
    Some(match (level, name) {
        (6, 1) => (libc::IPPROTO_TCP, libc::TCP_NODELAY),
        (0xffff, n) => (libc::SOL_SOCKET, match n { 4 => libc::SO_REUSEADDR, 8 => libc::SO_KEEPALIVE, 0x20 => libc::SO_BROADCAST, 0x1001 => libc::SO_SNDBUF,
            0x1002 => libc::SO_RCVBUF, 0x1007 => libc::SO_ERROR, _ => return None }),
        _ => return None,
    })
}
fn getsockopt(c: &mut Cpu, a: &[u32]) -> HostResult {
    let Some((l, n)) = option(a[1], a[2]) else { set_error(c, 10042); return FAIL };
    let r = check(c, unsafe { libc::getsockopt(a[0] as i32, l, n, ptr(a[3]), ptr(a[4])) } as isize);
    if n == libc::SO_ERROR { let e: i32 = read(a[3]); write(a[3], if e == 0 { 0 } else { winerr(e) }); }
    r
}
fn setsockopt(c: &mut Cpu, a: &[u32]) -> HostResult {
    // SO_LINGER has 16-bit fields on Windows.
    if (a[1], a[2]) == (0xffff, 0x80) {
        let l = libc::linger { l_onoff: read::<u16>(a[3]) as i32, l_linger: read::<u16>(a[3] + 2) as i32 };
        return check(c, unsafe { libc::setsockopt(a[0] as i32, libc::SOL_SOCKET, libc::SO_LINGER, &l as *const _ as *const _, 8) } as isize);
    }
    // ~SO_LINGER (SO_DONTLINGER) is already the default behaviour.
    if (a[1], a[2]) == (0xffff, !0x80) { return Ok(0); }
    let Some((l, n)) = option(a[1], a[2]) else { set_error(c, 10042); return FAIL };
    check(c, unsafe { libc::setsockopt(a[0] as i32, l, n, ptr(a[3]), a[4]) } as isize)
}
fn ioctl(c: &mut Cpu, a: &[u32]) -> HostResult {
    let op = match a[1] { 0x8004_667e => libc::FIONBIO, 0x4004_667f => libc::FIONREAD, _ => { set_error(c, 10022); return FAIL } };
    check(c, unsafe { libc::ioctl(a[0] as i32, op, ptr::<i32>(a[2])) } as isize)
}
/// fd_set here is a count followed by up to 64 sockets.
fn select(c: &mut Cpu, a: &[u32]) -> HostResult {
    let list = |at: u32| -> Vec<u32> { if at == 0 { vec![] } else { (0..read::<u32>(at).min(64)).map(|k| read(at + 4 + k * 4)).collect() } };
    let sets = [(a[1], libc::POLLIN), (a[2], libc::POLLOUT), (a[3], libc::POLLPRI)].map(|(at, ev)| (at, ev, list(at)));
    let mut p: Vec<libc::pollfd> = sets.iter().flat_map(|s| s.2.iter().map(|&fd| libc::pollfd { fd: fd as i32, events: s.1, revents: 0 })).collect();
    let ms = if a[4] == 0 { -1 } else { let t: [i32; 2] = read(a[4]); t[0] * 1000 + (t[1] + 999) / 1000 };
    let r = unsafe { libc::poll(p.as_mut_ptr(), p.len() as u64, ms) };
    if r < 0 { return check(c, -1); }
    let (mut k, mut total) = (0, 0);
    for (at, ev, fds) in sets {
        let mut n = 0;
        for fd in fds {
            let want = if ev == libc::POLLPRI { ev | libc::POLLERR } else { ev | libc::POLLHUP };
            if p[k].revents & want != 0 { n += 1; write(at + n * 4, fd); }
            k += 1;
        }
        if at != 0 { write(at, n); }
        total += n;
    }
    Ok(total)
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
    "#1"(3) |c, a| check(c, unsafe { libc::accept(a[0] as i32, ptr(a[1]), ptr(a[2])) } as isize);
    "#2"(3) |c, a| check(c, unsafe { libc::bind(a[0] as i32, ptr(a[1]), a[2]) } as isize);
    "#3"(1) |c, a| check(c, unsafe { libc::close(a[0] as i32) } as isize);
    "#4"(3) |c, a| check(c, unsafe { libc::connect(a[0] as i32, ptr(a[1]), a[2]) } as isize);
    "#5"(3) |c, a| check(c, unsafe { libc::getpeername(a[0] as i32, ptr(a[1]), ptr(a[2])) } as isize);
    "#6"(3) |c, a| check(c, unsafe { libc::getsockname(a[0] as i32, ptr(a[1]), ptr(a[2])) } as isize);
    "#7"(5) getsockopt;
    "#8"(1) |_, a| Ok(a[0].to_be());
    "#9"(1) |_, a| Ok((a[0] as u16).to_be() as u32);
    "#13"(2) |c, a| check(c, unsafe { libc::listen(a[0] as i32, a[1] as i32) } as isize);
    "#14"(1) |_, a| Ok(u32::from_be(a[0]));
    "#15"(1) |_, a| Ok(u16::from_be(a[0] as u16) as u32);
    "#16"(4) |c, a| check(c, unsafe { libc::recv(a[0] as i32, ptr(a[1]), a[2] as usize, a[3] as i32 & 3) });
    "#17"(6) |c, a| check(c, unsafe { libc::recvfrom(a[0] as i32, ptr(a[1]), a[2] as usize, a[3] as i32 & 3, ptr(a[4]), ptr(a[5])) });
    "#18"(5) select;
    "#19"(4) |c, a| check(c, unsafe { libc::send(a[0] as i32, ptr(a[1]), a[2] as usize, a[3] as i32 & 1 | libc::MSG_NOSIGNAL) });
    "#20"(6) |c, a| check(c, unsafe { libc::sendto(a[0] as i32, ptr(a[1]), a[2] as usize, libc::MSG_NOSIGNAL, ptr(a[4]), a[5]) });
    "#21"(5) setsockopt;
    "#22"(2) |c, a| check(c, unsafe { libc::shutdown(a[0] as i32, a[1] as i32) } as isize);
    "#23"(3) |c, a| check(c, unsafe { libc::socket(a[0] as i32, a[1] as i32 & 0xf, a[2] as i32) } as isize);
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
    ("wsock32.dll", "#10", 1, |_, a| inet_addr(a)), ("wsock32.dll", "#11", 1, |_, a| inet_ntoa(a)), ("wsock32.dll", "#12", 3, ioctl),
    ("ws2_32.dll", "#10", 3, ioctl), ("ws2_32.dll", "#11", 1, |_, a| inet_addr(a)), ("ws2_32.dll", "#12", 1, |_, a| inet_ntoa(a)),
];
