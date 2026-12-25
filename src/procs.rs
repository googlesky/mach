//! Scans `/proc/<pid>` every medium tick, caching by `ProcKey`, plus the details of the process being viewed.
//! Contract: docs/PLAN.md sections 4, 5.

use crate::gpu::{DrmCard, GpuUse, intel_client};
use crate::model::*;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const BUF: usize = 8192;
const CMD_MAX: usize = 256;
/// A process's cgroup and cmdline are read again once every this many scans.
const REFRESH: u32 = 30;

pub struct PidStat {
    pub comm: String,
    pub state: u8,
    pub ppid: Pid,
    pub utime: u64, // utime, stime: clock ticks
    pub stime: u64,
    pub nice: i8,
    pub threads: u32,
    pub start: u64,
    pub last_cpu: u16,
}

/// The CPUs thread `tid` may run on, None when the thread is gone. Readable for other users' processes too.
pub fn cpu_set(tid: Pid) -> Option<libc::cpu_set_t> {
    // SAFETY: an all-zero cpu_set_t is valid, the size matches the pointer.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        (libc::sched_getaffinity(tid, size_of_val(&set), &mut set) == 0).then_some(set)
    }
}

/// The number of CPUs in [`cpu_set`], 0 when the thread is gone.
pub fn affinity(tid: Pid) -> u16 {
    // SAFETY: only reads the set just obtained.
    cpu_set(tid).map_or(0, |s| unsafe { libc::CPU_COUNT(&s) } as u16)
}

/// Splits at the LAST ')' because comm may contain ')' and spaces. A truncated line gives None.
pub fn parse_pid_stat(s: &str) -> Option<PidStat> {
    let (head, tail) = s.rsplit_once(')')?;
    let comm = head.split_once('(')?.1.to_string();
    let mut f = tail.split_ascii_whitespace();
    // Field N of proc(5) is element N−3 after the ')'. `nth` counts from the current position.
    let state = *f.next()?.as_bytes().first()?; // 3
    let ppid = f.next()?.parse().ok()?; // 4
    let utime = f.nth(9)?.parse().ok()?; // 14
    let stime = f.next()?.parse().ok()?; // 15
    let nice = f.nth(3)?.parse().ok()?; // 19
    let threads = f.next()?.parse().ok()?; // 20
    let start = f.nth(1)?.parse().ok()?; // 22
    let last_cpu = f.nth(16).and_then(|v| v.parse().ok()).unwrap_or(0); // 39
    Some(PidStat { comm, state, ppid, utime, stime, nice, threads, start, last_cpu })
}

/// Reads one `/proc` file into an existing buffer. Not `read_to_end`: it adds a statx and an lseek per file.
/// A file longer than the buffer is cut.
pub(crate) fn read_into<'a>(path: &Path, buf: &'a mut [u8]) -> io::Result<&'a [u8]> {
    let mut f = File::open(path)?;
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..])? {
            0 => break,
            k => n += k,
        }
    }
    Ok(&buf[..n])
}

/// Builds the path `<proc>/<pid>/<name>` in place, with no allocation per file.
pub(crate) fn at<'a>(dir: &'a mut PathBuf, name: &str) -> &'a Path {
    dir.set_file_name(name);
    dir
}

/// (read_bytes, write_bytes).
fn parse_io(b: &[u8]) -> (u64, u64) {
    let s = String::from_utf8_lossy(b);
    let get = |key: &str| s.lines().find_map(|l| l.strip_prefix(key)?.trim().parse().ok()).unwrap_or(0);
    (get("read_bytes:"), get("write_bytes:"))
}

/// NULs become spaces, cut at `CMD_MAX` bytes but never inside a character.
fn cmdline(b: &[u8]) -> String {
    let mut s = String::from_utf8_lossy(b).replace('\0', " ");
    s.truncate(s.floor_char_boundary(CMD_MAX));
    s.truncate(s.trim_end().len());
    s
}

fn cgroup_path(b: &[u8]) -> String {
    let s = String::from_utf8_lossy(b);
    let path = s.lines().find_map(|l| l.strip_prefix("0::")).unwrap_or("");
    // A zombie of a deleted cgroup carries this suffix; keeping it would make it a separate, odd unit.
    path.strip_suffix(" (deleted)").unwrap_or(path).to_string()
}

/// Replaces the `Arc` only when the content changes, so that ticks and history share one allocation.
pub(crate) fn intern(slot: &mut Str, new: &str) {
    if **slot != *new {
        *slot = new.into();
    }
}

struct Entry {
    seen: u64, // sequence number of the last scan that saw this process
    age: u32,  // number of scans since the first one
    ticks: u64,
    io: Option<(u64, u64)>,
    io_denied: bool,
    uid: u32,
    user: Str,
    name: Str,
    cmd: Str,
    cg: Str, // cgroup path, units.rs groups apps from it
}

pub struct Scanner {
    proc_dir: PathBuf,
    passwd: PathBuf,
    buf: Box<[u8]>,
    pid_text: String,
    pids: Vec<Pid>,
    page: u64,
    tck: f64,
    users: Option<HashMap<u32, Str>>,
    cache: HashMap<ProcKey, Entry>,
    n: u64,
    last_mono: Option<f64>,
    /// The result of the last scan, kept unchanged for ticks that do not scan.
    pub procs: Arc<[Proc]>,
    /// The cgroup path of `procs[i]`. `Proc.app` is left empty, units.rs fills it in.
    pub cgs: Vec<Str>,
    pub n_threads: u32,
    pub io_procs: (u32, u32), // (readable, total)
}

impl Scanner {
    pub fn new(root: &Path) -> Self {
        // SAFETY: sysconf takes no pointers.
        let (page, tck) = unsafe { (libc::sysconf(libc::_SC_PAGESIZE), libc::sysconf(libc::_SC_CLK_TCK)) };
        Self {
            proc_dir: root.join("proc"),
            passwd: root.join("etc/passwd"),
            buf: vec![0; BUF].into(),
            pid_text: String::new(),
            pids: Vec::new(),
            page: u64::try_from(page).ok().filter(|p| *p > 0).unwrap_or(4096),
            tck: if tck > 0 { tck as f64 } else { 100.0 },
            users: None,
            cache: HashMap::new(),
            n: 0,
            last_mono: None,
            procs: Arc::default(),
            cgs: Vec::new(),
            n_threads: 0,
            io_procs: (0, 0),
        }
    }

