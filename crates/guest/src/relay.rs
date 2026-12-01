//! `pumasi-guest net-relay` (1.27): the network of a Docker task with an
//! allow list or a cap. See [`pumasi_guest::RELAY_COMMAND`].
//!
//! The agent runs this binary as the entrypoint of a small helper
//! container (`--network none`, only `CAP_NET_ADMIN` and `/dev/net/tun`),
//! attached to its standard input and output. The TAP device it makes has
//! no offloads, so the kernel hands it whole frames with their checksums,
//! as QEMU's card does, and the agent's gateway takes them as they are.

use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
};

use pumasi_guest::{RELAY_PROBE, RELAY_READY, RelaySpec};

use crate::init::{R, loopback_up, network_up, network6_up};

/// `_IOW('T', 202, int)`.
const TUNSETIFF: libc::c_ulong = 0x4004_54ca;
const IFF_TAP: libc::c_short = 0x0002;
const IFF_NO_PI: libc::c_short = 0x1000;
/// Largest frame read from the device (the MTU is 1500).
const MAX_FRAME: usize = 65_536;

pub fn main(args: Vec<String>) -> ! {
    match run(&args) {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("pumasi-guest net-relay: {e}");
            std::process::exit(1)
        }
    }
}

fn run(args: &[String]) -> R<()> {
    let arg = args
        .first()
        .ok_or_else(|| "usage: net-relay SPEC_JSON | --probe".to_string())?;
    let tap = open_tap("eth0")?;
    if arg == RELAY_PROBE {
        println!("TAP devices work here");
        return Ok(());
    }
    let spec: RelaySpec = serde_json::from_str(arg).map_err(|e| format!("bad spec: {e}"))?;
    set_mac("eth0", spec.mac)?;
    loopback_up();
    network_up(&spec.net)?;
    if let Some(v6) = &spec.net.v6
        && let Err(e) = network6_up(v6)
    {
        // A kernel or container without IPv6 goes on with IPv4.
        eprintln!("pumasi-guest net-relay: no IPv6: {e}");
    }
    let dns = std::net::Ipv4Addr::from(spec.net.dns);
    // The task's container shares this file (Docker gives a container
    // that joins another's network that one's resolv.conf).
    std::fs::write("/etc/resolv.conf", format!("nameserver {dns}\n"))
        .map_err(|e| format!("write /etc/resolv.conf: {e}"))?;

    // SAFETY: standard output and input stay open for the process's life.
    let mut out = unsafe { File::from_raw_fd(libc::dup(1)) };
    let mut inp = unsafe { File::from_raw_fd(libc::dup(0)) };
    out.write_all(RELAY_READY)
        .and_then(|()| out.flush())
        .map_err(|e| format!("write to the agent: {e}"))?;

    let mut tap_rx = tap.try_clone().map_err(|e| format!("dup: {e}"))?;
    std::thread::spawn(move || {
        let mut buf = vec![0u8; 4 + MAX_FRAME];
        loop {
            match tap_rx.read(&mut buf[4..]) {
                Ok(0) => continue,
                Ok(n) => {
                    buf[..4].copy_from_slice(&(n as u32).to_be_bytes());
                    if out.write_all(&buf[..4 + n]).is_err() {
                        // The agent is gone: so is the task's network.
                        std::process::exit(0);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    eprintln!("pumasi-guest net-relay: read eth0: {e}");
                    std::process::exit(1);
                }
            }
        }
    });

    let mut tap_tx = tap;
    let mut len = [0u8; 4];
    let mut frame = vec![0u8; MAX_FRAME];
    loop {
        match inp.read_exact(&mut len) {
            Ok(()) => {}
            // The agent closed the pipe: the task is over.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(format!("read from the agent: {e}")),
        }
        let n = u32::from_be_bytes(len) as usize;
        if n > MAX_FRAME {
            return Err(format!("a frame of {n} bytes from the agent"));
        }
        inp.read_exact(&mut frame[..n])
            .map_err(|e| format!("read from the agent: {e}"))?;
        // A frame the device refuses (too long, not up yet) is dropped, as
        // a card would.
        let _ = tap_tx.write(&frame[..n]);
    }
}

fn ifreq(name: &str) -> libc::ifreq {
    // SAFETY: a plain C struct; all zeroes is valid.
    let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
    for (i, b) in name.bytes().take(ifr.ifr_name.len() - 1).enumerate() {
        ifr.ifr_name[i] = b as libc::c_char;
    }
    ifr
}

/// Makes the TAP device `name` (gone when the process ends).
fn open_tap(name: &str) -> R<File> {
    // SAFETY: a valid C string; the fd is owned below.
    let fd = unsafe { libc::open(c"/dev/net/tun".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(format!(
            "open /dev/net/tun: {} (the container needs --device /dev/net/tun)",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: just opened, and owned from here.
    let file = unsafe { File::from_raw_fd(fd) };
    let mut ifr = ifreq(name);
    ifr.ifr_ifru.ifru_flags = IFF_TAP | IFF_NO_PI;
    // SAFETY: TUNSETIFF takes a `struct ifreq`.
    if unsafe { libc::ioctl(file.as_raw_fd(), TUNSETIFF as _, &mut ifr) } < 0 {
        return Err(format!(
            "make the TAP device {name}: {} (the container needs CAP_NET_ADMIN)",
            io::Error::last_os_error()
        ));
    }
    Ok(file)
}

fn set_mac(name: &str, mac: [u8; 6]) -> R<()> {
    // SAFETY: plain socket and ioctl calls on a struct we own.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(format!("socket: {}", io::Error::last_os_error()));
        }
        let mut ifr = ifreq(name);
        ifr.ifr_ifru.ifru_hwaddr.sa_family = libc::ARPHRD_ETHER;
        for (i, b) in mac.iter().enumerate() {
            ifr.ifr_ifru.ifru_hwaddr.sa_data[i] = *b as libc::c_char;
        }
        let r = libc::ioctl(fd, libc::SIOCSIFHWADDR as _, &ifr);
        let err = io::Error::last_os_error();
        libc::close(fd);
        if r < 0 {
            return Err(format!("set the MAC address of {name}: {err}"));
        }
    }
    Ok(())
}
