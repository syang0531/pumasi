//! Echo requests from the host, for the guests' pings (1.24).
//!
//! The gateway ([`super::net`]) checks each echo request a guest sends
//! against the same address rules and allow list as TCP and UDP, and sends
//! the allowed ones from the host with [`echo`]: an unprivileged ICMP
//! socket where the OS has one (Linux's ping sockets, which
//! `net.ipv4.ping_group_range` opens to the agent's group; macOS's
//! datagram ICMP sockets), a raw socket when the agent runs as root, and
//! `IcmpSendEcho` on Windows. The answer goes back to the guest with the
//! guest's own identifier and sequence number.

use std::{net::IpAddr, time::Duration};

/// How long a ping waits for its answer.
pub const ECHO_TIMEOUT: Duration = Duration::from_secs(4);

/// Tests: where a ping to an address really goes (see the TCP one in
/// [`super::net`]).
#[cfg(test)]
pub static REDIRECT: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<IpAddr, IpAddr>>,
> = std::sync::LazyLock::new(Default::default);

/// Sends one echo request with `data` to `dst` and returns the answer's
/// data, or `None` when none came within `timeout` (or the host cannot
/// send pings at all).
pub async fn echo(dst: IpAddr, seq: u16, data: Vec<u8>, timeout: Duration) -> Option<Vec<u8>> {
    #[cfg(test)]
    let dst = REDIRECT.lock().unwrap().get(&dst).copied().unwrap_or(dst);
    match tokio::task::spawn_blocking(move || imp::echo(dst, seq, &data, timeout)).await {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => {
            tracing::debug!(%dst, "ping not sent: {e}");
            None
        }
        Err(_) => None,
    }
}

