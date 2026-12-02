//! TCP — Transmission Control Protocol (RFC 793 + RFC 7323 timestamps).
//!
//! Per-connection state machine with:
//!   3-way handshake (SYN / SYN-ACK / ACK)
//!   Sliding window with cumulative ACKs
//!   Retransmit timeout (simple fixed 200 ms)
//!   FIN / RST teardown
//!   Listen backlog queue
//!   TCP_NODELAY: skip Nagle coalescing when set

extern crate alloc;

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use spin::Mutex;

use crate::net::ip;

pub const TCP_HDR_MIN: usize = 20;

pub const FIN: u8 = 0x01;
pub const SYN: u8 = 0x02;
pub const RST: u8 = 0x04;
pub const PSH: u8 = 0x08;
pub const ACK: u8 = 0x10;
pub const URG: u8 = 0x20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TcpState {
    Closed,
    Listen,
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
}

pub struct TcpConn {
    pub state: TcpState,
    pub local_ip: u32,
    pub local_port: u16,
    pub remote_ip: u32,
    pub remote_port: u16,

    pub snd_una: u32,
    pub snd_nxt: u32,
    pub snd_wnd: u16,
    pub snd_isn: u32,

    pub rcv_nxt: u32,
    pub rcv_wnd: u16,
    pub rcv_isn: u32,

    pub rx_buf: VecDeque<u8>,
    pub tx_buf: VecDeque<u8>,
    pub unacked: Vec<(u32, Vec<u8>)>,

    pub backlog: VecDeque<TcpConn>,

    /// When true, bypass Nagle: send immediately regardless of segment size.
    pub nodelay: bool,
    pub keepalive: bool,
    pub keepidle_secs: u32,
    pub last_activity_ns: u64,
    pub read_closed: bool,
    pub write_closed: bool,
}

impl TcpConn {
    pub fn new() -> Self {
        TcpConn {
            state: TcpState::Closed,
            local_ip: 0,
            local_port: 0,
            remote_ip: 0,
            remote_port: 0,
            snd_una: 0,
            snd_nxt: 0,
            snd_wnd: 65535,
            snd_isn: 0,
            rcv_nxt: 0,
            rcv_wnd: 65535,
            rcv_isn: 0,
            rx_buf: VecDeque::new(),
            tx_buf: VecDeque::new(),
            unacked: Vec::new(),
            backlog: VecDeque::new(),
            nodelay: false,
            keepalive: false,
            keepidle_secs: 7200,
            last_activity_ns: crate::time::monotonic_ns(),
            read_closed: false,
            write_closed: false,
        }
    }
}

pub static TCP_CONNS: Mutex<Vec<Option<TcpConn>>> = Mutex::new(Vec::new());

fn alloc_tcp_slot(conns: &mut Vec<Option<TcpConn>>) -> usize {
    if let Some(idx) = conns.iter().position(|c| c.is_none()) {
        idx
    } else {
        conns.push(None);
        conns.len() - 1
    }
}

fn ensure_slot(conns: &mut Vec<Option<TcpConn>>, idx: usize) {
    while conns.len() <= idx {
        conns.push(None);
    }
}

pub fn tcp_checksum(src_ip: u32, dst_ip: u32, segment: &[u8]) -> u16 {
    let len = segment.len() as u32;
    let mut pseudo = [0u8; 12];
    pseudo[0..4].copy_from_slice(&src_ip.to_be_bytes());
    pseudo[4..8].copy_from_slice(&dst_ip.to_be_bytes());
    pseudo[8] = 0;
    pseudo[9] = ip::PROTO_TCP;
    pseudo[10] = (len >> 8) as u8;
    pseudo[11] = len as u8;

    let mut sum: u32 = 0;
    for chunk in pseudo.chunks(2) {
        sum += u16::from_be_bytes([chunk[0], chunk[1]]) as u32;
    }

    for i in (0..segment.len()).step_by(2) {
        let a = segment[i];
        let b = if i + 1 < segment.len() {
            segment[i + 1]
        } else {
            0
        };
        sum += u16::from_be_bytes([a, b]) as u32;
    }

    while sum >> 16 != 0 {
        sum = (sum & 0xFFFF) + (sum >> 16);
    }

    !(sum as u16)
}