    /// `mono`: CLOCK_BOOTTIME seconds, same origin as starttime. `gap`: only take new baselines, every rate is 0.
    /// `ncpu`: 0 if unknown.
    pub fn scan(&mut self, mono: f64, gap: bool, ncpu: usize) {
        // The time between two SCANS, not `Snapshot.dt`. None the first
        // time, after a gap and when the clock stands still.
        let span = self.last_mono.replace(mono).map(|l| mono - l).filter(|d| !gap && *d > 0.0);
        self.n += 1;

        self.pids.clear();
        for e in fs::read_dir(&self.proc_dir).into_iter().flatten().flatten() {
            if let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<Pid>().ok()).filter(|p| *p > 0) {
                self.pids.push(pid);
            }
        }
        self.pids.sort_unstable();

        let mut out = Vec::with_capacity(self.pids.len());
        let mut path = self.proc_dir.join("0/stat");
        self.cgs.clear();
        let (mut threads, mut readable) = (0u32, 0u32);
        for i in 0..self.pids.len() {
            let pid = self.pids[i];
            self.pid_text.clear();
            let _ = write!(self.pid_text, "{pid}");
            path.clone_from(&self.proc_dir);
            path.push(&self.pid_text);
            path.push("stat");
            if let Some(p) = self.one(pid, &mut path, mono, span, ncpu) {
                threads = threads.saturating_add(p.threads);
                readable += u32::from(p.io_ok);
                out.push(p);
            }
        }
        let n = self.n;
        self.cache.retain(|_, e| e.seen == n);
        self.n_threads = threads;
        self.io_procs = (readable, out.len() as u32);
        self.procs = out.into();
    }

    /// One process. None when it vanishes between being listed and being read.
    fn one(&mut self, pid: Pid, path: &mut PathBuf, mono: f64, span: Option<f64>, ncpu: usize) -> Option<Proc> {
        let stat = parse_pid_stat(&String::from_utf8_lossy(read_into(path, &mut self.buf).ok()?))?;
        let key = ProcKey { pid, start: stat.start };

        // statm: size resident shared … in pages.
        let (mut rss, mut shared) = (0u64, 0u64);
        // Kernel threads (children of kthreadd) have no memory of their
        // own: skip statm, they are nearly half the processes.
        if pid != 2
            && stat.ppid != 2
            && let Ok(b) = read_into(at(path, "statm"), &mut self.buf)
        {
            let mut f = b.split(|c| *c == b' ').skip(1);
            let mut next = || f.next().and_then(|v| str::from_utf8(v).ok()?.parse::<u64>().ok()).unwrap_or(0);
            (rss, shared) = (next(), next());
        }

        let fresh = !self.cache.contains_key(&key);
        let e = self.cache.entry(key).or_insert_with(|| Entry {
            seen: 0,
            age: 0,
            ticks: 0,
            io: None,
            io_denied: false,
            uid: 0,
            user: Str::default(),
            name: Str::default(),
            cmd: Str::default(),
            cg: Str::default(),
        });

        // exec changes comm and cmdline. systemd moves a process to
        // another scope right after it starts, so read again on
        // the second and third scan, then less often (staggered by pid so they do not pile up on one tick).
        let renamed = !fresh && *e.name != *stat.comm;
        let due = !fresh && (e.age <= 2 || (e.age + pid as u32).is_multiple_of(REFRESH));
        if fresh || renamed {
            // The owner of the /proc/<pid> directory is the process's euid.
            path.pop();
            e.uid = fs::metadata(&*path).map_or(e.uid, |m| m.uid());
            path.push("stat");
            let passwd = &self.passwd;
            let users = self.users.get_or_insert_with(|| read_passwd(passwd));
            e.user = users.entry(e.uid).or_insert_with(|| e.uid.to_string().into()).clone();
        }
        intern(&mut e.name, &stat.comm);
        if fresh || renamed || due {
            if let Ok(b) = read_into(at(path, "cmdline"), &mut self.buf[..CMD_MAX + 4]) {
                intern(&mut e.cmd, &cmdline(b));
            }
            if let Ok(b) = read_into(at(path, "cgroup"), &mut self.buf) {
                intern(&mut e.cg, &cgroup_path(b));
            }
        }

        let ticks = stat.utime.saturating_add(stat.stime);
        let cpu = span.map_or(0.0, |span| {
            // New process: all its ticks fall inside this scan interval, so divide by the whole interval as for an old
            // process. Dividing by its age would make short-lived ones
            // spike and push the process sum past the machine total.
            // An age longer than the scan interval (the previous read missed it) takes the lifetime average.
            let (used, secs) = if fresh {
                (ticks, span.max(mono - stat.start as f64 / self.tck))
            } else {
                (ticks.saturating_sub(e.ticks), span)
            };
            // Not capped by thread count: threads that ran and exited before the read still contribute ticks.
            let cap = if ncpu == 0 { f64::INFINITY } else { ncpu as f64 * 100.0 };
            (used as f64 / self.tck / secs * 100.0).min(cap) as f32
        });

        let (mut io_r, mut io_w, mut io_ok) = (0.0, 0.0, false);
        if !e.io_denied {
            match read_into(at(path, "io"), &mut self.buf) {
                Ok(b) => {
                    let now = parse_io(b);
                    if let (Some(was), Some(span)) = (e.io.replace(now), span) {
                        io_r = (now.0.saturating_sub(was.0) as f64 / span) as f32;
                        io_w = (now.1.saturating_sub(was.1) as f64 / span) as f32;
                    }
                    io_ok = true;
                }
                Err(err) => {
                    e.io = None;
                    // Other errors (the process just died) are retried next time.
                    e.io_denied = err.kind() == io::ErrorKind::PermissionDenied;
                }
            }
        }

        e.seen = self.n;
        e.age = e.age.saturating_add(1);
        e.ticks = ticks;
        self.cgs.push(e.cg.clone());
        Some(Proc {
            key,
            ppid: stat.ppid,
            uid: e.uid,
            user: e.user.clone(),
            name: e.name.clone(),
            cmd: e.cmd.clone(),
            state: stat.state,
            nice: stat.nice,
            threads: stat.threads,
            last_cpu: stat.last_cpu,
            cpu,
            // RssAnon: does NOT include shmem and file pages, so Σmem is smaller than the RAM in use.
            mem: rss.saturating_sub(shared).saturating_mul(self.page),
            io_r,
            io_w,
            io_ok,
            ..Proc::default()
        })
    }

    /// Reads right now. None when the process died or the pid changed
    /// hands. Without permission the field is empty or 0.
    /// `smaps_rollup` takes tens of ms on a large process, so call this only for the process being viewed.
    pub fn detail(&mut self, key: ProcKey, mono: f64, wall: i64) -> Option<Detail> {
        let dir = self.proc_dir.join(key.pid.to_string());
        let stat = parse_pid_stat(&String::from_utf8_lossy(read_into(&dir.join("stat"), &mut self.buf).ok()?))?;
        if stat.start != key.start {
            return None;
        }
        let link = |n: &str| fs::read_link(dir.join(n)).map_or_else(|_| String::new(), |p| p.to_string_lossy().into());
        let mut d = Detail {
            key,
            exe: link("exe"),
            cwd: link("cwd"),
            fds: fs::read_dir(dir.join("fd")).map_or(0, |d| d.count() as u32),
            started_wall: wall.saturating_sub((mono - key.start as f64 / self.tck).max(0.0) as i64),
            ..Detail::default()
        };
        if let Ok(b) = read_into(&dir.join("cgroup"), &mut self.buf) {
            d.cgroup = cgroup_path(b);
        }
        let mut kb = |file: &str, tag: &str| {
            let b = read_into(&dir.join(file), &mut self.buf).unwrap_or_default();
            let s = String::from_utf8_lossy(b);
            let v = s.lines().find_map(|l| l.strip_prefix(tag)?.split_ascii_whitespace().next()?.parse::<u64>().ok());
            v.unwrap_or(0).saturating_mul(1024)
        };
        d.vm_swap = kb("status", "VmSwap:");
        d.pss = kb("smaps_rollup", "Pss:");
        if let Ok(b) = read_into(&dir.join("io"), &mut self.buf) {
            (d.read_total, d.write_total) = parse_io(b);
        }
        Some(d)
    }
}

