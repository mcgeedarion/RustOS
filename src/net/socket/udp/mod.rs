//! UDP socket adapters. User addresses are copied, never dereferenced directly.
use super::address::{next_ephemeral, read_sockaddr_in, read_sockaddr_in6};
use super::core::SOCKETS;
use super::types::{SockAddr, SocketState, AF_INET, AF_INET6, SOCK_DGRAM};
use crate::net::{ip, udp};
use crate::uaccess::{copy_from_user, copy_to_user};
use alloc::vec::Vec;

const MAX_QUEUED_BYTES: usize = 256 * 1024;
const MAX_QUEUED_DATAGRAMS: usize = 64;

/// Send through a kernel-owned backing socket without a user-pointer roundtrip.
pub fn send_to(fd: usize, data: &[u8], peer: SockAddr) -> isize {
    if data.len() > 65_507 {
        return -90;
    }
    let mut sockets = SOCKETS.lock();
    let Some(sock) = sockets.get_mut(fd).and_then(Option::as_mut) else {
        return -9;
    };
    if sock.kind != SOCK_DGRAM {
        return -95;
    }
    if !matches!(
        (sock.domain, &peer),
        (AF_INET, SockAddr::V4 { .. }) | (AF_INET6, SockAddr::V6 { .. })
    ) {
        return -97;
    }
    if sock.local.is_none() {
        let mut reserved = None;
        for _ in 0..=super::types::MAX_SOCKETS {
            let candidate = next_ephemeral();
            if udp::try_register_port(candidate, fd) {
                reserved = Some(candidate);
                break;
            }
        }
        let Some(port) = reserved else {
            return -98;
        };
        sock.local = Some(match &peer {
            SockAddr::V4 { .. } => SockAddr::V4 {
                ip: ip::our_ip(),
                port,
            },
            SockAddr::V6 { .. } => SockAddr::V6 {
                ip: crate::net::ipv6::our_ip6(),
                port,
                flowinfo: 0,
                scope_id: 0,
            },
            _ => unreachable!(),
        });
        sock.state = SocketState::Bound;
    }
    let port = match sock.local.as_ref() {
        Some(SockAddr::V4 { port, .. } | SockAddr::V6 { port, .. }) => *port,
        _ => return -22,
    };
    drop(sockets);
    match peer {
        SockAddr::V4 { ip, port: remote } => udp::send(port, ip, remote, data),
        SockAddr::V6 {
            ip, port: remote, ..
        } => {
            if let Err(errno) = udp::send6(port, &ip, remote, data) {
                return errno;
            }
        },
        _ => return -97,
    }
    data.len() as isize
}

pub fn sys_sendto(
    fd: usize,
    buf_va: usize,
    len: usize,
    flags: u32,
    addr_va: usize,
    addr_len: usize,
) -> isize {
    if len > 65_507 {
        return -90;
    }
    let (domain, kind, connected) = {
        let sockets = SOCKETS.lock();
        let Some(sock) = sockets.get(fd).and_then(Option::as_ref) else {
            return -9;
        };
        (sock.domain, sock.kind, sock.peer.clone())
    };
    if kind != SOCK_DGRAM {
        if addr_va != 0 {
            return -106;
        }
        return super::syscalls::sys_send(fd, buf_va, len, flags);
    }
    if flags & !(0x40 | 0x4000) != 0 {
        return -95;
    }
    let peer = if addr_va == 0 {
        match connected {
            Some(peer) => peer,
            None => return -89,
        }
    } else {
        match domain {
            AF_INET if addr_len >= 16 => match read_sockaddr_in(addr_va) {
                Some((port, ip)) => SockAddr::V4 { ip, port },
                None => return -14,
            },
            AF_INET6 if addr_len >= 28 => match read_sockaddr_in6(addr_va) {
                Some((port, ip, flowinfo, scope_id)) => SockAddr::V6 {
                    ip,
                    port,
                    flowinfo,
                    scope_id,
                },
                None => return -14,
            },
            _ => return -22,
        }
    };
    let mut data = alloc::vec![0; len];
    if copy_from_user(&mut data, buf_va).is_err() {
        return -14;
    }
    send_to(fd, &data, peer)
}