pub fn send_segment(
    src_ip: u32,
    src_port: u16,
    dst_ip: u32,
    dst_port: u16,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    data: &[u8],
) {
    let hdr_len = TCP_HDR_MIN;
    let mut seg = alloc::vec![0u8; hdr_len + data.len()];

    seg[0] = (src_port >> 8) as u8;
    seg[1] = src_port as u8;
    seg[2] = (dst_port >> 8) as u8;
    seg[3] = dst_port as u8;
    seg[4] = (seq >> 24) as u8;
    seg[5] = (seq >> 16) as u8;
    seg[6] = (seq >> 8) as u8;
    seg[7] = seq as u8;
    seg[8] = (ack >> 24) as u8;
    seg[9] = (ack >> 16) as u8;
    seg[10] = (ack >> 8) as u8;
    seg[11] = ack as u8;
    seg[12] = ((hdr_len / 4) << 4) as u8;
    seg[13] = flags;
    seg[14] = (window >> 8) as u8;
    seg[15] = window as u8;
    seg[hdr_len..].copy_from_slice(data);

    let csum = tcp_checksum(src_ip, dst_ip, &seg);
    seg[16] = (csum >> 8) as u8;
    seg[17] = csum as u8;

    ip::send(dst_ip, ip::PROTO_TCP, &seg);
}

fn send_rst(src_ip: u32, src_port: u16, dst_ip: u32, dst_port: u16, seq: u32, ack: u32) {
    send_segment(
        src_ip,
        src_port,
        dst_ip,
        dst_port,
        seq,
        ack,
        RST | ACK,
        0,
        &[],
    );
}

pub fn receive(src_ip: u32, pkt: &[u8]) {
    if pkt.len() < TCP_HDR_MIN {
        return;
    }

    let src_port = u16::from_be_bytes([pkt[0], pkt[1]]);
    let dst_port = u16::from_be_bytes([pkt[2], pkt[3]]);
    let seq = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    let ack_num = u32::from_be_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);
    let data_off = ((pkt[12] >> 4) * 4) as usize;
    let flags = pkt[13];
    let window = u16::from_be_bytes([pkt[14], pkt[15]]);

    if pkt.len() < data_off {
        return;
    }

    let data = &pkt[data_off..];

    let our_ip = ip::our_ip();
    if tcp_checksum(src_ip, our_ip, pkt) != 0 {
        return;
    }

    let mut conns = TCP_CONNS.lock();

    let conn_idx = conns.iter().position(|slot| {
        let Some(c) = slot.as_ref() else {
            return false;
        };

        c.local_port == dst_port
            && c.remote_ip == src_ip
            && c.remote_port == src_port
            && !matches!(c.state, TcpState::Closed | TcpState::Listen)
    });

    if let Some(idx) = conn_idx {
        process_established(idx, &mut conns, seq, ack_num, flags, window, data);
        return;
    }

    let listen_idx = conns.iter().position(|slot| {
        let Some(c) = slot.as_ref() else {
            return false;
        };

        c.local_port == dst_port && c.state == TcpState::Listen
    });

    if let Some(lidx) = listen_idx {
        if flags & SYN != 0 && flags & ACK == 0 {
            let isn = crate::rand::next_u64() as u32;

            let mut nc = TcpConn::new();
            nc.state = TcpState::SynReceived;
            nc.local_ip = our_ip;
            nc.local_port = dst_port;
            nc.remote_ip = src_ip;
            nc.remote_port = src_port;
            nc.rcv_isn = seq;
            nc.rcv_nxt = seq.wrapping_add(1);
            nc.snd_isn = isn;
            nc.snd_nxt = isn.wrapping_add(1);
            nc.snd_una = isn;
            nc.snd_wnd = window;

            send_segment(
                our_ip,
                dst_port,
                src_ip,
                src_port,
                isn,
                nc.rcv_nxt,
                SYN | ACK,
                65535,
                &[],
            );

            if let Some(listener) = conns[lidx].as_mut() {
                listener.backlog.push_back(nc);
            }

            return;
        }
    }

    if flags & RST == 0 {
        let ack_seq = if flags & ACK != 0 {
            ack_num
        } else {
            seq.wrapping_add(data.len() as u32)
        };

        send_rst(our_ip, dst_port, src_ip, src_port, ack_seq, seq);
    }
}