/// Number of fd links read per medium tick, shared by everything that needs fds.
const FD_BUDGET: usize = 2000;
/// A socket whose owner cannot be found is searched for again only after this many seconds.
const RETRY_S: f64 = 30.0;

/// After this long, the `/dev/dri` fds of an already scanned process are searched for again.
const DRI_RESCAN_S: f64 = 60.0;

/// Reads the links in `/proc/<pid>/fd`, only when needed: scanning every process costs over ten thousand readlinks.
pub struct Fds {
    proc_dir: PathBuf,
    uid: u32,
    budget: usize,
    n: u64,
    /// Processes of the same uid whose fds cannot be read (not dumpable).
    denied: HashSet<ProcKey>,
    /// The last fd scan of each process: the ones not scanned for longest go first.
    scanned: HashMap<ProcKey, u64>,
    /// socket inode → the process holding it.
    pub owner: HashMap<u32, ProcKey>,
    /// inode being searched for → the tick the search started.
    pending: HashMap<u32, u64>,
    /// inode not found → when it may be searched for again.
    missing: HashMap<u32, f64>,
    /// (time searched, fds) of the process's `/dev/dri` fds.
    dri: HashMap<ProcKey, (f64, Vec<u32>)>,
    /// (pdev, drm client id) → engine ns at the previous read.
    clients: HashMap<(String, u32), u64>,
    clients_at: Option<f64>,
    /// Intel GPU use per process at the last fdinfo read.
    pub intel: Vec<GpuUse>,
}

impl Fds {
    pub fn new(root: &Path) -> Self {
        Self {
            proc_dir: root.join("proc"),
            // SAFETY: getuid cannot fail.
            uid: unsafe { libc::getuid() },
            budget: FD_BUDGET,
            n: 0,
            denied: HashSet::new(),
            scanned: HashMap::new(),
            owner: HashMap::new(),
            pending: HashMap::new(),
            missing: HashMap::new(),
            dri: HashMap::new(),
            clients: HashMap::new(),
            clients_at: None,
            intel: Vec::new(),
        }
    }

    /// At the start of each medium tick: refill the budget, forget dead processes. `procs` is sorted by pid.
    pub fn tick(&mut self, procs: &[Proc]) {
        self.budget = FD_BUDGET;
        self.n += 1;
        let alive = |k: &ProcKey| procs.binary_search_by_key(&k.pid, |p| p.key.pid).is_ok_and(|i| procs[i].key == *k);
        self.denied.retain(alive);
        self.scanned.retain(|k, _| alive(k));
        self.owner.retain(|_, k| alive(k));
        self.dri.retain(|k, _| alive(k));
    }

