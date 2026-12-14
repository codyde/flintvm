//! Minimal network configuration with ioctls (address/netmask/flags) and a
//! netlink RTM_NEWROUTE for the default gateway. No `ip` binary required, so it
//! works on the smallest images; avoids pulling a DHCP client into the guest.

use std::io;
use std::mem;
use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

const IFNAMSIZ: usize = 16;

// From linux/sockios.h (libc does not expose these for Linux targets).
const SIOCGIFFLAGS: libc::c_ulong = 0x8913;
const SIOCSIFFLAGS: libc::c_ulong = 0x8914;
const SIOCSIFADDR: libc::c_ulong = 0x8916;
const SIOCSIFNETMASK: libc::c_ulong = 0x891c;
const SIOCGIFINDEX: libc::c_ulong = 0x8933;

// From linux/rtnetlink.h.
const RTM_NEWROUTE: u16 = 24;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_ACK: u16 = 0x4;
const NLM_F_EXCL: u16 = 0x200;
const NLM_F_CREATE: u16 = 0x400;
const NLMSG_ERROR: u16 = 0x2;
const RTA_DST: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RT_TABLE_MAIN: u8 = 254;
const RTPROT_BOOT: u8 = 3;
const RT_SCOPE_UNIVERSE: u8 = 0;
const RTN_UNICAST: u8 = 1;

fn einval_msg(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

/// Parse `a.b.c.d/prefix` into an address and prefix length.
pub fn parse_cidr(s: &str) -> io::Result<(Ipv4Addr, u8)> {
    let (addr, prefix) = s
        .split_once('/')
        .ok_or_else(|| einval_msg(format!("{s:?} is not CIDR (expected a.b.c.d/n)")))?;
    let addr: Ipv4Addr = addr
        .parse()
        .map_err(|_| einval_msg(format!("{addr:?} is not an IPv4 address")))?;
    let prefix: u8 = prefix
        .parse()
        .map_err(|_| einval_msg(format!("{prefix:?} is not a prefix length")))?;
    if prefix > 32 {
        return Err(einval_msg(format!("prefix /{prefix} is larger than /32")));
    }
    Ok((addr, prefix))
}

/// Netmask for a prefix length, as an IPv4 address.
pub fn netmask(prefix: u8) -> Ipv4Addr {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix.min(32))
    };
    Ipv4Addr::from(mask)
}

fn parse_ip(s: &str) -> io::Result<Ipv4Addr> {
    s.parse::<Ipv4Addr>()
        .map_err(|_| einval_msg(format!("{s:?} is not an IPv4 address")))
}

// ---------------------------------------------------------------------------
// ifreq (kernel struct; libc does not define it for Linux)
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Clone, Copy)]
struct IfReq {
    name: [libc::c_char; IFNAMSIZ],
    /// Union of sockaddr (16), short, int, pointers, ifmap (24 bytes).
    data: [u8; 24],
}

impl IfReq {
    fn new(name: &str) -> io::Result<Self> {
        if name.is_empty() || name.len() >= IFNAMSIZ {
            return Err(einval_msg(format!("interface name {name:?} is invalid")));
        }
        let mut r = IfReq {
            name: [0; IFNAMSIZ],
            data: [0; 24],
        };
        for (dst, src) in r.name.iter_mut().zip(name.bytes()) {
            *dst = src as libc::c_char;
        }
        Ok(r)
    }

    fn set_sockaddr_in(&mut self, ip: Ipv4Addr) {
        let sin = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: 0,
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(ip.octets()),
            },
            sin_zero: [0; 8],
        };
        // SAFETY: sockaddr_in is plain old data and smaller than the union.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                &sin as *const libc::sockaddr_in as *const u8,
                mem::size_of::<libc::sockaddr_in>(),
            )
        };
        self.data[..bytes.len()].copy_from_slice(bytes);
    }

    fn get_int(&self) -> i32 {
        i32::from_ne_bytes([self.data[0], self.data[1], self.data[2], self.data[3]])
    }

    fn get_flags(&self) -> i16 {
        i16::from_ne_bytes([self.data[0], self.data[1]])
    }

    fn set_flags(&mut self, flags: i16) {
        self.data[..2].copy_from_slice(&flags.to_ne_bytes());
    }
}