fn process_established(
    idx: usize,
    conns: &mut Vec<Option<TcpConn>>,
    seq: u32,
    ack: u32,
    flags: u8,
    window: u16,
    data: &[u8],
) {
    let our_ip = ip::our_ip();

    let Some(conn) = conns.get_mut(idx).and_then(|c| c.as_mut()) else {
        return;
    };
    conn.last_activity_ns = crate::time::monotonic_ns();

    if flags & RST != 0 {
        conn.state = TcpState::Closed;
        return;
    }

    conn.snd_wnd = window;

    if flags & ACK != 0 {
        if conn.state == TcpState::SynSent && flags & SYN != 0 {
            conn.rcv_isn = seq;
            conn.rcv_nxt = seq.wrapping_add(1);
            conn.snd_una = ack;
            conn.state = TcpState::Established;

            send_segment(
                our_ip,
                conn.local_port,
                conn.remote_ip,
                conn.remote_port,
                conn.snd_nxt,
                conn.rcv_nxt,
                ACK,
                conn.rcv_wnd,
                &[],
            );

            return;
        }

        if is_between(conn.snd_una, ack, conn.snd_nxt.wrapping_add(1)) {
            conn.unacked
                .retain(|(s, _)| !is_between(conn.snd_una, *s, ack));
            conn.snd_una = ack;
        }

        if conn.state == TcpState::SynReceived {
            conn.state = TcpState::Established;
        }

        if conn.state == TcpState::FinWait1 && conn.snd_una == conn.snd_nxt {
            conn.state = TcpState::FinWait2;
        }

        if conn.state == TcpState::LastAck && conn.snd_una == conn.snd_nxt {
            conn.state = TcpState::Closed;
            return;
        }
    }

    if matches!(
        conn.state,
        TcpState::Established | TcpState::FinWait1 | TcpState::FinWait2
    ) {
        if seq == conn.rcv_nxt && !data.is_empty() {
            if !conn.read_closed {
                conn.rx_buf.extend(data.iter().copied());
            }
            conn.rcv_nxt = conn.rcv_nxt.wrapping_add(data.len() as u32);
        }

        if flags & FIN != 0 {
            conn.rcv_nxt = conn.rcv_nxt.wrapping_add(1);

            match conn.state {
                TcpState::Established => conn.state = TcpState::CloseWait,
                TcpState::FinWait2 => conn.state = TcpState::TimeWait,
                _ => {},
            }
        }

        send_segment(
            our_ip,
            conn.local_port,
            conn.remote_ip,
            conn.remote_port,
            conn.snd_nxt,
            conn.rcv_nxt,
            ACK,
            conn.rcv_wnd,
            &[],
        );
    }
}

fn is_between(lo: u32, x: u32, hi: u32) -> bool {
    if lo <= hi {
        lo <= x && x < hi
    } else {
        lo <= x || x < hi
    }
}

/// Start an active TCP connection and return the TCP connection id.
pub fn connect(local_ip: u32, src_port: u16, dst_ip: u32, dst_port: u16) -> u64 {
    let our_ip = if local_ip == 0 {
        ip::our_ip()
    } else {
        local_ip
    };
    let isn = crate::rand::next_u64() as u32;

    let mut c = TcpConn::new();
    c.state = TcpState::SynSent;
    c.local_ip = our_ip;
    c.local_port = src_port;
    c.remote_ip = dst_ip;
    c.remote_port = dst_port;
    c.snd_isn = isn;
    c.snd_nxt = isn.wrapping_add(1);
    c.snd_una = isn;

    send_segment(our_ip, src_port, dst_ip, dst_port, isn, 0, SYN, 65535, &[]);

    let mut conns = TCP_CONNS.lock();
    let idx = alloc_tcp_slot(&mut conns);
    conns[idx] = Some(c);
    idx as u64
}

