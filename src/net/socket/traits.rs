use super::core::SOCKETS;
use super::types::{
    SocketState, IPPROTO_TCP, SHUT_RD, SHUT_RDWR, SHUT_WR, SOL_SOCKET, SO_ERROR, SO_KEEPALIVE,
    SO_REUSEADDR,
};
use crate::net::tcp;
use crate::uaccess::{copy_from_user, copy_to_user};

pub fn sys_setsockopt(fd: usize, level: u32, optname: u32, optval_va: usize, optlen: u32) -> isize {
    if optlen < 4 {
        return -22;
    }
    let mut sockets = SOCKETS.lock();
    let Some(Some(sock)) = sockets.get_mut(fd) else {
        return -9;
    };
    let mut val = [0u8; 4];
    if copy_from_user(&mut val, optval_va).is_err() {
        return -14;
    }
    let v = u32::from_ne_bytes(val);
    match (level, optname) {
        (SOL_SOCKET, SO_REUSEADDR) => {
            sock.reuse_addr = v != 0;
        },
        (SOL_SOCKET, SO_KEEPALIVE) => {
            sock.keepalive = v != 0;
            if let Some(id) = sock.tcp_id {
                drop(sockets);
                tcp::set_keepalive(id, v != 0);
                return 0;
            }
        },
        (IPPROTO_TCP, 1) => {
            // TCP_NODELAY
            if let Some(id) = sock.tcp_id {
                drop(sockets);
                tcp::set_nodelay(id, v != 0);
                return 0;
            }
        },
        (IPPROTO_TCP, 4) => {
            // TCP_KEEPIDLE
            if v == 0 || v > i32::MAX as u32 {
                return -22;
            }
            if let Some(id) = sock.tcp_id {
                let secs = v;
                drop(sockets);
                tcp::set_keepidle(id, secs);
                return 0;
            }
        },
        _ => return -92,
    }
    0
}

pub fn sys_getsockopt(
    fd: usize,
    level: u32,
    optname: u32,
    optval_va: usize,
    optlen_va: usize,
) -> isize {
    let sockets = SOCKETS.lock();
    let Some(Some(sock)) = sockets.get(fd) else {
        return -9;
    };
    let mut out = 0u32;
    match (level, optname) {
        (SOL_SOCKET, SO_REUSEADDR) => {
            out = sock.reuse_addr as u32;
        },
        (SOL_SOCKET, SO_KEEPALIVE) => {
            out = sock.keepalive as u32;
        },
        (SOL_SOCKET, SO_ERROR) => {
            out = sock.so_error as u32;
        },
        (IPPROTO_TCP, 1) => {
            if let Some(id) = sock.tcp_id {
                out = tcp::get_nodelay(id) as u32;
            }
        },
        _ => return -92,
    }
    drop(sockets);
    let mut capacity = [0u8; 4];
    if copy_from_user(&mut capacity, optlen_va).is_err() {
        return -14;
    }
    let size = (u32::from_ne_bytes(capacity) as usize).min(4);
    if copy_to_user(optval_va, &out.to_ne_bytes()[..size]).is_err() {
        return -14;
    }
    let len: u32 = 4;
    if copy_to_user(optlen_va, &len.to_ne_bytes()).is_err() {
        return -14;
    }
    0
}

pub fn sys_shutdown(fd: usize, how: u32) -> isize {
    let mut sockets = SOCKETS.lock();
    let Some(Some(sock)) = sockets.get_mut(fd) else {
        return -9;
    };
    match how {
        SHUT_RD | SHUT_WR | SHUT_RDWR => {
            if let Some(id) = sock.tcp_id {
                drop(sockets);
                return tcp::shutdown(id, how);
            }
            if let Some(conn) = &sock.unix_conn {
                if how == SHUT_WR || how == SHUT_RDWR {
                    conn.close_tx();
                }
            }
            sock.state = SocketState::Closed;
        },
        _ => return -22,
    }
    0
}