pub fn sys_recvfrom(
    fd: usize,
    buf_va: usize,
    len: usize,
    flags: u32,
    addr_va: usize,
    addrlen_va: usize,
) -> isize {
    let mut sockets = SOCKETS.lock();
    let Some(sock) = sockets.get_mut(fd).and_then(Option::as_mut) else {
        return -9;
    };
    if sock.kind != SOCK_DGRAM {
        drop(sockets);
        return super::syscalls::sys_recv(fd, buf_va, len, flags);
    }
    if flags & !(0x40 | 0x2 | 0x20) != 0 {
        return -95;
    }
    let peek = flags & 0x2 != 0;
    let (peer, data) = if sock.domain == AF_INET6 {
        let packet = if peek {
            sock.udp_rx6.front().cloned()
        } else {
            sock.udp_rx6.pop_front()
        };
        match packet {
            Some((ip, port, data)) => (
                SockAddr::V6 {
                    ip,
                    port,
                    flowinfo: 0,
                    scope_id: 0,
                },
                data,
            ),
            None => return -11,
        }
    } else {
        let packet = if peek {
            sock.udp_rx.front().cloned()
        } else {
            sock.udp_rx.pop_front()
        };
        match packet {
            Some((ip, port, data)) => (SockAddr::V4 { ip, port }, data),
            None => return -11,
        }
    };
    drop(sockets);
    let n = len.min(data.len());
    if copy_to_user(buf_va, &data[..n]).is_err() {
        return -14;
    }
    if addr_va != 0 {
        let mut capacity = [0u8; 4];
        if copy_from_user(&mut capacity, addrlen_va).is_err() {
            return -14;
        }
        let cap = u32::from_ne_bytes(capacity) as usize;
        let mut addr = [0u8; 28];
        let size = match peer {
            SockAddr::V4 { ip, port } => {
                addr[..2].copy_from_slice(&(AF_INET as u16).to_ne_bytes());
                addr[2..4].copy_from_slice(&port.to_be_bytes());
                addr[4..8].copy_from_slice(&ip.to_be_bytes());
                16usize
            },
            SockAddr::V6 { ip, port, .. } => {
                addr[..2].copy_from_slice(&(AF_INET6 as u16).to_ne_bytes());
                addr[2..4].copy_from_slice(&port.to_be_bytes());
                addr[8..24].copy_from_slice(&ip);
                28usize
            },
            _ => unreachable!(),
        };
        if copy_to_user(addr_va, &addr[..cap.min(size)]).is_err()
            || copy_to_user(addrlen_va, &(size as u32).to_ne_bytes()).is_err()
        {
            return -14;
        }
    }
    if flags & 0x20 != 0 {
        data.len() as isize
    } else {
        n as isize
    }
}

pub fn demux_udp(src_ip: u32, src_port: u16, dst_port: u16, data: &[u8]) -> bool {
    let mut sockets = SOCKETS.lock();
    for sock in sockets.iter_mut().flatten() {
        if sock.kind != SOCK_DGRAM || sock.domain != AF_INET {
            continue;
        }
        if !matches!(sock.local.as_ref(), Some(SockAddr::V4 { port, .. }) if *port == dst_port) {
            continue;
        }
        if let Some(SockAddr::V4 { ip, port }) = sock.peer.as_ref() {
            if *ip != src_ip || *port != src_port {
                continue;
            }
        }
        if sock.udp_rx.len() < MAX_QUEUED_DATAGRAMS
            && sock
                .udp_rx
                .iter()
                .map(|(_, _, packet)| packet.len())
                .sum::<usize>()
                + data.len()
                <= MAX_QUEUED_BYTES
        {
            sock.udp_rx.push_back((src_ip, src_port, data.to_vec()));
        }
        return true;
    }
    false
}

pub fn demux_udp6(src: &[u8; 16], src_port: u16, dst_port: u16, data: &[u8]) -> bool {
    let mut sockets = SOCKETS.lock();
    for sock in sockets.iter_mut().flatten() {
        if sock.kind != SOCK_DGRAM || sock.domain != AF_INET6 {
            continue;
        }
        if !matches!(sock.local.as_ref(), Some(SockAddr::V6 { port, .. }) if *port == dst_port) {
            continue;
        }
        if let Some(SockAddr::V6 { ip, port, .. }) = sock.peer.as_ref() {
            if ip != src || *port != src_port {
                continue;
            }
        }
        if sock.udp_rx6.len() < MAX_QUEUED_DATAGRAMS
            && sock
                .udp_rx6
                .iter()
                .map(|(_, _, packet)| packet.len())
                .sum::<usize>()
                + data.len()
                <= MAX_QUEUED_BYTES
        {
            sock.udp_rx6.push_back((*src, src_port, data.to_vec()));
        }
        return true;
    }
    false
}

pub fn recv_kernel(fd: usize) -> Option<Vec<u8>> {
    SOCKETS
        .lock()
        .get_mut(fd)?
        .as_mut()?
        .udp_rx
        .pop_front()
        .map(|(_, _, data)| data)
}