/// Return the current TCP state for `idx`.
pub fn conn_state(idx: u64) -> Option<TcpState> {
    TCP_CONNS
        .lock()
        .get(idx as usize)?
        .as_ref()
        .map(|c| c.state)
}

/// Enable or disable TCP_NODELAY on an existing connection.
pub fn set_nodelay(idx: u64, enabled: bool) {
    if let Some(Some(c)) = TCP_CONNS.lock().get_mut(idx as usize) {
        c.nodelay = enabled;
    }
}

/// Return the configured no-delay option for the selected connection.
pub fn get_nodelay(idx: u64) -> bool {
    TCP_CONNS
        .lock()
        .get(idx as usize)
        .and_then(Option::as_ref)
        .is_some_and(|c| c.nodelay)
}

pub fn set_keepalive(idx: u64, enabled: bool) {
    if let Some(Some(c)) = TCP_CONNS.lock().get_mut(idx as usize) {
        c.keepalive = enabled;
        c.last_activity_ns = crate::time::monotonic_ns();
    }
}

pub fn set_keepidle(idx: u64, seconds: u32) {
    if let Some(Some(c)) = TCP_CONNS.lock().get_mut(idx as usize) {
        c.keepidle_secs = seconds.max(1);
    }
}

/// Half-close the stream without discarding the remaining receive half.
pub fn shutdown(idx: u64, how: u32) -> isize {
    if how > 2 {
        return -22;
    }
    let mut conns = TCP_CONNS.lock();
    let Some(c) = conns.get_mut(idx as usize).and_then(Option::as_mut) else {
        return -9;
    };
    if matches!(
        c.state,
        TcpState::Closed | TcpState::Listen | TcpState::SynSent | TcpState::SynReceived
    ) {
        return -107;
    }
    if how == 0 || how == 2 {
        c.read_closed = true;
        c.rx_buf.clear();
    }
    let send_fin = how != 0 && !c.write_closed;
    if send_fin {
        c.write_closed = true;
    }
    drop(conns);
    if send_fin {
        flush(idx);
        close(idx);
    }
    0
}

/// There is no IPv6 TCP listener implementation yet. Valid unicast traffic
/// receives a closed-port reset instead of being routed into the IPv4 table.
pub fn receive6(src: &[u8; 16], dst: &[u8; 16], packet: &[u8]) {
    if packet.len() < TCP_HDR_MIN
        || src[0] == 0xff
        || *src == [0; 16]
        || *dst != crate::net::ipv6::our_ip6()
        || crate::net::udp::checksum6(src, dst, 6, packet) != 0
    {
        return;
    }
    let header_len = (packet[12] >> 4) as usize * 4;
    if header_len < TCP_HDR_MIN || header_len > packet.len() || packet[13] & RST != 0 {
        return;
    }
    let mut reply = [0u8; TCP_HDR_MIN];
    reply[..2].copy_from_slice(&packet[2..4]);
    reply[2..4].copy_from_slice(&packet[..2]);
    reply[12] = 5 << 4;
    if packet[13] & ACK != 0 {
        reply[4..8].copy_from_slice(&packet[8..12]);
        reply[13] = RST;
    } else {
        let sequence = u32::from_be_bytes(packet[4..8].try_into().unwrap());
        let advance = (packet.len() - header_len) as u32
            + u32::from(packet[13] & SYN != 0)
            + u32::from(packet[13] & FIN != 0);
        reply[8..12].copy_from_slice(&sequence.wrapping_add(advance).to_be_bytes());
        reply[13] = RST | ACK;
    }
    let checksum = crate::net::udp::checksum6(dst, src, 6, &reply);
    reply[16..18].copy_from_slice(&checksum.to_be_bytes());
    crate::net::ipv6::send6(src, 6, &reply);
}

/// Create a passive listening entry at a specific socket fd.
pub fn listen(fd: usize, local_port: u16) {
    let mut c = TcpConn::new();
    c.state = TcpState::Listen;
    c.local_ip = ip::our_ip();
    c.local_port = local_port;

    let mut conns = TCP_CONNS.lock();
    ensure_slot(&mut conns, fd);
    conns[fd] = Some(c);
}