fn ctl_socket() -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: freshly created, uniquely owned fd.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn ifreq_ioctl(sock: &OwnedFd, request: libc::c_ulong, ifr: &mut IfReq) -> io::Result<()> {
    // On musl the request argument is c_int, on glibc c_ulong; let inference
    // pick the right width. All requests used here fit in 31 bits.
    let rc = unsafe { libc::ioctl(sock.as_raw_fd(), request as _, ifr as *mut IfReq) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn set_flags(name: &str, add: i16) -> io::Result<()> {
    let sock = ctl_socket()?;
    let mut ifr = IfReq::new(name)?;
    ifreq_ioctl(&sock, SIOCGIFFLAGS, &mut ifr)?;
    let flags = ifr.get_flags() | add;
    ifr.set_flags(flags);
    ifreq_ioctl(&sock, SIOCSIFFLAGS, &mut ifr)
}

/// Bring an interface administratively up (used for `lo` at boot).
pub fn iface_up(name: &str) -> io::Result<()> {
    set_flags(name, libc::IFF_UP as i16)
}

fn iface_index(name: &str) -> io::Result<u32> {
    let sock = ctl_socket()?;
    let mut ifr = IfReq::new(name)?;
    ifreq_ioctl(&sock, SIOCGIFINDEX, &mut ifr)?;
    Ok(ifr.get_int() as u32)
}

/// Configure `name` from CIDR + optional gateway + DNS list, then write
/// /etc/resolv.conf when DNS servers were supplied.
pub fn configure(
    name: &str,
    ip: Ipv4Addr,
    prefix: u8,
    gateway: Option<Ipv4Addr>,
    dns: &[String],
) -> io::Result<()> {
    let sock = ctl_socket()?;

    let mut ifr = IfReq::new(name)?;
    ifr.set_sockaddr_in(ip);
    // EEXIST = the address is already configured (a second configure call, or
    // a network stack that came up first). That is success, not a failure.
    match ifreq_ioctl(&sock, SIOCSIFADDR, &mut ifr) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
        Err(e) => return Err(e),
    }

    let mut ifr = IfReq::new(name)?;
    ifr.set_sockaddr_in(netmask(prefix));
    match ifreq_ioctl(&sock, SIOCSIFNETMASK, &mut ifr) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {}
        Err(e) => return Err(e),
    }

    let mut ifr = IfReq::new(name)?;
    ifreq_ioctl(&sock, SIOCGIFFLAGS, &mut ifr)?;
    ifr.set_flags(ifr.get_flags() | libc::IFF_UP as i16);
    ifreq_ioctl(&sock, SIOCSIFFLAGS, &mut ifr)?;
    drop(sock);

    if let Some(gw) = gateway {
        add_default_route(name, gw)?;
    }
    if !dns.is_empty() {
        write_resolv_conf(dns)?;
    }
    Ok(())
}

/// Parse a CIDR and configure `name`; convenience for boot and `configure`.
pub fn configure_from_cidr(
    name: &str,
    cidr: &str,
    gateway: Option<&str>,
    dns: &[String],
) -> io::Result<()> {
    let (ip, prefix) = parse_cidr(cidr)?;
    let gw = gateway.map(parse_ip).transpose()?;
    configure(name, ip, prefix, gw, dns)
}

/// Contents for /etc/resolv.conf.
pub fn resolv_conf(dns: &[String]) -> String {
    let mut out = String::from("# written by flint-agent\n");
    for server in dns {
        out.push_str("nameserver ");
        out.push_str(server);
        out.push('\n');
    }
    out
}

pub fn write_resolv_conf(dns: &[String]) -> io::Result<()> {
    write_resolv_conf_at(std::path::Path::new("/etc/resolv.conf"), dns)
}

/// Write `path`, replacing a dangling symlink with a regular file.
///
/// systemd images ship `/etc/resolv.conf -> /run/systemd/resolve/stub-resolv.conf`.
/// flint mounts a fresh tmpfs on `/run`, and the systemd resolver is not running,
/// so the target has no parent directory and `write` returns ENOENT — even though
/// eth0 is already configured. Retrying that as "NIC missing" cost 3 s and hid
/// the real state; replacing the dangling link is what containers do too.
fn write_resolv_conf_at(path: &std::path::Path, dns: &[String]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let data = resolv_conf(dns);
    match std::fs::write(path, &data) {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::IsADirectory
            ) =>
        {
            if std::fs::symlink_metadata(path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
            {
                std::fs::remove_file(path)?;
            }
            std::fs::write(path, data)
        }
        Err(e) => Err(e),
    }
}

