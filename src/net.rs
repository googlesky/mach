//! sock_diag: TCP byte counts per socket. Contract: docs/PLAN.md section 3.2.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

// libc does not have these constants. Checked against linux/sock_diag.h, linux/inet_diag.h, netinet/tcp.h.
const SOCK_DIAG_BY_FAMILY: u16 = 20;
const INET_DIAG_INFO: u16 = 2;
const INET_DIAG_CGROUP_ID: u16 = 21;
const TCP_LISTEN: u32 = 10;

const HDR: usize = 16; // nlmsghdr
const DIAG_MSG: usize = 72; // inet_diag_msg
const REQ: usize = HDR + 56; // nlmsghdr + inet_diag_req_v2

pub struct Sock {
    pub ino: u32,
    pub uid: u32,
    pub cgroup: u64,
    pub rx: u64, // bytes_received
    pub tx: u64, // bytes_acked
    /// Both ends are on this machine (loopback, or connected to its own address): the bytes cross no network card.
    pub local: bool,
}

/// The traffic of one socket between two scans, bytes/second.
pub struct Flow {
    pub ino: u32,
    pub uid: u32,
    pub cgroup: u64,
    pub local: bool,
    pub rx: f32,
    pub tx: f32,
}

struct Mark {
    rx: u64,
    tx: u64,
    t: f64,
    missed: u8,
}

/// The previous counts of each socket. The key includes the cgroup because inodes are reused for other sockets.
#[derive(Default)]
pub struct Flows {
    marks: HashMap<(u32, u64), Mark>,
    /// Time of the last successful scan. None: no baseline yet.
    last: Option<f64>,
}

impl Flows {
    /// After a gap (machine asleep): the next `update` only takes a baseline.
    pub fn reset(&mut self) {
        self.marks.clear();
        self.last = None;
    }

    /// Call only when the scan SUCCEEDED: after a failed scan the old baseline stays, the next one divides by the whole
    /// span and so makes no false spike. Returns the sockets that moved bytes during that span.
    pub fn update(&mut self, mono: f64, socks: &[Sock]) -> Vec<Flow> {
        let last = self.last.replace(mono);
        let mut out = Vec::new();
        for s in socks {
            let was = self.marks.insert((s.ino, s.cgroup), Mark { rx: s.rx, tx: s.tx, t: mono, missed: 0 });
            let (rx, tx, since) = match (was, last) {
                // Listed twice in one dump (the socket table changed midway).
                (Some(m), _) if m.t == mono => continue,
                // Counters went backwards: a new socket reusing the inode of an old one.
                (Some(m), _) if s.rx >= m.rx && s.tx >= m.tx => (s.rx - m.rx, s.tx - m.tx, m.t),
                (_, Some(l)) => (s.rx, s.tx, l),
                (_, None) => continue,
            };
            let dt = mono - since;
            if dt > 0.0 && (rx > 0 || tx > 0) {
                let (rx, tx) = ((rx as f64 / dt) as f32, (tx as f64 / dt) as f32);
                out.push(Flow { ino: s.ino, uid: s.uid, cgroup: s.cgroup, local: s.local, rx, tx });
            }
        }
        // NLM_F_DUMP_INTR makes a socket go missing for exactly one tick: keep its baseline for two more ticks.
        self.marks.retain(|_, m| {
            if m.t != mono {
                m.missed = m.missed.saturating_add(1);
            }
            m.missed <= 2
        });
        out
    }
}

/// The share of card traffic that TCP can see, smoothed over a few ticks. `seen`: bytes/second of non-local sockets,
/// `card`: bytes all physical cards moved in `secs` seconds. With nearly idle cards the ratio is just noise.
pub fn coverage(old: f32, seen: f64, card: f64, secs: f64) -> f32 {
    if secs <= 0.0 || card / secs < 10240.0 {
        return old;
    }
    let now = (seen * secs / card).clamp(0.0, 1.0) as f32;
    old * 0.7 + now * 0.3
}