    /// Search for `/dev/dri` fds with the remaining budget: unscanned processes first, then the oldest scan.
    pub fn find_dri(&mut self, mono: f64, procs: &[Proc]) {
        let mut who: Vec<(f64, ProcKey)> = procs
            .iter()
            .filter(|p| self.readable(p))
            .filter_map(|p| {
                let at = self.dri.get(&p.key).map_or(f64::NEG_INFINITY, |d| d.0);
                (mono - at >= DRI_RESCAN_S).then_some((at, p.key))
            })
            .collect();
        who.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.pid.cmp(&b.1.pid)));
        for (_, key) in who {
            if self.budget == 0 {
                break;
            }
            let mut fds = Vec::new();
            self.links(key, |path, to| {
                if to.starts_with("/dev/dri/")
                    && let Some(fd) = path.file_name().and_then(|n| n.to_str()?.parse().ok())
                {
                    fds.push(fd);
                }
            });
            self.dri.insert(key, (mono, fds));
        }
    }

    /// Reads the known fdinfo again. A client's % = Δns engine / Δt. A newly seen client only takes a baseline.
    pub fn read_dri(&mut self, mono: f64, gap: bool, cards: &[DrmCard]) {
        let dt = self.clients_at.replace(mono).map(|t| mono - t).filter(|d| !gap && *d > 0.0);
        let before = std::mem::take(&mut self.clients);
        self.intel.clear();
        let Some(first) = cards.iter().position(|c| !c.nvidia) else { return };
        let mut buf = [0u8; 4096];
        // Sorted by pid so a shared client (inherited fd) is always attributed to the same process.
        let mut keys: Vec<ProcKey> = self.dri.iter().filter(|d| !d.1.1.is_empty()).map(|d| *d.0).collect();
        keys.sort_unstable_by_key(|k| k.pid);
        for key in keys {
            let Some((_, fds)) = self.dri.get_mut(&key) else { continue };
            let dir = self.proc_dir.join(key.pid.to_string()).join("fdinfo");
            fds.retain(|fd| {
                let Ok(b) = read_into(&dir.join(fd.to_string()), &mut buf) else { return false };
                let text = String::from_utf8_lossy(b);
                // If the fd was closed and its number reused for another file, there are no drm lines any more.
                let Some((pdev, client, ns)) = intel_client(&text) else { return false };
                let id = (pdev.to_string(), client);
                if self.clients.contains_key(&id) {
                    return true;
                }
                if let (Some(&was), Some(dt)) = (before.get(&id), dt) {
                    let util = (ns.saturating_sub(was) as f64 / (dt * 1e9) * 100.0).min(100.0) as f32;
                    let card = cards.iter().position(|c| c.pdev == pdev).unwrap_or(first);
                    self.intel.push(GpuUse { card, pid: key.pid, util, mem: 0 });
                }
                self.clients.insert(id, ns);
                true
            });
        }
    }

    /// Whether this process's fds can be read (same uid only).
    pub fn readable(&self, p: &Proc) -> bool {
        p.uid == self.uid && !self.denied.contains(&p.key)
    }

    /// Calls `f(link path, target)` for each fd, charged to the budget. EACCES is remembered and not retried.
    fn links(&mut self, key: ProcKey, mut f: impl FnMut(&Path, &str)) {
        let dir = self.proc_dir.join(key.pid.to_string()).join("fd");
        match fs::read_dir(dir) {
            // ponytail: only the first 8192 fds of a process are read.
            // Raise the cap for a server with more connections.
            Ok(rd) => {
                for e in rd.flatten().take(8192) {
                    self.budget = self.budget.saturating_sub(1);
                    let path = e.path();
                    if let Ok(to) = fs::read_link(&path) {
                        f(&path, to.to_str().unwrap_or(""));
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => _ = self.denied.insert(key),
            Err(_) => {}
        }
    }

    /// Finds the processes holding sockets that have traffic but no known owner. `wanted`: (inode, cgroup id, 0 if
    /// unknown); `cg_of(i)`: cgroup id of `procs[i]`; `live`: inodes of every socket that exists now.
    pub fn resolve(
        &mut self,
        mono: f64,
        wanted: &[(u32, u64)],
        procs: &[Proc],
        cg_of: impl Fn(usize) -> u64,
        live: &HashSet<u32>,
    ) {
        self.owner.retain(|i, _| live.contains(i));
        self.pending.retain(|i, _| live.contains(i));
        self.missing.retain(|i, t| live.contains(i) && *t > mono);
        let wanted: Vec<(u32, u64)> = wanted
            .iter()
            .filter(|(i, _)| !self.owner.contains_key(i) && !self.missing.contains_key(i))
            .copied()
            .collect();
        if wanted.is_empty() {
            return;
        }
        let groups: HashSet<u64> = wanted.iter().map(|w| w.1).collect();
        let anywhere = groups.contains(&0);
        let mut who: Vec<(u64, ProcKey, u64)> = (0..procs.len())
            .filter_map(|i| {
                let p = &procs[i];
                let cg = cg_of(i);
                (self.readable(p) && (anywhere || groups.contains(&cg)))
                    .then(|| (self.scanned.get(&p.key).copied().unwrap_or(0), p.key, cg))
            })
            .collect();
        who.sort_unstable_by_key(|w| (w.0, w.1.pid));
        for &(ino, _) in &wanted {
            self.pending.entry(ino).or_insert(self.n);
        }
        let mut left = wanted.len();
        for &(_, key, _) in &who {
            if self.budget == 0 || left == 0 {
                break;
            }
            let mut found = Vec::new();
            self.links(key, |_, to| {
                if let Some(ino) = to.strip_prefix("socket:[").and_then(|t| t.strip_suffix(']')?.parse::<u32>().ok()) {
                    found.push(ino);
                }
            });
            self.scanned.insert(key, self.n);
            for ino in found {
                // A socket inherited through fork belongs to the first process scanned.
                if let std::collections::hash_map::Entry::Vacant(e) = self.owner.entry(ino) {
                    e.insert(key);
                    left -= usize::from(self.pending.remove(&ino).is_some());
                }
            }
        }
        for (ino, cg) in wanted {
            let Some(&since) = self.pending.get(&ino) else { continue };
            // Give up only once every candidate was scanned since the search began; out of budget, continue next tick.
            let mine = who.iter().filter(|w| cg == 0 || w.2 == cg);
            if mine.into_iter().all(|w| self.scanned.get(&w.1).is_some_and(|n| *n >= since)) {
                self.pending.remove(&ino);
                self.missing.insert(ino, mono + RETRY_S);
            }
        }
    }
}

/// uid → name. With no file the table is empty and callers show the number.
fn read_passwd(p: &Path) -> HashMap<u32, Str> {
    let mut users = HashMap::new();
    for line in String::from_utf8_lossy(&fs::read(p).unwrap_or_default()).lines() {
        let mut f = line.split(':');
        if let (Some(name), Some(uid)) = (f.next(), f.nth(1).and_then(|u| u.parse().ok())) {
            // Two names with the same uid: take the first line, like getpwuid.
            users.entry(uid).or_insert_with(|| name.into());
        }
    }
    users
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::Collector;
    use std::os::unix::fs::{PermissionsExt, symlink};

    /// A fake /proc tree in a temporary directory, removed even when an assert fails.
    struct Tree(PathBuf);
    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    impl Tree {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("mach-procs-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(p.join("proc")).unwrap();
            Tree(p)
        }
        fn put(&self, rel: &str, data: impl AsRef<[u8]>) {
            let p = self.0.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, data).unwrap();
        }
        fn stat(&self, pid: Pid, comm: &str, ticks: (u64, u64), threads: u32, start: u64) {
            let (u, s) = ticks;
            let line = format!(
                "{pid} ({comm}) S 1 {pid} {pid} 0 -1 4194560 100 0 0 0 {u} {s} 7 8 20 -5 {threads} 0 {start} \
                 1000000 250 18446744073709551615 1 1 0 0 0 0 0 0 0 0 0 0 17 13 0 0 0 0 0\n"
            );
            self.put(&format!("proc/{pid}/stat"), line);
        }
        fn proc(&self, pid: Pid, comm: &str, ticks: u64, start: u64) {
            self.stat(pid, comm, (ticks, 0), 8, start);
            self.put(&format!("proc/{pid}/statm"), "900 500 120 1 0 300 0\n");
            self.put(&format!("proc/{pid}/cmdline"), format!("{comm}\0--x\0"));
            self.put(&format!("proc/{pid}/cgroup"), "0::/system.slice/foo.service\n");
            self.io(pid, 1000, 2000);
        }
        fn io(&self, pid: Pid, r: u64, w: u64) {
            let text = format!("rchar: 9\nwchar: 9\nread_bytes: {r}\nwrite_bytes: {w}\ncancelled_write_bytes: 5\n");
            self.put(&format!("proc/{pid}/io"), text);
        }
        fn kill(&self, pid: Pid) {
            fs::remove_dir_all(self.0.join(format!("proc/{pid}"))).unwrap();
        }
        fn chmod(&self, rel: &str, mode: u32) {
            fs::set_permissions(self.0.join(rel), fs::Permissions::from_mode(mode)).unwrap();
        }
    }

    fn tck() -> u64 {
        // SAFETY: sysconf takes no pointers.
        unsafe { libc::sysconf(libc::_SC_CLK_TCK) as u64 }
    }

    fn get(s: &Scanner, pid: Pid) -> &Proc {
        s.procs.iter().find(|p| p.key.pid == pid).unwrap()
    }

    fn cg(s: &Scanner, pid: Pid) -> &str {
        &s.cgs[s.procs.iter().position(|p| p.key.pid == pid).unwrap()]
    }

    fn near(a: f32, b: f32) {
        assert!((a - b).abs() <= b.abs() * 1e-4 + 1e-3, "{a} differs from {b}");
    }

    #[test]
    fn stat_fields_and_broken_lines() {
        let t = Tree::new("stat");
        t.stat(7, "a) (b c", (11, 22), 3, 4444);
        let line = fs::read_to_string(t.0.join("proc/7/stat")).unwrap();
        let s = parse_pid_stat(&line).unwrap();
        assert_eq!((&*s.comm, s.state, s.ppid), ("a) (b c", b'S', 1));
        assert_eq!((s.utime, s.stime, s.nice, s.threads, s.start, s.last_cpu), (11, 22, -5, 3, 4444, 13));
        for bad in ["", "7 (x", "7 x) S 1", "7 (x) S 1 2 3"] {
            assert!(parse_pid_stat(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn fields_vanished_pid_and_non_utf8() {
        let t = Tree::new("fields");
        // SAFETY: getuid cannot fail.
        let uid = unsafe { libc::getuid() };
        t.put("etc/passwd", format!("# c\nbroken\nann:x:{uid}:1::/:/bin/sh\nbob:x:{uid}:1::/:/bin/sh\n"));
        t.proc(30, "a) (b c", 0, 100);
        t.proc(4, "kworker/0", 0, 100);
        t.put("proc/4/cmdline", "");
        t.put("proc/4/cgroup", "0::/\n");
        t.stat(4, "kworker/0", (0, 0), 1, 100);
        fs::create_dir_all(t.0.join("proc/8")).unwrap(); // died between being listed and being read
        t.put("proc/self/stat", "not a pid");
        // A comm that is not UTF-8 must not drop the process.
        t.proc(31, "x", 0, 100);
        let mut raw = fs::read(t.0.join("proc/31/stat")).unwrap();
        raw[4] = 0xff;
        t.put("proc/31/stat", raw);
        // 100 copies of U+1EC7 are 300 bytes: cut at 255, not inside a character.
        t.put("proc/30/cmdline", "ệ".repeat(100));

        let mut s = Scanner::new(&t.0);
        s.scan(1000.0, false, 2);
        assert_eq!(s.procs.iter().map(|p| p.key.pid).collect::<Vec<_>>(), [4, 30, 31]);
        let p = get(&s, 30);
        assert_eq!((&*p.name, p.key.start, p.uid, &*p.user), ("a) (b c", 100, uid, "ann"));
        assert_eq!(&*p.cmd, "ệ".repeat(85));
        assert_eq!(cg(&s, 30), "/system.slice/foo.service");
        assert_eq!(p.mem, (500 - 120) * s.page);
        assert!(p.io_ok && p.cpu == 0.0 && p.io_r == 0.0);
        let k = get(&s, 4);
        assert_eq!((&*k.cmd, cg(&s, 4)), ("", "/"));
        assert_eq!(&*get(&s, 31).name, "\u{fffd}");
        assert_eq!((s.n_threads, s.io_procs), (17, (3, 3)));

        // Without passwd the number is shown.
        fs::remove_file(t.0.join("etc/passwd")).unwrap();
        let mut s = Scanner::new(&t.0);
        s.scan(1000.0, false, 2);
        assert_eq!(&*get(&s, 30).user, uid.to_string());
        assert_eq!(cmdline(b"a\0b c\0\0"), "a b c");
    }

    #[test]
    fn cpu_and_io_by_hand() {
        let t = Tree::new("cpu");
        let hz = tck();
        t.proc(10, "busy", 500, 100);
        t.proc(11, "clamped", 0, 100);
        t.stat(16, "joined", (0, 0), 8, 100);
        t.stat(11, "clamped", (0, 0), 64, 100);
        let mut s = Scanner::new(&t.0);
        s.scan(1000.0, false, 2);
        assert!(s.procs.iter().all(|p| p.cpu == 0.0), "the app's first scan");

        // One core-second of user and one of system in 4 seconds is 50%.
        t.stat(10, "busy", (500 + hz, hz), 8, 100);
        t.io(10, 1000 + 8192, 2000 + 4096);
        t.stat(11, "clamped", (1000 * hz, 0), 64, 100);
        // 6 core-seconds, then the extra threads all exit before the read: still 150%, not cut to 100%.
        t.stat(16, "joined", (6 * hz, 0), 1, 100);
        // Born at second 1002, used 1 core-second: divided by the whole 4 second interval.
        t.proc(12, "newborn", hz, 1002 * hz);
        // Born 1 tick ago: no spike from a tiny age.
        t.stat(13, "tiny", (hz / 25, 0), 1, 1004 * hz - 1);
        // Born after mono was taken, before it was read: no division by a negative number.
        t.proc(14, "future", hz / 25, 1004 * hz + 1);
        // Around for a long time but missed by the previous read: lifetime average.
        t.proc(17, "missed", 502 * hz, 0);
        s.scan(1004.0, false, 2);
        near(get(&s, 10).cpu, 50.0);
        near(get(&s, 10).io_r, 2048.0);
        near(get(&s, 10).io_w, 1024.0);
        near(get(&s, 11).cpu, 200.0); // capped by the core count
        near(get(&s, 16).cpu, 150.0);
        near(get(&s, 12).cpu, 25.0);
        near(get(&s, 13).cpu, 1.0);
        near(get(&s, 14).cpu, 1.0);
        near(get(&s, 17).cpu, 50.0);

        // Counters that go backwards give 0, a stopped clock does not divide.
        t.stat(10, "busy", (1, 0), 8, 100);
        t.io(10, 1, 1);
        s.scan(1006.0, false, 2);
        assert_eq!((get(&s, 10).cpu, get(&s, 10).io_r), (0.0, 0.0));
        t.stat(10, "busy", (1 + hz, 0), 8, 100);
        s.scan(1006.0, false, 2);
        assert_eq!(get(&s, 10).cpu, 0.0);

        // Gap: all 0, new processes included, and new baselines are taken.
        t.stat(10, "busy", (1 + 100 * hz, 0), 8, 100);
        t.proc(15, "after", hz, 1090 * hz);
        s.scan(1100.0, true, 0);
        assert!(s.procs.iter().all(|p| p.cpu == 0.0 && p.io_r == 0.0));
        t.stat(10, "busy", (1 + 101 * hz, 0), 8, 100);
        s.scan(1102.0, false, 0);
        near(get(&s, 10).cpu, 50.0);
    }

    #[test]
    fn pid_reuse_and_cache_follows_live_processes() {
        let t = Tree::new("reuse");
        let hz = tck();
        for pid in 1..=20 {
            t.proc(pid, "old", 1000 * hz, 100);
        }
        let mut s = Scanner::new(&t.0);
        s.scan(1000.0, false, 4);
        assert_eq!(s.cache.len(), 20);
        for pid in 2..=20 {
            t.kill(pid);
        }
        // Same pid 1, different start: a new process, the old process's counts are not subtracted.
        t.proc(1, "new", hz, 1001 * hz);
        s.scan(1002.0, false, 4);
        assert_eq!((s.cache.len(), s.procs.len()), (1, 1));
        assert_eq!((get(&s, 1).key.start, &*get(&s, 1).name), (1001 * hz, "new"));
        near(get(&s, 1).cpu, 50.0);
    }

    #[test]
    fn exec_and_scope_moves_are_picked_up() {
        let t = Tree::new("exec");
        t.proc(5, "bash", 0, 100);
        let mut s = Scanner::new(&t.0);
        s.scan(10.0, false, 1);
        let first = get(&s, 5).clone();

        // Moved to a scope right after starting: the second scan sees it.
        t.put("proc/5/cgroup", "0::/system.slice/bar.service\n");
        s.scan(12.0, false, 1);
        assert_eq!(cg(&s, 5), "/system.slice/bar.service");
        assert!(Arc::ptr_eq(&first.cmd, &get(&s, 5).cmd), "unchanged content keeps the old Arc");
        assert!(Arc::ptr_eq(&first.name, &get(&s, 5).name));

        // From the fourth time on it is not read every tick, but it is read within REFRESH scans.
        s.scan(14.0, false, 1);
        s.scan(16.0, false, 1);
        t.put("proc/5/cgroup", "0::/system.slice/baz.service\n");
        s.scan(18.0, false, 1);
        assert_eq!(cg(&s, 5), "/system.slice/bar.service");
        for i in 0..REFRESH {
            s.scan(20.0 + f64::from(i), false, 1);
        }
        assert_eq!(cg(&s, 5), "/system.slice/baz.service");

        // exec: when comm changes, cmdline is read again at once.
        t.stat(5, "cargo", (0, 0), 1, 100);
        t.put("proc/5/cmdline", "cargo\0build\0");
        s.scan(100.0, false, 1);
        assert_eq!((&*get(&s, 5).name, &*get(&s, 5).cmd), ("cargo", "cargo build"));
    }

    #[test]
    fn unreadable_io_is_remembered() {
        // SAFETY: geteuid cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return; // root can read even a 000 file
        }
        let t = Tree::new("io");
        t.proc(5, "a", 0, 100);
        t.proc(6, "b", 0, 100);
        t.proc(7, "c", 0, 100);
        t.chmod("proc/5/io", 0);
        fs::remove_file(t.0.join("proc/7/io")).unwrap(); // errors other than EACCES are still retried
        let mut s = Scanner::new(&t.0);
        s.scan(10.0, false, 1);
        assert!(!get(&s, 5).io_ok && get(&s, 6).io_ok && !get(&s, 7).io_ok);
        assert_eq!(s.io_procs, (1, 3));
        t.chmod("proc/5/io", 0o644);
        t.io(7, 1, 1);
        s.scan(12.0, false, 1);
        assert!(!get(&s, 5).io_ok, "after EACCES it is not opened again");
        assert!(get(&s, 7).io_ok);
        assert_eq!(s.io_procs, (2, 3));
    }

    #[test]
    fn collector_wiring_cadence_gap_and_detail() {
        let t = Tree::new("wire");
        let hz = tck();
        t.proc(42, "app", 0, 100 * hz);
        t.put("proc/42/status", "Name:\tapp\nVmSwap:\t    12 kB\n");
        t.put("proc/42/smaps_rollup", "00-ff ---p 0 00:00 0 [rollup]\nRss: 99 kB\nPss:\t 34 kB\nPss_Anon: 1 kB\n");
        for fd in 0..3 {
            t.put(&format!("proc/42/fd/{fd}"), "");
        }
        symlink("/usr/bin/app", t.0.join("proc/42/exe")).unwrap();
        let mut c = Collector::new(&t.0);
        let a = c.tick(1000.0, 5000);
        assert_eq!((a.sys.n_procs, a.sys.n_threads, a.sys.cov.io_procs), (1, 8, (1, 1)));
        assert!(c.detail().is_none());

        t.stat(42, "app", (hz, 0), 8, 100 * hz);
        let key = a.procs[0].key;
        c.watch(Some(key));
        assert!(c.detail().is_none(), "watch() does not read the disk");
        let b = c.tick(1001.0, 5001);
        assert!(Arc::ptr_eq(&a.procs, &b.procs));
        assert_eq!((b.sys.n_procs, b.sys.n_threads, b.sys.cov.io_procs), (1, 8, (1, 1)));
        // An odd tick, but watch just changed: read at once.
        let d = c.detail().unwrap();
        assert_eq!((d.key, &*d.exe, &*d.cwd, &*d.cgroup), (key, "/usr/bin/app", "", "/system.slice/foo.service"));
        assert_eq!((d.fds, d.vm_swap, d.pss, d.read_total, d.write_total), (3, 12 * 1024, 34 * 1024, 1000, 2000));
        assert_eq!(d.started_wall, 5001 - 901);

        // Scan tick: 1 core-second in 2 seconds is 50%, divided by the time between two scans and not by dt.
        let s = c.tick(1002.0, 5002);
        assert!(!Arc::ptr_eq(&a.procs, &s.procs));
        near(s.procs[0].cpu, 50.0);

        // A gap on an odd tick still scans and takes new baselines.
        t.stat(42, "app", (50 * hz, 0), 8, 100 * hz);
        let g = c.tick(1060.0, 5060);
        assert!(g.gap && !Arc::ptr_eq(&s.procs, &g.procs));
        assert_eq!(g.procs[0].cpu, 0.0);

        // A reused pid: the details of the old key are not returned.
        t.stat(42, "other", (0, 0), 1, 1059 * hz);
        c.tick(1061.0, 5061);
        c.tick(1062.0, 5062);
        assert!(c.detail().is_none());
        c.watch(None);
        c.tick(1063.0, 5063);
        assert!(c.detail().is_none());
    }

    fn fd_proc(t: &Tree, pid: Pid, uid: u32, links: &[&str]) -> Proc {
        let dir = t.0.join(format!("proc/{pid}/fd"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for (i, to) in links.iter().enumerate() {
            symlink(to, dir.join(i.to_string())).unwrap();
        }
        Proc { key: ProcKey { pid, start: 1 }, uid, ..Proc::default() }
    }

    #[test]
    fn socket_owners_are_found_lazily() {
        let t = Tree::new("fds");
        let mut f = Fds::new(&t.0);
        let me = f.uid;
        let procs = vec![
            fd_proc(&t, 1, me, &["socket:[10]", "/dev/null", "pipe:[3]"]),
            fd_proc(&t, 2, me, &["socket:[20]", "socket:[x]", "socket:[21]"]),
            fd_proc(&t, 3, me.wrapping_add(1), &["socket:[30]"]),
            fd_proc(&t, 4, me, &["socket:[40]"]),
        ];
        let cg = |i: usize| [7, 8, 7, 9][i];
        let live = HashSet::from([10, 20, 21, 30, 40, 99]);
        f.tick(&procs);
        // Only scan processes of the same uid in the right cgroup: pid 2 (cgroup 8) and 4 (cgroup 9) are untouched.
        f.resolve(100.0, &[(10, 7), (99, 7)], &procs, cg, &live);
        assert_eq!(f.owner, HashMap::from([(10, procs[0].key)]));
        assert_eq!(f.scanned.keys().map(|k| k.pid).collect::<Vec<_>>(), [1]);
        // Nobody holds 99: remembered, searched again 30 s later even though the process does open it.
        assert_eq!(f.missing.get(&99), Some(&130.0));
        fd_proc(&t, 1, me, &["socket:[10]", "socket:[99]"]);
        f.tick(&procs);
        f.resolve(129.0, &[(99, 7)], &procs, cg, &live);
        assert!(!f.owner.contains_key(&99));
        f.resolve(131.0, &[(99, 7)], &procs, cg, &live);
        assert_eq!(f.owner.get(&99), Some(&procs[0].key));
        // cgroup 0 (the kernel did not report it): scan every process of the same uid.
        f.resolve(132.0, &[(20, 0), (40, 0), (30, 0)], &procs, cg, &live);
        assert_eq!(
            (f.owner.get(&20), f.owner.get(&40), f.owner.get(&30)),
            (Some(&procs[1].key), Some(&procs[3].key), None)
        );
        // A socket that disappears loses its owner; so does a dead process.
        f.tick(&procs[..1]);
        assert!(f.owner.keys().all(|i| [10, 99].contains(i)), "{:?}", f.owner);
        f.resolve(134.0, &[], &procs, cg, &HashSet::from([99]));
        assert_eq!(f.owner.keys().copied().collect::<Vec<_>>(), [99]);
    }

    #[test]
    fn fd_budget_and_denied() {
        let t = Tree::new("budget");
        let mut f = Fds::new(&t.0);
        let me = f.uid;
        let many: Vec<String> = (0..FD_BUDGET).map(|i| format!("pipe:[{i}]")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let procs = vec![fd_proc(&t, 1, me, &many), fd_proc(&t, 2, me, &["socket:[5]"]), fd_proc(&t, 3, me, &[])];
        let live = HashSet::from([5]);
        // SAFETY: geteuid cannot fail.
        let root = unsafe { libc::geteuid() } == 0;
        t.chmod("proc/3/fd", 0);
        f.tick(&procs);
        f.resolve(0.0, &[(5, 0)], &procs, |_| 1, &live);
        // The first process eats the whole budget: not found yet, and not yet treated as absent.
        assert!(f.owner.is_empty() && f.missing.is_empty());
        f.tick(&procs);
        f.resolve(2.0, &[(5, 0)], &procs, |_| 1, &live);
        assert_eq!(f.owner.get(&5), Some(&procs[1].key), "the next tick carries on from the unscanned process");
        f.tick(&procs);
        f.resolve(4.0, &[(6, 0)], &procs, |_| 1, &HashSet::from([6]));
        if !root {
            assert!(!f.readable(&procs[2]) && f.readable(&procs[1]));
        }
        t.chmod("proc/3/fd", 0o755);
    }

    #[test]
    fn dri_fds_and_clients() {
        let t = Tree::new("dri");
        let mut f = Fds::new(&t.0);
        let me = f.uid;
        let procs = vec![
            fd_proc(&t, 1, me, &["/dev/dri/renderD128", "/dev/dri/card1", "/dev/null"]),
            fd_proc(&t, 2, me, &["/dev/dri/renderD128", "/dev/dri/renderD129"]),
            fd_proc(&t, 3, me.wrapping_add(1), &["/dev/dri/renderD128"]),
        ];
        let info = |pid: Pid, fd: u32, driver: &str, pdev: &str, client: u32, ns: u64| {
            let text = format!(
                "drm-driver:\t{driver}\ndrm-client-id:\t{client}\ndrm-pdev:\t{pdev}\ndrm-engine-render:\t{ns} ns\n"
            );
            t.put(&format!("proc/{pid}/fdinfo/{fd}"), text);
        };
        const INTEL: &str = "0000:00:02.0";
        let card = |dir: &str, pdev: &str, nvidia| DrmCard { dir: dir.into(), pdev: pdev.into(), nvidia };
        let cards = [card("card0", "0000:01:00.0", true), card("card1", INTEL, false)];
        // Two fds of the same client (dup), and pid 2 inherited it: counted only once.
        info(1, 0, "i915", INTEL, 4, 1_000_000_000);
        info(1, 1, "i915", INTEL, 4, 1_000_000_000);
        info(2, 0, "i915", INTEL, 4, 1_000_000_000);
        info(2, 1, "nvidia-drm", "0000:01:00.0", 9, 0);
        f.tick(&procs);
        f.find_dri(100.0, &procs);
        assert_eq!(f.dri.len(), 2, "other users' processes are not touched");
        f.read_dri(100.0, false, &cards);
        assert!(f.intel.is_empty(), "the first time only takes a baseline");
        assert_eq!(f.dri[&procs[1].key].1, [0], "a non-Intel fd is dropped");

        // 2.5 s of engine time in 5 s is 50%.
        for (pid, fd) in [(1, 0), (1, 1), (2, 0)] {
            info(pid, fd, "i915", INTEL, 4, 3_500_000_000);
        }
        f.read_dri(105.0, false, &cards);
        assert_eq!(f.intel, [GpuUse { card: 1, pid: 1, util: 50.0, mem: 0 }]);
        // After a gap: take baselines again.
        info(1, 0, "i915", INTEL, 4, 9_000_000_000);
        f.read_dri(500.0, true, &cards);
        assert!(f.intel.is_empty());

        // Once scanned, it is scanned again only 60 s later.
        fd_proc(&t, 1, me, &["/dev/dri/renderD128", "/dev/dri/card1", "/dev/dri/renderD128"]);
        f.tick(&procs);
        f.find_dri(159.0, &procs);
        assert_eq!(f.dri[&procs[0].key].1.len(), 2);
        f.find_dri(160.0, &procs);
        assert_eq!(f.dri[&procs[0].key].1.len(), 3);
    }

    /// Measure on a real machine: `cargo test --release machine_procs -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn machine_procs() {
        let now = || {
            let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
            // SAFETY: pointer to a valid local variable.
            unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut t) };
            t.tv_sec as f64 + t.tv_nsec as f64 / 1e9
        };
        let mut s = Scanner::new(Path::new("/"));
        let ncpu = std::thread::available_parallelism().map_or(0, |n| n.get());
        let mut ms = Vec::new();
        for _ in 0..6 {
            let start = now();
            s.scan(start, false, ncpu);
            ms.push((now() - start) * 1e3);
            std::thread::sleep(std::time::Duration::from_secs(2));
        }
        let mut top: Vec<&Proc> = s.procs.iter().collect();
        top.sort_by(|a, b| b.cpu.total_cmp(&a.cpu));
        println!("scan ms {ms:.1?}; {} process, {} threads, io {:?}", s.procs.len(), s.n_threads, s.io_procs);
        println!("total cpu {:.0}%", top.iter().map(|p| p.cpu).sum::<f32>());
        for p in top.iter().take(12) {
            println!("{:>8} {:>7.1} {:>6} MiB {} [{}]", p.key.pid, p.cpu, p.mem >> 20, p.name, p.app);
        }
        let k = top.iter().max_by_key(|p| p.mem).unwrap().key;
        let start = now();
        let d = s.detail(k, start, 0);
        println!("detail {:.1} ms {d:?}", (now() - start) * 1e3);
    }
}