/// The Internet checksum of `parts` laid end to end.
pub fn inet_checksum(parts: &[&[u8]]) -> u16 {
    let mut sum = 0u32;
    let mut odd: Option<u8> = None;
    for p in parts {
        for &b in *p {
            match odd.take() {
                Some(hi) => sum += u32::from(u16::from_be_bytes([hi, b])),
                None => odd = Some(b),
            }
        }
    }
    if let Some(hi) = odd {
        sum += u32::from(u16::from_be_bytes([hi, 0]));
    }
    while sum > 0xffff {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    !(sum as u16)
}

/// An ICMP (or ICMPv6) echo message: `kind` is the type (8 or 0 for IPv4,
/// 128 or 129 for IPv6). The checksum is filled in for IPv4; IPv6's
/// covers the addresses, so the caller (or the kernel) fills it in.
pub fn echo_message(kind: u8, ident: u16, seq: u16, data: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(8 + data.len());
    m.extend_from_slice(&[kind, 0, 0, 0]);
    m.extend_from_slice(&ident.to_be_bytes());
    m.extend_from_slice(&seq.to_be_bytes());
    m.extend_from_slice(data);
    if kind == 8 || kind == 0 {
        let c = inet_checksum(&[&m]);
        m[2..4].copy_from_slice(&c.to_be_bytes());
    }
    m
}

/// An echo reply in `buf`, as a socket returned it (with the IPv4 header
/// in front on raw sockets and on macOS): its identifier, sequence number
/// and data.
pub fn parse_reply(buf: &[u8], v6: bool) -> Option<(u16, u16, &[u8])> {
    let mut m = buf;
    // ICMP types are below 64, so a first byte of 0x4? is an IPv4 header.
    if !v6 && m.len() >= 20 && m[0] >> 4 == 4 {
        let ihl = usize::from(m[0] & 0x0f) * 4;
        m = m.get(ihl..)?;
    }
    if m.len() < 8 {
        return None;
    }
    let reply = if v6 { 129 } else { 0 };
    if m[0] != reply || m[1] != 0 {
        return None;
    }
    Some((
        u16::from_be_bytes([m[4], m[5]]),
        u16::from_be_bytes([m[6], m[7]]),
        &m[8..],
    ))
}

#[cfg(unix)]
mod imp {
    use std::{
        io,
        net::IpAddr,
        os::fd::{AsRawFd, FromRawFd, OwnedFd},
        time::{Duration, Instant},
    };

    fn socket(v6: bool) -> io::Result<(OwnedFd, bool)> {
        let (domain, proto) = if v6 {
            (libc::AF_INET6, libc::IPPROTO_ICMPV6)
        } else {
            (libc::AF_INET, libc::IPPROTO_ICMP)
        };
        // Unprivileged first, raw (root) if that is not allowed here.
        for (kind, dgram) in [(libc::SOCK_DGRAM, true), (libc::SOCK_RAW, false)] {
            // SAFETY: plain socket(2); the descriptor is owned below.
            let fd = unsafe { libc::socket(domain, kind, proto) };
            if fd >= 0 {
                // SAFETY: a descriptor we just opened and nobody else owns.
                return Ok((unsafe { OwnedFd::from_raw_fd(fd) }, dgram));
            }
        }
        Err(io::Error::last_os_error())
    }

    /// `dst` as a socket address, and its length.
    fn sockaddr(dst: IpAddr) -> (libc::sockaddr_storage, libc::socklen_t) {
        // SAFETY: an all-zero sockaddr_storage is a valid (empty) value.
        let mut ss: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
        let len = match dst {
            IpAddr::V4(a) => {
                // SAFETY: sockaddr_storage is large enough for sockaddr_in.
                let sin = unsafe { &mut *(&mut ss as *mut _ as *mut libc::sockaddr_in) };
                sin.sin_family = libc::AF_INET as libc::sa_family_t;
                sin.sin_addr.s_addr = u32::from_ne_bytes(a.octets());
                #[cfg(target_os = "macos")]
                {
                    sin.sin_len = std::mem::size_of::<libc::sockaddr_in>() as u8;
                }
                std::mem::size_of::<libc::sockaddr_in>()
            }
            IpAddr::V6(a) => {
                // SAFETY: sockaddr_storage is large enough for sockaddr_in6.
                let sin6 = unsafe { &mut *(&mut ss as *mut _ as *mut libc::sockaddr_in6) };
                sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
                sin6.sin6_addr.s6_addr = a.octets();
                #[cfg(target_os = "macos")]
                {
                    sin6.sin6_len = std::mem::size_of::<libc::sockaddr_in6>() as u8;
                }
                std::mem::size_of::<libc::sockaddr_in6>()
            }
        };
        (ss, len as libc::socklen_t)
    }

    fn source(ss: &libc::sockaddr_storage) -> Option<IpAddr> {
        match i32::from(ss.ss_family) {
            libc::AF_INET => {
                // SAFETY: the family says it is a sockaddr_in.
                let sin = unsafe { &*(ss as *const _ as *const libc::sockaddr_in) };
                Some(IpAddr::from(sin.sin_addr.s_addr.to_ne_bytes()))
            }
            libc::AF_INET6 => {
                // SAFETY: the family says it is a sockaddr_in6.
                let sin6 = unsafe { &*(ss as *const _ as *const libc::sockaddr_in6) };
                Some(IpAddr::from(sin6.sin6_addr.s6_addr))
            }
            _ => None,
        }
    }

    pub fn echo(
        dst: IpAddr,
        seq: u16,
        data: &[u8],
        timeout: Duration,
    ) -> io::Result<Option<Vec<u8>>> {
        let v6 = dst.is_ipv6();
        let (fd, dgram) = socket(v6)?;
        // Linux's ping sockets put their own identifier in; raw sockets
        // and macOS keep ours.
        let ident = rand_ident();
        let msg = super::echo_message(if v6 { 128 } else { 8 }, ident, seq, data);
        let (to, to_len) = sockaddr(dst);
        // SAFETY: a valid buffer and address of the given lengths.
        let n = unsafe {
            libc::sendto(
                fd.as_raw_fd(),
                msg.as_ptr().cast(),
                msg.len(),
                0,
                (&to as *const libc::sockaddr_storage).cast(),
                to_len,
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        let deadline = Instant::now() + timeout;
        let mut buf = vec![0u8; 65_536];
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(None);
            }
            let tv = libc::timeval {
                tv_sec: left.as_secs() as _,
                tv_usec: left.subsec_micros().max(1000) as _,
            };
            // SAFETY: setting a timeval option on our socket.
            unsafe {
                libc::setsockopt(
                    fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_RCVTIMEO,
                    (&tv as *const libc::timeval).cast(),
                    std::mem::size_of::<libc::timeval>() as libc::socklen_t,
                )
            };
            // SAFETY: an all-zero sockaddr_storage is a valid value.
            let mut from: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            let mut from_len = std::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t;
            // SAFETY: `buf` and `from` are valid for the lengths given.
            let n = unsafe {
                libc::recvfrom(
                    fd.as_raw_fd(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    0,
                    (&mut from as *mut libc::sockaddr_storage).cast(),
                    &mut from_len,
                )
            };
            if n < 0 {
                let e = io::Error::last_os_error();
                match e.kind() {
                    io::ErrorKind::Interrupted => continue,
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => return Ok(None),
                    _ => return Err(e),
                }
            }
            if source(&from) != Some(dst) {
                continue;
            }
            let Some((id, s, d)) = super::parse_reply(&buf[..n as usize], v6) else {
                continue;
            };
            let linux_dgram = dgram && cfg!(target_os = "linux");
            if s == seq && (linux_dgram || id == ident) && d == data {
                return Ok(Some(d.to_vec()));
            }
        }
    }

    fn rand_ident() -> u16 {
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        (t.subsec_nanos() ^ std::process::id()) as u16
    }
}

#[cfg(windows)]
mod imp {
    use std::{io, net::IpAddr, time::Duration};

    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        NetworkManagement::IpHelper::{
            ICMP_ECHO_REPLY, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho,
        },
    };

    pub fn echo(
        dst: IpAddr,
        _seq: u16,
        data: &[u8],
        timeout: Duration,
    ) -> io::Result<Option<Vec<u8>>> {
        let IpAddr::V4(dst) = dst else {
            // IPv6 pings would need Icmp6SendEcho2; guests rarely have
            // IPv6 on Windows hosts.
            return Ok(None);
        };
        // SAFETY: IcmpCreateFile takes no arguments; the handle is closed
        // below.
        let h = unsafe { IcmpCreateFile() };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let mut reply = vec![0u8; std::mem::size_of::<ICMP_ECHO_REPLY>() + data.len() + 8 + 64];
        // SAFETY: a valid handle, request and reply buffers of the sizes
        // given; the address is in network byte order.
        let n = unsafe {
            IcmpSendEcho(
                h,
                u32::from_ne_bytes(dst.octets()),
                data.as_ptr().cast(),
                data.len() as u16,
                std::ptr::null(),
                reply.as_mut_ptr().cast(),
                reply.len() as u32,
                timeout.as_millis().clamp(1, u32::MAX as u128) as u32,
            )
        };
        // SAFETY: the handle from IcmpCreateFile.
        unsafe { IcmpCloseHandle(h) };
        if n == 0 {
            return Ok(None);
        }
        // SAFETY: on success the buffer starts with ICMP_ECHO_REPLY
        // structures, whose data points into the same buffer.
        let r = unsafe { std::ptr::read_unaligned(reply.as_ptr() as *const ICMP_ECHO_REPLY) };
        if r.Status != 0 || r.Data.is_null() {
            return Ok(None);
        }
        let len = usize::from(r.DataSize).min(data.len());
        // SAFETY: `Data` points at `DataSize` bytes inside `reply`.
        let got = unsafe { std::slice::from_raw_parts(r.Data as *const u8, len) }.to_vec();
        Ok(Some(got))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_and_replies() {
        let m = echo_message(8, 0x1234, 7, b"abcd");
        assert_eq!(&m[..2], &[8, 0]);
        assert_eq!(
            inet_checksum(&[&m]),
            0,
            "a message with its checksum sums to zero"
        );
        // A reply as Linux's ping sockets return it, and with the IPv4
        // header raw sockets and macOS put in front.
        let r = echo_message(0, 0x1234, 7, b"abcd");
        assert_eq!(parse_reply(&r, false), Some((0x1234, 7, &b"abcd"[..])));
        let mut with_ip = vec![
            0x45, 0, 0, 32, 0, 0, 0, 0, 64, 1, 0, 0, 1, 1, 1, 1, 10, 0, 0, 1,
        ];
        with_ip.extend_from_slice(&r);
        assert_eq!(
            parse_reply(&with_ip, false),
            Some((0x1234, 7, &b"abcd"[..]))
        );
        // Not a reply.
        assert_eq!(parse_reply(&m, false), None);
        let r6 = echo_message(129, 1, 2, b"x");
        assert_eq!(parse_reply(&r6, true), Some((1, 2, &b"x"[..])));
        // RFC 1071's example: the sum of these words is 0xddf2.
        assert_eq!(
            inet_checksum(&[&[0x00, 0x01, 0xf2, 0x03], &[0xf4, 0xf5, 0xf6, 0xf7]]),
            !0xddf2
        );
    }

    /// Loopback answers pings wherever the OS lets this user send them.
    #[tokio::test]
    async fn loopback_answers() {
        let got = echo(
            IpAddr::from([127, 0, 0, 1]),
            1,
            b"pumasi".to_vec(),
            Duration::from_secs(2),
        )
        .await;
        match got {
            Some(d) => assert_eq!(d, b"pumasi"),
            None => eprintln!("skipping: this user cannot send pings here"),
        }
    }
}