#[derive(Debug, PartialEq, Eq)]
enum End {
    More,
    Done,
    Error(i32), // positive errno
}

/// Every TCP socket (IPv4 and IPv6) except LISTEN. Returns all of them or an error: the caller counts the whole total
/// of a newly seen socket, so a list short for one tick would become a false traffic spike on the next one.
pub fn tcp_socks() -> io::Result<Vec<Sock>> {
    let fd = open()?;
    let mut buf = vec![0u8; 32 * 1024];
    let mut out = Vec::new();
    dump(fd.as_raw_fd(), libc::AF_INET, 1, &mut buf, &mut out)?;
    let v4 = out.len();
    if let Err(e) = dump(fd.as_raw_fd(), libc::AF_INET6, 2, &mut buf, &mut out) {
        // Ignore only when the kernel has no IPv6 support (a stable error), anything else is a real error.
        match e.raw_os_error() {
            Some(libc::ENOENT | libc::EAFNOSUPPORT | libc::EPROTONOSUPPORT | libc::EOPNOTSUPP) => out.truncate(v4),
            _ => return Err(e),
        }
    }
    // TIME_WAIT sockets and ones the process already closed have inode 0: they cannot be told apart between two ticks,
    // and keeping them would make the caller count twice.
    out.retain(|s| s.ino != 0);
    Ok(out)
}

/// Parses a netlink packet and appends the sockets it can read to `out`. Bad bytes stop it or are skipped.
#[cfg(test)]
pub fn parse_diag(buf: &[u8], out: &mut Vec<Sock>) {
    parse(buf, None, out);
}

fn get<const N: usize>(b: &[u8], off: usize) -> Option<[u8; N]> {
    b.get(off..)?.get(..N)?.try_into().ok()
}

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    get(b, off).map(u16::from_ne_bytes)
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    get(b, off).map(u32::from_ne_bytes)
}

fn u64_at(b: &[u8], off: usize) -> Option<u64> {
    get(b, off).map(u64::from_ne_bytes)
}

/// Cuts off the first record (netlink and rtattr both align to 4 bytes). Returns (record, the rest).
/// A `len` shorter than the header or past the buffer gives None, so the loop always advances.
fn split(b: &[u8], len: usize, min: usize) -> Option<(&[u8], &[u8])> {
    if len < min {
        return None;
    }
    let rec = b.get(..len)?;
    Some((rec, b.get(len.next_multiple_of(4)..).unwrap_or_default()))
}

fn parse(mut buf: &[u8], seq: Option<u32>, out: &mut Vec<Sock>) -> End {
    while let Some(len) = u32_at(buf, 0) {
        let Some((msg, rest)) = split(buf, len as usize, HDR) else {
            break;
        };
        buf = rest;
        // Filter on seq before looking at the type: the DONE of an old dump must not end this one.
        if seq.is_some_and(|s| u32_at(msg, 8) != Some(s)) {
            continue;
        }
        let body = msg.get(HDR..).unwrap_or_default();
        // DONE and ERROR start with a negative error code, a successful DONE is 0.
        let code = u32_at(body, 0).map(|v| v as i32);
        match u16_at(msg, 4).map(i32::from) {
            Some(libc::NLMSG_DONE) => {
                return match code {
                    Some(e) if e < 0 => End::Error(e.saturating_neg()),
                    _ => End::Done,
                };
            }
            Some(libc::NLMSG_ERROR) => {
                return End::Error(match code {
                    Some(e) if e < 0 => e.saturating_neg(),
                    _ => libc::EPROTO,
                });
            }
            Some(t) if t == i32::from(SOCK_DIAG_BY_FAMILY) => out.extend(sock(body)),
            _ => {}
        }
    }
    End::More
}