/// Create a passive listening entry and return its TCP id.
pub fn listen_auto(local_port: u16) -> u64 {
    let mut c = TcpConn::new();
    c.state = TcpState::Listen;
    c.local_ip = ip::our_ip();
    c.local_port = local_port;

    let mut conns = TCP_CONNS.lock();
    let idx = alloc_tcp_slot(&mut conns);
    conns[idx] = Some(c);
    idx as u64
}

/// Pop the next fully-established connection from a listener's backlog.
pub fn accept(listen_idx: usize) -> isize {
    let mut conns = TCP_CONNS.lock();

    let Some(listener) = conns.get_mut(listen_idx).and_then(|c| c.as_mut()) else {
        return -9;
    };

    let Some(pos) = listener
        .backlog
        .iter()
        .position(|c| c.state == TcpState::Established)
    else {
        return -11;
    };

    let Some(accepted) = listener.backlog.remove(pos) else {
        return -4; // EINTR - connection removed concurrently
    };
    let idx = alloc_tcp_slot(&mut conns);
    conns[idx] = Some(accepted);

    idx as isize
}

pub fn has_pending_accept(listen_idx: usize) -> bool {
    TCP_CONNS
        .lock()
        .get(listen_idx)
        .and_then(|c| c.as_ref())
        .map(|c| c.backlog.iter().any(|c| c.state == TcpState::Established))
        .unwrap_or(false)
}

/// Return `(remote_ip, remote_port)` for a connection.
pub fn peer_addr(idx: u64) -> Option<(u32, u16)> {
    TCP_CONNS
        .lock()
        .get(idx as usize)?
        .as_ref()
        .map(|c| (c.remote_ip, c.remote_port))
}

/// Write data to the TX buffer and immediately flush.
pub fn send(idx: u64, data: &[u8]) -> isize {
    let n = write(idx, data);

    if n > 0 {
        flush(idx);
    }

    n
}

/// Drain up to `buf.len()` bytes from the RX buffer.
pub fn recv(idx: u64, buf: &mut [u8]) -> isize {
    read(idx, buf)
}

pub fn peek(idx: u64, buf: &mut [u8]) -> isize {
    let conns = TCP_CONNS.lock();

    match conns.get(idx as usize).and_then(|c| c.as_ref()) {
        Some(c) => {
            let n = c.rx_buf.len().min(buf.len());

            for (i, b) in c.rx_buf.iter().take(n).enumerate() {
                buf[i] = *b;
            }

            n as isize
        },
        None => -9,
    }
}

pub fn bytes_available(idx: u64) -> usize {
    TCP_CONNS
        .lock()
        .get(idx as usize)
        .and_then(|c| c.as_ref())
        .map(|c| c.rx_buf.len())
        .unwrap_or(0)
}

/// True if there is data in the RX buffer.
pub fn rx_available(idx: u64) -> bool {
    bytes_available(idx) != 0
}

/// Append to TX buffer without flushing.
pub fn write(idx: u64, data: &[u8]) -> isize {
    let mut conns = TCP_CONNS.lock();

    match conns.get_mut(idx as usize).and_then(|c| c.as_mut()) {
        Some(c) if c.write_closed => -32,
        Some(c) if matches!(c.state, TcpState::Established | TcpState::CloseWait) => {
            c.tx_buf.extend(data.iter().copied());
            c.last_activity_ns = crate::time::monotonic_ns();
            data.len() as isize
        },
        Some(_) => -104,
        None => -9,
    }
}

/// Transmit all pending TX data.
pub fn flush(idx: u64) {
    let our_ip = ip::our_ip();
    let mut conns = TCP_CONNS.lock();

    if let Some(c) = conns.get_mut(idx as usize).and_then(|c| c.as_mut()) {
        if !matches!(c.state, TcpState::Established | TcpState::CloseWait) {
            return;
        }

        const MSS: usize = 1460;

        while !c.tx_buf.is_empty() {
            let limit = c.tx_buf.len().min(MSS);
            let n = limit.min(c.snd_wnd as usize);

            if n == 0 {
                break;
            }

            let chunk: Vec<u8> = c.tx_buf.drain(..n).collect();

            send_segment(
                our_ip,
                c.local_port,
                c.remote_ip,
                c.remote_port,
                c.snd_nxt,
                c.rcv_nxt,
                PSH | ACK,
                c.rcv_wnd,
                &chunk,
            );

            c.unacked.push((c.snd_nxt, chunk));
            c.snd_nxt = c.snd_nxt.wrapping_add(n as u32);
        }
    }
}