// ---------------------------------------------------------------------------
// Netlink default route
// ---------------------------------------------------------------------------

#[repr(C)]
struct NlMsgHdr {
    len: u32,
    ty: u16,
    flags: u16,
    seq: u32,
    pid: u32,
}

#[repr(C)]
struct RtMsg {
    family: u8,
    dst_len: u8,
    src_len: u8,
    tos: u8,
    table: u8,
    protocol: u8,
    scope: u8,
    kind: u8,
    flags: u32,
}

#[repr(C)]
struct SockaddrNl {
    family: libc::sa_family_t,
    pad: u16,
    pid: u32,
    groups: u32,
}

fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn push_attr(buf: &mut Vec<u8>, ty: u16, payload: &[u8]) {
    buf.extend_from_slice(&((4 + payload.len()) as u16).to_ne_bytes());
    buf.extend_from_slice(&ty.to_ne_bytes());
    buf.extend_from_slice(payload);
    while buf.len() % 4 != 0 {
        buf.push(0);
    }
}

/// Install a default route via `gateway` on `ifname`.
pub fn add_default_route(ifname: &str, gateway: Ipv4Addr) -> io::Result<()> {
    let oif = iface_index(ifname)?;

    let mut buf = Vec::with_capacity(64);
    // Space for nlmsghdr + rtmsg; filled in below.
    buf.resize(mem::size_of::<NlMsgHdr>() + mem::size_of::<RtMsg>(), 0);
    push_attr(&mut buf, RTA_DST, &[0, 0, 0, 0]);
    push_attr(&mut buf, RTA_GATEWAY, &gateway.octets());
    push_attr(&mut buf, RTA_OIF, &oif.to_ne_bytes());

    let hdr = NlMsgHdr {
        len: buf.len() as u32,
        ty: RTM_NEWROUTE,
        flags: NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL,
        seq: 1,
        pid: 0,
    };
    let rt = RtMsg {
        family: libc::AF_INET as u8,
        dst_len: 0,
        src_len: 0,
        tos: 0,
        table: RT_TABLE_MAIN,
        protocol: RTPROT_BOOT,
        scope: RT_SCOPE_UNIVERSE,
        kind: RTN_UNICAST,
        flags: 0,
    };
    // SAFETY: both structs are plain old data; writing them at the start of the
    // buffer we just sized for them.
    unsafe {
        std::ptr::write_unaligned(buf.as_mut_ptr() as *mut NlMsgHdr, hdr);
        std::ptr::write_unaligned(
            buf.as_mut_ptr().add(mem::size_of::<NlMsgHdr>()) as *mut RtMsg,
            rt,
        );
    }

    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: uniquely owned fd.
    let sock = unsafe { OwnedFd::from_raw_fd(fd) };

    // Bound the ack wait so a broken netlink cannot wedge a connection thread.
    let tv = libc::timeval {
        tv_sec: 2,
        tv_usec: 0,
    };
    unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &tv as *const libc::timeval as *const libc::c_void,
            mem::size_of::<libc::timeval>() as libc::socklen_t,
        );
    }

    let addr = SockaddrNl {
        family: libc::AF_NETLINK as libc::sa_family_t,
        pad: 0,
        pid: 0,
        groups: 0,
    };
    let sent = unsafe {
        libc::sendto(
            sock.as_raw_fd(),
            buf.as_ptr() as *const libc::c_void,
            buf.len(),
            0,
            &addr as *const SockaddrNl as *const libc::sockaddr,
            mem::size_of::<SockaddrNl>() as libc::socklen_t,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut reply = [0u8; 4096];
    let n = unsafe {
        libc::recv(
            sock.as_raw_fd(),
            reply.as_mut_ptr() as *mut libc::c_void,
            reply.len(),
            0,
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let n = n as usize;
    let mut off = 0;
    while off + mem::size_of::<NlMsgHdr>() <= n {
        // SAFETY: the buffer has at least a header at `off`; unaligned read.
        let hdr = unsafe { std::ptr::read_unaligned(reply[off..].as_ptr() as *const NlMsgHdr) };
        if hdr.len < mem::size_of::<NlMsgHdr>() as u32 {
            break;
        }
        if hdr.ty == NLMSG_ERROR {
            let at = off + mem::size_of::<NlMsgHdr>();
            if at + 4 <= n {
                let err =
                    i32::from_ne_bytes([reply[at], reply[at + 1], reply[at + 2], reply[at + 3]]);
                // 0 = ack; -EEXIST = the route is already there (a second
                // configure, or the net stack installed it first).
                if err == 0 || -err == libc::EEXIST {
                    return Ok(());
                }
                return Err(io::Error::from_raw_os_error(-err));
            }
            break;
        }
        off += align4(hdr.len as usize);
    }
    Err(io::Error::new(
        io::ErrorKind::Other,
        "netlink: no RTM_NEWROUTE acknowledgement",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ifreq_matches_the_kernel_layout() {
        assert_eq!(mem::size_of::<IfReq>(), 40);
        assert_eq!(mem::size_of::<NlMsgHdr>(), 16);
        assert_eq!(mem::size_of::<RtMsg>(), 12);
        assert_eq!(mem::size_of::<SockaddrNl>(), 12);
    }

    #[test]
    fn cidr_parsing() {
        assert_eq!(
            parse_cidr("10.0.0.2/24").unwrap(),
            (Ipv4Addr::new(10, 0, 0, 2), 24)
        );
        assert_eq!(parse_cidr("0.0.0.0/0").unwrap().1, 0);
        assert!(parse_cidr("10.0.0.2").is_err());
        assert!(parse_cidr("10.0.0.2/33").is_err());
        assert!(parse_cidr("nope/24").is_err());
        assert!(parse_cidr("10.0.0.2/x").is_err());
    }

    #[test]
    fn netmasks() {
        assert_eq!(netmask(24), Ipv4Addr::new(255, 255, 255, 0));
        assert_eq!(netmask(8), Ipv4Addr::new(255, 0, 0, 0));
        assert_eq!(netmask(32), Ipv4Addr::new(255, 255, 255, 255));
        assert_eq!(netmask(0), Ipv4Addr::new(0, 0, 0, 0));
    }

    #[test]
    fn resolv_conf_replaces_a_dangling_symlink() {
        let dir = std::env::temp_dir().join(format!(
            "flint-agent-resolv-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("resolv.conf");
        std::os::unix::fs::symlink("missing/stub-resolv.conf", &link).unwrap();
        write_resolv_conf_at(&link, &["1.1.1.1".into()]).unwrap();
        assert!(!std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(&link).unwrap(),
            "# written by flint-agent\nnameserver 1.1.1.1\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolv_conf_format() {
        assert_eq!(
            resolv_conf(&["1.1.1.1".into(), "8.8.8.8".into()]),
            "# written by flint-agent\nnameserver 1.1.1.1\nnameserver 8.8.8.8\n"
        );
    }

    #[test]
    fn ifreq_sockaddr_bytes_are_network_order() {
        let mut ifr = IfReq::new("eth0").unwrap();
        ifr.set_sockaddr_in(Ipv4Addr::new(10, 0, 0, 2));
        // sockaddr_in: family (2 LE bytes) then port then addr.
        assert_eq!(ifr.data[0], libc::AF_INET as u8);
        assert_eq!(&ifr.data[4..8], &[10, 0, 0, 2]);
        assert_eq!(
            ifr.name[..4],
            [
                b'e' as libc::c_char,
                b't' as libc::c_char,
                b'h' as libc::c_char,
                b'0' as libc::c_char
            ]
        );
    }

    #[test]
    fn netlink_attrs_are_aligned() {
        let mut buf = Vec::new();
        push_attr(&mut buf, RTA_OIF, &7u32.to_ne_bytes());
        assert_eq!(buf.len(), 8);
        assert_eq!(u16::from_ne_bytes([buf[0], buf[1]]), 8);
        push_attr(&mut buf, RTA_DST, &[0, 0, 0, 0]);
        assert_eq!(buf.len(), 16);
    }
}