fn sock(body: &[u8]) -> Option<Sock> {
    let local = is_local(body);
    let mut s = Sock { uid: u32_at(body, 64)?, ino: u32_at(body, 68)?, cgroup: 0, rx: 0, tx: 0, local };
    let mut attrs = body.get(DIAG_MSG..).unwrap_or_default();
    while let (Some(len), Some(kind)) = (u16_at(attrs, 0), u16_at(attrs, 2)) {
        let Some((attr, rest)) = split(attrs, len.into(), 4) else {
            break;
        };
        attrs = rest;
        let data = attr.get(4..).unwrap_or_default();
        match kind & libc::NLA_TYPE_MASK as u16 {
            // tcp_info of older kernels is shorter: a missing field is 0.
            INET_DIAG_INFO => {
                s.tx = u64_at(data, 120).unwrap_or(0);
                s.rx = u64_at(data, 128).unwrap_or(0);
            }
            INET_DIAG_CGROUP_ID => s.cgroup = u64_at(data, 0).unwrap_or(0),
            _ => {}
        }
    }
    Some(s)
}

/// `inet_diag_msg`: family at byte 0, source address at 8..24,
/// destination at 24..40 (network order; IPv4 uses 4 bytes).
fn is_local(body: &[u8]) -> bool {
    let (Some(src), Some(dst)) = (get::<16>(body, 8), get::<16>(body, 24)) else { return false };
    let loopback = |a: [u8; 16]| match body.first().map(|f| i32::from(*f)) {
        Some(libc::AF_INET) => a[0] == 127,
        Some(libc::AF_INET6) => {
            let v6 = std::net::Ipv6Addr::from(a);
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
        _ => false,
    };
    src == dst || loopback(src) || loopback(dst)
}

/// Turns a syscall return value into a Result, calling again when a signal interrupts it.
fn retry(mut f: impl FnMut() -> isize) -> io::Result<usize> {
    loop {
        if let Ok(n) = usize::try_from(f()) {
            return Ok(n);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

fn open() -> io::Result<OwnedFd> {
    // SAFETY: socket() takes no pointers.
    let raw = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, libc::NETLINK_SOCK_DIAG) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the fd was just opened and nobody else holds it. OwnedFd closes it on every exit path.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    // The kernel answers at once, past this limit something is broken. Do not let the collector thread hang.
    let tv = libc::timeval { tv_sec: 0, tv_usec: 500_000 };
    // SAFETY: the pointer and length point exactly at `tv`.
    let rc = unsafe {
        libc::setsockopt(
            raw,
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            (&raw const tv).cast(),
            size_of_val(&tv) as libc::socklen_t,
        )
    };
    if rc < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(fd)
}

fn request(family: i32, seq: u32) -> [u8; REQ] {
    let mut r = [0u8; REQ];
    let flags = (libc::NLM_F_REQUEST | libc::NLM_F_DUMP) as u16;
    r[0..4].copy_from_slice(&(REQ as u32).to_ne_bytes());
    r[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    r[6..8].copy_from_slice(&flags.to_ne_bytes());
    r[8..12].copy_from_slice(&seq.to_ne_bytes());
    r[16] = family as u8;
    r[17] = libc::IPPROTO_TCP as u8;
    r[18] = 1 << (INET_DIAG_INFO - 1);
    let states: u32 = 0xFFF & !(1 << TCP_LISTEN);
    r[20..24].copy_from_slice(&states.to_ne_bytes());
    r
}

/// One dump. NLM_F_DUMP_INTR (the socket table changed midway) is not treated as an error.
fn dump(fd: RawFd, family: i32, seq: u32, buf: &mut [u8], out: &mut Vec<Sock>) -> io::Result<()> {
    let req = request(family, seq);
    // SAFETY: pointer and length come from the same array. No destination address means send to the kernel.
    retry(|| unsafe { libc::send(fd, req.as_ptr().cast(), req.len(), 0) })?;
    loop {
        // MSG_TRUNC: the kernel returns the datagram's real length, larger than the buffer means it was cut.
        // SAFETY: the kernel writes at most buf.len() bytes into buf.
        let n = retry(|| unsafe { libc::recv(fd, buf.as_mut_ptr().cast(), buf.len(), libc::MSG_TRUNC) })?;
        let Some(data) = buf.get(..n).filter(|d| !d.is_empty()) else {
            return Err(io::Error::other("sock_diag: empty or truncated reply"));
        };
        match parse(data, Some(seq), out) {
            End::More => {}
            End::Done => return Ok(()),
            End::Error(e) => return Err(io::Error::from_raw_os_error(e)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::unix::fs::MetadataExt;

    fn nlmsg(kind: u16, seq: u32, body: &[u8]) -> Vec<u8> {
        let mut m = Vec::new();
        m.extend((16 + body.len() as u32).to_ne_bytes());
        m.extend(kind.to_ne_bytes());
        m.extend(2u16.to_ne_bytes()); // NLM_F_MULTI
        m.extend(seq.to_ne_bytes());
        m.extend(0u32.to_ne_bytes());
        m.extend(body);
        m.resize(m.len().next_multiple_of(4), 0);
        m
    }

    fn rta(kind: u16, data: &[u8]) -> Vec<u8> {
        let mut a = Vec::new();
        a.extend((4 + data.len() as u16).to_ne_bytes());
        a.extend(kind.to_ne_bytes());
        a.extend(data);
        a.resize(a.len().next_multiple_of(4), 0);
        a
    }

    fn diag(uid: u32, ino: u32, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b.extend(uid.to_ne_bytes());
        b.extend(ino.to_ne_bytes());
        b.extend(attrs.concat());
        b
    }

    fn info(len: usize, acked: u64, received: u64) -> Vec<u8> {
        let mut t = vec![0xAAu8; 232];
        t[120..128].copy_from_slice(&acked.to_ne_bytes());
        t[128..136].copy_from_slice(&received.to_ne_bytes());
        t.truncate(len);
        rta(2, &t)
    }

    fn cgroup(id: u64) -> Vec<u8> {
        rta(21, &id.to_ne_bytes())
    }

    fn run(buf: &[u8]) -> Vec<(u32, u32, u64, u64, u64)> {
        let mut out = Vec::new();
        parse_diag(buf, &mut out);
        out.iter().map(|s| (s.ino, s.uid, s.cgroup, s.rx, s.tx)).collect()
    }

    fn two() -> Vec<u8> {
        let a = diag(
            1000,
            4242,
            // an unknown attribute of odd length comes first to exercise the 4 byte alignment
            &[rta(8, &[7]), info(232, 111, 222), cgroup(0x1_0000_0005)],
        );
        let b = diag(0, 99, &[cgroup(77), info(136, 3, 4)]);
        [nlmsg(20, 1, &a), nlmsg(20, 1, &b)].concat()
    }

    const A: (u32, u32, u64, u64, u64) = (4242, 1000, 0x1_0000_0005, 222, 111);
    const B: (u32, u32, u64, u64, u64) = (99, 0, 77, 4, 3);

    #[test]
    fn two_sockets() {
        assert_eq!(run(&two()), [A, B]);
    }

    #[test]
    fn local_addresses() {
        let msg = |family: i32, src: [u8; 16], dst: [u8; 16]| {
            let mut b = diag(5, 6, &[]);
            b[0] = family as u8;
            b[8..24].copy_from_slice(&src);
            b[24..40].copy_from_slice(&dst);
            let mut out = Vec::new();
            parse_diag(&nlmsg(20, 1, &b), &mut out);
            out[0].local
        };
        let v4 = |a: [u8; 4]| {
            let mut x = [0; 16];
            x[..4].copy_from_slice(&a);
            x
        };
        let v6 = |a: &str| a.parse::<std::net::Ipv6Addr>().unwrap().octets();
        let (inet, inet6) = (libc::AF_INET, libc::AF_INET6);
        let lan = v4([192, 168, 1, 5]);
        assert!(!msg(inet, lan, v4([1, 1, 1, 1])));
        assert!(msg(inet, lan, lan), "connected to the machine's own LAN IP");
        assert!(msg(inet, v4([127, 0, 0, 53]), v4([127, 0, 0, 1])));
        assert!(msg(inet, lan, v4([127, 8, 9, 1])));
        assert!(!msg(inet, v4([10, 127, 0, 1]), v4([1, 1, 1, 127])));
        assert!(msg(inet6, v6("::1"), v6("fe80::2")));
        assert!(msg(inet6, v6("2001:db8::1"), v6("::ffff:127.0.0.1")));
        assert!(msg(inet6, v6("2001:db8::1"), v6("2001:db8::1")));
        assert!(!msg(inet6, v6("2001:db8::1"), v6("::ffff:10.0.0.1")));
        // An IPv6 address starting with 0x7f is not loopback.
        assert!(!msg(inet6, v6("7f00::1"), v6("2001:db8::2")));
    }

    fn sk(ino: u32, cgroup: u64, rx: u64, tx: u64) -> Sock {
        Sock { ino, uid: 1000, cgroup, rx, tx, local: false }
    }

    fn rates(f: &[Flow]) -> Vec<(u32, f32, f32)> {
        f.iter().map(|f| (f.ino, f.rx, f.tx)).collect()
    }

    #[test]
    fn flows_delta_by_hand() {
        let mut f = Flows::default();
        // The first time only takes a baseline, even though the socket already has gigabytes.
        assert!(f.update(10.0, &[sk(1, 7, 1 << 30, 500)]).is_empty());
        // Old socket: Δ / 2 s. New socket: its whole count / 2 s. Listed twice in one dump: counted once.
        let got = f.update(12.0, &[sk(1, 7, (1 << 30) + 4096, 500), sk(2, 7, 100, 200), sk(2, 7, 100, 200)]);
        assert_eq!(rates(&got), [(1, 2048.0, 0.0), (2, 50.0, 100.0)]);
        // Counters went backwards: another socket reuses the inode, counted from 0.
        let got = f.update(14.0, &[sk(1, 7, 1000, 10), sk(2, 7, 100, 200)]);
        assert_eq!(rates(&got), [(1, 500.0, 5.0)]);
        // Same inode with a different cgroup is a different socket.
        assert_eq!(rates(&f.update(16.0, &[sk(1, 8, 2000, 0)])), [(1, 1000.0, 0.0)]);
    }

    #[test]
    fn flows_keep_marks_across_misses_and_errors() {
        let mut f = Flows::default();
        f.update(0.0, &[sk(1, 7, 1000, 0)]);
        // Missing for two ticks then back: divided by the whole span since the baseline, not treated as a new socket.
        f.update(2.0, &[]);
        f.update(4.0, &[]);
        assert_eq!(rates(&f.update(6.0, &[sk(1, 7, 7000, 0)])), [(1, 1000.0, 0.0)]);
        // Missing for three ticks: the baseline is dropped, it comes back as a new socket.
        for t in [8.0, 10.0, 12.0] {
            f.update(t, &[]);
        }
        assert_eq!(rates(&f.update(14.0, &[sk(1, 7, 7000, 0)])), [(1, 3500.0, 0.0)]);
        // Two failed scans (update not called): the next one divides by 6 s, new socket included.
        let got = f.update(20.0, &[sk(1, 7, 13000, 0), sk(2, 7, 600, 0)]);
        assert_eq!(rates(&got), [(1, 1000.0, 0.0), (2, 100.0, 0.0)]);
        // After a gap only a baseline is taken.
        f.reset();
        assert!(f.update(1000.0, &[sk(1, 7, 1 << 40, 0)]).is_empty());
        // A stopped clock does not divide by 0.
        assert!(f.update(1000.0, &[sk(3, 7, 5, 5)]).is_empty());
    }

    #[test]
    fn coverage_smooths_and_ignores_idle_cards() {
        // 2 s, card 2 MiB, TCP 0.5 MiB/s: ratio 0.5, pulls 1.0 down to 0.85.
        let c = coverage(1.0, 524288.0, 2097152.0, 2.0);
        assert!((c - 0.85).abs() < 1e-6, "{c}");
        assert_eq!(coverage(0.4, 0.0, 10000.0, 2.0), 0.4, "below 10 KiB/s the old number stays");
        assert_eq!(coverage(0.4, 1.0, 0.0, 0.0), 0.4);
        assert_eq!(coverage(1.0, 1e12, 1e6, 1.0), 1.0, "clamped to 1");
    }

    #[test]
    fn missing_and_short_attributes() {
        let one = |attrs: &[Vec<u8>]| run(&nlmsg(20, 1, &diag(5, 6, attrs)));
        assert_eq!(one(&[cgroup(9)]), [(6, 5, 9, 0, 0)]);
        assert_eq!(one(&[info(232, 1, 2)]), [(6, 5, 0, 2, 1)]);
        assert_eq!(one(&[info(104, 1, 2)]), [(6, 5, 0, 0, 0)]); // the kernel lacks both byte fields
        assert_eq!(one(&[info(128, 1, 2)]), [(6, 5, 0, 0, 1)]); // only bytes_acked
        assert_eq!(one(&[rta(21, &[1, 2, 3])]), [(6, 5, 0, 0, 0)]);
        // the NLA_F_NESTED flag in the type must not hide the attribute
        let nested = rta(0x8000 | 21, &8u64.to_ne_bytes());
        assert_eq!(one(&[nested]), [(6, 5, 8, 0, 0)]);
    }

    #[test]
    fn bad_attribute_lengths() {
        for len in [0u16, 1, 3, 13, 0xFFFF] {
            let mut bad = cgroup(9);
            bad[0..2].copy_from_slice(&len.to_ne_bytes());
            let got = run(&nlmsg(20, 1, &diag(5, 6, &[bad])));
            assert_eq!(got, [(6, 5, 0, 0, 0)], "rta_len {len}");
        }
    }

    #[test]
    fn bad_message_lengths() {
        for len in [0u32, 1, 15, 100_000, u32::MAX] {
            let mut buf = two();
            buf[0..4].copy_from_slice(&len.to_ne_bytes());
            assert_eq!(run(&buf), [], "nlmsg_len {len}");
        }
        // truncated second message: the first is still kept
        let buf = two();
        assert_eq!(run(&buf[..buf.len() - 1]), [A]);
        assert_eq!(run(&buf[..3]), []);
        assert_eq!(run(&[]), []);
        // an inet_diag_msg shorter than 72 bytes is dropped, the next one is still read
        let short = [nlmsg(20, 1, &[0; 71]), two()].concat();
        assert_eq!(run(&short), [A, B]);
        // unknown types are ignored
        let odd = [nlmsg(1, 1, &[0; 5]), two()].concat();
        assert_eq!(run(&odd), [A, B]);
    }

    #[test]
    fn done_error_and_seq() {
        let end = |buf: &[u8]| {
            let mut out = Vec::new();
            let e = parse(buf, Some(1), &mut out);
            (e, out.len())
        };
        let done = nlmsg(3, 1, &0i32.to_ne_bytes());
        assert_eq!(end(&two()), (End::More, 2));
        assert_eq!(end(&[two(), done.clone(), two()].concat()), (End::Done, 2));
        let err = nlmsg(2, 1, &(-13i32).to_ne_bytes());
        assert_eq!(end(&err), (End::Error(13), 0));
        assert_eq!(end(&nlmsg(2, 1, &[])), (End::Error(libc::EPROTO), 0));
        let failed = nlmsg(3, 1, &(-12i32).to_ne_bytes());
        assert_eq!(end(&failed), (End::Error(12), 0));
        // DONE and data from another dump do not leak into this one
        let stale = [nlmsg(3, 2, &[0; 4]), nlmsg(20, 2, &diag(1, 2, &[])), done];
        assert_eq!(end(&stale.concat()), (End::Done, 0));
    }

    #[test]
    fn random_bytes() {
        let mut x = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as usize
        };
        let good = two();
        let mut out = Vec::new();
        for i in 0..100_000 {
            let buf = if i % 2 == 0 {
                (0..next() % 512).map(|_| next() as u8).collect()
            } else {
                // corrupt a good packet to get deep into the attribute loop
                let mut b = good.clone();
                for _ in 0..1 + next() % 6 {
                    let at = next() % b.len();
                    b[at] = next() as u8;
                }
                if next() % 4 == 0 {
                    b.truncate(next() % b.len());
                }
                b
            };
            out.clear();
            parse_diag(&buf, &mut out);
            assert!(out.len() <= buf.len() / (HDR + DIAG_MSG));
        }
    }

    /// None when the sandbox blocks netlink (the reason has been printed).
    fn socks() -> Option<Vec<Sock>> {
        match tcp_socks() {
            Ok(v) => Some(v),
            Err(e) if matches!(e.raw_os_error(), Some(libc::EPERM | libc::EACCES | libc::EPROTONOSUPPORT)) => {
                eprintln!("skipped: could not open sock_diag: {e}");
                None
            }
            Err(e) => panic!("tcp_socks: {e}"),
        }
    }

    fn inode(s: &TcpStream) -> u32 {
        let fd = s.as_raw_fd();
        std::fs::metadata(format!("/proc/self/fd/{fd}")).unwrap().ino() as u32
    }

    fn own_cgroup() -> u64 {
        let text = std::fs::read_to_string("/proc/self/cgroup").unwrap();
        let path = text.lines().find_map(|l| l.strip_prefix("0::")).unwrap();
        std::fs::metadata(format!("/sys/fs/cgroup{path}")).unwrap().ino()
    }

    fn loopback(addr: &str) {
        const N: usize = 1 << 20;
        let listener = match TcpListener::bind(addr) {
            Ok(l) => l,
            Err(e) => return eprintln!("skipped: could not bind {addr}: {e}"),
        };
        let mut tx = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let mut rx = listener.accept().unwrap().0;
        std::thread::scope(|s| {
            s.spawn(|| tx.write_all(&vec![1; N]).unwrap());
            rx.read_exact(&mut vec![0; N]).unwrap();
        });
        // Wait for one byte back: the ACK rides on it, so the sender's bytes_acked is complete by then.
        rx.write_all(&[1]).unwrap();
        tx.read_exact(&mut [0]).unwrap();

        let Some(all) = socks() else { return };
        let find = |ino| all.iter().find(|s| s.ino == ino).expect("socket missing");
        let (a, b) = (find(inode(&tx)), find(inode(&rx)));
        assert!(a.tx >= N as u64, "{addr}: tx {}", a.tx);
        assert!(b.rx >= N as u64, "{addr}: rx {}", b.rx);
        assert!(a.rx < 1000 && b.tx < 1000, "{addr}: rx and tx are swapped");
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        for s in [a, b] {
            assert_ne!(s.cgroup, 0);
            assert_eq!(s.cgroup, own_cgroup());
            assert_eq!(s.uid, uid);
            assert!(s.local, "{addr}: loopback must be local");
        }
    }

    #[test]
    fn live_ipv4() {
        loopback("127.0.0.1:0");
    }

    #[test]
    fn live_ipv6() {
        loopback("[::1]:0");
    }

    /// `cargo test net:: -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn compare_with_ss() {
        let ss = std::process::Command::new("ss").args(["-Htan", "state", "established"]).output().expect("run ss");
        let n_ss = String::from_utf8_lossy(&ss.stdout).lines().count();
        let mut times = Vec::new();
        let mut n = 0;
        for _ in 0..21 {
            let t = std::time::Instant::now();
            let Some(v) = socks() else { return };
            times.push(t.elapsed());
            n = v.len();
        }
        times.sort();
        println!(
            "ss established: {n_ss}, tcp_socks (every state but LISTEN): {n}, \
             one call: median {:?}, worst {:?}",
            times[10], times[20]
        );
        assert!(n + 5 >= n_ss, "sockets missing compared with ss");
    }
}