/// Drain up to `buf.len()` bytes from the RX ring buffer.
pub fn read(idx: u64, buf: &mut [u8]) -> isize {
    let mut conns = TCP_CONNS.lock();

    match conns.get_mut(idx as usize).and_then(|c| c.as_mut()) {
        Some(c) => {
            if c.read_closed {
                return 0;
            }
            if c.rx_buf.is_empty() && !buf.is_empty() {
                return if matches!(
                    c.state,
                    TcpState::CloseWait | TcpState::Closed | TcpState::TimeWait
                ) {
                    0
                } else {
                    -11
                };
            }
            let n = c.rx_buf.len().min(buf.len());

            for (i, b) in c.rx_buf.drain(..n).enumerate() {
                buf[i] = b;
            }

            n as isize
        },
        None => -9,
    }
}

/// Initiate graceful close (FIN), then release closed slots.
pub fn close(idx: u64) {
    let our_ip = ip::our_ip();
    let mut conns = TCP_CONNS.lock();

    if let Some(slot) = conns.get_mut(idx as usize) {
        if let Some(c) = slot.as_mut() {
            match c.state {
                TcpState::Established => {
                    send_segment(
                        our_ip,
                        c.local_port,
                        c.remote_ip,
                        c.remote_port,
                        c.snd_nxt,
                        c.rcv_nxt,
                        FIN | ACK,
                        c.rcv_wnd,
                        &[],
                    );
                    c.snd_nxt = c.snd_nxt.wrapping_add(1);
                    c.state = TcpState::FinWait1;
                    return;
                },
                TcpState::CloseWait => {
                    send_segment(
                        our_ip,
                        c.local_port,
                        c.remote_ip,
                        c.remote_port,
                        c.snd_nxt,
                        c.rcv_nxt,
                        FIN | ACK,
                        c.rcv_wnd,
                        &[],
                    );
                    c.snd_nxt = c.snd_nxt.wrapping_add(1);
                    c.state = TcpState::LastAck;
                    return;
                },
                _ => {},
            }
        }

        *slot = None;
    }
}

/// Retransmit all unacknowledged segments.
/// Call from a periodic timer interrupt (e.g. every 200 ms).
pub fn tick_retransmit() {
    let our_ip = ip::our_ip();
    let now = crate::time::monotonic_ns();
    let mut conns = TCP_CONNS.lock();

    for slot in conns.iter_mut() {
        let Some(c) = slot.as_mut() else {
            continue;
        };

        if c.state != TcpState::Established {
            continue;
        }
        if c.keepalive
            && c.unacked.is_empty()
            && now.saturating_sub(c.last_activity_ns) >= c.keepidle_secs as u64 * 1_000_000_000
        {
            send_segment(
                our_ip,
                c.local_port,
                c.remote_ip,
                c.remote_port,
                c.snd_nxt.wrapping_sub(1),
                c.rcv_nxt,
                ACK,
                c.rcv_wnd,
                &[],
            );
            c.last_activity_ns = now;
        }

        for (seq, data) in &c.unacked {
            send_segment(
                our_ip,
                c.local_port,
                c.remote_ip,
                c.remote_port,
                *seq,
                c.rcv_nxt,
                PSH | ACK,
                c.rcv_wnd,
                data,
            );
        }
    }
}

fn parse_ipv4(s: &str) -> Result<u32, scheme_api::SchemeError> {
    let mut out = 0u32;
    let mut count = 0usize;

    for part in s.split('.') {
        if count >= 4 || part.is_empty() {
            return Err(scheme_api::SchemeError::InvalidArg);
        }

        let octet: u8 = part
            .parse()
            .map_err(|_| scheme_api::SchemeError::InvalidArg)?;
        out = (out << 8) | octet as u32;
        count += 1;
    }

    if count != 4 {
        return Err(scheme_api::SchemeError::InvalidArg);
    }

    Ok(out)
}

fn parse_port(s: &str) -> Result<u16, scheme_api::SchemeError> {
    let port: u16 = s.parse().map_err(|_| scheme_api::SchemeError::InvalidArg)?;

    if port == 0 {
        return Err(scheme_api::SchemeError::InvalidArg);
    }

    Ok(port)
}

fn errno_to_scheme_error(errno: isize) -> scheme_api::SchemeError {
    match errno {
        -11 => scheme_api::SchemeError::WouldBlock,
        -22 => scheme_api::SchemeError::InvalidArg,
        -104 => scheme_api::SchemeError::Unreachable,
        -9 => scheme_api::SchemeError::InvalidArg,
        _ => scheme_api::SchemeError::Io,
    }
}

/// Scheme adapter for `tcp:` URLs.
///
/// Supported paths:
/// - `listen/<local-port>`
/// - `connect/<dst-ip>/<dst-port>`
/// - `connect/<dst-ip>/<dst-port>/<src-port>`
/// - `<dst-ip>:<dst-port>`
/// - `<dst-ip>:<dst-port>:<src-port>`
pub struct TcpScheme;

impl TcpScheme {
    pub const fn new() -> Self {
        Self
    }
}

impl crate::fs::scheme_table::Scheme for TcpScheme {
    fn open(
        &self,
        path: &str,
        _flags: scheme_api::OpenFlags,
    ) -> Result<scheme_api::SchemeFileId, scheme_api::SchemeError> {
        let path = path.trim_matches('/');

        if let Some(rest) = path.strip_prefix("listen/") {
            let local_port = parse_port(rest)?;
            let idx = listen_auto(local_port);
            return Ok(scheme_api::SchemeFileId(idx));
        }

        let target = path.strip_prefix("connect/").unwrap_or(path);

        let mut slash_parts = target.split('/');
        let first = slash_parts
            .next()
            .ok_or(scheme_api::SchemeError::InvalidArg)?;

        let (dst_ip, dst_port, src_port) = if let Some(second) = slash_parts.next() {
            let dst_ip = parse_ipv4(first)?;
            let dst_port = parse_port(second)?;
            let src_port = match slash_parts.next() {
                Some(src) => parse_port(src)?,
                None => crate::net::socket::next_ephemeral(),
            };

            if slash_parts.next().is_some() {
                return Err(scheme_api::SchemeError::InvalidArg);
            }

            (dst_ip, dst_port, src_port)
        } else {
            let mut parts = target.rsplitn(3, ':');

            let maybe_src_or_dst = parts.next().ok_or(scheme_api::SchemeError::InvalidArg)?;
            let maybe_dst = parts.next().ok_or(scheme_api::SchemeError::InvalidArg)?;
            let maybe_ip = parts.next();

            match maybe_ip {
                Some(ip) => (
                    parse_ipv4(ip)?,
                    parse_port(maybe_dst)?,
                    parse_port(maybe_src_or_dst)?,
                ),
                None => (
                    parse_ipv4(maybe_dst)?,
                    parse_port(maybe_src_or_dst)?,
                    crate::net::socket::next_ephemeral(),
                ),
            }
        };

        let idx = connect(ip::our_ip(), src_port, dst_ip, dst_port);
        Ok(scheme_api::SchemeFileId(idx))
    }

    fn read(
        &self,
        fid: scheme_api::SchemeFileId,
        buf: &mut [u8],
    ) -> Result<usize, scheme_api::SchemeError> {
        let n = recv(fid.0, buf);

        if n < 0 {
            return Err(errno_to_scheme_error(n));
        }

        Ok(n as usize)
    }

    fn write(
        &self,
        fid: scheme_api::SchemeFileId,
        buf: &[u8],
    ) -> Result<usize, scheme_api::SchemeError> {
        let n = send(fid.0, buf);

        if n < 0 {
            return Err(errno_to_scheme_error(n));
        }

        Ok(n as usize)
    }

    fn close(&self, fid: scheme_api::SchemeFileId) -> Result<(), scheme_api::SchemeError> {
        close(fid.0);
        Ok(())
    }
}
